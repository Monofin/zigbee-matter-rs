//! Read a member back after each command. Never replay a mutation.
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
    settles_at: Option<Instant>,
    membership: Option<MembershipWindow>,
    permit: Option<matter_frontend::CommandPermit>,
    admission: Option<Box<dyn FnOnce(Instant)>>,
    sent: Option<Box<dyn FnOnce()>>,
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
            settles_at: None,
            permit,
            admission: None,
            sent: None,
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
    /// Run `observe` once, when the radio has handed a command of this
    /// mutation to the network.
    pub fn on_sent(&mut self, observe: impl FnOnce() + 'static) {
        self.sent = Some(Box::new(observe));
    }
    pub(crate) fn sent(&mut self) {
        if let Some(observe) = self.sent.take() {
            observe();
        }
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
    /// When a device still fading to the state it accepted has got there: its
    /// OnOff is to be read again then.
    pub fn settles_at(&self) -> Option<Instant> {
        self.settles_at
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

/// One device transaction at a time, as seen by a command: address resolution
/// and a correlated request and response.
///
/// [`Inline`] drives the radio itself and routes unrelated reports while it
/// waits. [`crate::pipeline::Pipelined`] hands each request to the radio loop
/// and waits for the loop to route the response back, so commands to different
/// devices are in flight together.
/// Whether work bounded by `until` may still start: always when there is no
/// deadline.
pub(crate) fn open(until: Option<Instant>) -> bool {
    until.is_none_or(|until| Instant::now() < until)
}

/// How a command or read reaches its device. `until` of `None` puts no
/// deadline on the transaction: it ends on the stack's delivery verdict, the
/// device's answer or the device leaving or rejoining. Only the pipeline
/// takes that, since a transaction waiting there holds up no other device.
pub(crate) trait Link {
    async fn resolve(&mut self, ieee: u64, until: Option<Instant>) -> Result<Member>;
    /// Send a ZCL frame (its sequence number is assigned on send) and wait for
    /// the response command `response` with the same sequence number.
    async fn exchange(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Option<Instant>,
    ) -> Result<Reply<Vec<u8>>>;
    /// [`Link::exchange`], calling `sent` once the frame is on its way. A link
    /// that cannot tell when that is calls it with the response.
    #[allow(clippy::too_many_arguments)]
    async fn exchange_reporting_send(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Option<Instant>,
        sent: &mut dyn FnMut(),
    ) -> Result<Reply<Vec<u8>>> {
        let reply = self
            .exchange(member, peer, cluster, frame, response, until)
            .await?;
        sent();
        Ok(reply)
    }
    /// Send a command, calling `sent` once it is on its way, and wait until
    /// the device has it: its answer, or the stack's word that the frame was
    /// delivered. A link that does not follow deliveries waits for the answer.
    #[allow(clippy::too_many_arguments)]
    async fn hand_over(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Option<Instant>,
        sent: &mut dyn FnMut(),
    ) -> Result<Handed> {
        self.exchange_reporting_send(member, peer, cluster, frame, response, until, sent)
            .await
            .map(Handed::Answered)
    }
}

/// How far a command handed over by [`Link::hand_over`] got.
pub(crate) enum Handed {
    Answered(Reply<Vec<u8>>),
    /// Delivered at `at`. The answer may still come, or be lost on the way.
    Delivered {
        at: Instant,
        answer: tokio::sync::oneshot::Receiver<Result<Reply<Vec<u8>>>>,
    },
}

/// A [`Link`] that owns the radio for the whole transaction.
pub(crate) struct Inline<'a, 'r, F> {
    pub radio: &'a mut Ezsp<'r>,
    pub directory: &'a Directory,
    pub seq: &'a mut u8,
    pub other: &'a mut F,
}

impl<F: FnMut(&Report) -> Result<()>> Link for Inline<'_, '_, F> {
    async fn resolve(&mut self, ieee: u64, until: Option<Instant>) -> Result<Member> {
        let until = until.ok_or_else(|| anyhow::anyhow!("an inline transaction needs a deadline"))?;
        resolve(
            self.radio,
            self.directory,
            ieee,
            self.seq,
            until,
            self.other,
        )
        .await
    }
    async fn exchange(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Option<Instant>,
    ) -> Result<Reply<Vec<u8>>> {
        let until = until.ok_or_else(|| anyhow::anyhow!("an inline transaction needs a deadline"))?;
        exchange(
            self.radio,
            self.directory,
            member,
            peer,
            cluster,
            frame,
            response,
            self.seq,
            until,
            self.other,
        )
        .await
    }
}

/// Whether `r` is the ZCL response `response` to the frame sent to `peer` on
/// `cluster` with sequence number `token`.
pub(crate) fn answers(
    r: &Report,
    peer: (u64, u8),
    cluster: u16,
    token: u8,
    response: u8,
) -> Option<&[u8]> {
    if r.ieee == peer.0
        && r.endpoint == peer.1
        && r.destination == 1
        && r.profile == 0x0104
        && r.cluster == cluster
        && let Some((control, tsn, cmd, payload)) = split_header(&r.body)
        && control & 0xeb == 0x08
        && tsn == token
        && cmd == response
    {
        Some(payload)
    } else {
        None
    }
}

/// A ZCL frame's control, sequence number, command and payload, past any
/// manufacturer code.
fn split_header(body: &[u8]) -> Option<(u8, u8, u8, &[u8])> {
    match body {
        [control, _, _, tsn, cmd, payload @ ..] if control & 0x04 != 0 => Some((*control, *tsn, *cmd, payload)),
        [control, tsn, cmd, payload @ ..] if control & 0x04 == 0 => Some((*control, *tsn, *cmd, payload)),
        _ => None,
    }
}

/// Whether `r` is the cluster-specific response `response` to the frame sent
/// to `peer` on `cluster` with sequence number `token`.
pub(crate) fn answers_specific(
    r: &Report,
    peer: (u64, u8),
    cluster: u16,
    token: u8,
    response: u8,
) -> Option<&[u8]> {
    if r.ieee == peer.0
        && r.endpoint == peer.1
        && r.destination == 1
        && r.profile == 0x0104
        && r.cluster == cluster
        && let [control, tsn, cmd, payload @ ..] = r.body.as_slice()
        && control & 0xef == 0x09
        && *tsn == token
        && *cmd == response
    {
        Some(payload)
    } else {
        None
    }
}

/// A Default Response standing in for a cluster-specific response.
#[derive(Debug)]
pub(crate) struct DefaultResponse {
    command: u8,
    status: u8,
}
impl std::fmt::Display for DefaultResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "device answered command {:#04x} with status {:#04x}", self.command, self.status)
    }
}
impl std::error::Error for DefaultResponse {}

/// Send a cluster-specific command and wait for its response, which has
/// the same command ID (as Door Lock's do) and a status first: refused
/// unless it is SUCCESS.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn command_response(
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
) -> Result<Reply<Vec<u8>>> {
    ensure!(
        Instant::now() < until && member.current(radio),
        "command expired before send"
    );
    mutation.admit()?;
    let reply = exchange(radio, directory, member, peer, cluster, frame, frame[2], seq, until, other)
        .await;
    mutation.sent();
    let reply = match reply {
        Ok(r) => r,
        Err(e) => {
            if e.downcast_ref::<DefaultResponse>().is_some() {
                mutation.state = MutationState::Refused;
            }
            return Err(e);
        }
    };
    if reply.value.first() != Some(&0) {
        mutation.state = MutationState::Refused;
        bail!("device refused command: {:02x?}", reply.value);
    }
    Ok(reply)
}

/// Resolve `ieee` to a current member. An address the directory and adapter
/// do not know is asked of the network; while the answer is on its way,
/// pipelined commands keep going and unrelated reports are routed.
pub(crate) async fn resolve(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    ieee: u64,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Member> {
    if let Some(member) = directory.lookup(radio, ieee).await? {
        return Ok(member);
    }
    ensure!(Instant::now() < until, "address resolution expired");
    let (reply, answer) = tokio::sync::oneshot::channel();
    directory.discover(radio, ieee, seq, reply).await;
    tokio::pin!(answer);
    enum Wake {
        Answer(Result<Member>),
        Abandoned,
        Pipeline,
        Expired,
    }
    loop {
        let wake = async {
            tokio::select! {
                biased;
                answer = &mut answer => match answer {
                    Ok(member) => Wake::Answer(member),
                    Err(_) => Wake::Abandoned,
                },
                _ = crate::pipeline::ready(crate::pipeline::Scope::Sends) => Wake::Pipeline,
                _ = tokio::time::sleep_until(until.into()) => Wake::Expired,
            }
        };
        match device_reports::next_or(radio, directory, |_, _| true, wake).await? {
            Activity::Report(r) => {
                directory.sweep_discoveries(radio);
                if !crate::pipeline::deliver(&r) {
                    other(&r)?;
                }
            }
            Activity::Wake(Wake::Answer(member)) => return member,
            Activity::Wake(Wake::Abandoned) => bail!("address discovery abandoned"),
            Activity::Wake(Wake::Expired) => bail!("address discovery expired"),
            Activity::Wake(Wake::Pipeline) => {
                crate::pipeline::serve(radio, directory, seq).await;
                crate::pipeline::sweep(radio, directory);
            }
        }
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
    // A cluster-specific command answered by its own response, which a
    // Default Response stands in for when the device refuses it.
    let specific = frame[0] & 0x03 == 0x01 && response != 0x0b;
    let command = frame[2];
    let token = member.send(radio, peer.1, cluster, frame, seq).await?;
    loop {
        ensure!(Instant::now() < until, "Zigbee response timed out");
        // Pipelined commands keep going while this transaction waits.
        let wake = async {
            tokio::select! {
                _ = tokio::time::sleep_until(until.into()) => false,
                _ = crate::pipeline::ready(crate::pipeline::Scope::Sends) => true,
            }
        };
        let r = match device_reports::next_or(radio, directory, |_, _| true, wake).await? {
            Activity::Report(r) => r,
            Activity::Wake(true) => {
                crate::pipeline::serve(radio, directory, seq).await;
                crate::pipeline::sweep(radio, directory);
                continue;
            }
            Activity::Wake(false) => bail!("Zigbee response timed out"),
        };
        ensure!(member.current(radio), "device rejoined during transaction");
        if specific {
            if let Some(payload) = answers_specific(&r, peer, cluster, token, response) {
                return Ok(Reply {
                    value: payload.to_vec(),
                    received: r.received,
                });
            }
            if let Some(&[c, status]) = answers(&r, peer, cluster, token, 0x0b)
                && c == command
            {
                return Err(DefaultResponse { command, status }.into());
            }
        } else if let Some(payload) = answers(&r, peer, cluster, token, response) {
            return Ok(Reply {
                value: payload.to_vec(),
                received: r.received,
            });
        }
        if crate::pipeline::deliver(&r) {
            continue;
        }
        other(&r)?;
    }
}

pub(crate) async fn read_attr(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    attr: (u16, u16, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Reply<Vec<u8>>> {
    let mut link = Inline {
        radio,
        directory,
        seq,
        other,
    };
    read_attr_via(&mut link, member, peer, attr, until).await
}

pub(crate) async fn read_attr_via(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    attr: (u16, u16, u8),
    until: Instant,
) -> Result<Reply<Vec<u8>>> {
    read_attr_on(link, member, peer, attr, Some(until)).await
}

/// [`read_attr_via`], with no deadline when `until` is `None`.
async fn read_attr_on(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    (cluster, attr, ty): (u16, u16, u8),
    until: Option<Instant>,
) -> Result<Reply<Vec<u8>>> {
    let [lo, hi] = attr.to_le_bytes();
    let reply = link
        .exchange(member, peer, cluster, &mut [0x10, 0, 0, lo, hi], 1, until)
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
    attr: (u16, u16, u8),
    value: &[u8],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<()> {
    ensure!(member.current(radio), "write expired before send");
    let mut link = Inline {
        radio,
        directory,
        seq,
        other,
    };
    write_attr_via(&mut link, member, peer, attr, value, until, mutation).await
}

pub(crate) async fn write_attr_via(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    (cluster, attr, ty): (u16, u16, u8),
    value: &[u8],
    until: Instant,
    mutation: &mut crate::controls::Mutation,
) -> Result<()> {
    let [lo, hi] = attr.to_le_bytes();
    let mut frame = vec![0x10, 0, 2, lo, hi, ty];
    frame.extend(value);
    ensure!(Instant::now() < until, "write expired before send");
    mutation.admit()?;
    let reply = link
        .exchange(member, peer, cluster, &mut frame, 4, Some(until))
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
    ensure!(member.current(radio), "command expired before send");
    let mut link = Inline {
        radio,
        directory,
        seq,
        other,
    };
    command_ack_via(&mut link, member, peer, cluster, frame, until, mutation).await
}

pub(crate) async fn command_ack_via(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    cluster: u16,
    frame: &mut [u8],
    until: Instant,
    mutation: &mut crate::controls::Mutation,
) -> Result<Instant> {
    command_ack_on(link, member, peer, cluster, frame, Some(until), mutation).await
}

/// [`command_ack_via`], with no deadline when `until` is `None`.
async fn command_ack_on(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    cluster: u16,
    frame: &mut [u8],
    until: Option<Instant>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Instant> {
    ensure!(open(until), "command expired before send");
    mutation.admit()?;
    let reply = link
        .exchange_reporting_send(member, peer, cluster, frame, 0x0b, until, &mut || {
            mutation.sent()
        })
        .await?;
    accepted(&reply, frame[2], mutation)?;
    Ok(reply.received)
}

/// Check the Default Response to `command`.
fn accepted(reply: &Reply<Vec<u8>>, command: u8, mutation: &mut Mutation) -> Result<()> {
    if matches!(reply.value.as_slice(), [cmd,status] if *cmd==command && *status!=0) {
        mutation.state = MutationState::Refused;
    }
    ensure!(reply.value == [command, 0], "device rejected command");
    Ok(())
}

async fn read_member(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    until: Option<Instant>,
) -> Result<Reply<bool>> {
    let raw = read_attr_on(link, member, peer, (6, 0, 0x10), until).await?;
    match raw.value.as_slice() {
        [v @ 0..=1] => Ok(Reply {
            value: *v == 1,
            received: raw.received,
        }),
        _ => bail!("invalid OnOff value"),
    }
}

/// [`read`] over any [`Link`], such as the pipeline.
pub(crate) async fn read_via(link: &mut impl Link, peer: (u64, u8), until: Instant) -> Result<Reply<bool>> {
    let member = link.resolve(peer.0, Some(until)).await?;
    read_member(link, &member, peer, Some(until)).await
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Reply<bool>> {
    let mut link = Inline {
        radio,
        directory,
        seq,
        other,
    };
    let member = link.resolve(peer.0, Some(until)).await?;
    read_member(&mut link, &member, peer, Some(until)).await
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    peer: (u64, u8),
    op: PowerCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Reply<bool>> {
    let mut link = Inline {
        radio,
        directory,
        seq,
        other,
    };
    execute_via(&mut link, peer, op, Some(until), mutation).await
}

/// How long the lamp fades when switched to `on`, by its own Level Control
/// settings: OnTransitionTime or OffTransitionTime where it has one, else
/// OnOffTransitionTime (ZCL 3.10.2.2). They count tenths of a second, so the
/// fade may run up to a tenth past the value. `None` for a device that does
/// not fade or does not say.
async fn fade(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    on: bool,
    until: Option<Instant>,
) -> Result<Option<std::time::Duration>> {
    let own = if on { 0x12 } else { 0x13 };
    let reply = link
        .exchange(member, peer, 8, &mut [0x10, 0, 0, 0x10, 0, own, 0], 1, until)
        .await?;
    Ok(fade_time(&reply.value, own))
}

/// The fade in a Read Attributes Response holding OnOffTransitionTime (0x10)
/// and `own`, which overrides it unless it is absent or 0xffff.
fn fade_time(mut records: &[u8], own: u8) -> Option<std::time::Duration> {
    let (mut shared, mut specific) = (None, None);
    loop {
        records = match records {
            [id, 0, 0, 0x21, lo, hi, rest @ ..] => {
                let ticks = Some(u16::from_le_bytes([*lo, *hi])).filter(|&v| v != 0xffff);
                if *id == own {
                    specific = ticks;
                } else if *id == 0x10 {
                    shared = ticks;
                }
                rest
            }
            [_, _, status, rest @ ..] if *status != 0 => rest,
            _ => break,
        };
    }
    specific
        .or(shared)
        .filter(|&ticks| ticks > 0)
        .map(|ticks| std::time::Duration::from_millis((u64::from(ticks) + 1) * 100))
}

/// Read back what `command` did once the stack has delivered it, without
/// waiting for its answer first: the answer can be lost on the way, and the
/// read-back shows the state all the same. Also returns when the device
/// accepted the command, if its answer came before the read-back's.
async fn read_delivered(
    link: &mut impl Link,
    member: &Member,
    peer: (u64, u8),
    command: u8,
    mut answer: tokio::sync::oneshot::Receiver<Result<Reply<Vec<u8>>>>,
    until: Option<Instant>,
    mutation: &mut Mutation,
) -> Result<(Reply<bool>, Option<Instant>)> {
    let read = read_member(link, member, peer, until);
    tokio::pin!(read);
    let mut accepted_at = None;
    loop {
        tokio::select! {
            biased;
            reply = &mut answer, if accepted_at.is_none() => {
                let reply = reply.map_err(|_| anyhow::anyhow!("radio loop dropped the transaction"))??;
                accepted(&reply, command, mutation)?;
                accepted_at = Some(reply.received);
            }
            state = &mut read => return Ok((state?, accepted_at)),
        }
    }
}

/// Send the command, then read the state back. Toggle reports whatever state
/// the device reads back after acknowledging it: reading first as well would
/// add a radio round trip before the command is even sent. With `until` of
/// `None` the command has no deadline (see [`Link`]).
pub(crate) async fn execute_via(
    link: &mut impl Link,
    peer: (u64, u8),
    op: PowerCommand,
    until: Option<Instant>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Reply<bool>> {
    let member = link.resolve(peer.0, until).await?;
    let (command, want) = match op {
        PowerCommand::Off => (0, false),
        PowerCommand::On => (1, true),
        PowerCommand::Toggle => {
            command_ack_on(link, &member, peer, 6, &mut [1, 0, 2], until, mutation).await?;
            return read_member(link, &member, peer, until).await;
        }
    };
    ensure!(open(until), "command expired before send");
    mutation.admit()?;
    let handed = link
        .hand_over(&member, peer, 6, &mut [1, 0, command], 0x0b, until, &mut || {
            mutation.sent()
        })
        .await?;
    let (since, state, answered) = match handed {
        Handed::Answered(reply) => {
            accepted(&reply, command, mutation)?;
            let state = read_member(link, &member, peer, until).await?;
            (reply.received, state, true)
        }
        Handed::Delivered { at, answer } => {
            let (state, accepted_at) =
                read_delivered(link, &member, peer, command, answer, until, mutation).await?;
            (accepted_at.unwrap_or(at), state, accepted_at.is_some())
        }
    };
    if state.value == want {
        return Ok(state);
    }
    // A lamp that fades keeps its old OnOff until the fade ends. It has taken
    // the command, so that is its state to serve; the radio loop reads it
    // again once the lamp's own fade time has passed.
    if let Ok(Some(fade)) = fade(link, &member, peer, want, until).await {
        mutation.settles_at = Some(since + fade);
        return Ok(Reply { value: want, received: state.received });
    }
    // Read before the device answered the command, the state may be the one
    // before it.
    if !answered {
        let state = read_member(link, &member, peer, until).await?;
        if state.value == want {
            return Ok(state);
        }
    }
    bail!("device did not confirm requested state")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(body: &[u8]) -> Report {
        Report {
            received: Instant::now(),
            ieee: 7,
            profile: 0x0104,
            destination: 1,
            endpoint: 2,
            cluster: 6,
            body: body.to_vec(),
        }
    }

    #[test]
    fn only_the_correlated_response_answers_a_transaction() {
        // Default response to command 1 with status 0, sequence 9.
        let r = report(&[0x18, 9, 0x0b, 1, 0]);
        assert_eq!(answers(&r, (7, 2), 6, 9, 0x0b), Some(&[1, 0][..]));
        // Another sequence number, response command, cluster, endpoint or device.
        assert_eq!(answers(&r, (7, 2), 6, 8, 0x0b), None);
        assert_eq!(answers(&r, (7, 2), 6, 9, 0x01), None);
        assert_eq!(answers(&r, (7, 2), 8, 9, 0x0b), None);
        assert_eq!(answers(&r, (7, 3), 6, 9, 0x0b), None);
        assert_eq!(answers(&r, (8, 2), 6, 9, 0x0b), None);
        // A client-to-server frame with the same sequence is not a response.
        assert_eq!(
            answers(&report(&[0x10, 9, 0x0b, 1, 0]), (7, 2), 6, 9, 0x0b),
            None
        );
    }

    #[test]
    fn send_observer_runs_once() {
        let seen = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut mutation = Mutation::new(None);
        let counter = seen.clone();
        mutation.on_sent(move || counter.set(counter.get() + 1));
        mutation.sent();
        mutation.sent();
        assert_eq!(seen.get(), 1);
    }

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
