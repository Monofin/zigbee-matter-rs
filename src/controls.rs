//! Read a member back before reporting command success. Never replay a mutation.
use crate::observed::Reply;
use anyhow::{Result, bail, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{self, Activity, Directory, Member, Report},
};
use matter_frontend::PowerCommand;
use std::time::Instant;

/// The backend may lose a reply after handing a write to the adapter.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum MutationState {
    #[default]
    NotSent,
    MayHaveApplied,
    Refused,
}

/// A scene permit is checked at mutation admission, after address and attribute
/// awaits. Retiring it never drops a serial transaction already in progress.
#[derive(Default)]
pub(crate) struct Mutation {
    state: MutationState,
    admitted_at: Option<Instant>,
    uncertain_since: Option<Instant>,
    membership: Option<MembershipWindow>,
    permit: Option<matter_frontend::CommandPermit>,
    admission: Option<Box<dyn FnOnce(Instant)>>,
}
pub(crate) struct MembershipWindow {
    pub ieee: u64,
    pub submitted: Instant,
    pub changes: tokio::sync::watch::Receiver<std::collections::BTreeMap<u64, Instant>>,
}
impl MembershipWindow {
    fn current(&self) -> bool {
        self.changes
            .borrow()
            .get(&self.ieee)
            .is_none_or(|&at| at < self.submitted)
    }
}
impl Mutation {
    pub fn new(permit: Option<matter_frontend::CommandPermit>) -> Self {
        Self {
            state: MutationState::NotSent,
            admitted_at: None,
            uncertain_since: None,
            permit,
            admission: None,
            membership: None,
        }
    }
    pub fn bind(&mut self, window: MembershipWindow) {
        self.membership = Some(window);
    }
    pub fn current(&self) -> bool {
        self.membership
            .as_ref()
            .is_none_or(MembershipWindow::current)
    }
    pub fn state(&self) -> MutationState {
        self.state
    }
    pub fn admitted_at(&self) -> Option<Instant> {
        self.admitted_at
    }
    pub fn on_admission(&mut self, observe: impl FnOnce(Instant) + 'static) {
        self.admission = Some(Box::new(observe));
    }
    /// A refused later step cannot undo an earlier confirmed one. Physical
    /// state observed before `step` (including that step's predecessors'
    /// readbacks) is no longer known; reports after it still are.
    pub(crate) fn preserve_partial_change(&mut self, step: Instant) {
        self.state = MutationState::MayHaveApplied;
        self.uncertain_since = Some(step);
    }
    /// Observations older than this may not describe the device any more.
    pub fn uncertain_since(&self) -> Option<Instant> {
        self.uncertain_since.or(self.admitted_at)
    }
    pub(crate) fn admit(&mut self) -> Result<()> {
        if !self.current() || self.permit.as_ref().is_some_and(|p| !p.current()) {
            return Err(matter_frontend::CommandError::Busy.into());
        }
        self.admitted_at.get_or_insert_with(Instant::now);
        self.state = MutationState::MayHaveApplied;
        if let Some(observe) = self.admission.take() {
            observe(self.admitted_at.unwrap());
        }
        Ok(())
    }
}

/// Wait only for the response to this transaction and keep routing unrelated reports.
pub(crate) async fn exchange(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    cluster: u16,
    frame: &mut [u8],
    response: u8,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Reply<Vec<u8>>> {
    ensure!(
        Instant::now() < until && member.current(radio),
        "transaction expired before send"
    );
    let token = member.send(radio, peer.1, cluster, frame, seq).await?;
    loop {
        ensure!(Instant::now() < until, "Zigbee response timed out");
        let Activity::Report(r) = device_reports::next_or(
            radio,
            directory,
            |_, _| true,
            tokio::time::sleep_until(until.into()),
        )
        .await?
        else {
            bail!("Zigbee response timed out")
        };
        ensure!(member.current(radio), "device rejoined during transaction");
        if r.ieee == peer.0
            && r.endpoint == peer.1
            && r.destination == 1
            && r.profile == 0x0104
            && r.cluster == cluster
            && let [control, tsn, cmd, payload @ ..] = r.body.as_slice()
            && control & 0xef == 0x08
            && *tsn == token
            && *cmd == response
        {
            return Ok(Reply {
                value: payload.to_vec(),
                received: r.received,
            });
        }
        other(&r)?;
    }
}

pub(crate) async fn read_attr(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    (cluster, attr, ty): (u16, u16, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Reply<Vec<u8>>> {
    let [lo, hi] = attr.to_le_bytes();
    let reply = exchange(
        radio,
        directory,
        member,
        peer,
        cluster,
        &mut [0x10, 0, 0, lo, hi],
        1,
        seq,
        until,
        other,
    )
    .await?;
    ensure!(
        reply.value.starts_with(&[lo, hi, 0, ty]),
        "attribute read failed or returned an unexpected type"
    );
    Ok(reply.map(|p| p[4..].to_vec()))
}

pub(crate) async fn write_attr(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    (cluster, attr, ty): (u16, u16, u8),
    value: &[u8],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<()> {
    let [lo, hi] = attr.to_le_bytes();
    let mut frame = vec![0x10, 0, 2, lo, hi, ty];
    frame.extend(value);
    ensure!(
        Instant::now() < until && member.current(radio),
        "write expired before send"
    );
    mutation.admit()?;
    let reply = exchange(
        radio, directory, member, peer, cluster, &mut frame, 4, seq, until, other,
    )
    .await?;
    if matches!(reply.value.as_slice(), [status, a, b] if *status!=0 && [*a,*b]==[lo,hi]) {
        mutation.state = MutationState::Refused;
    }
    ensure!(reply.value == [0], "device rejected attribute write");
    Ok(())
}

pub(crate) async fn command_ack(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    cluster: u16,
    frame: &mut [u8],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Instant> {
    ensure!(
        Instant::now() < until && member.current(radio),
        "command expired before send"
    );
    mutation.admit()?;
    let reply = exchange(
        radio, directory, member, peer, cluster, frame, 0x0b, seq, until, other,
    )
    .await?;
    if matches!(reply.value.as_slice(), [cmd,status] if *cmd==frame[2] && *status!=0) {
        mutation.state = MutationState::Refused;
    }
    ensure!(reply.value == [frame[2], 0], "device rejected command");
    Ok(reply.received)
}
async fn read_member(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Reply<bool>> {
    let raw = read_attr(
        radio,
        directory,
        member,
        peer,
        (6, 0, 0x10),
        seq,
        until,
        other,
    )
    .await?;
    match raw.value.as_slice() {
        [v @ 0..=1] => Ok(Reply {
            value: *v == 1,
            received: raw.received,
        }),
        _ => bail!("invalid OnOff value"),
    }
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Reply<bool>> {
    let member = directory.resolve(radio, peer.0, seq, until, other).await?;
    read_member(radio, directory, &member, peer, seq, until, other).await
}
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    op: PowerCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Reply<bool>> {
    let member = directory.resolve(radio, peer.0, seq, until, other).await?;
    let (command, want) = match op {
        PowerCommand::Off => (0, false),
        PowerCommand::On => (1, true),
        PowerCommand::Toggle => (
            2,
            !read_member(radio, directory, &member, peer, seq, until, other)
                .await?
                .value,
        ),
    };
    ensure!(Instant::now() < until, "command expired before send");
    command_ack(
        radio,
        directory,
        &member,
        peer,
        6,
        &mut [1, 0, command],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let confirmed = read_member(radio, directory, &member, peer, seq, until, other).await?;
    ensure!(
        confirmed.value == want,
        "device did not confirm requested state"
    );
    Ok(confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superseded_scene_cannot_admit_its_next_mutation() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(2);
        let commands = matter_frontend::Commands::new(sender);
        let permit = commands.reserve(2);
        let mut mutation = Mutation::new(Some(permit));
        let _newer = commands.reserve(2);
        assert!(mutation.admit().is_err());
        assert!(mutation.state() == MutationState::NotSent);
    }

    #[test]
    fn retiring_a_scene_keeps_an_already_admitted_write_uncertain() {
        let (sender, _receiver) = tokio::sync::mpsc::channel(2);
        let commands = matter_frontend::Commands::new(sender);
        let permit = commands.reserve(2);
        let mut mutation = Mutation::new(Some(permit));
        mutation.admit().unwrap();
        let _newer = commands.reserve(2);
        assert!(mutation.admit().is_err());
        assert!(mutation.state() == MutationState::MayHaveApplied);
    }
}

#[cfg(test)]
mod membership_tests {
    use super::*;
    use std::collections::BTreeMap;
    #[test]
    fn queued_and_partially_applied_intents_respect_the_original_membership() {
        let start = Instant::now();
        let (changes, rx) = tokio::sync::watch::channel(BTreeMap::new());
        let mut command = Mutation::new(None);
        command.bind(MembershipWindow {
            ieee: 42,
            submitted: start,
            changes: rx,
        });
        changes.send_modify(|m| {
            m.insert(17, start);
        });
        assert!(command.admit().is_ok());
        changes.send_modify(|m| {
            m.insert(42, start);
        });
        assert!(command.admit().is_err());
        assert!(command.state() == MutationState::MayHaveApplied);
        let mut queued = Mutation::new(None);
        queued.bind(MembershipWindow {
            ieee: 42,
            submitted: start,
            changes: changes.subscribe(),
        });
        assert!(queued.admit().is_err());
        assert!(queued.state() == MutationState::NotSent);
    }
}
