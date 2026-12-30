//! Session-owned protocol services, before application filters or reply correlation.
//! A service never runs inside ASH's byte parser: command-wait callbacks are queued.
use crate::{
    ash::{Callback, Destination, Ezsp},
    received_frame::Incoming,
};
use anyhow::{Result, ensure};

#[derive(Debug)]
pub(crate) struct DeliveryRefused;
impl std::fmt::Display for DeliveryRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("protocol send refused by adapter")
    }
}
impl std::error::Error for DeliveryRefused {}

use std::collections::BTreeMap;
use zigbee_devices::tuya::household::Device;
pub use zigbee_services::{Config, datapoint_query};

/// A reviewed profile selected from a completed interview, never from TS0601 alone.
#[derive(Clone)]
pub struct Profile {
    ieee: u64,
    endpoint: u8,
    maker: String,
    model: String,
    device: Device,
}
impl Profile {
    pub fn from_interview(report: &crate::interview_log::InterviewReport) -> Result<Vec<Self>> {
        ensure!(report.finished, "unfinished service interview");
        let evidence = crate::catalogue_evidence::evidence(report)?;
        let Some(ieee) = report
            .entries
            .iter()
            .find_map(|entry| match &entry.observation {
                crate::interview_log::Observation::Target { ieee, .. } => {
                    u64::from_str_radix(ieee, 16).ok()
                }
                _ => None,
            })
        else {
            anyhow::bail!("service interview has no identity")
        };
        ensure!(
            ieee != 0 && ieee != u64::MAX,
            "invalid service peer identity"
        );
        let (Some(maker), Some(model)) = (evidence.manufacturer, evidence.model) else {
            return Ok(vec![]);
        };
        let mut profiles = Vec::new();
        for ep in evidence.endpoints {
            let servers = ep
                .servers
                .unwrap_or_default()
                .into_iter()
                .collect::<Vec<_>>();
            let clients = ep
                .clients
                .unwrap_or_default()
                .into_iter()
                .collect::<Vec<_>>();
            let endpoint = zigbee_devices::Endpoint {
                id: ep.id,
                profile: ep.profile.unwrap_or_default(),
                servers: &servers,
                clients: &clients,
            };
            if let Some(device) = Device::resolve(&maker, &model, &endpoint)? {
                profiles.push(Self {
                    ieee,
                    endpoint: ep.id,
                    maker: maker.clone(),
                    model: model.clone(),
                    device,
                });
            }
        }
        Ok(profiles)
    }
}
#[derive(Default)]
pub(crate) struct Services {
    pub ias: Option<crate::ias::Service>,
    protocol: Option<zigbee_services::Server>,
    ota: crate::ota::Server,
    ota_peers: BTreeMap<u64, Destination>,
    version_sequence: u8,
    profiles: BTreeMap<(u64, u8), Profile>,
    versions: BTreeMap<(u64, u8), (Destination, String)>,
}
impl Services {
    pub(crate) async fn handle(
        &mut self,
        radio: &mut Ezsp<'_>,
        cb: &Callback,
        source: Option<u64>,
    ) -> Result<bool> {
        if let Some(ias) = self.ias.as_mut()
            && ias.handle(radio, cb, source).await?
        {
            return Ok(true);
        }
        self.versions.retain(|_, (peer, _)| radio.current(peer));
        if self.protocol.is_none() || cb.id != 0x45 {
            return Ok(false);
        }
        let Ok(msg) = crate::received_frame::incoming(&cb.payload) else {
            return Ok(false);
        };
        if msg.kind > 1
            || msg.aps.profile != 0x104
            || msg.aps.dst != 1
            || !(1..=240).contains(&msg.aps.src)
            || !zigbee_services::Server::interested(msg.aps.cluster, msg.body)
        {
            return Ok(false);
        }
        let Some(peer) = radio.service_peer(&msg, source).await? else {
            return Ok(false);
        };
        let key = (peer.ieee(), msg.aps.src);
        if msg.aps.cluster == zigbee_services::ota::CLUSTER {
            // An offer belongs to the membership that queried for it. A reset,
            // leave or reassignment requires a new query before resuming blocks.
            self.ota_peers.retain(|ieee, previous| {
                if radio.current(previous) {
                    true
                } else {
                    self.ota.retire_transfer(*ieee);
                    false
                }
            });
            if self
                .ota_peers
                .get(&key.0)
                .is_some_and(|old| !old.same_assignment(&peer))
            {
                self.ota.retire_transfer(key.0);
            }
            let frame = zigbee_zcl::Frame::decode(msg.body)?;
            let reply = zigbee_services::ota::reply(msg.kind, frame, |request| {
                self.ota.respond(key.0, key.1, request)
            })?;
            if self.ota.is_transferring(key.0) {
                self.ota_peers.insert(key.0, peer.clone());
            } else {
                self.ota_peers.remove(&key.0);
            }
            if let Some(reply) = reply {
                radio.protocol_reply(&peer, &msg, &reply).await?;
            }
            return Ok(true);
        }
        let device = self.profiles.get(&key).map(|p| p.device);
        let dispatch = self.protocol.as_mut().expect("enabled").handle(
            msg.kind,
            msg.aps.cluster,
            msg.body,
            device,
            zigbee_services::Timestamp::now(),
        );
        if let Some(version) = dispatch.mcu_version {
            self.versions.remove(&key);
            if let Some(version) = version {
                self.versions.insert(key, (peer.clone(), version));
            }
        }
        if let Some(reply) = dispatch.reply {
            radio.protocol_reply(&peer, &msg, &reply).await?;
        }
        Ok(dispatch.consumed)
    }
}
impl Ezsp<'_> {
    pub(crate) fn service_input(&self, msg: &Incoming<'_>) -> bool {
        msg.kind <= 1
            && msg.aps.profile == 0x104
            && msg.aps.dst == 1
            && (1..=240).contains(&msg.aps.src)
            && self.services.as_ref().is_some_and(|s| {
                s.protocol.is_some()
                    && zigbee_services::Server::interested(msg.aps.cluster, msg.body)
                    || s.ias.as_ref().is_some_and(|ias| ias.interested(msg))
            })
    }

    pub(crate) fn owns_service_input(&self, ieee: u64, msg: &Incoming<'_>) -> Result<bool> {
        if !self.service_input(msg) {
            return Ok(false);
        }
        let services = self.services.as_ref().expect("enabled service");
        Ok(
            msg.aps.cluster == zigbee_services::ota::CLUSTER
                && (services.ota.scheduled(ieee) || services.ota.watched(ieee))
                || services.profiles.contains_key(&(ieee, msg.aps.src))
                || services
                    .ias
                    .as_ref()
                    .map(|s| s.owns(ieee, msg.aps.src))
                    .transpose()?
                    .unwrap_or(false),
        )
    }

    pub fn install_ota_catalogue(&mut self, server: crate::ota::Server) {
        let services = self.services.get_or_insert_with(Default::default);
        services.ota_peers.clear();
        services.ota = server;
    }

    /// The firmware server, once the bridge serves.
    pub fn firmware(&mut self) -> Option<&mut crate::ota::Server> {
        self.services.as_mut().filter(|s| s.protocol.is_some()).map(|s| &mut s.ota)
    }

    pub fn configure_services(
        &mut self,
        config: &Config,
        profiles: impl IntoIterator<Item = Profile>,
    ) -> Result<()> {
        let protocol = zigbee_services::Server::new(config)?;
        let profiles = profiles.into_iter().collect::<Vec<_>>();
        validate_profiles(&profiles)?;
        let registered = profiles
            .into_iter()
            .map(|p| ((p.ieee, p.endpoint), p))
            .collect();
        let services = self.services.get_or_insert_with(Default::default);
        ensure!(
            services.protocol.is_none(),
            "protocol services already configured"
        );
        services.protocol = Some(protocol);
        services.profiles = registered;
        Ok(())
    }
    pub(crate) async fn query_tuya_version(&mut self, peer: &Destination, ep: u8) -> Result<()> {
        let Some(services) = self.services.as_ref() else {
            return Ok(());
        };
        if services.protocol.is_none()
            || !services
                .profiles
                .get(&(peer.ieee(), ep))
                .is_some_and(|p| p.device.supports(zigbee_devices::tuya::Service::McuVersion))
        {
            return Ok(());
        }
        let first = services.version_sequence;
        let seq = (0..=255u16)
            .map(|n| first.wrapping_add(n as u8))
            .find(|&seq| self.application_sequence_free(peer, 0x104, 0xef00, (1, ep), seq))
            .ok_or_else(|| anyhow::anyhow!("Tuya version sequence pool busy"))?;
        self.services.as_mut().expect("enabled").version_sequence = seq.wrapping_add(1);
        match self
            .service_send(peer, 0x104, 0xef00, (1, ep), seq, &[0x11, seq, 0x10, 2, 0])
            .await
        {
            Err(error) if error.is::<DeliveryRefused>() => {
                eprintln!("Tuya version query refused by adapter");
                Ok(())
            }
            result => result,
        }
    }
    pub fn tuya_version(&self, ieee: u64, endpoint: u8) -> Option<&str> {
        self.services
            .as_ref()?
            .versions
            .get(&(ieee, endpoint))
            .filter(|(peer, _)| self.current(peer))
            .map(|(_, v)| v.as_str())
    }
    pub(crate) fn register_tuya(
        &mut self,
        peer: &Destination,
        maker: &str,
        model: &str,
        ep: &zigbee_devices::Endpoint<'_>,
    ) -> Result<()> {
        ensure!(
            self.current(peer),
            "Tuya identity belongs to retired membership"
        );
        let Some(services) = self.services.as_mut() else {
            return Ok(());
        };
        let key = (peer.ieee(), ep.id);
        services.profiles.remove(&key);
        services.versions.remove(&key);
        if let Some(device) = Device::resolve(maker, model, ep)? {
            services.profiles.insert(
                key,
                Profile {
                    ieee: peer.ieee(),
                    endpoint: ep.id,
                    maker: maker.into(),
                    model: model.into(),
                    device,
                },
            );
        }
        Ok(())
    }
    async fn protocol_reply(
        &mut self,
        peer: &Destination,
        msg: &Incoming<'_>,
        body: &[u8],
    ) -> Result<()> {
        let mut args = vec![0];
        args.extend(peer.short().to_le_bytes());
        args.extend(msg.aps.profile.to_le_bytes());
        args.extend(msg.aps.cluster.to_le_bytes());
        args.extend([
            msg.aps.dst,
            msg.aps.src,
            0x40 | if msg.aps_encrypted { 0x20 } else { 0 },
            1,
            0,
            0,
            0,
            0xff,
            u8::try_from(body.len())?,
        ]);
        args.extend(body);
        let result = self.submit_to(peer, &args).await?;
        ensure!(matches!(result.as_slice(), [0, _]), DeliveryRefused);
        ensure!(self.current(peer), crate::ash::DestinationRetired);
        Ok(())
    }
    /// Preserve a peer request's ZCL TSN; it is not a new host transaction.
    pub(crate) async fn reply_zcl(
        &mut self,
        peer: &Destination,
        profile: u16,
        cluster: u16,
        endpoints: (u8, u8),
        body: &[u8],
    ) -> Result<()> {
        self.service_send(peer, profile, cluster, endpoints, 0xff, body)
            .await
    }
    /// No application sender can interleave between submission and ownership:
    /// both happen under this exclusive session borrow, before callbacks dispatch.
    pub(crate) async fn service_query(
        &mut self,
        peer: &Destination,
        profile: u16,
        cluster: u16,
        endpoints: (u8, u8),
        sequence: u8,
        body: &[u8],
    ) -> Result<crate::ash::QueryReservation> {
        self.service_send(peer, profile, cluster, endpoints, sequence, body)
            .await?;
        self.hold_application_sequence(peer, profile, cluster, endpoints, sequence)
    }
    pub(crate) async fn service_send(
        &mut self,
        peer: &Destination,
        profile: u16,
        cluster: u16,
        (local, remote): (u8, u8),
        tag: u8,
        body: &[u8],
    ) -> Result<()> {
        let mut args = vec![0];
        args.extend(peer.short().to_le_bytes());
        args.extend(profile.to_le_bytes());
        args.extend(cluster.to_le_bytes());
        args.extend([
            local,
            remote,
            0x40,
            1,
            0,
            0,
            0,
            tag,
            u8::try_from(body.len())?,
        ]);
        args.extend(body);
        let result = self.submit_to(peer, &args).await?;
        ensure!(matches!(result.as_slice(), [0, _]), DeliveryRefused);
        ensure!(self.current(peer), crate::ash::DestinationRetired);
        Ok(())
    }
    /// Authenticated source metadata and current session assignments are already
    /// identity evidence. Neither requires an NCP address-table slot. Unidentified
    /// requests still verify both NCP indexes before acquiring a reply lease.
    pub(crate) async fn service_peer(
        &mut self,
        msg: &Incoming<'_>,
        source: Option<u64>,
    ) -> Result<Option<Destination>> {
        if !self.sender_lookup_unambiguous(msg.sender, source) {
            return Ok(None);
        }
        let ieee = if let Some(id) = source.or_else(|| self.verified_sender(msg.sender)) {
            if !crate::ash::valid_pair(id, msg.sender)
                || !self.sender_lookup_unambiguous(msg.sender, Some(id))
                || !self.adapter_mapping(id, msg.sender)
            {
                return Ok(None);
            }
            let peer = self.destination(id, msg.sender)?;
            return Ok(self.current(&peer).then_some(peer));
        } else {
            let reply = crate::coordinator::request(self, 0x61, &msg.sender.to_le_bytes()).await?;
            let [0, bytes @ ..] = reply.as_slice() else {
                return Ok(None);
            };
            let Ok(bytes) = <[u8; 8]>::try_from(bytes) else {
                return Ok(None);
            };
            u64::from_le_bytes(bytes)
        };
        if !crate::ash::valid_pair(ieee, msg.sender)
            || !self.sender_lookup_unambiguous(msg.sender, Some(ieee))
        {
            return Ok(None);
        }
        let forward = crate::coordinator::request(self, 0x60, &ieee.to_le_bytes()).await?;
        if forward.as_slice() != msg.sender.to_le_bytes()
            || !self.sender_lookup_unambiguous(msg.sender, Some(ieee))
            || !self.adapter_mapping(ieee, msg.sender)
        {
            return Ok(None);
        }
        let peer = self.destination(ieee, msg.sender)?;
        Ok(self.current(&peer).then_some(peer))
    }
}

/// Validate policy without opening a serial port.
pub fn validate(config: &Config) -> Result<()> {
    zigbee_services::Server::new(config).map(|_| ())
}

/// Reject contradictory imported identities before opening a serial session.
pub fn validate_profiles(profiles: &[Profile]) -> Result<()> {
    let mut identities = BTreeMap::new();
    for p in profiles {
        if let Some(old) = identities.insert((p.ieee, p.endpoint), (&p.maker, &p.model)) {
            ensure!(
                old == (&p.maker, &p.model),
                "conflicting service identities"
            );
        }
    }
    Ok(())
}
