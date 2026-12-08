//! Standard Fan Control requires a consistent mode sequence and a confirmed mode.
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
use matter_frontend::FanSequence;
use std::time::Instant;
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<FanSequence> {
    if ep.profile != 0x104 || !ep.servers.contains(&0x202) {
        return None;
    }
    let mut values = std::collections::BTreeMap::new();
    for entry in &report.entries {
        let InterviewObservation::Attribute {
            endpoint,
            cluster: 0x202,
            attribute,
            result:
                AttributeResult::Value {
                    data_type: 0x30,
                    bytes,
                },
            ..
        } = &entry.observation
        else {
            continue;
        };
        if *endpoint != ep.id || !matches!(attribute, 0 | 1) {
            continue;
        }
        let [value] = bytes.as_slice() else {
            return None;
        };
        if values
            .insert(*attribute, *value)
            .is_some_and(|old| old != *value)
        {
            return None;
        }
    }
    let sequence = match values.get(&1)? {
        0 => FanSequence::LowMediumHigh,
        1 => FanSequence::LowHigh,
        2 => FanSequence::LowMediumHighAuto,
        3 => FanSequence::LowHighAuto,
        4 => FanSequence::OnAuto,
        _ => return None,
    };
    sequence.from_wire(*values.get(&0)?).map(|_| sequence)
}

pub fn reports(
    endpoint: u16,
    sequence: FanSequence,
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
            if a.id != 0 || a.value.data_type().id() != 0x30 {
                return None;
            }
            let [mode] = a.value.as_bytes() else {
                return None;
            };
            Some((
                (endpoint, 0x202, 0),
                sequence.from_wire(*mode).map(i32::from),
            ))
        })
        .collect()
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    sequence: FanSequence,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    read_member(radio, directory, &member, peer, sequence, seq, until, other).await
}
async fn read_member(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    sequence: FanSequence,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let declared = read_attr(
        radio,
        directory,
        member,
        peer,
        (0x202, 1, 0x30),
        seq,
        until,
        other,
    )
    .await?;
    ensure!(
        declared.value == [sequence.wire()],
        "fan mode sequence changed"
    );
    let raw = read_attr(
        radio,
        directory,
        &member,
        peer,
        (0x202, 0, 0x30),
        seq,
        until,
        other,
    )
    .await?;
    let [mode] = raw.value.as_slice() else {
        anyhow::bail!("invalid fan mode readback");
    };
    Ok(vec![Observation {
        cluster: 0x202,
        attr: 0,
        value: sequence.from_wire(*mode).map(i64::from),
        received: raw.received,
    }])
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    sequence: FanSequence,
    mode: u8,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    ensure!(sequence.valid_mode(mode), "unsupported fan mode");
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    read_member(radio, directory, &member, peer, sequence, seq, until, other).await?;
    let wire_mode = sequence
        .to_wire(mode)
        .ok_or_else(|| anyhow::anyhow!("unsupported fan mode"))?;
    write_attr(
        radio,
        directory,
        &member,
        peer,
        (0x202, 0, 0x30),
        &[wire_mode],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let observed =
        read_member(radio, directory, &member, peer, sequence, seq, until, other).await?;
    ensure!(
        observed[0].value == Some(i64::from(mode)),
        "fan did not confirm requested mode"
    );
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;
    #[test]
    fn declared_sequences_gate_manual_and_auto_modes() {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0x202],
            clients: &[],
        };
        let report = |mode: u8, seq: u8| InterviewReport {
            finished: true,
            entries: [(0, mode), (1, seq)]
                .into_iter()
                .map(|(attr, value)| Entry {
                    unix_ms: 0,
                    observation: InterviewObservation::Attribute {
                        sequence: 1,
                        endpoint: 1,
                        cluster: 0x202,
                        attribute: attr,
                        result: AttributeResult::Value {
                            data_type: 0x30,
                            bytes: vec![value],
                        },
                    },
                })
                .collect(),
        };
        assert_eq!(
            classify(&report(2, 0), &ep),
            Some(FanSequence::LowMediumHigh)
        );
        assert_eq!(classify(&report(2, 1), &ep), None);
        assert_eq!(classify(&report(3, 1), &ep), Some(FanSequence::LowHigh));
        assert_eq!(
            classify(&report(5, 2), &ep),
            Some(FanSequence::LowMediumHighAuto)
        );
        assert_eq!(classify(&report(4, 4), &ep), Some(FanSequence::OnAuto));
        assert_eq!(classify(&report(1, 4), &ep), None);
        assert_eq!(classify(&report(5, 0), &ep), None);
        let mut conflicting = report(1, 0);
        conflicting.entries.extend(report(1, 1).entries);
        assert_eq!(classify(&conflicting, &ep), None);
    }
}
