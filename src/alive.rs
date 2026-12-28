//! Liveness for peers that keep their receiver on when idle. Silence only
//! decides when to ask; a peer is unreachable only when the network reports
//! that a frame to it was not delivered (no APS acknowledgement). Any later
//! frame from it is newer evidence and brings it back.
//!
//! A frame needs an address. A device that is missing when the bridge starts
//! has none, and the network is asked for it. A device that listens answers
//! that question itself, so one that leaves it unanswered twice in a row, a
//! [`CHECK_AFTER`] apart, is unreachable too. The question is a broadcast,
//! which nothing acknowledges, so one alone settles nothing. Which devices
//! listen is remembered across a restart for this; it is asked again all the same.
//!
//! Whether a peer's receiver stays on comes from its own MAC capability
//! "receiver on when idle", never from its power source: a DC powered device
//! can still sleep. The bridge reads it from the peer's Node Descriptor, or
//! from its parent's neighbour table, where RxOnWhenIdle records the
//! capability the child gave when it associated or rejoined. A sleeper's
//! parent holds a request only until the sleeper next polls, so a sleeper that
//! polls rarely may never take delivery of a Node Descriptor request; its
//! parent's table settles it without one. Peers that sleep, or never answer, are not
//! pinged and stay reachable until they leave the network.
use anyhow::Result;
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// How long a receiver-on peer may stay quiet before we ask whether it is
/// still there. Zigbee2MQTT's active availability default. This is only the
/// cadence of the question; silence never marks a peer unreachable.
pub const CHECK_AFTER: Duration = Duration::from_secs(600);

const NODE_DESC_REQ: u16 = 0x0002;
const NODE_DESC_RSP: u16 = 0x8002;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    /// Receiver on when idle: ping it.
    On,
    /// Sleeps between polls: never ping it.
    Sleeps,
}

#[derive(Clone, Copy)]
pub struct Sent {
    short: u16,
    tag: u8,
    at: Instant,
}

pub enum Outcome {
    /// The peer is there (delivery acknowledged, or a sleeper answered its describe).
    Alive(u64, Instant),
    /// A frame to the peer was not delivered.
    Lost(u64, Instant),
}

#[derive(Default)]
pub struct Alive {
    /// Zigbee endpoint used for the ping, per peer.
    endpoints: BTreeMap<u64, u8>,
    receiver: BTreeMap<u64, Receiver>,
    heard: BTreeMap<u64, Instant>,
    describing: BTreeMap<u64, Sent>,
    /// A describe was delivered but not answered: do not ask again this run.
    unanswered: BTreeSet<u64>,
    /// A describe was not delivered: ask again after the next frame.
    awaiting_frame: BTreeSet<u64>,
    pinging: BTreeMap<u64, Sent>,
    /// Peers that missed a question, with when it was asked.
    down: BTreeMap<u64, Instant>,
    acknowledged: BTreeSet<u64>,
    /// Peers that kept their receiver on when the bridge last ran, until they
    /// say so again.
    remembered: BTreeSet<u64>,
    /// Peers nobody gave an address for, since when, and not heard since.
    unlocated: BTreeMap<u64, Instant>,
    /// Peers found missing since the last `settle`.
    missing: Vec<(u64, Instant)>,
}

impl Alive {
    #[cfg(test)]
    pub fn new(endpoints: BTreeMap<u64, u8>) -> Self {
        Self {
            endpoints,
            ..Self::default()
        }
    }
    /// A live inventory change: peers that stay keep what was learned about
    /// them; peers that left are forgotten.
    pub fn set_endpoints(&mut self, endpoints: BTreeMap<u64, u8>) {
        let kept = |ieee: &u64| endpoints.contains_key(ieee);
        self.receiver.retain(|ieee, _| kept(ieee));
        self.heard.retain(|ieee, _| kept(ieee));
        self.describing.retain(|ieee, _| kept(ieee));
        self.unanswered.retain(kept);
        self.awaiting_frame.retain(kept);
        self.pinging.retain(|ieee, _| kept(ieee));
        self.down.retain(|ieee, _| kept(ieee));
        self.acknowledged.retain(kept);
        self.unlocated.retain(|ieee, _| kept(ieee));
        self.missing.retain(|(ieee, _)| kept(ieee));
        self.endpoints = endpoints;
    }
    /// What the bridge knew when it last stopped: the peers whose receiver
    /// stays on, and those that were unreachable, with since when.
    pub fn restore(&mut self, listening: BTreeSet<u64>, down: BTreeMap<u64, Instant>) {
        self.remembered = listening;
        self.down = down;
    }
    /// Peers whose receiver stays on when idle, as far as is known.
    pub fn listening(&self) -> BTreeSet<u64> {
        self.endpoints.keys().copied().filter(|&ieee| self.listens(ieee)).collect()
    }
    fn listens(&self, ieee: u64) -> bool {
        match self.receiver.get(&ieee) {
            Some(receiver) => matches!(receiver, Receiver::On),
            None => self.remembered.contains(&ieee),
        }
    }
    fn lost(&mut self, ieee: u64, at: Instant, why: &str) -> Outcome {
        eprintln!("Peer {ieee:016x} {why}; unreachable until it is heard again");
        self.down.insert(ieee, at);
        Outcome::Lost(ieee, at)
    }
    /// The network was asked at `at` where the peer is and nobody answered.
    /// `last_frame` is when the peer last sent a frame of any kind.
    pub fn unlocated(&mut self, ieee: u64, at: Instant, last_frame: Option<Instant>) {
        let heard = self.heard.get(&ieee).copied().max(last_frame);
        match self.unlocated.get(&ieee) {
            Some(&since) if heard.is_none_or(|seen| seen <= since) => {
                if self.listens(ieee) && !self.is_down(ieee) {
                    self.missing.push((ieee, at));
                }
            }
            _ => {
                self.unlocated.insert(ieee, at);
            }
        }
    }
    pub fn peers(&self) -> impl Iterator<Item = u64> + '_ {
        self.endpoints.keys().copied()
    }
    /// A verified frame from the peer. Returns true when it was marked lost,
    /// so its endpoints need fresh evidence of activity.
    pub fn heard(&mut self, ieee: u64, at: Instant) -> bool {
        if !self.endpoints.contains_key(&ieee) {
            return false;
        }
        self.heard
            .entry(ieee)
            .and_modify(|old| *old = (*old).max(at))
            .or_insert(at);
        self.awaiting_frame.remove(&ieee);
        self.unlocated.remove(&ieee);
        self.down.remove(&ieee).is_some()
    }
    /// What to do for a peer now, and when to look at it again.
    pub fn next(&self, ieee: u64, now: Instant) -> Step {
        match self.receiver.get(&ieee) {
            Some(Receiver::Sleeps) => Step::Never,
            None if self.unanswered.contains(&ieee) => Step::Never,
            None if self.awaiting_frame.contains(&ieee) && !self.listens(ieee) => Step::Later(now + CHECK_AFTER),
            None if self.describing.contains_key(&ieee) => Step::Later(now + CHECK_AFTER),
            None => Step::Describe,
            Some(Receiver::On) if self.pinging.contains_key(&ieee) => {
                Step::Later(now + CHECK_AFTER)
            }
            Some(Receiver::On) => match self.heard.get(&ieee) {
                Some(&seen) if seen + CHECK_AFTER > now => Step::Later(seen + CHECK_AFTER),
                _ => Step::Ping,
            },
        }
    }
    /// Lost peers that sent a frame of any kind after the ping they missed:
    /// a ZDO answer (to a table or descriptor request) proves the peer is
    /// back as much as a report does, so it need not wait for the next ping.
    fn heard_again(&mut self, last_frame: impl Fn(u64) -> Option<Instant>) -> Vec<Outcome> {
        let back: Vec<_> = self
            .down
            .iter()
            .filter_map(|(&ieee, &lost)| last_frame(ieee).filter(|&at| at > lost).map(|at| (ieee, at)))
            .collect();
        back.into_iter()
            .map(|(ieee, at)| {
                self.heard(ieee, at);
                eprintln!("Peer {ieee:016x} was heard again; reachable again");
                Outcome::Alive(ieee, at)
            })
            .collect()
    }
    /// Record outcomes the network has reported since the last call.
    pub fn settle(&mut self, directory: &Directory) -> Vec<Outcome> {
        let mut outcomes = self.heard_again(|ieee| directory.heard(ieee));
        for (ieee, at) in std::mem::take(&mut self.missing) {
            outcomes.push(self.lost(ieee, at, "has no address on the network"));
        }
        let described: Vec<_> = self.describing.iter().map(|(&i, &s)| (i, s)).collect();
        for (ieee, sent) in described {
            if let Some(body) = directory.zdo_reply(sent.short, NODE_DESC_RSP, sent.tag, sent.at) {
                self.describing.remove(&ieee);
                match receiver_on(&body) {
                    Some(true) => {
                        eprintln!("Peer {ieee:016x}: receiver on when idle; pinged when quiet");
                        self.receiver.insert(ieee, Receiver::On);
                    }
                    Some(false) => {
                        eprintln!("Peer {ieee:016x}: sleeps; reachable until it leaves");
                        self.receiver.insert(ieee, Receiver::Sleeps);
                        // A sleeper is never pinged, so its answer is the only proof
                        // that it is there until it next reports. Receiver-on peers
                        // prove it by acknowledging their first ping.
                        self.down.remove(&ieee);
                        outcomes.push(Outcome::Alive(ieee, sent.at));
                    }
                    None if self.listens(ieee) => {
                        self.receiver.insert(ieee, Receiver::On);
                    }
                    None => {
                        self.unanswered.insert(ieee);
                    }
                }
            } else if let Some(delivered) = directory.delivery(sent.short, sent.tag, sent.at)
                && !delivered
            {
                // Ask again the next time the peer is heard.
                self.describing.remove(&ieee);
                if self.listens(ieee) {
                    // As good as a missed ping, and asked again as often.
                    if self.heard.get(&ieee).copied().max(directory.heard(ieee)).is_none_or(|seen| seen <= sent.at) {
                        outcomes.push(self.lost(ieee, sent.at, "did not acknowledge a Node Descriptor request"));
                    }
                } else if self.awaiting_frame.insert(ieee) {
                    eprintln!(
                        "Peer {ieee:016x}: Node Descriptor request not delivered; asking again after its next frame"
                    );
                }
            }
        }
        let pinged: Vec<_> = self.pinging.iter().map(|(&i, &s)| (i, s)).collect();
        for (ieee, sent) in pinged {
            if let Some(delivered) = directory.delivery(sent.short, sent.tag, sent.at) {
                self.pinging.remove(&ieee);
                if delivered {
                    if self.down.remove(&ieee).is_some() {
                        eprintln!("Peer {ieee:016x} acknowledged a ping; reachable again");
                    } else if self.acknowledged.insert(ieee) {
                        eprintln!("Peer {ieee:016x} acknowledged its first ping");
                    }
                    outcomes.push(Outcome::Alive(ieee, sent.at));
                } else if self.heard.get(&ieee).is_none_or(|&seen| seen <= sent.at) {
                    outcomes.push(self.lost(ieee, sent.at, "did not acknowledge a ping"));
                }
            }
        }
        outcomes
    }
    /// A delivered describe that the peer has not answered by the time it
    /// is due again: stop asking it this run, and go by what it said before.
    pub fn give_up_describe(&mut self, ieee: u64, directory: &Directory) {
        if let Some(sent) = self.describing.get(&ieee)
            && directory.delivery(sent.short, sent.tag, sent.at) == Some(true)
        {
            self.describing.remove(&ieee);
            if self.listens(ieee) {
                self.receiver.insert(ieee, Receiver::On);
            } else {
                self.unanswered.insert(ieee);
            }
        }
    }
    /// Whether the peer's radio stays on when idle, once the network has said.
    pub fn receiver_on(&self, ieee: u64) -> Option<bool> {
        self.receiver.get(&ieee).map(|r| matches!(r, Receiver::On))
    }
    /// A router listed the peer as its child, with the receiver-on-when-idle
    /// capability the peer gave it. Settles what a Node Descriptor would and
    /// stops asking for one; an answer the peer itself gave is kept.
    pub fn from_parent(&mut self, ieee: u64, receiver_on: bool, parent: &str) {
        if !self.endpoints.contains_key(&ieee) || self.receiver.contains_key(&ieee) {
            return;
        }
        let receiver = if receiver_on { Receiver::On } else { Receiver::Sleeps };
        if receiver_on {
            eprintln!("Peer {ieee:016x}: receiver on when idle, as its parent {parent} records; pinged when quiet");
        } else {
            eprintln!("Peer {ieee:016x}: sleeps, as its parent {parent} records; reachable until it leaves");
        }
        self.receiver.insert(ieee, receiver);
        self.describing.remove(&ieee);
        self.awaiting_frame.remove(&ieee);
        self.unanswered.remove(&ieee);
    }
    /// The peer's membership was retired: questions sent to its previous
    /// address will never be settled, so forget them and ask afresh.
    pub fn retired(&mut self, ieee: u64) {
        self.describing.remove(&ieee);
        self.pinging.remove(&ieee);
        self.unlocated.remove(&ieee);
    }
    /// The peer missed its last question and has not been heard since.
    pub fn is_down(&self, ieee: u64) -> bool {
        self.down.contains_key(&ieee)
    }
    pub fn endpoint(&self, ieee: u64) -> Option<u8> {
        self.endpoints.get(&ieee).copied()
    }
    pub fn describing(&mut self, ieee: u64, sent: Sent) {
        self.awaiting_frame.remove(&ieee);
        self.unlocated.remove(&ieee);
        self.describing.insert(ieee, sent);
    }
    pub fn pinging(&mut self, ieee: u64, sent: Sent) {
        self.unlocated.remove(&ieee);
        self.pinging.insert(ieee, sent);
    }
}

/// Ask the peer for its Node Descriptor.
pub async fn describe(
    ieee: u64,
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Sent> {
    let member = directory.resolve(radio, ieee, seq, until, other).await?;
    let at = Instant::now();
    let short = member.short();
    let tag = member
        .send_zdo(radio, NODE_DESC_REQ, &short.to_le_bytes(), seq)
        .await?;
    Ok(Sent { short, tag, at })
}

/// Ask the peer for its ZCL version; only the APS verdict matters.
pub async fn ping(
    ieee: u64,
    endpoint: u8,
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Sent> {
    let member = directory.resolve(radio, ieee, seq, until, other).await?;
    let at = Instant::now();
    let tag = member
        .send(radio, endpoint, 0x0000, &mut [0x10, 0, 0, 0, 0], seq)
        .await?;
    Ok(Sent {
        short: member.short(),
        tag,
        at,
    })
}

pub enum Step {
    Describe,
    Ping,
    Later(Instant),
    Never,
}

/// MAC capability "receiver on when idle" from a successful Node_Desc_rsp:
/// tsn, status, NWKAddrOfInterest, then the 13-byte Node Descriptor.
fn receiver_on(body: &[u8]) -> Option<bool> {
    match body {
        [_, 0, _, _, _, _, capability, ..] if body.len() >= 4 + 13 => Some(capability & 0x08 != 0),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_on_comes_from_the_mac_capability_not_the_power_source() {
        // Router, mains: receiver on.
        let mut router = vec![7, 0, 0x34, 0x12, 0x01, 0x40, 0x8e];
        router.extend([0; 10]);
        assert_eq!(receiver_on(&router), Some(true));
        // End device that claims a mains/DC power source but sleeps.
        let mut dc_sleeper = vec![7, 0, 0x34, 0x12, 0x02, 0x40, 0x84];
        dc_sleeper.extend([0; 10]);
        assert_eq!(receiver_on(&dc_sleeper), Some(false));
        // Errors and short bodies decide nothing.
        assert_eq!(receiver_on(&[7, 0x80, 0x34, 0x12]), None);
        assert_eq!(receiver_on(&router[..10]), None);
    }

    #[test]
    fn silence_only_schedules_a_question() {
        let now = Instant::now();
        let mut alive = Alive::new([(1, 1), (2, 1)].into());
        alive.receiver.insert(1, Receiver::On);
        alive.receiver.insert(2, Receiver::Sleeps);
        assert!(matches!(alive.next(1, now), Step::Ping));
        assert!(matches!(alive.next(2, now), Step::Never));
        alive.heard(1, now);
        assert!(matches!(alive.next(1, now), Step::Later(at) if at == now + CHECK_AFTER));
        assert!(matches!(alive.next(1, now + CHECK_AFTER), Step::Ping));
    }

    #[test]
    fn a_retired_peer_is_asked_again() {
        let now = Instant::now();
        let sent = Sent { short: 0x1234, tag: 7, at: now };
        let mut alive = Alive::new([(1, 1), (2, 1)].into());
        alive.receiver.insert(1, Receiver::On);
        alive.pinging(1, sent);
        alive.describing(2, sent);
        assert!(matches!(alive.next(1, now), Step::Later(_)));
        assert!(matches!(alive.next(2, now), Step::Later(_)));
        alive.retired(1);
        alive.retired(2);
        assert!(matches!(alive.next(1, now), Step::Ping));
        assert!(matches!(alive.next(2, now), Step::Describe));
    }

    #[test]
    fn a_parent_table_settles_a_sleeper_without_a_describe() {
        let now = Instant::now();
        let sent = Sent { short: 0x1234, tag: 7, at: now };
        let mut alive = Alive::new([(1, 1), (2, 1), (3, 1)].into());
        alive.describing(1, sent);
        alive.awaiting_frame.insert(2);
        alive.from_parent(1, false, "Hall Light");
        alive.from_parent(2, true, "Hall Light");
        assert!(matches!(alive.next(1, now), Step::Never), "never asked again");
        assert!(alive.describing.is_empty());
        assert!(matches!(alive.next(2, now), Step::Ping));
        // The peer's own answer wins over its parent's record.
        alive.receiver.insert(3, Receiver::On);
        alive.from_parent(3, false, "Hall Light");
        assert_eq!(alive.receiver[&3], Receiver::On);
        // Devices the bridge does not serve are ignored.
        alive.from_parent(9, false, "Hall Light");
        assert!(!alive.receiver.contains_key(&9));
    }

    #[test]
    fn a_listening_peer_nobody_can_locate_twice_is_lost() {
        let start = Instant::now();
        let again = start + CHECK_AFTER;
        let mut alive = Alive::new([(1, 1), (2, 1), (3, 1), (4, 1)].into());
        // 1 and 4 listened when the bridge last ran; 2 sleeps; 3 is not known.
        alive.restore([1, 4].into(), BTreeMap::new());
        alive.receiver.insert(2, Receiver::Sleeps);
        for ieee in 1..=4 {
            alive.unlocated(ieee, start, None);
        }
        assert!(alive.missing.is_empty(), "one unanswered broadcast settles nothing");
        for ieee in 1..=3 {
            alive.unlocated(ieee, again, None);
        }
        alive.unlocated(4, again, Some(start + Duration::from_secs(1)));
        assert_eq!(alive.missing, [(1, again)], "4 was heard in between");
        assert_eq!(alive.listening(), [1, 4].into());
        // Any frame starts the count afresh.
        alive.missing.clear();
        alive.heard(1, again);
        alive.unlocated(1, again + CHECK_AFTER, None);
        assert!(alive.missing.is_empty());
    }

    #[test]
    fn a_peer_lost_before_a_restart_is_still_lost_and_still_asked() {
        let now = Instant::now();
        let mut alive = Alive::new([(1, 1)].into());
        alive.restore([1].into(), [(1, now)].into());
        assert!(alive.is_down(1));
        assert!(matches!(alive.next(1, now), Step::Describe));
        alive.awaiting_frame.insert(1);
        assert!(matches!(alive.next(1, now), Step::Describe), "a listening peer is asked again");
        let back = alive.heard_again(|_| Some(now + Duration::from_secs(1)));
        assert!(matches!(back[..], [Outcome::Alive(1, _)]));
    }

    #[test]
    fn a_lost_peer_comes_back_on_its_next_frame() {
        let now = Instant::now();
        let mut alive = Alive::new([(1, 1)].into());
        alive.down.insert(1, now);
        assert!(alive.heard(1, now));
        assert!(!alive.heard(1, now));
        assert!(!alive.heard(9, now), "unknown peers are ignored");
    }

    #[test]
    fn any_frame_after_the_missed_ping_brings_a_lost_peer_back() {
        let before = Instant::now();
        let lost = before + Duration::from_secs(1);
        let mut alive = Alive::new([(1, 1), (2, 1), (3, 1)].into());
        alive.down.insert(1, lost);
        alive.down.insert(2, lost);
        let later = lost + Duration::from_secs(5);
        let frames = [(1, later), (2, before)];
        let last = |ieee| frames.iter().find(|(i, _)| *i == ieee).map(|&(_, at)| at);
        let back = alive.heard_again(last);
        assert!(matches!(back[..], [Outcome::Alive(1, at)] if at == later));
        assert!(!alive.is_down(1));
        assert!(alive.is_down(2), "a frame before the missed ping proves nothing");
        assert!(alive.heard_again(last).is_empty(), "reported once");
    }
}
