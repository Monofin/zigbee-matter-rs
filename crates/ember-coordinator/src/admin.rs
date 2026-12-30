//! Explicit operator administration of physical Zigbee groups and bindings.
//! Adapted from zigbee-bridge-rs's reviewed endpoint_admin/zdo paths; no MQTT
//! transport or Matter fabric group state belongs in this layer.
use crate::{
    ash::Ezsp,
    device_reports::{Directory, Report},
    interview_log::{Descriptor, InterviewReport, Observation},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};
mod wire;
use wire::Session;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Ieee(#[serde(with = "ieee_text")] pub u64);
mod ieee_text {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format!("{value:016x}"))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() != 16 {
            return Err(D::Error::custom(
                "IEEE address needs exactly 16 hexadecimal digits",
            ));
        }
        let value = u64::from_str_radix(&text, 16).map_err(D::Error::custom)?;
        if value == 0 || value == u64::MAX {
            return Err(D::Error::custom("reserved IEEE address"));
        }
        Ok(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub ieee: Ieee,
    pub endpoint: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BindingTarget {
    Coordinator,
    Device { peer: Endpoint },
    Group { group: u16 },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    GroupList {
        peer: Endpoint,
    },
    GroupView {
        peer: Endpoint,
        group: u16,
    },
    GroupAdd {
        peer: Endpoint,
        group: u16,
        #[serde(default)]
        name: String,
    },
    GroupRemove {
        peer: Endpoint,
        group: u16,
    },
    Bindings {
        ieee: Ieee,
    },
    Bind {
        source: Endpoint,
        cluster: u16,
        target: BindingTarget,
    },
    Unbind {
        source: Endpoint,
        cluster: u16,
        target: BindingTarget,
    },
    /// SONOFF relays' local timer ("inching"): after each switch to the
    /// opposite of `mode`, the relay returns to `mode` by itself after
    /// `seconds`. The device acknowledges the setting but cannot report it.
    SonoffInching {
        peer: Endpoint,
        enabled: bool,
        #[serde(default)]
        mode: InchingMode,
        #[serde(default)]
        seconds: f64,
    },
}

/// The state a SONOFF relay's local timer returns it to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InchingMode {
    #[default]
    On,
    Off,
}

/// SONOFF's (Shenzhen CoolKit) manufacturer code and private cluster.
pub const SONOFF_MANUFACTURER: u16 = 0x1286;
pub const SONOFF_CLUSTER: u16 = 0xfc11;

/// The protocolData payload that sets a relay channel's inching timer, as
/// zigbee-herdsman-converters' `inchingControlSet` builds it: command 0x01,
/// sub-command 0x17, seven bytes, sequence 0x80, mode (bit 7 enable, bit 0
/// back-to-ON), channel, time in half seconds (LE), two reserved bytes, and an
/// XOR check over everything before it.
pub fn inching_payload(
    enabled: bool,
    mode: InchingMode,
    seconds: f64,
    channel: u8,
) -> Result<Vec<u8>> {
    ensure!(
        !enabled || (0.5..=3599.5).contains(&seconds),
        "inching time must be 0.5..3599.5 seconds"
    );
    let halves = if enabled {
        (seconds * 2.0).round() as u16
    } else {
        0
    };
    let mut p = vec![0x01, 0x17, 0x07, 0x80];
    p.push(if enabled { 0x80 } else { 0 } | u8::from(mode == InchingMode::On));
    p.push(channel);
    p.extend(halves.to_le_bytes());
    p.extend([0, 0]);
    let check = p.iter().fold(0, |a, b| a ^ b);
    p.push(check);
    Ok(p)
}

#[derive(Default)]
pub struct Inventory {
    peers: BTreeMap<Ieee, BTreeMap<u8, Descriptor>>,
}
impl Inventory {
    /// A completed, single-target interview authorizes inspection of that peer.
    /// Runtime address resolution and a fresh descriptor still precede mutations.
    pub fn insert(&mut self, report: &InterviewReport) -> Result<()> {
        ensure!(
            report.finished,
            "administration needs a completed interview"
        );
        let mut target = None;
        let mut listed = None;
        let mut descriptors = BTreeMap::new();
        for entry in &report.entries {
            match &entry.observation {
                Observation::Target { ieee, .. } => {
                    ensure!(target.is_none(), "multiple interview targets");
                    let id = u64::from_str_radix(ieee, 16)?;
                    ensure!(id != 0 && id != u64::MAX, "invalid interview target");
                    target = Some(Ieee(id));
                }
                Observation::ActiveEndpoints { endpoints, .. } => {
                    ensure!(
                        listed.replace(endpoints).is_none(),
                        "multiple endpoint lists"
                    );
                }
                Observation::SimpleDescriptor {
                    endpoint,
                    descriptor,
                    ..
                } => {
                    ensure!(
                        descriptors.insert(*endpoint, descriptor.clone()).is_none(),
                        "duplicate descriptor"
                    );
                }
                _ => {}
            }
        }
        let listed = listed.context("interview has no active endpoint list")?;
        descriptors.retain(|ep, d| {
            listed.contains(ep) && (1..=240).contains(ep) && matches!(d.profile, 0x104 | 0xc05e)
        });
        ensure!(
            !descriptors.is_empty(),
            "no interviewed application endpoints"
        );
        let target = target.context("missing interview target")?;
        if let Some(old) = self.peers.get(&target) {
            ensure!(old == &descriptors, "conflicting interviews for peer");
        }
        self.peers.insert(target, descriptors);
        Ok(())
    }
    fn endpoint(&self, peer: Endpoint) -> Result<&Descriptor> {
        self.peers
            .get(&peer.ieee)
            .and_then(|eps| eps.get(&peer.endpoint))
            .context("endpoint absent from operator inventory")
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Read,
    Confirmed,
    Acknowledged,
    Rejected,
    Indeterminate,
}
#[derive(Debug, Serialize)]
pub struct Response {
    pub outcome: Outcome,
    pub device_status: Option<u8>,
    pub detail: String,
    pub data: Value,
}
impl Response {
    fn read(data: Value) -> Self {
        Self {
            outcome: Outcome::Read,
            device_status: None,
            detail: "Correlated device response".into(),
            data,
        }
    }
    fn rejected(status: u8) -> Self {
        Self {
            outcome: Outcome::Rejected,
            device_status: Some(status),
            detail: "Device rejected the operation".into(),
            data: Value::Null,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Binding {
    pub source: Endpoint,
    pub cluster: u16,
    pub destination: Destination,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Destination {
    Device { peer: Endpoint },
    Group { group: u16 },
}

fn group_id(group: u16) -> Result<()> {
    ensure!((1..=0xfff7).contains(&group), "group outside 1..0xfff7");
    Ok(())
}

impl Request {
    pub fn validate(&self, inventory: &Inventory) -> Result<()> {
        match self {
            Self::GroupList { peer }
            | Self::GroupView { peer, .. }
            | Self::GroupAdd { peer, .. }
            | Self::GroupRemove { peer, .. } => {
                ensure!(
                    inventory.endpoint(*peer)?.servers.contains(&4),
                    "endpoint has no interviewed Groups server"
                );
                // Door Lock may require APS security even for Groups on another endpoint.
                ensure!(
                    !inventory.peers[&peer.ieee]
                        .values()
                        .any(|d| d.servers.contains(&0x101)),
                    "lock member group administration requires a separate security policy"
                );
                match self {
                    Self::GroupView { group, .. } | Self::GroupRemove { group, .. } => {
                        group_id(*group)?
                    }
                    Self::GroupAdd { group, name, .. } => {
                        group_id(*group)?;
                        ensure!(
                            name.len() <= 16 && !name.contains('\0'),
                            "group name must be at most 16 UTF-8 bytes without NUL"
                        );
                    }
                    _ => {}
                }
            }
            Self::Bindings { ieee } => {
                ensure!(inventory.peers.contains_key(ieee), "unknown operator peer");
            }
            Self::SonoffInching {
                peer,
                enabled,
                mode,
                seconds,
            } => {
                ensure!(
                    inventory.endpoint(*peer)?.servers.contains(&SONOFF_CLUSTER),
                    "endpoint has no interviewed SONOFF private cluster"
                );
                inching_payload(*enabled, *mode, *seconds, 0)?;
            }
            Self::Bind {
                source,
                cluster,
                target,
            }
            | Self::Unbind {
                source,
                cluster,
                target,
            } => {
                let remove = matches!(self, Self::Unbind { .. });
                let descriptor = inventory.endpoint(*source)?;
                ensure!(
                    remove
                        || descriptor.servers.contains(cluster)
                        || descriptor.clients.contains(cluster),
                    "source did not advertise the binding cluster"
                );
                match target {
                    BindingTarget::Group { group } => {
                        group_id(*group)?;
                        ensure!(
                            remove || descriptor.clients.contains(cluster),
                            "group binding requires an interviewed client cluster"
                        );
                    }
                    BindingTarget::Device { peer } => {
                        ensure!(
                            peer.ieee.0 != 0
                                && peer.ieee.0 != u64::MAX
                                && (1..=240).contains(&peer.endpoint),
                            "invalid binding destination"
                        );
                        if !remove {
                            ensure!(source != peer, "cannot bind an endpoint to itself");
                            compatible(descriptor, inventory.endpoint(*peer)?, *cluster)?;
                        }
                    }
                    BindingTarget::Coordinator => ensure!(
                        local_endpoint(descriptor, *cluster).is_some(),
                        "coordinator has no complementary cluster endpoint"
                    ),
                }
            }
        }
        Ok(())
    }
}

fn compatible(source: &Descriptor, destination: &Descriptor, cluster: u16) -> Result<()> {
    ensure!(
        source.profile == destination.profile
            && (source.clients.contains(&cluster) && destination.servers.contains(&cluster)
                || source.servers.contains(&cluster) && destination.clients.contains(&cluster)),
        "incompatible binding endpoint profiles or cluster directions"
    );
    Ok(())
}

fn local_endpoint(source: &Descriptor, cluster: u16) -> Option<u8> {
    // The registered local Simple Descriptors use the Home Automation profile.
    if source.profile != 0x0104 {
        return None;
    }
    crate::interview::endpoints::ENDPOINTS
        .iter()
        .find(|ep| {
            source.clients.contains(&cluster) && ep.servers.contains(&cluster)
                || source.servers.contains(&cluster) && ep.clients.contains(&cluster)
        })
        .map(|ep| ep.id)
}

/// ZDO Bind_req: a device adds one row to its own binding table.
pub const BIND_REQ: u16 = 0x0021;
/// ZDO Mgmt_Bind_req: a device's binding table, paged.
pub const MGMT_BIND_REQ: u16 = 0x0033;

/// The coordinator endpoint that takes reports of the server cluster `cluster`.
pub fn report_endpoint(cluster: u16) -> Option<u8> {
    crate::interview::endpoints::ENDPOINTS
        .iter()
        .find(|ep| ep.clients.contains(&cluster))
        .map(|ep| ep.id)
}

/// The body of a Bind_req for `binding`, without its sequence byte.
pub fn bind_request(binding: &Binding) -> Vec<u8> {
    wire::binding_payload(binding)
}

/// A Bind_rsp's status.
pub fn bind_status(body: &[u8]) -> Result<u8> {
    let [_, status] = body else {
        anyhow::bail!("malformed Bind response");
    };
    Ok(*status)
}

/// One page of a binding table, from a Mgmt_Bind_rsp: how many rows the whole
/// table has, and the rows from `start` on. The inner error is the ZDO status
/// of a device that does not give its table.
pub fn bindings_page(
    body: &[u8],
    start: u8,
) -> Result<std::result::Result<(u8, Vec<Binding>), u8>> {
    match body {
        [_, status, ..] if *status != 0 => Ok(Err(*status)),
        _ => wire::parse_bindings(body, start).map(Ok),
    }
}

/// The adapter's own IEEE address, the destination of a binding to the bridge.
pub async fn coordinator_ieee(radio: &mut Ezsp<'_>) -> Result<u64> {
    let raw = crate::coordinator::request(radio, 0x26, &[]).await?;
    let ieee = u64::from_le_bytes(raw.as_slice().try_into()?);
    ensure!(ieee != 0 && ieee != u64::MAX, "invalid coordinator IEEE");
    Ok(ieee)
}

/// The caller owns the radio and decides how to retain unrelated application
/// reports. One operation is bounded; mutations are never blindly retransmitted.
pub async fn execute(
    radio: &mut Ezsp<'_>,
    inventory: &Inventory,
    request: &Request,
    limit: Duration,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Response> {
    request.validate(inventory)?;
    ensure!(
        (Duration::from_secs(1)..=Duration::from_secs(120)).contains(&limit),
        "admin deadline must be 1..120 seconds"
    );
    let directory = Directory::for_peers(inventory.peers.keys().map(|id| id.0));
    let mut sequence = 0xc0;
    let until = Instant::now() + limit;
    let ieee = match request {
        Request::GroupList { peer }
        | Request::GroupView { peer, .. }
        | Request::GroupAdd { peer, .. }
        | Request::GroupRemove { peer, .. }
        | Request::SonoffInching { peer, .. } => peer.ieee,
        Request::Bindings { ieee } => *ieee,
        Request::Bind { source, .. } | Request::Unbind { source, .. } => source.ieee,
    };
    let member = directory
        .resolve(radio, ieee.0, &mut sequence, until, other)
        .await?;
    let target = if let Request::Bind {
        target: BindingTarget::Device { peer },
        ..
    } = request
    {
        Some(
            directory
                .resolve(radio, peer.ieee.0, &mut sequence, until, other)
                .await?,
        )
    } else {
        None
    };
    let mut session = Session {
        radio,
        directory: &directory,
        source: member,
        target,
        sequence,
        until,
        other,
    };
    session.execute(request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inching_payload_matches_the_converters() -> Result<()> {
        // inching_control ENABLE, inching_time 60, inching_mode ON, channel 1:
        // mode 0x81, 120 half seconds.
        assert_eq!(
            inching_payload(true, InchingMode::On, 60.0, 0)?,
            [
                0x01,
                0x17,
                0x07,
                0x80,
                0x81,
                0x00,
                0x78,
                0x00,
                0x00,
                0x00,
                0x01 ^ 0x17 ^ 0x07 ^ 0x80 ^ 0x81 ^ 0x78
            ]
        );
        assert_eq!(
            inching_payload(true, InchingMode::On, 1200.0, 0)?[6..8],
            2400u16.to_le_bytes()
        );
        let off = inching_payload(false, InchingMode::On, 0.0, 0)?;
        assert_eq!(off[4], 0x01);
        assert_eq!(off[6..8], [0, 0]);
        assert!(inching_payload(true, InchingMode::On, 0.0, 0).is_err());
        let request: Request = serde_json::from_str(
            r#"{"operation":"sonoff_inching","peer":{"ieee":"04e3e5fffea6f1fc","endpoint":1},"enabled":true,"seconds":1200}"#,
        )?;
        assert!(matches!(
            request,
            Request::SonoffInching {
                enabled: true,
                mode: InchingMode::On,
                ..
            }
        ));
        Ok(())
    }
    #[test]
    fn operator_plan_checks_ids_profiles_and_cluster_direction() -> Result<()> {
        let peer = Endpoint {
            ieee: Ieee(1),
            endpoint: 1,
        };
        let other = Endpoint {
            ieee: Ieee(2),
            endpoint: 1,
        };
        let descriptor = Descriptor {
            profile: 0x104,
            device: 1,
            version: 1,
            servers: vec![4, 6],
            clients: vec![],
        };
        let mut inventory = Inventory {
            peers: BTreeMap::from([
                (peer.ieee, BTreeMap::from([(1, descriptor.clone())])),
                (other.ieee, BTreeMap::from([(1, descriptor.clone())])),
            ]),
        };
        assert!(
            Request::GroupAdd {
                peer,
                group: 0,
                name: String::new()
            }
            .validate(&inventory)
            .is_err()
        );
        assert!(
            Request::GroupAdd {
                peer,
                group: 1,
                name: "😃😃😃😃😃".into()
            }
            .validate(&inventory)
            .is_err()
        );
        assert!(
            Request::Bind {
                source: peer,
                cluster: 6,
                target: BindingTarget::Group { group: 1 }
            }
            .validate(&inventory)
            .is_err()
        );
        assert!(
            Request::Bind {
                source: peer,
                cluster: 6,
                target: BindingTarget::Device { peer: other }
            }
            .validate(&inventory)
            .is_err()
        );
        inventory
            .peers
            .get_mut(&other.ieee)
            .unwrap()
            .get_mut(&1)
            .unwrap()
            .clients
            .push(6);
        Request::Bind {
            source: peer,
            cluster: 6,
            target: BindingTarget::Device { peer: other },
        }
        .validate(&inventory)?;
        inventory
            .peers
            .get_mut(&other.ieee)
            .unwrap()
            .get_mut(&1)
            .unwrap()
            .profile = 0xc05e;
        assert!(
            Request::Bind {
                source: peer,
                cluster: 6,
                target: BindingTarget::Device { peer: other }
            }
            .validate(&inventory)
            .is_err()
        );
        assert!(
            local_endpoint(
                &Descriptor {
                    profile: 0xc05e,
                    ..descriptor
                },
                6
            )
            .is_none()
        );
        let sonoff = Request::SonoffInching {
            peer,
            enabled: true,
            mode: InchingMode::On,
            seconds: 1200.0,
        };
        assert!(
            sonoff.validate(&inventory).is_err(),
            "needs the private cluster"
        );
        inventory
            .peers
            .get_mut(&peer.ieee)
            .unwrap()
            .get_mut(&1)
            .unwrap()
            .servers
            .push(SONOFF_CLUSTER);
        sonoff.validate(&inventory)?;
        assert!(
            Request::SonoffInching {
                peer,
                enabled: true,
                mode: InchingMode::On,
                seconds: 3600.0
            }
            .validate(&inventory)
            .is_err()
        );
        Request::SonoffInching {
            peer,
            enabled: false,
            mode: InchingMode::On,
            seconds: 0.0,
        }
        .validate(&inventory)?;
        for raw in [
            r#"{"operation":"group_list","peer":{"ieee":1,"endpoint":1}}"#,
            r#"{"operation":"bindings","ieee":"0000000000000000"}"#,
            r#"{"operation":"bindings","ieee":"0000000000000001","unexpected":true}"#,
        ] {
            assert!(serde_json::from_str::<Request>(raw).is_err());
        }
        Ok(())
    }
}
