//! Recover short-only application input when the NCP address table is full.
//! Held frames keep their original arrival time and cannot cross membership or
//! session changes. Discovery is asynchronous: other radio work keeps flowing.
use super::*;
use crate::ash::{Callback, SenderGuard};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU8, Ordering},
    time::Duration,
};

// Local exchange/backpressure limits, not Zigbee requirements. Refuse excess
// work explicitly instead of evicting input from an admitted exchange.
const WINDOW: Duration = Duration::from_secs(8);
const MAX_PROBES: usize = 32;
const MAX_FRAMES: usize = 32;
static NEXT_SEQUENCE: AtomicU8 = AtomicU8::new(0);

struct Probe {
    guard: SenderGuard,
    sequence: u8,
    until: Instant,
    frames: VecDeque<Callback>,
}
struct Recovered {
    callback: Callback,
    ieee: u64,
    member: Member,
    guard: SenderGuard,
}
#[derive(Default)]
pub(super) struct Reverse {
    probes: BTreeMap<u16, Probe>,
    ready: VecDeque<Recovered>,
    used: BTreeMap<u8, Instant>,
}
impl Reverse {
    pub(super) fn prune(&mut self, radio: &Ezsp<'_>, now: Instant) {
        self.probes
            .retain(|_, p| p.until > now && radio.sender_guard_current(&p.guard));
        self.used.retain(|_, until| *until > now);
        self.ready
            .retain(|r| r.member.current(radio) && radio.sender_guard_current(&r.guard));
    }

    pub(super) fn waiting(&mut self, radio: &Ezsp<'_>, short: u16) -> bool {
        self.prune(radio, Instant::now());
        self.probes.contains_key(&short)
    }

    /// Returns the single IEEE_addr_req to submit for a newly admitted probe.
    pub(super) fn hold(
        &mut self,
        radio: &Ezsp<'_>,
        short: u16,
        frame: Callback,
        guard: SenderGuard,
    ) -> Option<Vec<u8>> {
        let now = Instant::now();
        self.prune(radio, now);
        if !radio.sender_guard_current(&guard) {
            return None;
        }
        if self.ready.len() + self.probes.values().map(|p| p.frames.len()).sum::<usize>()
            >= MAX_PROBES * MAX_FRAMES
        {
            eprintln!("address recovery input capacity reached; unidentified input discarded");
            return None;
        }
        let fresh = !self.probes.contains_key(&short);
        if fresh {
            if self.probes.len() >= MAX_PROBES {
                eprintln!("address recovery queue full; unidentified input discarded");
                return None;
            }
            let sequence = (0..=u8::MAX)
                .map(|_| NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed))
                .find(|s| !self.used.contains_key(s))?;
            self.used.insert(sequence, now + WINDOW * 2);
            self.probes.insert(
                short,
                Probe {
                    guard,
                    sequence,
                    until: now + WINDOW,
                    frames: VecDeque::new(),
                },
            );
        }
        let probe = self.probes.get_mut(&short)?;
        // A retransmitted APS frame is one input, even if the last-hop quality
        // changes. Distinct APS sequence numbers remain separate events.
        let same = |old: &Callback| {
            old.payload.get(..12) == frame.payload.get(..12)
                && old.payload.get(14..) == frame.payload.get(14..)
        };
        if !probe.frames.iter().any(same) {
            if probe.frames.len() >= MAX_FRAMES {
                eprintln!("address recovery frame queue full; unidentified input discarded");
            } else {
                probe.frames.push_back(frame);
            }
        }
        if !fresh {
            return None;
        }
        let [lo, hi] = short.to_le_bytes();
        Some(vec![
            0,
            lo,
            hi,
            0,
            0,
            1,
            0,
            0,
            0,
            0x40,
            1,
            0,
            0,
            0,
            0xff,
            5,
            probe.sequence,
            lo,
            hi,
            0,
            0,
        ])
    }

    pub(super) fn rejected(&mut self, short: u16) {
        self.probes.remove(&short);
    }

    pub(super) fn response(
        &mut self,
        radio: &Ezsp<'_>,
        callback: &Callback,
        source: Option<u64>,
        directory: &Directory,
    ) -> Result<()> {
        self.prune(radio, Instant::now());
        let Ok(msg) = incoming(&callback.payload) else {
            return Ok(());
        };
        if (msg.aps.profile, msg.aps.src, msg.aps.dst, msg.aps.cluster) != (0, 0, 0, 0x8001)
            || !matches!(msg.kind, 0 | 1)
        {
            return Ok(());
        }
        let [sequence, 0, bytes @ ..] = msg.body else {
            return Ok(());
        };
        let Ok(pair) = <&[u8; 10]>::try_from(bytes) else {
            return Ok(());
        };
        let ieee = u64::from_le_bytes(pair[..8].try_into().unwrap());
        let short = u16::from_le_bytes([pair[8], pair[9]]);
        let Some(probe) = self.probes.get(&short) else {
            return Ok(());
        };
        if *sequence != probe.sequence
            || !crate::ash::valid_pair(ieee, short)
            || !(1..0xfff8).contains(&msg.sender)
            || source.is_some_and(|id| {
                !crate::ash::valid_pair(id, msg.sender) || (msg.sender == short) != (id == ieee)
            })
            || !radio.sender_lookup_unambiguous(short, Some(ieee))
            || !radio.adapter_mapping_at(ieee, short, callback.received)
        {
            return Ok(());
        }
        if !directory.accepts(ieee) {
            let mut owned = false;
            for frame in &probe.frames {
                owned |= directory.eligible(radio, ieee, frame)?;
            }
            if !owned {
                return Ok(());
            }
        }
        // ZDP permits a router to answer about its sleeping child. The named
        // subject owns this mapping, never the response's APS sender.
        self.finish(radio, short, ieee, callback.received, None);
        Ok(())
    }

    pub(super) fn direct(
        &mut self,
        radio: &Ezsp<'_>,
        callback: &Callback,
        ieee: u64,
        directory: &Directory,
    ) -> Result<bool> {
        self.prune(radio, Instant::now());
        let Ok(msg) = incoming(&callback.payload) else {
            return Ok(false);
        };
        if !self.probes.contains_key(&msg.sender)
            || !directory.eligible(radio, ieee, callback)?
            || !crate::ash::valid_pair(ieee, msg.sender)
            || !radio.adapter_mapping_at(ieee, msg.sender, callback.received)
        {
            return Ok(false);
        }
        // Identity can also arrive in a later EZSP19 frame or a concurrent
        // verified lookup. Release the older inputs first, then this frame.
        Ok(self.finish(
            radio,
            msg.sender,
            ieee,
            callback.received,
            Some(callback.clone()),
        ))
    }

    fn finish(
        &mut self,
        radio: &Ezsp<'_>,
        short: u16,
        ieee: u64,
        received: Instant,
        current: Option<Callback>,
    ) -> bool {
        let Ok(destination) = radio.destination(ieee, short) else {
            return false;
        };
        let member = Member(destination, received);
        if !member.current(radio) {
            return false;
        }
        let mut probe = self.probes.remove(&short).unwrap();
        if let Some(current) = current {
            probe.frames.push_back(current);
        }
        for callback in probe.frames {
            self.ready.push_back(Recovered {
                callback,
                ieee,
                member: member.clone(),
                guard: probe.guard.clone(),
            });
        }
        true
    }

    pub(super) fn take(&mut self, radio: &Ezsp<'_>) -> Option<(Callback, u64)> {
        self.prune(radio, Instant::now());
        self.ready.pop_front().map(|r| (r.callback, r.ieee))
    }
}
