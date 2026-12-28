//! Receive a ZCL message with a verified physical sender. The application selects
//! endpoints before requesting an address lookup, and owns all device semantics.
use crate::{
    ash::{Ezsp, Next},
    coordinator::request,
    received_frame::incoming,
};
use anyhow::Result;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::sync::{oneshot, watch};
mod reverse;

pub struct Report {
    pub received: std::time::Instant,
    pub ieee: u64,
    pub profile: u16,
    pub destination: u8,
    pub endpoint: u8,
    pub cluster: u16,
    pub body: Vec<u8>,
}

impl Report {
    /// Endpoint 1 preserves legacy bindings. New complementary endpoints are
    /// accepted only for the cluster and direction they actually advertise.
    pub fn local_destination(&self) -> bool {
        self.destination == 0xff || local_cluster(self.destination, self.cluster, &self.body)
    }
}

fn local_cluster(endpoint: u8, cluster: u16, body: &[u8]) -> bool {
    endpoint == 1
        || zigbee_zcl::Frame::decode(body).ok().is_some_and(|frame| {
            crate::interview::accepts_cluster(endpoint, cluster, frame.header.direction)
        })
}

pub enum Activity<T> {
    Report(Report),
    Wake(T),
}

/// The network was asked for a device's address and nobody answered in time.
#[derive(Debug)]
pub struct Unlocated;
impl std::fmt::Display for Unlocated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("address discovery expired")
    }
}
impl std::error::Error for Unlocated {}

/// Only on-air or adapter-verified assignments from the current serial session.
pub struct Directory {
    members: RefCell<BTreeMap<u64, Member>>,
    // Passive observations need the same membership lifetime as outgoing work,
    // but do not change the existing address-lookup/cache policy.
    observed: RefCell<BTreeMap<u64, Member>>,
    invalidations: watch::Sender<BTreeMap<u64, Instant>>,
    peers: Arc<Mutex<BTreeSet<u64>>>,
    fixed_inventory: bool,
    reverse: RefCell<reverse::Reverse>,
    announced: Announcements,
    rejoined: crate::ash::Rejoins,
    outcomes: RefCell<Outcomes>,
    progress: watch::Sender<u64>,
    discoveries: RefCell<Vec<Discovery>>,
    mesh: RefCell<crate::mesh::Mesh>,
    /// When a frame of any kind (ZCL, ZDO) last came from each configured
    /// peer whose address was verified or current when it arrived.
    heard: RefCell<BTreeMap<u64, Instant>>,
}

/// A network-address request on the air. Its answer is matched as frames
/// arrive, wherever the radio is being read, so the lookup holds no radio wait.
struct Discovery {
    ieee: u64,
    seq: u8,
    guard: crate::ash::SenderGuard,
    waiters: Vec<oneshot::Sender<Result<Member>>>,
}

/// Recent stack completions for host transmissions and ZDO responses, so a
/// caller can wait for the network's own verdict on a frame it sent.
#[derive(Default)]
struct Outcomes {
    /// (destination short, message tag) -> EmberStatus of the stack's verdict.
    sent: std::collections::VecDeque<(u16, u8, u8, Instant)>,
    /// (sender short, ZDO cluster, body).
    zdo: std::collections::VecDeque<(u16, u16, Vec<u8>, Instant)>,
}
const OUTCOME_HISTORY: usize = 64;
/// Device announcements from configured peers, oldest first, for the
/// application to act on (for example a lamp's power-on settings).
pub type Announcements = Arc<Mutex<Vec<(u64, Instant)>>>;
impl Default for Directory {
    fn default() -> Self {
        Self {
            members: RefCell::default(),
            observed: RefCell::default(),
            invalidations: watch::channel(BTreeMap::new()).0,
            peers: Arc::default(),
            fixed_inventory: false,
            reverse: RefCell::default(),
            announced: Arc::default(),
            rejoined: Arc::default(),
            outcomes: RefCell::default(),
            progress: watch::channel(0).0,
            discoveries: RefCell::default(),
            mesh: RefCell::default(),
            heard: RefCell::default(),
        }
    }
}

pub(crate) async fn decode(
    radio: &mut Ezsp<'_>,
    cb: crate::ash::Callback,
    source: Option<u64>,
    directory: &Directory,
    interested: impl Fn(u8, u16) -> bool,
) -> Result<Option<Report>> {
    // The ASH layer has already retired assignments affected by this callback
    // (and by any buffered later barrier). Notify consumers before another
    // application report is permitted to update those devices.
    directory.retire_invalid(radio, cb.received);
    directory.reverse.borrow_mut().prune(radio, Instant::now());
    if cb.id == 0x3f
        && let [_, lo, hi, _aps @ .., tag, status, _len] = cb.payload.get(..17).unwrap_or_default()
    {
        directory.record_sent(
            u16::from_le_bytes([*lo, *hi]),
            *tag,
            *status,
            cb.received,
        );
    }
    if cb.id == crate::mesh::ROUTE_RECORD
        && let Some(record) = crate::mesh::route_record(&cb.payload)
        && crate::ash::valid_pair(record.ieee, record.short)
        && let Some(line) = directory.mesh.borrow_mut().route(record, cb.received)
    {
        eprintln!("{line}");
    }
    if cb.id != 0x45 {
        radio
            .dispatch_services(&cb, source)
            .await
            .map_err(|e| anyhow::anyhow!("protocol service: {e:?}"))?;
        crate::coordinator::observe(cb, radio.joining_opened())?;
        return Ok(None);
    }
    let Ok(msg) = incoming(&cb.payload) else {
        return Ok(None);
    };
    {
        // Who sent it, when already known without asking the radio.
        let known = source.or_else(|| {
            directory
                .members
                .borrow()
                .values()
                .chain(directory.observed.borrow().values())
                .find(|m| m.0.short() == msg.sender && m.current(radio))
                .map(|m| m.0.ieee())
        });
        directory
            .mesh
            .borrow_mut()
            .frame(msg.sender, known, msg.last_hop_lqi, cb.received);
        if let Some(ieee) = known
            && directory.accepts(ieee)
        {
            directory
                .heard
                .borrow_mut()
                .entry(ieee)
                .and_modify(|at| *at = (*at).max(cb.received))
                .or_insert(cb.received);
        }
    }
    if msg.aps.profile == 0 {
        if msg.aps.cluster & 0x8000 != 0 && msg.aps.src == 0 && msg.aps.dst == 0 {
            directory.record_zdo(msg.sender, msg.aps.cluster, msg.body, cb.received);
        }
        if let Some(ieee) = announcement(&msg)
            && directory.accepts(ieee)
        {
            let mut queue = directory.announced.lock().unwrap();
            // Bounded: a consumer that stops draining cannot grow it forever.
            if queue.len() < 256 {
                queue.push((ieee, cb.received));
            }
        }
        radio
            .dispatch_services(&cb, source)
            .await
            .map_err(|e| anyhow::anyhow!("protocol service: {e:?}"))?;
        directory
            .reverse
            .borrow_mut()
            .response(radio, &cb, source, directory)?;
        directory.discovered(radio, &msg, source, cb.received)?;
        return directory.recovered(radio, &interested).await;
    }
    if !application_input(&msg)
        || !(interested(msg.aps.src, msg.aps.cluster) || radio.service_input(&msg))
    {
        return Ok(None);
    }
    let guard = radio.sender_guard();
    let cached = || {
        directory
            .members
            .borrow()
            .values()
            .chain(directory.observed.borrow().values())
            .find(|m| m.0.short() == msg.sender && m.current(radio))
            .map(|m| m.0.ieee())
    };
    let ieee = if let Some(id) = source
        .or_else(cached)
        .or_else(|| radio.verified_sender(msg.sender))
    {
        id
    } else {
        if directory.reverse.borrow_mut().waiting(radio, msg.sender) {
            directory
                .reverse
                .borrow_mut()
                .hold(radio, msg.sender, cb.clone(), guard);
            return Ok(None);
        }
        if !radio.sender_lookup_unambiguous(msg.sender, None) {
            return Ok(None);
        }
        let raw = request(radio, 0x61, &msg.sender.to_le_bytes()).await?;
        let [0, bytes @ ..] = raw.as_slice() else {
            let args = directory
                .reverse
                .borrow_mut()
                .hold(radio, msg.sender, cb.clone(), guard);
            if let Some(args) = args {
                let result = radio.probe_ieee(msg.sender, &args).await?;
                if !matches!(result.as_slice(), [0, _]) {
                    directory.reverse.borrow_mut().rejected(msg.sender);
                }
            }
            return Ok(None);
        };
        let id = u64::from_le_bytes(bytes.try_into()?);
        if !crate::ash::valid_pair(id, msg.sender)
            || !radio.sender_lookup_unambiguous(msg.sender, Some(id))
        {
            return Ok(None);
        }
        if radio.has_buffered_callbacks() {
            // Verify both NCP indexes before accepting buffered input. Only
            // session-local verified assignments are cached, never short IDs
            // restored from a persistent device inventory.
            let forward = request(radio, 0x60, &id.to_le_bytes()).await?;
            if forward.as_slice() != msg.sender.to_le_bytes()
                || !radio.sender_lookup_unambiguous(msg.sender, Some(id))
            {
                return Ok(None);
            }
        }
        id
    };
    let recovered = directory
        .reverse
        .borrow_mut()
        .direct(radio, &cb, ieee, directory)?;
    if recovered {
        return directory.recovered(radio, &interested).await;
    }
    directory.deliver(radio, cb, ieee, &interested).await
}

/// A ZDO Device_annce (0x0013) sent by the device it names.
fn announcement(msg: &crate::received_frame::Incoming<'_>) -> Option<u64> {
    if (msg.aps.profile, msg.aps.cluster, msg.aps.src, msg.aps.dst) != (0, 0x0013, 0, 0) {
        return None;
    }
    let [_, lo, hi, ieee @ .., _capability] = msg.body else {
        return None;
    };
    let node = u16::from_le_bytes([*lo, *hi]);
    let ieee = u64::from_le_bytes(ieee.try_into().ok()?);
    (node == msg.sender && crate::ash::valid_pair(ieee, node)).then_some(ieee)
}

fn application_input(msg: &crate::received_frame::Incoming<'_>) -> bool {
    matches!(msg.aps.profile, 0x0104 | 0xc05e)
        && (1..=240).contains(&msg.aps.src)
        && matches!(msg.kind, 0 | 1 | 2 | 4)
        && (local_cluster(msg.aps.dst, msg.aps.cluster, msg.body)
            || msg.aps.dst == 0xff && matches!(msg.kind, 2 | 4))
}

fn attributed(
    radio: &Ezsp<'_>,
    directory: &Directory,
    cb: crate::ash::Callback,
    ieee: u64,
) -> Result<Option<Report>> {
    let msg = incoming(&cb.payload)?;
    if !application_input(&msg)
        || !crate::ash::valid_pair(ieee, msg.sender)
        || !radio.adapter_mapping_at(ieee, msg.sender, cb.received)
    {
        return Ok(None);
    }
    directory.retire_invalid(radio, cb.received);
    if !directory.accepts(ieee) {
        return Ok(None);
    }
    let member = Member(radio.destination(ieee, msg.sender)?, cb.received);
    if !member.current(radio) {
        return Ok(None);
    }
    directory.record_observation(ieee, member, cb.received);
    Ok(Some(Report {
        received: cb.received,
        ieee,
        profile: msg.aps.profile,
        destination: msg.aps.dst,
        endpoint: msg.aps.src,
        cluster: msg.aps.cluster,
        body: msg.body.to_vec(),
    }))
}

pub async fn next_or<T>(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    interested: impl Fn(u8, u16) -> bool,
    wake: impl std::future::Future<Output = T>,
) -> Result<Activity<T>> {
    radio.observe_membership_retirements(directory.invalidations.clone(), directory.peers.clone(), directory.rejoined.clone());
    tokio::pin!(wake);
    loop {
        if let Some(report) = directory.recovered(radio, &interested).await? {
            return Ok(Activity::Report(report));
        }
        let (activity, source) = radio
            .input_or(wake.as_mut())
            .await
            .map_err(|e| anyhow::anyhow!("radio callback: {e:?}"))?;
        match activity {
            Next::Wake(value) => return Ok(Activity::Wake(value)),
            Next::Callback(cb) => {
                if let Some(report) = decode(radio, cb, source, directory, &interested).await? {
                    return Ok(Activity::Report(report));
                }
            }
        }
    }
}

/// Accept a correlated single-device response, including a router answering
/// about a sleeping neighbor. The subject is the body, not the APS sender.
pub(crate) fn confirmed_node(
    msg: &crate::received_frame::Incoming<'_>,
    source: Option<u64>,
    ieee: u64,
    seq: u8,
) -> Option<u16> {
    if (msg.aps.profile, msg.aps.src, msg.aps.dst, msg.aps.cluster) != (0, 0, 0, 0x8000)
        || !matches!(msg.kind, 0 | 1)
    {
        return None;
    }
    let [token, 0, rest @ ..] = msg.body else {
        return None;
    };
    if rest.len() != 10 {
        return None;
    }
    let id = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
    let node = u16::from_le_bytes(rest.get(8..10)?.try_into().ok()?);
    (*token == seq
        && ieee == id
        && crate::ash::valid_pair(id, node)
        && (1..0xfff8).contains(&msg.sender)
        && source.is_none_or(|sender| {
            crate::ash::valid_pair(sender, msg.sender) && (msg.sender == node) == (sender == ieee)
        }))
    .then_some(node)
}

impl Directory {
    fn eligible(&self, radio: &Ezsp<'_>, ieee: u64, cb: &crate::ash::Callback) -> Result<bool> {
        Ok(self.accepts(ieee)
            || incoming(&cb.payload)
                .ok()
                .map(|msg| radio.owns_service_input(ieee, &msg))
                .transpose()?
                .unwrap_or(false))
    }

    async fn deliver(
        &self,
        radio: &mut Ezsp<'_>,
        cb: crate::ash::Callback,
        ieee: u64,
        interested: &impl Fn(u8, u16) -> bool,
    ) -> Result<Option<Report>> {
        let msg = incoming(&cb.payload)?;
        if !self.eligible(radio, ieee, &cb)?
            || !crate::ash::valid_pair(ieee, msg.sender)
            || !radio.adapter_mapping_at(ieee, msg.sender, cb.received)
        {
            return Ok(None);
        }
        let member = radio.destination(ieee, msg.sender)?;
        if !radio.current(&member) {
            return Ok(None);
        }
        let observed = interested(msg.aps.src, msg.aps.cluster);
        if radio
            .dispatch_services(&cb, Some(ieee))
            .await
            .map_err(|e| anyhow::anyhow!("protocol service: {e:?}"))?
            || !radio.current(&member)
            || !observed
        {
            return Ok(None);
        }
        attributed(radio, self, cb, ieee)
    }

    async fn recovered(
        &self,
        radio: &mut Ezsp<'_>,
        interested: &impl Fn(u8, u16) -> bool,
    ) -> Result<Option<Report>> {
        loop {
            let Some((frame, ieee)) = self.reverse.borrow_mut().take(radio) else {
                return Ok(None);
            };
            if let Some(report) = self.deliver(radio, frame, ieee, interested).await? {
                return Ok(Some(report));
            }
        }
    }
    /// Use the application's immutable inventory to bound passive bookkeeping
    /// and retirement history. Unconfigured peers can still invalidate an old
    /// owner's address, but cannot grow this directory's state themselves.
    pub fn for_peers(peers: impl IntoIterator<Item = u64>) -> Self {
        Self {
            peers: Arc::new(Mutex::new(peers.into_iter().collect())),
            fixed_inventory: true,
            ..Self::default()
        }
    }

    /// Replace the configured inventory after a live inventory change.
    pub fn set_peers(&self, peers: impl IntoIterator<Item = u64>) {
        *self.peers.lock().unwrap() = peers.into_iter().collect();
    }

    /// The live mesh view: last-hop LQI per device and paths from route records.
    pub fn mesh(&self) -> std::cell::Ref<'_, crate::mesh::Mesh> {
        self.mesh.borrow()
    }

    /// The `--mesh` table, given the coordinator's own tables read from the radio.
    pub fn mesh_report(
        &self,
        neighbours: &[crate::mesh::Neighbour],
        table: &[(u16, u8)],
        now: Instant,
    ) -> Vec<String> {
        let mut mesh = self.mesh.borrow_mut();
        mesh.learn_neighbours(neighbours);
        let peers: Vec<u64> = self.peers.lock().unwrap().iter().copied().collect();
        mesh.report(peers, neighbours, table, now)
    }

    /// The live mesh view, for recording router answers and queueing questions.
    pub fn mesh_mut(&self) -> std::cell::RefMut<'_, crate::mesh::Mesh> {
        self.mesh.borrow_mut()
    }

    /// Home names for the mesh view's log lines.
    pub fn set_mesh_names(&self, names: BTreeMap<u64, String>) {
        self.mesh.borrow_mut().set_names(names);
    }

    fn accepts(&self, ieee: u64) -> bool {
        !self.fixed_inventory || self.peers.lock().unwrap().contains(&ieee)
    }

    /// A coalescing, process-local invalidation stream. It is bounded by the
    /// configured inventory when supplied, otherwise the physical peers this
    /// directory has observed/resolved. Protocol-service-only peers are excluded.
    /// Consumers process changed entries before accepting the next report and
    /// wake on `changed()` so a quiet leave also retires presentation state.
    pub fn subscribe_invalidations(&self) -> watch::Receiver<BTreeMap<u64, Instant>> {
        self.invalidations.subscribe()
    }

    fn record_sent(&self, short: u16, tag: u8, status: u8, at: Instant) {
        let mut o = self.outcomes.borrow_mut();
        if o.sent.len() == OUTCOME_HISTORY {
            o.sent.pop_front();
        }
        o.sent.push_back((short, tag, status, at));
        drop(o);
        self.progress.send_modify(|n| *n = n.wrapping_add(1));
    }
    fn record_zdo(&self, short: u16, cluster: u16, body: &[u8], at: Instant) {
        let mut o = self.outcomes.borrow_mut();
        if o.zdo.len() == OUTCOME_HISTORY {
            o.zdo.pop_front();
        }
        o.zdo.push_back((short, cluster, body.to_vec(), at));
        drop(o);
        self.progress.send_modify(|n| *n = n.wrapping_add(1));
    }
    /// Changes whenever a delivery outcome or ZDO response is recorded.
    pub fn progress(&self) -> watch::Receiver<u64> {
        self.progress.subscribe()
    }
    /// The stack's APS verdict on a frame sent to `short` with `tag` at or
    /// after `since`: `Some(true)` acknowledged, `Some(false)` delivery failed.
    pub fn delivery(&self, short: u16, tag: u8, since: Instant) -> Option<bool> {
        self.delivery_status(short, tag, since).map(|status| status == 0)
    }
    /// The stack's EmberStatus for a frame sent to `short` with `tag` at or
    /// after `since`: 0 acknowledged, [`crate::ash::MAC_NO_ACK_RECEIVED`] when
    /// the first hop never took it, anything else a failed delivery.
    pub fn delivery_status(&self, short: u16, tag: u8, since: Instant) -> Option<u8> {
        self.outcomes
            .borrow()
            .sent
            .iter()
            .rev()
            .find(|(s, t, _, at)| *s == short && *t == tag && *at >= since)
            .map(|(_, _, status, _)| *status)
    }
    /// A ZDO response body from `short` for `cluster` whose sequence is `tsn`.
    pub fn zdo_reply(&self, short: u16, cluster: u16, tsn: u8, since: Instant) -> Option<Vec<u8>> {
        self.outcomes
            .borrow()
            .zdo
            .iter()
            .rev()
            .find(|(s, c, body, at)| {
                *s == short && *c == cluster && body.first() == Some(&tsn) && *at >= since
            })
            .map(|(_, _, body, _)| body.clone())
    }

    /// When the peer last sent a frame of any kind from a verified or current
    /// address: a ZDO answer proves it is there as much as a report does.
    pub fn heard(&self, ieee: u64) -> Option<Instant> {
        self.heard.borrow().get(&ieee).copied()
    }

    /// The queue that device announcements are added to; drain it with `take`.
    pub fn announcements(&self) -> Announcements {
        self.announced.clone()
    }

    /// Secured rejoins of configured peers (an end device changing parent, a
    /// router restoring its network), by the time of the peer's latest
    /// membership event. An invalidation at or before a peer's entry here was
    /// caused by that rejoin: the device kept the network key, so it is the same
    /// device with the same state, at an address the radio verifies afresh.
    /// A leave or admission removes the entry. The consumer removes entries.
    pub fn rejoins(&self) -> crate::ash::Rejoins {
        self.rejoined.clone()
    }

    fn retired(&self, peers: impl IntoIterator<Item = (u64, Instant)>) {
        let tracked = self.peers.lock().unwrap();
        let peers: Vec<_> = peers
            .into_iter()
            .filter(|(ieee, _)| tracked.contains(ieee))
            .collect();
        drop(tracked);
        if !peers.is_empty() {
            self.invalidations.send_modify(|changes| {
                for (ieee, received) in peers {
                    changes
                        .entry(ieee)
                        .and_modify(|old| *old = (*old).max(received))
                        .or_insert(received);
                }
            });
        }
    }

    fn retire_invalid(&self, radio: &Ezsp<'_>, received: Instant) {
        let mut retired = BTreeMap::new();
        for cache in [&self.members, &self.observed] {
            cache.borrow_mut().retain(|&ieee, member| {
                if member.current(radio) {
                    return true;
                }
                // The raw callback observer can already have notified this
                // exact lease before a protocol service consumed the callback.
                if self
                    .invalidations
                    .borrow()
                    .get(&ieee)
                    .is_none_or(|&at| at < member.1)
                {
                    retired.insert(ieee, radio.retirement_time(&member.0).unwrap_or(received));
                }
                false
            });
        }
        self.retired(retired);
    }

    fn record_observation(&self, ieee: u64, member: Member, received: Instant) {
        if !self.fixed_inventory {
            self.peers.lock().unwrap().insert(ieee);
        }
        let previous = self.observed.borrow_mut().insert(ieee, member.clone());
        if previous.is_some_and(|old| !old.0.same_assignment(&member.0)) {
            self.retired([(ieee, received)]);
        }
    }

    /// Resolve `ieee` to a current member, discovering its address on the
    /// network if neither the directory nor the adapter knows it. Reports that
    /// arrive meanwhile go to `other`.
    ///
    /// Fails with [`Unlocated`] when the network was asked and nobody answered.
    pub async fn resolve(
        &self,
        radio: &mut Ezsp<'_>,
        ieee: u64,
        sequence: &mut u8,
        until: std::time::Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
    ) -> Result<Member> {
        if let Some(m) = self.lookup(radio, ieee).await? {
            return Ok(m);
        }
        anyhow::ensure!(
            std::time::Instant::now() < until,
            "address resolution expired"
        );
        let (reply, mut answer) = oneshot::channel();
        self.discover(radio, ieee, sequence, reply).await;
        loop {
            match answer.try_recv() {
                Ok(member) => return member,
                Err(oneshot::error::TryRecvError::Closed) => {
                    anyhow::bail!("address discovery abandoned")
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            anyhow::ensure!(std::time::Instant::now() < until, Unlocated);
            let (activity, source) = radio
                .input_or(tokio::time::sleep_until(until.into()))
                .await
                .map_err(|e| anyhow::anyhow!("radio callback: {e:?}"))?;
            let Next::Callback(cb) = activity else {
                anyhow::bail!(Unlocated)
            };
            if let Some(r) = decode(radio, cb, source, self, |_, _| true).await? {
                other(&r)?
            }
            self.sweep_discoveries(radio);
        }
    }

    /// The current member for `ieee` from the directory or the adapter's own
    /// address table, without asking the network.
    pub async fn lookup(&self, radio: &mut Ezsp<'_>, ieee: u64) -> Result<Option<Member>> {
        anyhow::ensure!(
            self.accepts(ieee),
            "peer is not in the configured inventory"
        );
        radio.observe_membership_retirements(self.invalidations.clone(), self.peers.clone(), self.rejoined.clone());
        self.retire_invalid(radio, std::time::Instant::now());
        if let Some(m) = self
            .members
            .borrow()
            .get(&ieee)
            .filter(|m| m.current(radio))
        {
            return Ok(Some(m.clone()));
        }
        if let Some(m) = self
            .observed
            .borrow()
            .get(&ieee)
            .filter(|m| m.current(radio))
        {
            return Ok(Some(m.clone()));
        }
        let guard = radio.sender_guard();
        let short = u16::from_le_bytes(
            request(radio, 0x60, &ieee.to_le_bytes())
                .await?
                .as_slice()
                .try_into()?,
        );
        if radio.adapter_mapping(ieee, short) {
            let target = radio.destination(ieee, short)?;
            let raw = request(radio, 0x61, &short.to_le_bytes()).await?;
            if raw.split_first() == Some((&0, ieee.to_le_bytes().as_slice()))
                && radio.current(&target)
                && radio.sender_guard_current(&guard)
            {
                let m = Member(target, std::time::Instant::now());
                self.retire_invalid(radio, std::time::Instant::now());
                self.record_observation(ieee, m.clone(), std::time::Instant::now());
                self.members.borrow_mut().insert(ieee, m.clone());
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    /// Ask the network for the address of `ieee`, and send the member to
    /// `reply` when its answer arrives. A lookup already on the air for the
    /// same device is joined instead of broadcasting again. A refused request
    /// is sent to `reply` as the failure.
    pub async fn discover(
        &self,
        radio: &mut Ezsp<'_>,
        ieee: u64,
        sequence: &mut u8,
        reply: oneshot::Sender<Result<Member>>,
    ) {
        self.sweep_discoveries(radio);
        if let Some(d) = self
            .discoveries
            .borrow_mut()
            .iter_mut()
            .find(|d| d.ieee == ieee)
        {
            d.waiters.push(reply);
            return;
        }
        let guard = radio.sender_guard();
        *sequence = sequence.wrapping_add(1);
        let seq = *sequence;
        let mut args = 0xfffd_u16.to_le_bytes().to_vec();
        args.extend([0; 12]); // ZDO network address request, default radius
        args.extend([0xff, 11, seq]);
        args.extend(ieee.to_le_bytes());
        args.extend([0, 0]);
        match request(radio, 0x36, &args).await {
            Ok(status) if matches!(status.as_slice(), [0, _]) => {
                self.discoveries.borrow_mut().push(Discovery {
                    ieee,
                    seq,
                    guard,
                    waiters: vec![reply],
                })
            }
            Ok(_) => {
                let _ = reply.send(Err(anyhow::anyhow!("address request rejected")));
            }
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }

    /// Network-address requests still waiting for an answer.
    pub fn discoveries(&self) -> usize {
        self.discoveries.borrow().len()
    }

    /// Forget lookups nobody waits for any more, and fail those that the
    /// serial session or membership has moved past.
    pub fn sweep_discoveries(&self, radio: &Ezsp<'_>) {
        self.discoveries.borrow_mut().retain_mut(|d| {
            d.waiters.retain(|w| !w.is_closed());
            if d.waiters.is_empty() {
                return false;
            }
            if !radio.sender_guard_current(&d.guard) {
                for w in d.waiters.drain(..) {
                    let _ = w.send(Err(anyhow::anyhow!(
                        "membership changed during address discovery"
                    )));
                }
                return false;
            }
            true
        });
    }

    fn discovered(
        &self,
        radio: &mut Ezsp<'_>,
        msg: &crate::received_frame::Incoming<'_>,
        source: Option<u64>,
        received: Instant,
    ) -> Result<()> {
        self.sweep_discoveries(radio);
        let found = {
            let mut discoveries = self.discoveries.borrow_mut();
            let Some(i) = discoveries.iter().position(|d| {
                confirmed_node(msg, source, d.ieee, d.seq)
                    .is_some_and(|node| radio.adapter_mapping(d.ieee, node))
            }) else {
                return Ok(());
            };
            discoveries.swap_remove(i)
        };
        let node = confirmed_node(msg, source, found.ieee, found.seq).expect("matched above");
        let member = radio
            .destination(found.ieee, node)
            .map(|target| Member(target, received))
            .and_then(|m| {
                anyhow::ensure!(
                    m.current(radio),
                    "assignment changed during address discovery"
                );
                Ok(m)
            });
        if let Ok(m) = &member {
            self.retire_invalid(radio, std::time::Instant::now());
            self.record_observation(found.ieee, m.clone(), std::time::Instant::now());
            self.members.borrow_mut().insert(found.ieee, m.clone());
        }
        for w in found.waiters {
            let _ = w.send(match &member {
                Ok(m) => Ok(m.clone()),
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            });
        }
        Ok(())
    }
}
#[derive(Clone)]
pub struct Member(crate::ash::Destination, Instant);
impl Member {
    /// A membership of its own session, for tests outside this crate: no
    /// radio's session is this one, so no radio sends to it.
    #[cfg(feature = "test-fixtures")]
    pub fn fixture(ieee: u64, short: u16) -> Self {
        Member(crate::ash::Destination::fixture(ieee, short), Instant::now())
    }
    pub(crate) fn destination(&self) -> &crate::ash::Destination {
        &self.0
    }
    /// The network address this membership was verified with.
    pub fn short(&self) -> u16 {
        self.0.short()
    }
    pub fn current(&self, radio: &Ezsp<'_>) -> bool {
        radio.current(&self.0)
    }
    pub async fn send(
        &self,
        radio: &mut Ezsp<'_>,
        endpoint: u8,
        cluster: u16,
        payload: &mut [u8],
        sequence: &mut u8,
    ) -> Result<u8> {
        use anyhow::ensure;
        ensure!(payload.len() >= 3, "missing ZCL header");
        let seq = (0..=255)
            .map(|_| {
                *sequence = sequence.wrapping_add(1);
                *sequence
            })
            .find(|seq| {
                radio.application_sequence_free(&self.0, 0x0104, cluster, (1, endpoint), *seq)
            })
            .ok_or_else(|| anyhow::anyhow!("ZCL sequence pool busy"))?;
        // A manufacturer-specific frame carries its code before the sequence number.
        let at = if payload[0] & 0x04 != 0 { 3 } else { 1 };
        ensure!(payload.len() > at + 1, "missing ZCL header");
        payload[at] = seq;
        let mut args = vec![0];
        args.extend(self.0.short().to_le_bytes());
        args.extend(0x0104_u16.to_le_bytes());
        args.extend(cluster.to_le_bytes());
        args.extend([
            1,
            endpoint,
            0x40,
            1,
            0,
            0,
            0,
            seq,
            u8::try_from(payload.len())?,
        ]);
        args.extend_from_slice(payload);
        let result = radio.submit_to(&self.0, &args).await?;
        ensure!(
            matches!(result.as_slice(), [0, _]),
            "adapter rejected unicast"
        );
        Ok(seq)
    }

    /// Send a ZDO request (`payload` without its sequence byte) with APS
    /// acknowledgement. Returns the sequence, which is also the message tag.
    pub async fn send_zdo(
        &self,
        radio: &mut Ezsp<'_>,
        cluster: u16,
        payload: &[u8],
        sequence: &mut u8,
    ) -> Result<u8> {
        use anyhow::ensure;
        ensure!(cluster & 0x8000 == 0, "not a ZDO request");
        let seq = (0..=255)
            .map(|_| {
                *sequence = sequence.wrapping_add(1);
                *sequence
            })
            .find(|seq| radio.application_sequence_free(&self.0, 0, cluster, (0, 0), *seq))
            .ok_or_else(|| anyhow::anyhow!("ZDO sequence pool busy"))?;
        let mut args = vec![0];
        args.extend(self.0.short().to_le_bytes());
        args.extend(0u16.to_le_bytes());
        args.extend(cluster.to_le_bytes());
        args.extend([
            0,
            0,
            0x40,
            1,
            0,
            0,
            0,
            seq,
            u8::try_from(payload.len() + 1)?,
            seq,
        ]);
        args.extend_from_slice(payload);
        let result = radio.submit_to(&self.0, &args).await?;
        ensure!(
            matches!(result.as_slice(), [0, _]),
            "adapter rejected unicast"
        );
        Ok(seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::received_frame::{Aps, Incoming};

    #[test]
    fn external_group_input_is_valid_but_loopback_and_wrong_endpoints_are_not() {
        let mut message = Incoming {
            kind: 0,
            aps_encrypted: false,
            aps: Aps {
                profile: 0x104,
                cluster: 6,
                src: 1,
                dst: 1,
            },
            sender: 42,
            last_hop_lqi: 70,
            body: &[],
        };
        for kind in [0, 1, 2, 4] {
            message.kind = kind;
            assert!(application_input(&message));
            message.aps.dst = 0xff;
            assert_eq!(application_input(&message), matches!(kind, 2 | 4));
            message.aps.dst = 1;
        }
        for kind in [3, 5, 6, 255] {
            message.kind = kind;
            assert!(!application_input(&message));
        }
        message.kind = 0;
        message.aps.dst = 2;
        assert!(!application_input(&message));
        message.aps.dst = 1;
        message.aps.src = 0;
        assert!(!application_input(&message));
    }

    #[test]
    fn local_complementary_endpoints_accept_reports_and_commands_not_crossed_roles() {
        for (endpoint, cluster, body) in [
            (3, 0x40d, &[0x18, 1, 0x0a, 0, 0, 0x39, 0, 0, 0, 0][..]),
            (4, 0x42a, &[0x18, 1, 0x0a, 0, 0, 0x39, 0, 0, 0, 0][..]),
            (5, 0xfc80, &[0x15, 0x7c, 0x11, 1, 3, 0][..]),
        ] {
            assert!(local_cluster(endpoint, cluster, body));
            assert!(!local_cluster(2, cluster, body));
            let mut reversed = body.to_vec();
            reversed[0] ^= 8;
            assert!(!local_cluster(endpoint, cluster, &reversed));
            assert!(!local_cluster(endpoint, cluster, &[]));
        }
    }

    #[test]
    fn fixed_inventory_bounds_retirement_history_without_eviction() {
        let directory = Directory::for_peers([11]);
        let at = Instant::now();
        assert!(directory.accepts(11));
        assert!(!directory.accepts(22));
        directory.retired((12..1000).map(|ieee| (ieee, at)));
        assert!(directory.invalidations.borrow().is_empty());
        directory.retired([(11, at), (11, at + std::time::Duration::from_secs(1))]);
        let changes = directory.invalidations.borrow();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[&11], at + std::time::Duration::from_secs(1));
        assert!(directory.members.borrow().is_empty());
        assert!(directory.observed.borrow().is_empty());
    }

    #[test]
    fn unrestricted_directory_tracks_only_its_own_observations() {
        let directory = Directory::default();
        let at = Instant::now();
        directory.retired([(11, at), (22, at)]);
        assert!(directory.invalidations.borrow().is_empty());
        directory.record_observation(11, Member(crate::ash::Destination::fixture(11, 1), at), at);
        directory.retired([(11, at), (22, at)]);
        assert_eq!(
            directory
                .invalidations
                .borrow()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![11]
        );
    }

    #[test]
    fn discovery_requires_the_named_peer_and_outstanding_transaction() {
        let id = 12u64;
        let mut body = vec![5, 0];
        body.extend(id.to_le_bytes());
        body.extend(42u16.to_le_bytes());
        let message = Incoming {
            kind: 0,
            aps_encrypted: false,
            aps: Aps {
                profile: 0,
                cluster: 0x8000,
                src: 0,
                dst: 0,
            },
            sender: 42,
            last_hop_lqi: 70,
            body: &body,
        };
        assert_eq!(confirmed_node(&message, None, id, 5), Some(42));
        assert_eq!(confirmed_node(&message, Some(id + 1), id, 5), None);
        assert_eq!(confirmed_node(&message, None, id + 1, 5), None);
        assert_eq!(confirmed_node(&message, None, id, 6), None);
        assert_eq!(
            confirmed_node(
                &Incoming {
                    sender: 43,
                    ..message
                },
                None,
                id,
                5
            ),
            Some(42)
        );
        assert_eq!(
            confirmed_node(
                &Incoming {
                    body: &body[..8],
                    ..message
                },
                None,
                id,
                5
            ),
            None
        );
    }

    fn zdo(cluster: u16, sender: u16, body: &[u8]) -> Vec<u8> {
        let mut raw = vec![0, 0, 0];
        raw.extend(cluster.to_le_bytes());
        raw.extend([0, 0, 0, 0, 0, 0, 0, 0xff, 0]);
        raw.extend(sender.to_le_bytes());
        raw.extend([0xff, 0xff, u8::try_from(body.len()).unwrap()]);
        raw.extend(body);
        raw
    }

    #[test]
    fn only_a_device_announcing_itself_is_queued() {
        let ieee: u64 = 0xccccccfffe2c4376;
        let mut body = vec![7];
        body.extend(0x5205u16.to_le_bytes());
        body.extend(ieee.to_le_bytes());
        body.push(0x8e);
        let raw = zdo(0x0013, 0x5205, &body);
        let msg = crate::received_frame::incoming(&raw).unwrap();
        assert_eq!(super::announcement(&msg), Some(ieee));
        // Relayed or mismatched addresses, other ZDO clusters, short bodies.
        let raw = zdo(0x0013, 0x1234, &body);
        assert_eq!(
            super::announcement(&crate::received_frame::incoming(&raw).unwrap()),
            None
        );
        let raw = zdo(0x8000, 0x5205, &body);
        assert_eq!(
            super::announcement(&crate::received_frame::incoming(&raw).unwrap()),
            None
        );
        let raw = zdo(0x0013, 0x5205, &body[..10]);
        assert_eq!(
            super::announcement(&crate::received_frame::incoming(&raw).unwrap()),
            None
        );
    }
}
