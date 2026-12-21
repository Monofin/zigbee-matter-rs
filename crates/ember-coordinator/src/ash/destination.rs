//! Destination authority at the host's last cancellable unicast boundary.
use super::{Callback, Ezsp, MemberUpdate, ezsp19};
use crate::{coordinator::DEADLINE, interview::incoming};
use anyhow::{Result, ensure};
use std::time::Duration;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{Arc, Mutex},
};
use tokio::time::Instant;

pub(crate) fn valid_pair(ieee: u64, node: u16) -> bool {
    ieee != 0 && ieee != u64::MAX && (1..0xfff8).contains(&node)
}

#[derive(Clone, Debug)]
pub(crate) struct Destination {
    ieee: u64,
    short: u16,
    session: Arc<()>,
    pre_admission: Option<Arc<()>>,
}

/// An unidentified input can only be recovered inside its original session and
/// before new membership evidence. Unlike Destination this grants no transmit
/// authority and does not invent an IEEE address for the observed short.
#[derive(Clone)]
pub(crate) struct SenderGuard {
    session: Arc<()>,
    generation: u64,
}

impl Destination {
    pub(crate) fn ieee(&self) -> u64 {
        self.ieee
    }
    pub(crate) fn short(&self) -> u16 {
        self.short
    }
    pub(crate) fn same_assignment(&self, other: &Self) -> bool {
        self.ieee == other.ieee
            && self.short == other.short
            && Arc::ptr_eq(&self.session, &other.session)
            && match (&self.pre_admission, &other.pre_admission) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub(crate) fn fixture(ieee: u64, short: u16) -> Self {
        Self {
            ieee,
            short,
            session: Arc::new(()),
            pre_admission: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct DestinationRetired;

impl fmt::Display for DestinationRetired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("destination assignment changed before submission or completion")
    }
}
impl std::error::Error for DestinationRetired {}

// The ASH decoder can accept callbacks during another command. Inspect the
// buffered evidence without consuming or reordering it. ACK flow stays in ASH.
fn affects(cb: &Callback, protocol: u8, ieee: u64, short: u16) -> bool {
    match (cb.id, cb.payload.as_slice()) {
        (0x19, status) => {
            // NETWORK_OPENED/CLOSED only changes permit-join.
            if protocol == 19 {
                !matches!(status, [0x18 | 0x19, 0x0c, 0, 0])
            } else {
                !matches!(status, [0x9c | 0x9d])
            }
        }
        (0x7c, [lo, hi]) => u16::from_le_bytes([*lo, *hi]) == short,
        (0x24, _) => cb.member_update().is_some_and(|(peer, node, change)| {
            if change == MemberUpdate::Left {
                peer == ieee && node == short
            } else {
                peer == ieee || node == short
            }
        }),
        (0x45, p) => {
            let normalized;
            let (p, source) = if protocol == 19 {
                let Ok(Some(c)) = ezsp19::callback(0x45, p) else {
                    return true;
                };
                normalized = c;
                (normalized.payload.as_slice(), ezsp19::source_eui(0x45, p))
            } else {
                (p, None)
            };
            let Ok(msg) = incoming(p) else { return true };
            let disagrees =
                |id: u64, node: u16| (id == ieee && node != short) || (node == short && id != ieee);
            if source.is_some_and(|id| valid_pair(id, msg.sender) && disagrees(id, msg.sender)) {
                return true;
            }
            if (msg.aps.profile, msg.aps.src, msg.aps.dst) != (0, 0, 0) {
                return false;
            }
            let pair = match (msg.aps.cluster, msg.body) {
                (0x13, [_, lo, hi, id @ .., _]) => <[u8; 8]>::try_from(id)
                    .ok()
                    .map(|id| (u64::from_le_bytes(id), u16::from_le_bytes([*lo, *hi]))),
                (0x8000 | 0x8001, [_, 0, id @ .., lo, hi]) => <[u8; 8]>::try_from(id)
                    .ok()
                    .map(|id| (u64::from_le_bytes(id), u16::from_le_bytes([*lo, *hi]))),
                _ => None,
            };
            pair.is_some_and(|(id, node)| {
                valid_pair(id, node) && node == msg.sender && disagrees(id, node)
            })
        }
        _ => false,
    }
}

/// Keep retired short-address / sequence tuples apart for the bridge's
/// response window. Replies to peer-initiated requests must echo their TSN.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct WireId {
    short: u16,
    profile: u16,
    cluster: u16,
    local: u8,
    remote: u8,
    seq: u8,
}

impl WireId {
    fn request(args: &[u8]) -> Option<(Self, bool)> {
        if args.len() < 17 || args.len() - 16 != usize::from(args[15]) {
            return None;
        }
        let profile = u16::from_le_bytes([args[3], args[4]]);
        let cluster = u16::from_le_bytes([args[5], args[6]]);
        let tag = args[14];
        let seq = if profile == 0 {
            if cluster & 0x8000 != 0 {
                return None;
            }
            args[16]
        } else {
            let frame = zigbee_zcl::Frame::decode(&args[16..]).ok()?;
            // A 0xff-tagged application reply has no host pending transaction.
            // Include coordinator-originated foundation reads from interview.
            if tag == 0xff
                && !(frame.header.frame_type == zigbee_zcl::FrameType::General
                    && frame.header.direction == zigbee_zcl::Direction::ClientToServer
                    && matches!(
                        frame.header.command_id,
                        0x00 | 0x02 | 0x06 | 0x08 | 0x0c | 0x11 | 0x13 | 0x15
                    ))
            {
                return None;
            }
            frame.header.sequence
        };
        Some((
            Self {
                short: u16::from_le_bytes([args[1], args[2]]),
                profile,
                cluster,
                local: args[7],
                remote: args[8],
                seq,
            },
            tag != 0xff,
        ))
    }
}

const LATE_REPLY_WINDOW: Duration = Duration::from_secs(16);

/// The owning operation retains this until it stops accepting replies.
/// Dropping it starts the late-reply window, rather than freeing the TSN at once.
pub(crate) struct QueryReservation(Arc<Mutex<Option<Instant>>>);
impl Drop for QueryReservation {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = Some(Instant::now() + LATE_REPLY_WINDOW);
    }
}
struct RecentRequest {
    target: Destination,
    until: Instant,
    ownership: Option<Arc<Mutex<Option<Instant>>>>,
}
impl RecentRequest {
    fn expired(&self, now: Instant) -> bool {
        match &self.ownership {
            Some(owner) => owner.lock().unwrap().is_some_and(|until| until <= now),
            None => self.until <= now,
        }
    }
}
#[derive(Default)]
pub(super) struct RecentRequests {
    entries: BTreeMap<WireId, RecentRequest>,
    next_prune: Option<Instant>,
}
impl RecentRequests {
    fn available(&self, key: &WireId, target: &Destination, unique: bool, now: Instant) -> bool {
        self.entries.get(key).is_none_or(|entry| {
            entry.expired(now)
                || (entry.ownership.is_none() && !unique && target.same_assignment(&entry.target))
        })
    }
    fn record(&mut self, key: WireId, target: &Destination, now: Instant) {
        if self.next_prune.is_none_or(|t| t <= now) {
            self.entries.retain(|_, entry| !entry.expired(now));
            self.next_prune = Some(now + Duration::from_secs(1));
        }
        self.entries.insert(
            key,
            RecentRequest {
                target: target.clone(),
                until: now + LATE_REPLY_WINDOW,
                ownership: None,
            },
        );
    }
    fn hold(&mut self, key: WireId, target: &Destination) -> Result<QueryReservation> {
        let entry = self.entries.get_mut(&key).ok_or(SequenceInUse)?;
        ensure!(
            entry.target.same_assignment(target) && entry.ownership.is_none(),
            SequenceInUse
        );
        let owner = Arc::new(Mutex::new(None));
        entry.ownership = Some(owner.clone());
        Ok(QueryReservation(owner))
    }
}

#[derive(Debug)]
pub(crate) struct SequenceInUse;
impl fmt::Display for SequenceInUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("radio transaction sequence is still reserved")
    }
}
impl std::error::Error for SequenceInUse {}

pub(crate) fn locally_refused(error: &anyhow::Error) -> bool {
    error.is::<DestinationRetired>() || error.is::<SequenceInUse>()
}

#[derive(Default)]
pub(super) struct Standalone {
    assignments: Mutex<BTreeMap<(u64, u16), Arc<()>>>,
    observers: Mutex<Vec<RetirementObserver>>,
    sender_generation: std::sync::atomic::AtomicU64,
}
struct RetirementObserver {
    peers: Arc<Mutex<BTreeSet<u64>>>,
    changes: tokio::sync::watch::Sender<BTreeMap<u64, std::time::Instant>>,
    rejoins: Rejoins,
}
/// Per peer, the time of its latest membership event when that event was a
/// secured rejoin. Recorded before the rejoin's retirement is published, so a
/// consumer can tell a rejoin (the device still holds the network key: same
/// device, same state) from a leave or a fresh admission.
pub type Rejoins = Arc<Mutex<BTreeMap<u64, std::time::Instant>>>;
impl Standalone {
    fn capture(&self, ieee: u64, short: u16) -> Arc<()> {
        self.assignments
            .lock()
            .unwrap()
            .entry((ieee, short))
            .or_default()
            .clone()
    }
    fn current(&self, t: &Destination) -> bool {
        let Some(original) = &t.pre_admission else {
            return false;
        };
        self.assignments
            .lock()
            .unwrap()
            .get(&(t.ieee, t.short))
            .is_some_and(|a| Arc::ptr_eq(a, original))
    }
    fn subscribe(
        &self,
        changes: tokio::sync::watch::Sender<BTreeMap<u64, std::time::Instant>>,
        peers: Arc<Mutex<BTreeSet<u64>>>,
        rejoins: Rejoins,
    ) {
        let mut observers = self.observers.lock().unwrap();
        observers.retain(|observer| !observer.changes.is_closed());
        if !changes.is_closed()
            && !observers
                .iter()
                .any(|observer| observer.changes.same_channel(&changes))
        {
            observers.push(RetirementObserver {
                peers,
                changes,
                rejoins,
            });
        }
    }
    fn retain(&self, at: std::time::Instant, mut keep: impl FnMut(u64, u16) -> bool) {
        let mut retired = std::collections::BTreeSet::new();
        self.assignments
            .lock()
            .unwrap()
            .retain(|&(ieee, short), _| {
                if keep(ieee, short) {
                    true
                } else {
                    retired.insert(ieee);
                    false
                }
            });
        if !retired.is_empty() {
            let mut observers = self.observers.lock().unwrap();
            observers.retain(|observer| !observer.changes.is_closed());
            for observer in observers.iter() {
                let peers = observer.peers.lock().unwrap();
                let relevant: Vec<_> = retired.intersection(&peers).copied().collect();
                drop(peers);
                if relevant.is_empty() {
                    continue;
                }
                observer.changes.send_modify(|changes| {
                    for &ieee in &relevant {
                        changes
                            .entry(ieee)
                            .and_modify(|old| *old = (*old).max(at))
                            .or_insert(at);
                    }
                });
            }
        }
    }
    pub(super) fn observe(&self, cb: &Callback, protocol: u8) {
        // Be conservative while the sender is unknown: an IEEE can move to a
        // different short, so a guard cannot filter lifecycle events by short.
        let barrier = match cb.id {
            0x24 => cb.member_update().is_some(),
            0x7c => true,
            0x19 => {
                if protocol == 19 {
                    !matches!(cb.payload.as_slice(), [0x18 | 0x19, 0x0c, 0, 0])
                } else {
                    !matches!(cb.payload.as_slice(), [0x9c | 0x9d])
                }
            }
            0x45 => {
                let normalized = (protocol == 19)
                    .then(|| ezsp19::callback(cb.id, &cb.payload).ok().flatten())
                    .flatten();
                let bytes = normalized
                    .as_ref()
                    .map_or(cb.payload.as_slice(), |c| &c.payload);
                incoming(bytes).is_ok_and(|m| {
                    (m.aps.profile, m.aps.src, m.aps.dst, m.aps.cluster) == (0, 0, 0, 0x13)
                })
            }
            _ => false,
        };
        if barrier {
            self.sender_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some((ieee, _, change)) = cb.member_update() {
            for observer in self.observers.lock().unwrap().iter() {
                if !observer.peers.lock().unwrap().contains(&ieee) {
                    continue;
                }
                let mut rejoins = observer.rejoins.lock().unwrap();
                if change == MemberUpdate::SecuredRejoin {
                    let at = rejoins.entry(ieee).or_insert(cb.received);
                    *at = (*at).max(cb.received);
                } else {
                    rejoins.remove(&ieee);
                }
            }
        }
        self.retain(cb.received, |id, n| !affects(cb, protocol, id, n));
    }
}

impl Ezsp<'_> {
    /// Only assignments acquired in this live session, never imported shorts.
    pub(crate) fn verified_sender(&self, short: u16) -> Option<u64> {
        let ieee = self
            .standalone
            .assignments
            .lock()
            .unwrap()
            .keys()
            .find_map(|&(id, node)| (node == short).then_some(id))?;
        let peer = self.destination(ieee, short).ok()?;
        (self.current(&peer) && self.sender_lookup_unambiguous(short, Some(ieee))).then_some(ieee)
    }

    pub(crate) fn sender_guard(&self) -> SenderGuard {
        SenderGuard {
            session: self.incarnation.clone(),
            generation: self
                .standalone
                .sender_generation
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    pub(crate) fn sender_guard_current(&self, guard: &SenderGuard) -> bool {
        Arc::ptr_eq(&guard.session, &self.incarnation)
            && guard.generation
                == self
                    .standalone
                    .sender_generation
                    .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub(crate) fn observe_membership_retirements(
        &self,
        channel: tokio::sync::watch::Sender<BTreeMap<u64, std::time::Instant>>,
        peers: Arc<Mutex<BTreeSet<u64>>>,
        rejoins: Rejoins,
    ) {
        self.standalone.subscribe(channel, peers, rejoins);
    }

    pub(crate) fn adapter_mapping(&self, ieee: u64, short: u16) -> bool {
        self.adapter_mapping_at(ieee, short, std::time::Instant::now())
    }

    pub(crate) fn adapter_mapping_at(
        &self,
        ieee: u64,
        short: u16,
        received: std::time::Instant,
    ) -> bool {
        if !valid_pair(ieee, short) {
            return false;
        }
        self.standalone
            .retain(received, |id, n| (ieee == id) == (short == n));
        true
    }

    pub(crate) fn destination(&self, ieee: u64, short: u16) -> Result<Destination> {
        ensure!(valid_pair(ieee, short), DestinationRetired);
        Ok(Destination {
            ieee,
            short,
            session: self.incarnation.clone(),
            pre_admission: Some(self.standalone.capture(ieee, short)),
        })
    }

    pub(crate) fn current(&self, target: &Destination) -> bool {
        Arc::ptr_eq(&target.session, &self.incarnation)
            && self.standalone.current(target)
            && !self
                .link
                .callbacks
                .iter()
                .any(|c| affects(c, self.protocol, target.ieee, target.short))
    }

    /// Timestamp the first buffered barrier, not the older report being
    /// decoded before it. Presentation retirement must not freshen old values.
    pub(crate) fn retirement_time(&self, target: &Destination) -> Option<std::time::Instant> {
        self.link
            .callbacks
            .iter()
            .filter(|cb| affects(cb, self.protocol, target.ieee, target.short))
            .map(|cb| cb.received)
            .min()
    }

    pub(crate) fn application_sequence_free(
        &self,
        target: &Destination,
        profile: u16,
        cluster: u16,
        ep: (u8, u8),
        seq: u8,
    ) -> bool {
        let key = WireId {
            short: target.short,
            profile,
            cluster,
            local: ep.0,
            remote: ep.1,
            seq,
        };
        self.recent_requests
            .available(&key, target, true, Instant::now())
    }

    /// Called synchronously after submission, under the same exclusive session borrow.
    pub(crate) fn hold_application_sequence(
        &mut self,
        target: &Destination,
        profile: u16,
        cluster: u16,
        ep: (u8, u8),
        seq: u8,
    ) -> Result<QueryReservation> {
        self.recent_requests.hold(
            WireId {
                short: target.short,
                profile,
                cluster,
                local: ep.0,
                remote: ep.1,
                seq,
            },
            target,
        )
    }

    pub(crate) async fn submit_to(&mut self, target: &Destination, args: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            args.first() == Some(&0) && args.get(1..3) == Some(&target.short.to_le_bytes()),
            "unicast destination differs from planned peer"
        );
        ensure!(self.current(target), DestinationRetired);
        // exchange() submits its first serial frame synchronously before its
        // first suspension. Only this task decodes ASH input in this session.
        let wire = WireId::request(args);
        if let Some((key, unique)) = wire {
            ensure!(
                self.recent_requests
                    .available(&key, target, unique, Instant::now()),
                SequenceInUse
            );
        }
        let result = self.runtime_checked(0x34, args, DEADLINE).await;
        if let Some((key, _)) = wire
            && !matches!(result.as_deref(),Ok([status,_]) if *status!=0)
        {
            self.recent_requests.record(key, target, Instant::now());
        }
        result
    }

    pub(crate) async fn probe_ieee(&mut self, short: u16, args: &[u8]) -> Result<Vec<u8>> {
        let [lo, hi] = short.to_le_bytes();
        ensure!(
            (1..0xfff8).contains(&short)
                && matches!(args,
            [0,l,h,0,0,1,0,0,0,_,_,0,0,_,_,5,_,ql,qh,0,0] if (*l,*h,*ql,*qh)==(lo,hi,lo,hi)),
            "invalid IEEE address discovery request"
        );
        self.runtime_checked(0x34, args, DEADLINE).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_observers_are_scoped_deduplicated_and_pruned() {
        let standalone = Standalone::default();
        let (first, first_rx) = tokio::sync::watch::channel(BTreeMap::new());
        let (second, second_rx) = tokio::sync::watch::channel(BTreeMap::new());
        let first_peers = Arc::new(Mutex::new(BTreeSet::from([11])));
        let second_peers = Arc::new(Mutex::new(BTreeSet::from([22])));
        for _ in 0..20 {
            standalone.subscribe(first.clone(), first_peers.clone(), Rejoins::default());
        }
        standalone.subscribe(second.clone(), second_peers.clone(), Rejoins::default());
        assert_eq!(standalone.observers.lock().unwrap().len(), 2);
        let at = std::time::Instant::now();
        standalone.capture(11, 1);
        standalone.capture(22, 2);
        for ieee in 100..1000 {
            standalone.capture(ieee, 3);
            standalone.retain(at, |id, _| id != ieee);
        }
        assert!(first_rx.borrow().is_empty());
        assert!(second_rx.borrow().is_empty());
        assert!(!first_rx.has_changed().unwrap());
        assert!(!second_rx.has_changed().unwrap());
        standalone.retain(at, |id, _| id != 11);
        assert_eq!(*first_rx.borrow(), BTreeMap::from([(11, at)]));
        assert!(second_rx.borrow().is_empty());
        // A second incarnation at the same short must update the same bounded
        // tombstone rather than being hidden by the prior notification.
        standalone.capture(11, 1);
        let next = at + Duration::from_secs(1);
        standalone.retain(next, |id, _| id != 11);
        assert_eq!(*first_rx.borrow(), BTreeMap::from([(11, next)]));
        drop(first_rx);
        standalone.subscribe(second, second_peers, Rejoins::default());
        assert_eq!(standalone.observers.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_secured_rejoin_is_recorded_before_its_retirement_and_a_leave_clears_it() {
        let member = |ieee: u64, short: u16, update: u8, decision: u8, at| {
            let mut payload = short.to_le_bytes().to_vec();
            payload.extend(ieee.to_le_bytes());
            payload.extend([update, decision, 0, 0]);
            Callback {
                received: at,
                id: 0x24,
                payload,
            }
        };
        let standalone = Standalone::default();
        let (changes, rx) = tokio::sync::watch::channel(BTreeMap::new());
        let rejoins = Rejoins::default();
        standalone.subscribe(
            changes,
            Arc::new(Mutex::new(BTreeSet::from([11]))),
            rejoins.clone(),
        );
        standalone.capture(11, 0x0201);
        let at = std::time::Instant::now();
        // An end device changing parent: retired at the radio, recorded as a rejoin.
        standalone.observe(&member(11, 0x0201, 0, 3, at), 19);
        assert_eq!(*rx.borrow(), BTreeMap::from([(11, at)]));
        assert_eq!(*rejoins.lock().unwrap(), BTreeMap::from([(11, at)]));
        // A peer outside the inventory is not recorded.
        standalone.observe(&member(22, 0x0305, 0, 3, at), 19);
        assert!(!rejoins.lock().unwrap().contains_key(&22));
        // A later leave or admission is a real membership change.
        standalone.capture(11, 0x0201);
        let left = at + Duration::from_secs(1);
        standalone.observe(&member(11, 0x0201, 2, 3, left), 19);
        assert!(rejoins.lock().unwrap().is_empty());
        assert_eq!(*rx.borrow(), BTreeMap::from([(11, left)]));
        standalone.observe(&member(11, 0x0201, 0, 3, left), 19);
        standalone.observe(&member(11, 0x0201, 3, 0, left + Duration::from_secs(1)), 19);
        assert!(rejoins.lock().unwrap().is_empty());
    }

    #[test]
    fn late_reply_window_survives_same_short_reassignment_without_blocking_other_peers() {
        let old = Destination::fixture(1, 0x1234);
        let replacement = Destination::fixture(1, 0x1234);
        let key = WireId {
            short: old.short(),
            profile: 0x104,
            cluster: 6,
            local: 1,
            remote: 4,
            seq: 17,
        };
        let mut recent = RecentRequests::default();
        let now = Instant::now();
        recent.record(key, &old, now);

        assert!(!recent.available(&key, &old, true, now));
        assert!(!recent.available(&key, &replacement, false, now));
        assert!(recent.available(
            &WireId {
                short: 0x1235,
                ..key
            },
            &replacement,
            true,
            now
        ));
        assert!(recent.available(&key, &replacement, true, now + Duration::from_secs(16)));
    }

    #[test]
    fn outstanding_query_owns_sequence_until_retirement_then_guards_late_replies() {
        let peer = Destination::fixture(1, 0x1234);
        let replacement = Destination::fixture(1, 0x1234);
        let key = WireId {
            short: peer.short(),
            profile: 0x104,
            cluster: 0x500,
            local: 1,
            remote: 1,
            seq: 17,
        };
        let mut recent = RecentRequests::default();
        let now = Instant::now();
        recent.record(key, &peer, now);
        let query = recent.hold(key, &peer).unwrap();
        // IAS may still accept this query at 30s. Neither allocation nor
        // submission may reuse it after the previous fixed 16s window.
        for elapsed in [16, 20, 30, 120] {
            let later = now + Duration::from_secs(elapsed);
            assert!(!recent.available(&key, &peer, true, later));
            assert!(!recent.available(&key, &peer, false, later));
            assert!(!recent.available(&key, &replacement, true, later));
            // Recording other traffic prunes expired entries, not active owners.
            let other = WireId {
                seq: elapsed as u8,
                ..key
            };
            assert!(recent.available(&other, &peer, true, later));
            recent.record(other, &peer, later);
            assert!(!recent.available(&key, &peer, true, later));
        }
        drop(query);
        let retired = Instant::now();
        assert!(!recent.available(&key, &peer, true, retired));
        assert!(!recent.available(&key, &replacement, false, retired));
        assert!(recent.available(&key, &peer, true, retired + LATE_REPLY_WINDOW));
    }

    #[test]
    fn only_a_membership_change_retires_a_buffered_destination() {
        let mut payload = vec![1, 2];
        payload.extend(11u64.to_le_bytes());
        for (update, decision, change) in [
            (3, 2, None),
            (3, 3, None),
            (1, 2, None),
            (0xff, 0, None),
            (0, 3, Some(MemberUpdate::SecuredRejoin)),
            (3, 0, Some(MemberUpdate::Admission)),
            (2, 3, Some(MemberUpdate::Left)),
        ] {
            let mut wire = payload.clone();
            wire.extend([update, decision, 0, 0]);
            let cb = Callback {
                received: std::time::Instant::now(),
                id: 0x24,
                payload: wire,
            };
            assert_eq!(cb.member_update().map(|(_, _, event)| event), change);
            assert_eq!(affects(&cb, 19, 11, 0x0201), change.is_some());
        }
    }

    #[test]
    fn buffered_leave_spares_both_current_owners_after_a_move() {
        let mut payload = vec![1, 2];
        payload.extend(11u64.to_le_bytes());
        payload.extend([2, 0, 0, 0]);
        let leave = Callback {
            received: std::time::Instant::now(),
            id: 0x24,
            payload,
        };
        assert!(affects(&leave, 13, 11, 0x0201));
        assert!(!affects(&leave, 13, 22, 0x0201));
        assert!(!affects(&leave, 13, 11, 0x0202));
    }

    #[test]
    fn application_replies_can_echo_a_reserved_request_sequence() {
        let mut args = [
            0, 1, 2, 4, 1, 6, 0, 1, 1, 0, 0, 0, 0, 0, 0xff, 5, 0x18, 1, 0x0b, 1, 0,
        ];
        assert!(WireId::request(&args).is_none());
        args[16] = 0;
        args[18] = 0;
        assert_eq!(WireId::request(&args).unwrap().0.seq, 1);
    }
}
