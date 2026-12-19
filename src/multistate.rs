//! A Multistate Output or Value (ZCL 3.14.8, 3.14.9) as a Mode Select: its
//! PresentValue, 1 to NumberOfStates, is the mode, numbered from 0 on the
//! Matter side. The labels are the states its ApplicationType defines
//! (ZCL 3.14.11.19.8, .9: Tables 3-127 and 3-128), else its StateText, else
//! the state numbers. Only a PresentValue the interview found writable and
//! in service is served, because Mode Select always accepts ChangeToMode.
//! A Multistate Input cannot be set, so it has no Matter counterpart.
use crate::{
    controls::{Mutation, read_attr, write_attr},
    observed::Observation,
};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
    interview_log::{AttributeResult, InterviewReport, Observation as Interviewed},
};
use matter_frontend::modes::Definition;
use std::time::Instant;
use zigbee_devices::{Endpoint, basic_io::Channel};
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const OUTPUT: u16 = 0x0013;
pub const VALUE: u16 = 0x0014;
const PRESENT: u16 = zigbee_devices::basic_io::PRESENT;
const UINT16: u8 = 0x21;

/// The HVAC usages, by Index (Tables 3-127 and 3-128 are the same).
const HVAC: [&[&str]; 12] = [
    &["Off", "On", "Auto"],
    &["Off", "Low", "Medium", "High"],
    &["Auto", "Heat", "Cool", "Off", "Emergency Heat", "Fan Only", "Max Heat"],
    &["Occupied", "Unoccupied", "Standby", "Bypass"],
    &["Inactive", "Active", "Hold"],
    &[
        "Auto",
        "Warm-up",
        "Water Flush",
        "Autocalibration",
        "Shutdown Open",
        "Shutdown Closed",
        "Low Limit",
        "Test and Balance",
    ],
    &["Off", "Auto", "Heat Cool", "Heat Only", "Cool Only", "Fan Only"],
    &["High", "Normal", "Low"],
    &["Occupied", "Unoccupied", "Startup", "Shutdown"],
    &["Night", "Day", "Hold"],
    &["Off", "Cool", "Heat", "Auto", "Emergency Heat"],
    &[
        "Shutdown Closed",
        "Shutdown Open",
        "Satisfied",
        "Mixing",
        "Cooling",
        "Heating",
        "Supplemental Heat",
    ],
];

/// A settable multistate server: its cluster, number of states and modes.
#[derive(Clone, Debug, PartialEq)]
pub struct Multistate {
    pub cluster: u16,
    pub states: u16,
    pub definition: Definition,
}

pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<Multistate> {
    if ep.profile != 0x0104 {
        return None;
    }
    [OUTPUT, VALUE].into_iter().find_map(|cluster| {
        if !ep.servers.contains(&cluster) {
            return None;
        }
        let attribute = |id: u16| {
            report.entries.iter().rev().find_map(|e| match &e.observation {
                Interviewed::Attribute {
                    endpoint,
                    cluster: c,
                    attribute,
                    result: AttributeResult::Value { data_type, bytes },
                    ..
                } if *endpoint == ep.id && *c == cluster && *attribute == id => {
                    Some((*data_type, bytes.as_slice()))
                }
                _ => None,
            })
        };
        let access = report.entries.iter().rev().find_map(|e| match &e.observation {
            Interviewed::AttributeAccess {
                endpoint,
                cluster: c,
                attribute: PRESENT,
                data_type,
                access,
            } if *endpoint == ep.id && *c == cluster => Some((*data_type, *access)),
            _ => None,
        });
        let channel = Channel::resolve(cluster, access, attribute)?;
        let states = channel.layout.count?;
        if !channel.layout.writable || !(2..=255).contains(&states) {
            return None;
        }
        let group = if cluster == OUTPUT { 0x0E } else { 0x13 };
        let defined = match attribute(0x0100) {
            Some((0x23, [lo, hi, 0, g])) if *g == group => {
                HVAC.get(usize::from(u16::from_le_bytes([*lo, *hi]))).copied()
            }
            _ => None,
        }
        .filter(|l| l.len() == usize::from(states));
        let labels: Vec<String> = match defined {
            Some(l) => l.iter().map(|s| s.to_string()).collect(),
            None => (1..=states)
                .map(|n| {
                    channel
                        .label(&serde_json::json!(n))
                        .map_or_else(|| format!("State {n}"), str::to_owned)
                })
                .collect(),
        };
        let definition = Definition {
            description: if cluster == OUTPUT { "Multistate output" } else { "Multistate value" }
                .into(),
            labels,
        };
        definition.valid().then_some(Multistate { cluster, states, definition })
    })
}

/// The Matter mode for a PresentValue: one less, within the states.
fn mode(states: u16, bytes: &[u8]) -> Option<i32> {
    let n = u16::from_le_bytes(bytes.try_into().ok()?);
    (1..=states).contains(&n).then(|| i32::from(n) - 1)
}

pub fn reports(
    endpoint: u16,
    m: &Multistate,
    body: &[u8],
) -> Vec<(matter_frontend::AttributePath, Option<i32>)> {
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
        .filter(|a| a.id == PRESENT && a.value.data_type().id() == UINT16)
        .map(|a| ((endpoint, 0x0050, 3), mode(m.states, a.value.as_bytes())))
        .collect()
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    m: &Multistate,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let raw = read_attr(
        radio,
        directory,
        &member,
        peer,
        (m.cluster, PRESENT, UINT16),
        seq,
        until,
        other,
    )
    .await?;
    Ok(vec![Observation {
        cluster: 0x0050,
        attr: 3,
        value: mode(m.states, &raw.value).map(i64::from),
        received: raw.received,
    }])
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    m: &Multistate,
    wanted: u8,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    let n = u16::from(wanted) + 1;
    ensure!(n <= m.states, "unsupported mode");
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    write_attr(
        radio,
        directory,
        &member,
        peer,
        (m.cluster, PRESENT, UINT16),
        &n.to_le_bytes(),
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let observed = read(radio, directory, peer, m, seq, until, other).await?;
    ensure!(
        observed[0].value == Some(i64::from(wanted)),
        "device did not confirm the mode"
    );
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn entry(observation: Interviewed) -> Entry {
        Entry { unix_ms: 0, observation }
    }
    fn value(cluster: u16, attribute: u16, data_type: u8, bytes: &[u8]) -> Entry {
        entry(Interviewed::Attribute {
            sequence: 1,
            endpoint: 1,
            cluster,
            attribute,
            result: AttributeResult::Value { data_type, bytes: bytes.to_vec() },
        })
    }

    fn report(application: Option<[u8; 4]>, states: u16, writable: bool) -> InterviewReport {
        let mut entries = vec![
            value(OUTPUT, PRESENT, UINT16, &[2, 0]),
            value(OUTPUT, 0x51, 0x10, &[0]),
            value(OUTPUT, 0x4a, 0x21, &states.to_le_bytes()),
            entry(Interviewed::AttributeAccess {
                endpoint: 1,
                cluster: OUTPUT,
                attribute: PRESENT,
                data_type: UINT16,
                access: if writable { 7 } else { 5 },
            }),
        ];
        if let Some(a) = application {
            entries.push(value(OUTPUT, 0x0100, 0x23, &a));
        }
        InterviewReport { finished: true, entries }
    }

    #[test]
    fn settable_outputs_become_modes() {
        let ep = Endpoint { id: 1, profile: 0x0104, servers: &[OUTPUT], clients: &[] };
        let fan = classify(&report(Some([1, 0, 0, 0x0E]), 4, true), &ep).unwrap();
        assert_eq!(fan.definition.labels, ["Off", "Low", "Medium", "High"]);
        assert_eq!(fan.states, 4);
        // A count the table does not match, or no type: numbered states.
        let plain = classify(&report(Some([1, 0, 0, 0x0E]), 5, true), &ep).unwrap();
        assert_eq!(plain.definition.labels[4], "State 5");
        assert!(classify(&report(None, 3, true), &ep).is_some());
        // Not settable: no Mode Select.
        assert!(classify(&report(None, 3, false), &ep).is_none());
        assert_eq!(mode(4, &[1, 0]), Some(0));
        assert_eq!(mode(4, &[5, 0]), None);
        assert_eq!(mode(4, &[0, 0]), None);
    }
}
