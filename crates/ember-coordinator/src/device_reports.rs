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
use tokio::sync::watch;

pub struct Report {
    pub received: std::time::Instant,
    pub ieee: u64,
    pub profile: u16,
    pub destination: u8,
    pub endpoint: u8,
    pub cluster: u16,
    pub body: Vec<u8>,
}

pub enum Activity<T> {
    Report(Report),
    Wake(T),
}

/// Only on-air or adapter-verified assignments from the current serial session.
pub struct Directory {
    members: RefCell<BTreeMap<u64, Member>>,
    // Passive observations need the same membership lifetime as outgoing work,
    // but do not change the existing address-lookup/cache policy.
    observed: RefCell<BTreeMap<u64, Member>>,
    invalidations: watch::Sender<BTreeMap<u64, Instant>>,
    peers: Arc<Mutex<BTreeSet<u64>>>,
    fixed_inventory: bool,
}
impl Default for Directory {
    fn default() -> Self {
        Self {
            members: RefCell::default(),
            observed: RefCell::default(),
            invalidations: watch::channel(BTreeMap::new()).0,
            peers: Arc::default(),
            fixed_inventory: false,
        }
    }
}

async fn decode(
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
    if cb.id != 0x45 {
        crate::coordinator::observe(cb)?;
        return Ok(None);
    }
    let Ok(msg) = incoming(&cb.payload) else {
        return Ok(None);
    };
    if !matches!(msg.aps.profile, 0x0104 | 0xc05e) || !interested(msg.aps.src, msg.aps.cluster) {
        return Ok(None);
    }
    let cached = || {
        directory
            .members
            .borrow()
            .values()
            .find(|m| m.0.short() == msg.sender && m.current(radio))
            .map(|m| m.0.ieee())
    };
    let ieee = if let Some(id) = source.or_else(cached) {
        id
    } else {
        if !radio.sender_lookup_unambiguous(msg.sender, None) {
            return Ok(None);
        }
        let raw = request(radio, 0x61, &msg.sender.to_le_bytes()).await?;
        let [0, bytes @ ..] = raw.as_slice() else {
            return Ok(None);
        };
        let id = u64::from_le_bytes(bytes.try_into()?);
        if !crate::ash::valid_pair(id, msg.sender)
            || !radio.sender_lookup_unambiguous(msg.sender, Some(id))
        {
            return Ok(None);
        }
        if radio.has_buffered_callbacks() {
            // Verify both NCP indexes for a buffered attribution. No application
            // mutation or durable address-cache entry is created by this lookup.
            let forward = request(radio, 0x60, &id.to_le_bytes()).await?;
            if forward.as_slice() != msg.sender.to_le_bytes()
                || !radio.sender_lookup_unambiguous(msg.sender, Some(id))
            {
                return Ok(None);
            }
        }
        id
    };
    if !crate::ash::valid_pair(ieee, msg.sender)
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
    radio.observe_membership_retirements(directory.invalidations.clone(), directory.peers.clone());
    tokio::pin!(wake);
    loop {
        let (activity, source) = radio
            .callback_or_with_sender(wake.as_mut())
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

/// Accept a single-device network-address response from the device itself.
fn confirmed_node(
    msg: &crate::received_frame::Incoming<'_>,
    source: Option<u64>,
    ieee: u64,
    seq: u8,
) -> Option<u16> {
    if (msg.aps.profile, msg.aps.src, msg.aps.dst, msg.aps.cluster) != (0, 0, 0, 0x8000)
        || source.is_some_and(|id| id != ieee)
    {
        return None;
    }
    let [token, 0, rest @ ..] = msg.body else {
        return None;
    };
    let id = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
    let node = u16::from_le_bytes(rest.get(8..10)?.try_into().ok()?);
    (*token == seq && ieee == id && msg.sender == node && crate::ash::valid_pair(id, node))
        .then_some(node)
}

impl Directory {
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

    pub async fn resolve(
        &mut self,
        radio: &mut Ezsp<'_>,
        ieee: u64,
        sequence: &mut u8,
        until: std::time::Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
    ) -> Result<Member> {
        anyhow::ensure!(
            self.accepts(ieee),
            "peer is not in the configured inventory"
        );
        radio.observe_membership_retirements(self.invalidations.clone(), self.peers.clone());
        self.retire_invalid(radio, std::time::Instant::now());
        if let Some(m) = self
            .members
            .borrow()
            .get(&ieee)
            .filter(|m| m.current(radio))
        {
            return Ok(m.clone());
        }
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
            {
                let m = Member(target, std::time::Instant::now());
                self.retire_invalid(radio, std::time::Instant::now());
                self.record_observation(ieee, m.clone(), std::time::Instant::now());
                self.members.borrow_mut().insert(ieee, m.clone());
                return Ok(m);
            }
        }
        anyhow::ensure!(
            std::time::Instant::now() < until,
            "address resolution expired"
        );
        *sequence = sequence.wrapping_add(1);
        let seq = *sequence;
        let mut args = 0xfffd_u16.to_le_bytes().to_vec();
        args.extend([0; 12]); // ZDO network address request, default radius
        args.extend([0xff, 11, seq]);
        args.extend(ieee.to_le_bytes());
        args.extend([0, 0]);
        anyhow::ensure!(
            matches!(request(radio, 0x36, &args).await?.as_slice(), [0, _]),
            "address request rejected"
        );
        loop {
            anyhow::ensure!(
                std::time::Instant::now() < until,
                "address discovery expired"
            );
            let (activity, source) = radio
                .callback_or_with_sender(tokio::time::sleep_until(until.into()))
                .await
                .map_err(|e| anyhow::anyhow!("radio callback: {e:?}"))?;
            let Next::Callback(cb) = activity else {
                anyhow::bail!("address discovery expired")
            };
            if cb.id == 0x45
                && let Ok(msg) = incoming(&cb.payload)
                && let Some(node) = confirmed_node(&msg, source, ieee, seq)
                && radio.adapter_mapping(ieee, node)
            {
                let m = Member(radio.destination(ieee, node)?, cb.received);
                anyhow::ensure!(
                    m.current(radio),
                    "assignment changed during address discovery"
                );
                self.retire_invalid(radio, std::time::Instant::now());
                self.record_observation(ieee, m.clone(), std::time::Instant::now());
                self.members.borrow_mut().insert(ieee, m.clone());
                return Ok(m);
            }
            if let Some(r) = decode(radio, cb, source, self, |_, _| true).await? {
                other(&r)?
            }
        }
    }
}
#[derive(Clone)]
pub struct Member(crate::ash::Destination, Instant);
impl Member {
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
        payload[1] = seq;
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::received_frame::{Aps, Incoming};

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
            None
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
}
