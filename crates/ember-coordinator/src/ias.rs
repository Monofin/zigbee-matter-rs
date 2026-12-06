//! IAS enrollment is owned by one radio session; only ID reservations are durable.
mod ledger;
use crate::{
    ash::{Callback, Destination, Ezsp},
    coordinator::Network,
    received_frame::incoming,
};
use anyhow::{Result, ensure};
pub use ledger::{EnrollmentStore, verify_backup};
use ledger::{Scope, Zone};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use zigbee_zcl::{Direction, Frame, FrameType, attributes::Status, foundation::Payload};
const CLUSTER: u16 = 0x0500;
// Host recovery bound, not a Zigbee-mandated wait. No timer sends any command.
const VERIFY_WINDOW: Duration = Duration::from_secs(30);
pub(crate) fn enroll_request(msg: &crate::received_frame::Incoming<'_>) -> bool {
    msg.aps.cluster == CLUSTER
        && Frame::decode(msg.body).is_ok_and(|frame| {
            frame.header.manufacturer.is_none()
                && frame.header.direction == Direction::ServerToClient
                && frame.header.frame_type == FrameType::ClusterSpecific
                && frame.header.command_id == 1
                && frame.payload.len() == 4
        })
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrollmentState {
    Unverified,
    AwaitingConfirmation,
    Confirmed,
}
struct Early {
    peer: Destination,
    kind: u16,
    tsn: u8,
    until: Instant,
}
#[derive(Clone, Copy)]
enum Probe {
    Ownership(u8),
    WriteCie(u8),
    VerifyCie(u8),
    Confirmation,
}
struct Pending {
    peer: Destination,
    zone: Zone,
    query: Option<(u8, Probe)>,
    reservation: Option<crate::ash::QueryReservation>,
    until: Instant,
    confirmed: bool,
    authorized: bool,
}
pub(crate) struct Service {
    store: EnrollmentStore,
    cie: u64,
    pending: BTreeMap<(u64, u8), Pending>,
    early: BTreeMap<(u64, u8), Early>,
    admitted: BTreeMap<u64, Instant>,
    writes: BTreeMap<(u64, u8), Destination>,
    sequence: u8,
}
impl Ezsp<'_> {
    /// Call after network verification and before interviews or application reads.
    pub async fn enable_ias(&mut self, store: EnrollmentStore, network: Network) -> Result<()> {
        ensure!(
            self.services.as_ref().is_none_or(|s| s.ias.is_none()),
            "IAS service already enabled"
        );
        let raw = crate::coordinator::request(self, 0x26, &[]).await?;
        let cie = u64::from_le_bytes(raw.as_slice().try_into()?);
        store.bind(Scope {
            cie,
            extended_pan: network.extended_pan,
        })?;
        self.services.get_or_insert_with(Default::default).ias = Some(Service {
            store,
            cie,
            pending: BTreeMap::new(),
            early: BTreeMap::new(),
            admitted: BTreeMap::new(),
            writes: BTreeMap::new(),
            sequence: 0x80,
        });
        Ok(())
    }
    pub fn ias_state(&self, ieee: u64, endpoint: u8) -> EnrollmentState {
        self.services
            .as_ref()
            .and_then(|s| s.ias.as_ref())
            .and_then(|s| s.pending.get(&(ieee, endpoint)))
            .filter(|p| self.current(&p.peer) && (p.confirmed || Instant::now() < p.until))
            .map_or(EnrollmentState::Unverified, |p| {
                if p.confirmed {
                    EnrollmentState::Confirmed
                } else {
                    EnrollmentState::AwaitingConfirmation
                }
            })
    }
    pub(crate) fn confirm_ias(
        &mut self,
        peer: &Destination,
        ep: u8,
        confirmed: bool,
    ) -> Result<()> {
        ensure!(
            self.current(peer),
            "IAS membership changed during verification"
        );
        if let Some(p) = self
            .services
            .as_mut()
            .and_then(|s| s.ias.as_mut())
            .and_then(|s| s.pending.get_mut(&(peer.ieee(), ep)))
        {
            ensure!(p.peer.same_assignment(peer), "IAS membership changed");
            p.confirmed = confirmed;
            p.query = None;
            p.reservation = None;
        }
        Ok(())
    }
    pub(crate) fn prepare_ias(
        &mut self,
        peer: &Destination,
        ep: u8,
        kind: u16,
        cie: u64,
        state: u8,
        zone_id: u8,
    ) -> Result<Option<(u64, u8, bool)>> {
        ensure!(self.current(peer), "IAS membership changed");
        let Some(services) = self.services.as_mut() else {
            return Ok(None);
        };
        let Some(service) = services.ias.as_mut() else {
            return Ok(None);
        };
        ensure!(
            cie == 0 || cie == service.cie,
            "IAS device belongs to another CIE; explicit migration required"
        );
        ensure!(kind != 0xffff, "invalid IAS zone type");
        ensure!(state <= 1, "invalid IAS ZoneState");
        let zone = service.store.reserve(
            peer.ieee(),
            ep,
            kind,
            (cie == service.cie && state == 1).then_some(zone_id),
        )?;
        let confirmed = cie == service.cie && state == 1 && zone_id == zone.id;
        service.pending.insert(
            (peer.ieee(), ep),
            Pending {
                peer: peer.clone(),
                zone,
                query: None,
                reservation: None,
                until: Instant::now() + VERIFY_WINDOW,
                confirmed,
                authorized: true,
            },
        );
        Ok(Some((service.cie, zone.id, confirmed)))
    }
}
impl Service {
    pub(crate) fn interested(&self, msg: &crate::received_frame::Incoming<'_>) -> bool {
        enroll_request(msg)
            || msg.aps.cluster == CLUSTER
                && Frame::decode(msg.body).is_ok_and(|frame| {
                    frame.header.manufacturer.is_none()
                        && frame.header.direction == Direction::ServerToClient
                        && frame.header.frame_type == FrameType::General
                        && self.pending.values().any(|p| {
                            p.peer.short() == msg.sender
                                && p.zone.endpoint == msg.aps.src
                                && p.query.is_some_and(|(seq, _)| seq == frame.header.sequence)
                        })
                })
    }
    pub(crate) fn owns(&self, ieee: u64, endpoint: u8) -> Result<bool> {
        Ok(self
            .admitted
            .get(&ieee)
            .is_some_and(|until| *until > Instant::now())
            || self.store.find(ieee, endpoint)?.is_some())
    }
    fn expire(&mut self, now: Instant, current: impl Fn(&Destination) -> bool) {
        self.writes.retain(|_, peer| current(peer));
        self.pending
            .retain(|_, p| current(&p.peer) && (p.confirmed || now < p.until));
        self.early.retain(|_, p| current(&p.peer) && now < p.until);
        self.admitted.retain(|_, until| now < *until);
    }
    pub(crate) async fn handle(
        &mut self,
        radio: &mut Ezsp<'_>,
        cb: &Callback,
        source: Option<u64>,
    ) -> Result<bool> {
        self.expire(Instant::now(), |peer| radio.current(peer));
        if let Some((ieee, _, change)) = cb.member_update() {
            match change {
                crate::ash::MemberUpdate::Admission if self.admitted.len() < 255 => {
                    self.admitted
                        .insert(ieee, Instant::now() + Duration::from_secs(180));
                }
                crate::ash::MemberUpdate::Left => {
                    self.admitted.remove(&ieee);
                }
                _ => (),
            }
        }
        // Reconsider an early request after descriptor/CIE ownership checks.
        // At most one queued request per physical zone; no unbounded packet queue.
        let ready = self
            .early
            .keys()
            .find(|key| self.pending.contains_key(key))
            .copied();
        if let Some(key) = ready
            && let Some(early) = self.early.remove(&key)
        {
            if let Some(zone) = self.store.find(key.0, key.1)?
                && zone.kind == early.kind
            {
                self.respond(radio, early.peer, zone, early.tsn).await?;
            }
        }
        if cb.id != 0x45 {
            return Ok(false);
        };
        let Ok(msg) = incoming(&cb.payload) else {
            return Ok(false);
        };
        if msg.kind > 1
            || msg.aps.profile != 0x104
            || msg.aps.cluster != CLUSTER
            || msg.aps.dst != 1
        {
            return Ok(false);
        };
        let Ok(frame) = Frame::decode(msg.body) else {
            return Ok(false);
        };
        if frame.header.manufacturer.is_some()
            || frame.header.direction != Direction::ServerToClient
        {
            return Ok(false);
        };
        if frame.header.frame_type == FrameType::General {
            let key = self
                .pending
                .iter()
                .find(|(_, p)| {
                    p.peer.short() == msg.sender
                        && p.zone.endpoint == msg.aps.src
                        && p.query.is_some_and(|(seq, mode)| {
                            seq == frame.header.sequence
                                && match mode {
                                    Probe::WriteCie(_) => {
                                        matches!(frame.header.command_id, 4 | 0xb)
                                    }
                                    _ => frame.header.command_id == 1,
                                }
                        })
                        && source.is_none_or(|id| id == p.peer.ieee())
                })
                .map(|(key, _)| *key);
            let Some(key) = key else { return Ok(false) };
            let p = self.pending.get_mut(&key).expect("found");
            let mode = p.query.take().expect("outstanding").1;
            p.reservation = None;
            let written = matches!(
                (frame.header.command_id, frame.payload),
                (4, [0]) | (0xb, [2, 0])
            );
            let state = readback(frame);
            p.confirmed = false;
            p.authorized = false;
            p.until = Instant::now();
            match mode {
                Probe::Confirmation => {
                    p.confirmed = state == Some((1, p.zone.kind, self.cie, p.zone.id));
                    p.authorized = p.confirmed;
                    if p.confirmed {
                        println!("IAS endpoint {} enrollment confirmed", p.zone.endpoint);
                    }
                }
                Probe::WriteCie(tsn) => {
                    if written {
                        let peer = p.peer.clone();
                        let zone = p.zone;
                        self.probe(radio, peer, zone, Probe::VerifyCie(tsn)).await?;
                    }
                }
                Probe::Ownership(tsn) | Probe::VerifyCie(tsn) => {
                    if state.is_some_and(|(state, kind, cie, id)| {
                        kind == p.zone.kind && cie == self.cie && (state == 0 || id == p.zone.id)
                    }) {
                        let peer = p.peer.clone();
                        let zone = p.zone;
                        self.respond(radio, peer, zone, tsn).await?;
                    } else if matches!(mode, Probe::Ownership(_))
                        && state.is_some_and(|(state, kind, cie, _)| {
                            state == 0 && kind == p.zone.kind && cie == 0
                        })
                    {
                        let peer = p.peer.clone();
                        let zone = p.zone;
                        if !self.writes.contains_key(&key) {
                            self.write_cie(radio, peer, zone, tsn).await?;
                        }
                    }
                }
            }
            return Ok(true);
        }
        if frame.header.frame_type != FrameType::ClusterSpecific || frame.header.command_id != 1 {
            return Ok(false);
        };
        let [lo, hi, _, _] = frame.payload else {
            return Ok(false);
        };
        let kind = u16::from_le_bytes([*lo, *hi]);
        let tsn = frame.header.sequence;
        let peer = if let Some(p) = self.pending.values().find(|p| {
            p.peer.short() == msg.sender
                && p.zone.endpoint == msg.aps.src
                && source.is_none_or(|id| id == p.peer.ieee())
        }) {
            p.peer.clone()
        } else {
            let Some(peer) = radio.service_peer(&msg, source).await? else {
                return Ok(true);
            };
            peer
        };
        let Some(zone) = self.store.find(peer.ieee(), msg.aps.src)? else {
            // A just-admitted sensor can ask before its descriptor interview.
            // Do not deny it prematurely (some sensors leave after a denial).
            if self.admitted.contains_key(&peer.ieee()) && self.early.len() < 255 {
                self.early.insert(
                    (peer.ieee(), msg.aps.src),
                    Early {
                        peer,
                        kind,
                        tsn,
                        until: Instant::now() + VERIFY_WINDOW,
                    },
                );
            }
            return Ok(true);
        };
        if zone.kind != kind {
            radio
                .reply_zcl(
                    &peer,
                    0x104,
                    CLUSTER,
                    (1, msg.aps.src),
                    &[0x11, tsn, 0, 1, 255],
                )
                .await?;
            return Ok(true);
        }
        if let Some(Probe::WriteCie(original)) = self
            .pending
            .get(&(peer.ieee(), zone.endpoint))
            .and_then(|p| p.query.map(|(_, mode)| mode))
        {
            // The sensor can ask before its write acknowledgement. Reconcile the
            // write once; never resend it and never assume that it succeeded.
            self.probe(radio, peer, zone, Probe::VerifyCie(original))
                .await?;
            return Ok(true);
        }
        if self
            .pending
            .get(&(peer.ieee(), zone.endpoint))
            .is_some_and(|p| p.authorized && p.peer.same_assignment(&peer))
        {
            self.respond(radio, peer, zone, tsn).await?;
        } else if !self
            .pending
            .get(&(peer.ieee(), zone.endpoint))
            .is_some_and(|p| p.query.is_some())
        {
            // Durable allocation is not current CIE ownership. Recheck after restart/rejoin.
            self.probe(radio, peer, zone, Probe::Ownership(tsn)).await?;
        }
        Ok(true)
    }
    async fn respond(
        &mut self,
        radio: &mut Ezsp<'_>,
        peer: Destination,
        zone: Zone,
        tsn: u8,
    ) -> Result<()> {
        radio
            .reply_zcl(
                &peer,
                0x104,
                CLUSTER,
                (1, zone.endpoint),
                &[0x11, tsn, 0, 0, zone.id],
            )
            .await?;
        let key = (peer.ieee(), zone.endpoint);
        if self.pending.get(&key).is_some_and(|p| p.query.is_some()) {
            return Ok(());
        };
        self.probe(radio, peer, zone, Probe::Confirmation).await
    }
    fn sequence(&mut self, radio: &Ezsp<'_>, peer: &Destination, ep: u8) -> Result<u8> {
        (0..=255)
            .map(|_| {
                self.sequence = self.sequence.wrapping_add(1);
                self.sequence
            })
            .find(|seq| radio.application_sequence_free(peer, 0x104, CLUSTER, (1, ep), *seq))
            .ok_or_else(|| anyhow::anyhow!("IAS sequence pool busy"))
    }
    async fn write_cie(
        &mut self,
        radio: &mut Ezsp<'_>,
        peer: Destination,
        zone: Zone,
        tsn: u8,
    ) -> Result<()> {
        let seq = self.sequence(radio, &peer, zone.endpoint)?;
        let key = (peer.ieee(), zone.endpoint);
        self.writes.insert(key, peer.clone());
        self.pending.insert(
            key,
            Pending {
                peer: peer.clone(),
                zone,
                query: Some((seq, Probe::WriteCie(tsn))),
                reservation: None,
                until: Instant::now() + VERIFY_WINDOW,
                confirmed: false,
                authorized: false,
            },
        );
        let mut body = vec![0x10, seq, 2, 0x10, 0, 0xf0];
        body.extend(self.cie.to_le_bytes());
        let reservation = radio
            .service_query(&peer, 0x104, CLUSTER, (1, zone.endpoint), seq, &body)
            .await;
        self.retain_query(key, reservation)?;
        Ok(())
    }
    async fn probe(
        &mut self,
        radio: &mut Ezsp<'_>,
        peer: Destination,
        zone: Zone,
        mode: Probe,
    ) -> Result<()> {
        let seq = self.sequence(radio, &peer, zone.endpoint)?;
        self.pending.insert(
            (peer.ieee(), zone.endpoint),
            Pending {
                peer: peer.clone(),
                zone,
                query: Some((seq, mode)),
                reservation: None,
                until: Instant::now() + VERIFY_WINDOW,
                confirmed: false,
                authorized: matches!(mode, Probe::Confirmation),
            },
        );
        let reservation = radio
            .service_query(
                &peer,
                0x104,
                CLUSTER,
                (1, zone.endpoint),
                seq,
                &[0x10, seq, 0, 0, 0, 1, 0, 0x10, 0, 0x11, 0],
            )
            .await;
        self.retain_query((peer.ieee(), zone.endpoint), reservation)?;
        Ok(())
    }
    fn retain_query(
        &mut self,
        key: (u64, u8),
        result: Result<crate::ash::QueryReservation>,
    ) -> Result<()> {
        match result {
            Ok(reservation) => {
                self.pending.get_mut(&key).expect("registered").reservation = Some(reservation);
                Ok(())
            }
            Err(error) => {
                // A refused or uncertain submission must not keep a reply matcher
                // alive without its sequence ownership. The durable zone survives.
                self.pending.remove(&key);
                Err(error)
            }
        }
    }
}

fn readback(frame: Frame<'_>) -> Option<(u8, u16, u64, u8)> {
    let Payload::ReadAttributesResponse(records) = Payload::decode(frame).ok()? else {
        return None;
    };
    if records.len() != 4 {
        return None;
    }
    let mut seen = std::collections::BTreeSet::new();
    let (mut state, mut kind, mut cie, mut id) = (None, None, None, None);
    for r in records {
        if !seen.insert(r.id) {
            return None;
        }
        let Status::Success(v) = r.result else {
            return None;
        };
        match (r.id, v.data_type().id(), v.as_bytes()) {
            (0, 0x30, [value]) if *value <= 1 => state = Some(*value),
            (1, 0x31, [a, b]) => kind = Some(u16::from_le_bytes([*a, *b])),
            (0x10, 0xf0, bytes) => cie = Some(u64::from_le_bytes(bytes.try_into().ok()?)),
            (0x11, 0x20, [value]) => id = Some(*value),
            _ => return None,
        }
    }
    Some((state?, kind?, cie?, id?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deadline_releases_attempts_but_never_recycles_ids_or_retries_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = crate::store::Store::open(dir.path())?;
        let db = store.ias()?;
        db.bind(Scope {
            cie: 7,
            extended_pan: [2; 8],
        })?;
        let zone = db.reserve(8, 1, 0x15, None)?;
        let peer = Destination::fixture(8, 0x1234);
        let now = Instant::now();
        let mut service = Service {
            store: db.clone(),
            cie: 7,
            pending: BTreeMap::new(),
            early: BTreeMap::new(),
            admitted: BTreeMap::new(),
            writes: BTreeMap::new(),
            sequence: 0,
        };
        service.pending.insert(
            (8, 1),
            Pending {
                peer: peer.clone(),
                zone,
                query: Some((3, Probe::WriteCie(2))),
                reservation: None,
                until: now + VERIFY_WINDOW,
                confirmed: false,
                authorized: false,
            },
        );
        service.early.insert(
            (8, 1),
            Early {
                peer: peer.clone(),
                kind: 0x15,
                tsn: 2,
                until: now + VERIFY_WINDOW,
            },
        );
        service.writes.insert((8, 1), peer);
        service.expire(now + VERIFY_WINDOW, |_| true);
        assert!(service.pending.is_empty() && service.early.is_empty());
        assert_eq!(db.find(8, 1)?, Some(zone));
        assert_eq!(service.writes.len(), 1);
        service.expire(now + VERIFY_WINDOW, |_| false);
        assert!(service.writes.is_empty());
        Ok(())
    }
    #[test]
    fn confirmation_requires_all_typed_fields_once() {
        let mut raw = vec![
            0x18, 1, 1, 0, 0, 0, 0x30, 1, 1, 0, 0, 0x31, 0x15, 0, 0x10, 0, 0, 0xf0,
        ];
        raw.extend(7u64.to_le_bytes());
        raw.extend([0x11, 0, 0, 0x20, 3]);
        assert_eq!(
            readback(Frame::decode(&raw).unwrap()),
            Some((1, 0x15, 7, 3))
        );
        raw[7] = 2;
        assert_eq!(readback(Frame::decode(&raw).unwrap()), None);
    }
}
