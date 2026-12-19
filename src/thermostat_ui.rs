//! Thermostat User Interface Configuration (ZCL 6.5, Matter App 4.5): how
//! a thermostat with a screen and keypad shows itself. The three settings
//! are enum8 on both sides, with the same values.
use crate::{
    controls::{Mutation, read_attr, write_attr},
    observed::Observation,
};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Member, Report},
    interview_log::{AttributeResult, InterviewReport, Observation as InterviewObservation},
};
use std::time::Instant;
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const CLUSTER: u16 = 0x0204;
const ENUM8: u8 = 0x30;
/// The highest value of TemperatureDisplayMode, KeypadLockout and
/// ScheduleProgrammingVisibility.
const MAX: [u8; 3] = [1, 5, 1];

fn valid(attribute: u16, value: u8) -> bool {
    MAX.get(usize::from(attribute)).is_some_and(|m| value <= *m)
}

/// The settings a thermostat endpoint has: `Some(true)` when it also has
/// the optional ScheduleProgrammingVisibility, as its interview showed.
pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<bool> {
    if ep.profile != 0x104 || !ep.servers.contains(&CLUSTER) {
        return None;
    }
    let visibility = report.entries.iter().any(|e| {
        matches!(
            &e.observation,
            InterviewObservation::Attribute {
                endpoint,
                cluster: CLUSTER,
                attribute: 2,
                result: AttributeResult::Value { data_type: ENUM8, bytes },
                ..
            } if *endpoint == ep.id && matches!(bytes.as_slice(), [v] if valid(2, *v))
        )
    });
    Some(visibility)
}

fn attributes(visibility: bool) -> &'static [u16] {
    if visibility { &[0, 1, 2] } else { &[0, 1] }
}

pub fn reports(
    endpoint: u16,
    visibility: bool,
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
        .filter_map(|a| {
            if !attributes(visibility).contains(&a.id) || a.value.data_type().id() != ENUM8 {
                return None;
            }
            let [v] = a.value.as_bytes() else {
                return None;
            };
            Some((
                (endpoint, u32::from(CLUSTER), u32::from(a.id)),
                valid(a.id, *v).then_some(i32::from(*v)),
            ))
        })
        .collect()
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    visibility: bool,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    read_member(radio, directory, &member, peer, visibility, seq, until, other).await
}

async fn read_member(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    visibility: bool,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let mut out = Vec::new();
    for &attr in attributes(visibility) {
        let raw = read_attr(
            radio,
            directory,
            member,
            peer,
            (CLUSTER, attr, ENUM8),
            seq,
            until,
            other,
        )
        .await?;
        let [v] = raw.value.as_slice() else {
            anyhow::bail!("invalid thermostat display setting");
        };
        out.push(Observation {
            cluster: u32::from(CLUSTER),
            attr: u32::from(attr),
            value: valid(attr, *v).then_some(i64::from(*v)),
            received: raw.received,
        });
    }
    Ok(out)
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    visibility: bool,
    (attribute, value): (u16, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    ensure!(
        attributes(visibility).contains(&attribute) && valid(attribute, value),
        "unsupported thermostat display setting"
    );
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    write_attr(
        radio,
        directory,
        &member,
        peer,
        (CLUSTER, attribute, ENUM8),
        &[value],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let observed = read_member(radio, directory, &member, peer, visibility, seq, until, other).await?;
    ensure!(
        observed
            .iter()
            .any(|o| o.attr == u32::from(attribute) && o.value == Some(i64::from(value))),
        "thermostat did not confirm the display setting"
    );
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn ep() -> Endpoint<'static> {
        Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0x201, CLUSTER],
            clients: &[],
        }
    }

    fn report(visibility: Option<u8>) -> InterviewReport {
        InterviewReport {
            finished: true,
            entries: visibility
                .into_iter()
                .map(|v| Entry {
                    unix_ms: 0,
                    observation: InterviewObservation::Attribute {
                        sequence: 1,
                        endpoint: 1,
                        cluster: CLUSTER,
                        attribute: 2,
                        result: AttributeResult::Value {
                            data_type: ENUM8,
                            bytes: vec![v],
                        },
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn the_server_and_its_optional_setting_are_evidenced() {
        assert_eq!(classify(&report(None), &ep()), Some(false));
        assert_eq!(classify(&report(Some(1)), &ep()), Some(true));
        assert_eq!(classify(&report(Some(7)), &ep()), Some(false));
        let none = Endpoint {
            servers: &[0x201],
            ..ep()
        };
        assert_eq!(classify(&report(Some(0)), &none), None);
    }

    #[test]
    fn reports_carry_valid_settings_only() {
        // Report Attributes: lockout 3, display 9 (invalid), visibility 1.
        let body = [0x18, 1, 0x0a, 1, 0, ENUM8, 3, 0, 0, ENUM8, 9, 2, 0, ENUM8, 1];
        assert_eq!(
            reports(5, false, &body),
            vec![((5, 0x204, 1), Some(3)), ((5, 0x204, 0), None)]
        );
        assert_eq!(reports(5, true, &body).len(), 3);
    }
}
