//! Physical OnOff Lighting ownership: the lamp owns its timers, global scene,
//! and nonvolatile startup setting. Bridge shutdown cannot strand a host Off task.
use crate::{
    controls::{Mutation, command_ack, read_attr, read_attr_via, write_attr},
    observed::Observation,
};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Member, Report},
};
use matter_frontend::{AttributePath, LightingCommand};
use std::time::{Duration, Instant};
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const ATTRIBUTES: [(u16, u8); 5] = [
    (0, 0x10),
    (0x4000, 0x10),
    (0x4001, 0x21),
    (0x4002, 0x21),
    (0x4003, 0x30),
];
/// Which Zigbee Lighting services an interview established on one endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Physical {
    /// A Home Automation On/Off server with a typed OnOff sample.
    pub base: bool,
    /// GlobalSceneControl, OnTime, OffWaitTime and the three Lighting commands.
    pub timers: bool,
    /// StartUpOnOff.
    pub startup: bool,
    /// Level StartUpCurrentLevel, or no Level server at all.
    pub startup_level: bool,
}
impl Physical {
    pub fn all(self) -> bool {
        self.base && self.timers && self.startup && self.startup_level
    }
    /// The parts a bridge must own for a Matter light, given its kind.
    pub fn missing(self, dimmable: bool) -> crate::emulation::Parts {
        crate::emulation::Parts {
            timers: !self.timers,
            startup: !self.startup,
            startup_level: dimmable && !self.startup_level,
            startup_temperature: false,
        }
    }
}
/// A descriptor is not proof that optional Zigbee lighting services exist.
/// Require typed samples, writable attribute discovery, and received commands.
pub fn classify(
    report: &ember_coordinator::interview_log::InterviewReport,
    ep: &zigbee_devices::Endpoint<'_>,
) -> bool {
    physical(report, ep).all()
}
/// Judge each Lighting service separately, so a bridge that emulates the
/// missing ones never replaces one the lamp has.
pub fn physical(
    report: &ember_coordinator::interview_log::InterviewReport,
    ep: &zigbee_devices::Endpoint<'_>,
) -> Physical {
    use ember_coordinator::interview_log::{AttributeResult, Observation as Evidence};
    use std::collections::{BTreeMap, BTreeSet};
    if ep.profile != 0x104 || !ep.servers.contains(&6) {
        return Physical::default();
    }
    let mut attributes = BTreeMap::new();
    let mut access = BTreeSet::new();
    let mut commands: BTreeMap<u16, BTreeSet<u8>> = BTreeMap::new();
    for entry in &report.entries {
        match &entry.observation {
            Evidence::Attribute {
                endpoint,
                cluster,
                attribute,
                result: AttributeResult::Value { data_type, bytes },
                ..
            } if *endpoint == ep.id => {
                attributes.insert((*cluster, *attribute), (*data_type, bytes.as_slice()));
            }
            Evidence::AttributeAccess {
                endpoint,
                cluster,
                attribute,
                data_type,
                access: bits,
            } if *endpoint == ep.id && bits & 3 == 3 => {
                access.insert((*cluster, *attribute, *data_type));
            }
            Evidence::CommandsReceived {
                endpoint,
                cluster,
                commands: ids,
            } if *endpoint == ep.id => {
                commands.entry(*cluster).or_default().extend(ids);
            }
            _ => (),
        }
    }
    // A lamp that ignored both discovery requests (older ZLL firmware such as
    // Hue) can only show its Lighting services through typed samples.
    let silent = silent_discovery(report, ep.id);
    let typed = |attrs: &[u16]| {
        attrs.iter().all(|&attr| {
            ATTRIBUTES
                .iter()
                .find(|(a, _)| *a == attr)
                .is_some_and(|&(_, ty)| {
                    attributes
                        .get(&(6, attr))
                        .is_some_and(|&(got, bytes)| got == ty && decode(attr, ty, bytes).is_some())
                })
        })
    };
    let writable = |attrs: &[(u16, u8)]| {
        attrs
            .iter()
            .all(|&(attr, ty)| access.contains(&(6, attr, ty)))
    };
    let timers = typed(&[0x4000, 0x4001, 0x4002])
        && (silent
            || writable(&[(0x4001, 0x21), (0x4002, 0x21)])
                && commands.get(&6).is_some_and(|set| {
                    [0, 1, 2, 0x40, 0x41, 0x42]
                        .iter()
                        .all(|id| set.contains(id))
                }));
    let startup = typed(&[0x4003]) && (silent || writable(&[(0x4003, 0x30)]));
    let startup_level = !ep.servers.contains(&8)
        || (matches!(attributes.get(&(8, 0x4000)), Some((0x20, [_])))
            && (silent
                || access.contains(&(8, 0x4000, 0x20))
                    && commands
                        .get(&8)
                        .is_some_and(|set| (0..=7).all(|id| set.contains(&id)))));
    Physical {
        base: typed(&[0]),
        timers,
        startup,
        startup_level,
    }
}
/// The lamp's own OnOff attributes for a refresh, leaving out emulated ones.
pub fn physical_attributes(parts: crate::emulation::Parts) -> Vec<(u16, u8)> {
    ATTRIBUTES
        .iter()
        .copied()
        .filter(|&(attr, _)| match attr {
            0x4000..=0x4002 => !parts.timers,
            0x4003 => !parts.startup,
            _ => true,
        })
        .collect()
}
/// The interview asked this endpoint to discover both received commands and
/// attribute access, and it answered neither for any cluster: the device does
/// not implement discovery, which is different from denying a service.
pub fn silent_discovery(
    report: &ember_coordinator::interview_log::InterviewReport,
    endpoint: u8,
) -> bool {
    use ember_coordinator::interview_log::Observation as Evidence;
    let asked = |command: u8| {
        report.entries.iter().any(|entry| {
            matches!(&entry.observation,
                Evidence::Request { endpoint: e, profile: 0x104, payload, .. }
                if *e == endpoint
                    && payload.len() >= 3
                    && payload[0] & 0x07 == 0
                    && payload[2] == command)
        })
    };
    asked(0x11)
        && asked(0x15)
        && !report.entries.iter().any(|entry| {
            matches!(&entry.observation,
                Evidence::CommandsReceived { endpoint: e, .. }
                | Evidence::AttributeAccess { endpoint: e, .. } if *e == endpoint)
        })
}
fn decode(attr: u16, ty: u8, data: &[u8]) -> Option<i32> {
    match (attr, ty, data) {
        (0 | 0x4000, 0x10, [value @ 0..=1]) => Some(i32::from(*value)),
        (0x4001 | 0x4002, 0x21, [lo, hi]) => Some(i32::from(u16::from_le_bytes([*lo, *hi]))),
        (0x4003, 0x30, [value @ (0..=2 | 255)]) => Some(i32::from(*value)),
        _ => None,
    }
}
pub fn reports(
    ep: u16,
    emulated: crate::emulation::Parts,
    body: &[u8],
) -> Vec<(AttributePath, Option<i32>)> {
    let own = physical_attributes(emulated);
    let Ok(frame) = Frame::decode(body) else {
        return vec![];
    };
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return vec![];
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return vec![];
    };
    attrs
        .iter()
        .filter(|attr| own.iter().any(|(a, _)| *a == attr.id))
        .filter_map(|attr| {
            decode(attr.id, attr.value.data_type().id(), attr.value.as_bytes())
                .map(|value| ((ep, 6, u32::from(attr.id)), Some(value)))
        })
        .collect()
}
fn wire(command: LightingCommand) -> Result<Vec<u8>> {
    let mut frame = vec![1, 0];
    match command {
        LightingCommand::OffWithEffect { effect, variant } => {
            ensure!(
                matches!((effect, variant), (0, 0..=2) | (1, 0)),
                "unsupported lighting effect"
            );
            frame.extend([0x40, effect, variant]);
        }
        LightingCommand::RecallGlobalScene => frame.push(0x41),
        LightingCommand::TimedOff {
            control,
            on_time,
            off_wait_time,
        } => {
            ensure!(
                control <= 1 && on_time < u16::MAX && off_wait_time < u16::MAX,
                "invalid timed-off request"
            );
            frame.extend([0x42, control]);
            frame.extend(on_time.to_le_bytes());
            frame.extend(off_wait_time.to_le_bytes());
        }
        _ => anyhow::bail!("attribute setting has no cluster command"),
    }
    Ok(frame)
}
async fn collect(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    attributes: &[(u16, u8)],
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let mut link = crate::controls::Inline {
        radio,
        directory,
        seq,
        other,
    };
    collect_via(&mut link, member, peer, attributes, until).await
}
async fn collect_via(
    link: &mut impl crate::controls::Link,
    member: &Member,
    peer: (u64, u8),
    attributes: &[(u16, u8)],
    until: Instant,
) -> Result<Vec<Observation>> {
    let mut observations = Vec::new();
    for &(attr, ty) in attributes {
        let reply = read_attr_via(link, member, peer, (6, attr, ty), until).await?;
        let value = decode(attr, ty, &reply.value)
            .ok_or_else(|| anyhow::anyhow!("invalid physical lighting attribute {attr:#x}"))?;
        observations.push(Observation::known(
            6,
            u32::from(attr),
            value,
            reply.received,
        ));
    }
    Ok(observations)
}
/// [`refresh`] over any [`crate::controls::Link`], such as the pipeline.
pub(crate) async fn refresh_via(
    link: &mut impl crate::controls::Link,
    peer: (u64, u8),
    emulated: crate::emulation::Parts,
    until: Instant,
) -> Result<Vec<Observation>> {
    let member = link.resolve(peer.0, Some(until)).await?;
    collect_via(link, &member, peer, &physical_attributes(emulated), until).await
}
pub async fn refresh(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    emulated: crate::emulation::Parts,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    collect(
        radio,
        directory,
        &member,
        peer,
        &physical_attributes(emulated),
        seq,
        until,
        other,
    )
    .await
}
pub async fn read_startup(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    collect(
        radio,
        directory,
        &member,
        peer,
        &[(0x4003, 0x30)],
        seq,
        until,
        other,
    )
    .await
}
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    command: LightingCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let setting = match command {
        LightingCommand::OnTime(value) => Some((0x4001, 0x21, value.to_le_bytes().to_vec())),
        LightingCommand::OffWaitTime(value) => Some((0x4002, 0x21, value.to_le_bytes().to_vec())),
        LightingCommand::Startup(value) => {
            ensure!(value.is_none_or(|v| v <= 2), "invalid startup OnOff");
            Some((0x4003, 0x30, vec![value.unwrap_or(255)]))
        }
        _ => None,
    };
    if let Some((attr, ty, value)) = setting {
        let began = Instant::now();
        write_attr(
            radio,
            directory,
            &member,
            peer,
            (6, attr, ty),
            &value,
            seq,
            until,
            other,
            mutation,
        )
        .await?;
        let reply = read_attr(
            radio,
            directory,
            &member,
            peer,
            (6, attr, ty),
            seq,
            until,
            other,
        )
        .await?;
        let actual = decode(attr, ty, &reply.value)
            .ok_or_else(|| anyhow::anyhow!("invalid lighting setting readback"))?;
        if attr == 0x4003 {
            ensure!(reply.value == value, "startup setting was not confirmed");
        } else {
            let expected = u16::from_le_bytes(value.as_slice().try_into()?);
            let elapsed = u16::try_from(
                reply
                    .received
                    .saturating_duration_since(began)
                    .as_millis()
                    .div_ceil(100),
            )
            .unwrap_or(u16::MAX);
            ensure!(
                (expected.saturating_sub(elapsed)..=expected).contains(&(actual as u16)),
                "timer write was not confirmed"
            );
        }
        // The returned value is the readback, never the requested value.
        return Ok(vec![Observation::known(
            6,
            u32::from(attr),
            actual,
            reply.received,
        )]);
    }
    command_ack(
        radio,
        directory,
        &member,
        peer,
        6,
        &mut wire(command)?,
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    // An effect may still be running. Publish only physical observations;
    // the read scheduler uses these timers without issuing another mutation.
    collect(
        radio,
        directory,
        &member,
        peer,
        &ATTRIBUTES[..4],
        seq,
        until,
        other,
    )
    .await
}

/// Observation-derived deadline, for a read only. The device owns the action.
pub fn remaining(updates: &[Observation]) -> Option<Duration> {
    let on = updates
        .iter()
        .find(|value| value.cluster == 6 && value.attr == 0)?
        .value?;
    let attr = if on == 1 {
        0x4001
    } else if on == 0 {
        0x4002
    } else {
        return None;
    };
    let sample = updates
        .iter()
        .find(|value| value.cluster == 6 && value.attr == attr)?;
    let ticks = u16::try_from(sample.value?)
        .ok()
        .filter(|value| *value > 0 && *value < u16::MAX)?;
    Some(Duration::from_millis(u64::from(ticks) * 100).saturating_sub(sample.received.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_off_preserves_both_timers_and_rejects_reserved_values() {
        assert_eq!(
            wire(LightingCommand::TimedOff {
                control: 1,
                on_time: 0x1234,
                off_wait_time: 0x5678
            })
            .unwrap(),
            [1, 0, 0x42, 1, 0x34, 0x12, 0x78, 0x56]
        );
        for command in [
            LightingCommand::TimedOff {
                control: 2,
                on_time: 1,
                off_wait_time: 1,
            },
            LightingCommand::TimedOff {
                control: 0,
                on_time: 65535,
                off_wait_time: 1,
            },
            LightingCommand::OffWithEffect {
                effect: 1,
                variant: 1,
            },
        ] {
            assert!(wire(command).is_err());
        }
    }
    #[test]
    fn physical_countdown_never_becomes_a_mutation_or_guessed_state() {
        let now = Instant::now();
        let samples = [
            Observation::known(6, 0, 1, now),
            Observation::known(6, 0x4001, 20, now),
            Observation::known(6, 0x4002, 30, now),
        ];
        let next = remaining(&samples).unwrap();
        assert!(next <= Duration::from_secs(2) && next > Duration::from_secs(1));
        assert!(remaining(&samples[1..]).is_none());
        assert_eq!(decode(0x4003, 0x30, &[255]), Some(255));
        assert_eq!(decode(0x4003, 0x30, &[3]), None);
    }
    #[test]
    fn lighting_requires_received_commands_and_write_access_not_just_readable_attributes() {
        use ember_coordinator::interview_log::{
            AttributeResult, Entry, InterviewReport, Observation as Evidence,
        };
        let ep = zigbee_devices::Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[6, 8],
            clients: &[],
        };
        let mut report = InterviewReport {
            finished: true,
            entries: vec![],
        };
        for &(attr, ty) in &ATTRIBUTES {
            let bytes = match attr {
                0 | 0x4000 => vec![1],
                0x4003 => vec![255],
                _ => vec![0, 0],
            };
            report.entries.push(Entry {
                unix_ms: 0,
                observation: Evidence::Attribute {
                    sequence: 0,
                    endpoint: 1,
                    cluster: 6,
                    attribute: attr,
                    result: AttributeResult::Value {
                        data_type: ty,
                        bytes,
                    },
                },
            });
        }
        report.entries.push(Entry {
            unix_ms: 0,
            observation: Evidence::Attribute {
                sequence: 0,
                endpoint: 1,
                cluster: 8,
                attribute: 0x4000,
                result: AttributeResult::Value {
                    data_type: 0x20,
                    bytes: vec![255],
                },
            },
        });
        assert!(!classify(&report, &ep));
        for (cluster, commands) in [(6, vec![0, 1, 2, 64, 65, 66]), (8, (0..=7).collect())] {
            report.entries.push(Entry {
                unix_ms: 0,
                observation: Evidence::CommandsReceived {
                    endpoint: 1,
                    cluster,
                    commands,
                },
            });
        }
        assert!(!classify(&report, &ep));
        for (cluster, attribute, data_type) in [
            (6, 0x4001, 0x21),
            (6, 0x4002, 0x21),
            (6, 0x4003, 0x30),
            (8, 0x4000, 0x20),
        ] {
            report.entries.push(Entry {
                unix_ms: 0,
                observation: Evidence::AttributeAccess {
                    endpoint: 1,
                    cluster,
                    attribute,
                    data_type,
                    access: 3,
                },
            });
        }
        assert!(classify(&report, &ep));
        report.entries.retain(|entry| {
            !matches!(
                entry.observation,
                Evidence::CommandsReceived { cluster: 6, .. }
            )
        });
        assert!(!classify(&report, &ep));
    }
    #[test]
    fn a_lamp_that_ignores_discovery_is_judged_by_its_typed_samples() {
        use ember_coordinator::interview_log::{
            AttributeResult, Entry, InterviewReport, Observation as Evidence,
        };
        let ep = zigbee_devices::Endpoint {
            id: 11,
            profile: 0x104,
            servers: &[6, 8],
            clients: &[],
        };
        let entry = |observation| Entry {
            unix_ms: 0,
            observation,
        };
        let request = |cluster, command| {
            entry(Evidence::Request {
                sequence: 0,
                profile: 0x104,
                endpoint: 11,
                cluster,
                payload: vec![0x10, 0, command, 0, 64, 1],
            })
        };
        let mut report = InterviewReport {
            finished: true,
            entries: vec![],
        };
        for &(attr, ty) in &ATTRIBUTES {
            let bytes = match attr {
                0 | 0x4000 => vec![1],
                0x4003 => vec![255],
                _ => vec![0, 0],
            };
            report.entries.push(entry(Evidence::Attribute {
                sequence: 0,
                endpoint: 11,
                cluster: 6,
                attribute: attr,
                result: AttributeResult::Value {
                    data_type: ty,
                    bytes,
                },
            }));
        }
        report.entries.push(entry(Evidence::Attribute {
            sequence: 0,
            endpoint: 11,
            cluster: 8,
            attribute: 0x4000,
            result: AttributeResult::Value {
                data_type: 0x20,
                bytes: vec![254],
            },
        }));
        // Never asked: no evidence either way.
        assert!(!classify(&report, &ep));
        report.entries.push(request(6, 0x11));
        assert!(!classify(&report, &ep));
        report.entries.push(request(6, 0x15));
        assert!(classify(&report, &ep));
        // A partial answer is a real answer: missing Lighting commands now count.
        report.entries.push(entry(Evidence::CommandsReceived {
            endpoint: 11,
            cluster: 6,
            commands: vec![0, 1, 2],
        }));
        assert!(!classify(&report, &ep));
    }

    #[test]
    fn each_lighting_service_is_judged_separately_for_emulation() {
        use ember_coordinator::interview_log::{
            AttributeResult, Entry, InterviewReport, Observation as Evidence,
        };
        let ep = zigbee_devices::Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[6, 8],
            clients: &[],
        };
        let entry = |observation| Entry {
            unix_ms: 0,
            observation,
        };
        let value = |cluster, attribute, data_type, bytes: Vec<u8>| {
            entry(Evidence::Attribute {
                sequence: 0,
                endpoint: 1,
                cluster,
                attribute,
                result: AttributeResult::Value { data_type, bytes },
            })
        };
        // A Tuya lamp: OnOff only, every Lighting attribute unsupported.
        let tuya = InterviewReport {
            finished: true,
            entries: vec![value(6, 0, 0x10, vec![1])],
        };
        let p = physical(&tuya, &ep);
        assert_eq!(
            p,
            Physical {
                base: true,
                timers: false,
                startup: false,
                startup_level: false
            }
        );
        assert_eq!(
            p.missing(true),
            crate::emulation::Parts {
                timers: true,
                startup: true,
                startup_level: true,
                startup_temperature: false
            }
        );
        assert_eq!(physical_attributes(p.missing(true)), [(0, 0x10)]);
        // An IKEA lamp: writable timers and startup settings, but it does not
        // list the Lighting commands.
        let mut ikea = InterviewReport {
            finished: true,
            entries: vec![],
        };
        for &(attr, ty) in &ATTRIBUTES {
            ikea.entries.push(value(
                6,
                attr,
                ty,
                if ty == 0x21 { vec![0, 0] } else { vec![1] },
            ));
        }
        ikea.entries.push(value(8, 0x4000, 0x20, vec![255]));
        for (cluster, attribute, data_type) in [
            (6, 0x4001, 0x21),
            (6, 0x4002, 0x21),
            (6, 0x4003, 0x30),
            (8, 0x4000, 0x20),
        ] {
            ikea.entries.push(entry(Evidence::AttributeAccess {
                endpoint: 1,
                cluster,
                attribute,
                data_type,
                access: 7,
            }));
        }
        for (cluster, commands) in [(6, vec![0, 1, 2]), (8, (0..=7).collect())] {
            ikea.entries.push(entry(Evidence::CommandsReceived {
                endpoint: 1,
                cluster,
                commands,
            }));
        }
        let p = physical(&ikea, &ep);
        assert!(p.base && !p.timers && p.startup && p.startup_level);
        assert!(!classify(&ikea, &ep));
        let parts = p.missing(true);
        assert_eq!(physical_attributes(parts), [(0, 0x10), (0x4003, 0x30)]);
        // The lamp's own timer reports never replace the bridge's.
        let report = [
            0x18, 1, 0x0a, 0x01, 0x40, 0x21, 0x10, 0x00, 0x03, 0x40, 0x30, 0x01,
        ];
        assert_eq!(reports(2, parts, &report), [((2, 6, 0x4003), Some(1))]);
        assert_eq!(
            reports(2, Default::default(), &report),
            [((2, 6, 0x4001), Some(16)), ((2, 6, 0x4003), Some(1))]
        );
    }
}
