//! Standard position-aware lift and tilt projection. Each axis keeps its own
//! position and target. Shade Configuration identifies motion on a single-axis
//! device, but cannot identify the active axis on a combined blind.
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
    interview_log::{AttributeResult, InterviewReport, Observation},
};
use matter_frontend::{AttributePath, CoverCommand, CoverType};
use std::time::Instant;
use zigbee_devices::{
    Endpoint,
    cover::{Axis, CLUSTER, Cover},
};
use zigbee_zcl::{Direction, Frame, foundation::Payload};

const SHADE: u16 = 0x0100;

#[derive(Clone, Copy)]
pub struct CoverPeer {
    pub device: (u64, u8),
    pub kind: CoverType,
}
struct AxisPaths {
    percent: u16,
    hundredths: u32,
    target: u32,
    motion_shift: u8,
}
fn paths(axis: Axis) -> AxisPaths {
    if axis == Axis::Tilt {
        AxisPaths {
            percent: 9,
            hundredths: 15,
            target: 12,
            motion_shift: 4,
        }
    } else {
        AxisPaths {
            percent: 8,
            hundredths: 14,
            target: 11,
            motion_shift: 2,
        }
    }
}
fn axes(kind: CoverType) -> &'static [Axis] {
    if kind.combined() {
        &[Axis::Lift, Axis::Tilt]
    } else if kind.tilt() {
        &[Axis::Tilt]
    } else {
        &[Axis::Lift]
    }
}

/// Old inferred targets/motion must not survive a possibly applied command.
/// The caller invalidates only observations older than command admission.
pub fn affected(kind: CoverType, command: CoverCommand) -> Vec<u32> {
    let mut result = vec![10];
    let selected: &[Axis] = match command {
        CoverCommand::Position(_) => &axes(kind)[..1],
        CoverCommand::TiltPosition(_) => &[Axis::Tilt],
        _ => axes(kind),
    };
    result.extend(selected.iter().map(|&axis| paths(axis).target));
    if matches!(command, CoverCommand::Mode(_)) {
        result.extend([7, 23]);
    }
    result
}

pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<CoverType> {
    if ep.profile != 0x0104 || !ep.servers.contains(&SHADE) || !ep.servers.contains(&CLUSTER) {
        return None;
    }
    let mut product = None;
    let mut config = None;
    let mut lift = false;
    let mut tilt = false;
    let mut mode = false;
    let mut motion = false;
    let mut commands = &[][..];
    for entry in &report.entries {
        match &entry.observation {
            Observation::Attribute {
                endpoint,
                cluster,
                attribute,
                result: AttributeResult::Value { data_type, bytes },
                ..
            } if *endpoint == ep.id => match (*cluster, *attribute, *data_type, bytes.as_slice()) {
                (CLUSTER, 0, 0x30, [code]) => {
                    let kind = CoverType::from_zigbee(*code)?;
                    if product.replace(kind).is_some_and(|old| old != kind) {
                        return None;
                    }
                }
                (CLUSTER, 0, _, _) => return None,
                (CLUSTER, 7, 0x18, [bits]) => config = Some(*bits),
                (CLUSTER, 8, 0x20, [0..=100]) => lift = true,
                (CLUSTER, 9, 0x20, [0..=100]) => tilt = true,
                (CLUSTER, 0x17, 0x18, [0..=15]) => mode = true,
                (SHADE, 2, 0x18, [_]) => motion = true,
                _ => (),
            },
            Observation::CoverCommandsReviewed {
                endpoint,
                commands: ids,
            } if *endpoint == ep.id => commands = ids,
            _ => (),
        }
    }
    let kind = product?;
    let cover = Cover::resolve(ep, Some(kind as u8), config, commands)?;
    (mode
        && motion
        && if kind.combined() {
            lift && tilt && cover.sets(Axis::Lift) && cover.sets(Axis::Tilt)
        } else if kind.tilt() {
            tilt && cover.sets(Axis::Tilt)
        } else {
            lift && cover.sets(Axis::Lift)
        })
    .then_some(kind)
}

pub fn observe(
    kind: CoverType,
    endpoint: u16,
    cluster: u16,
    frame: Frame<'_>,
) -> Vec<(AttributePath, Option<i32>)> {
    if frame.header.manufacturer.is_some() || frame.header.direction != Direction::ServerToClient {
        return Vec::new();
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for attr in attrs {
        project(
            kind,
            cluster,
            attr.id,
            attr.value.data_type().id(),
            attr.value.as_bytes(),
            |id, value| result.push(((endpoint, u32::from(CLUSTER), id), value)),
        );
    }
    result
}

fn project(
    kind: CoverType,
    cluster: u16,
    attr: u16,
    ty: u8,
    bytes: &[u8],
    mut add: impl FnMut(u32, Option<i32>),
) {
    match (cluster, attr, ty, bytes) {
        (CLUSTER, 7, 0x18, [bits]) => {
            let mask = if kind.combined() {
                0x7d
            } else if kind.tilt() {
                0x51
            } else {
                0x2d
            };
            add(7, Some(i32::from(*bits & mask)));
        }
        (CLUSTER, id @ (8 | 9), 0x20, [value]) => {
            let axis = if id == 8 { Axis::Lift } else { Axis::Tilt };
            if !axes(kind).contains(&axis) {
                return;
            }
            let axis = paths(axis);
            let position = match value {
                0..=100 => Some(i32::from(*value)),
                0xff => None,
                _ => return,
            };
            add(u32::from(axis.percent), position);
            add(axis.hundredths, position.map(|p| p * 100));
        }
        (CLUSTER, 0x17, 0x18, [bits @ 0..=15]) => add(23, Some(i32::from(*bits))),
        (SHADE, 2, 0x18, [bits]) => {
            let motion = if bits & 2 == 0 {
                0
            } else if bits & 4 != 0 {
                1
            } else {
                2
            };
            // One adjusting/direction pair cannot distinguish lift, tilt or
            // simultaneous movement. Matter reserves rather than defines an
            // unknown per-axis status. Never turn missing evidence into zero.
            let status = if kind.combined() && motion != 0 {
                None
            } else {
                Some(motion | (motion << paths(axes(kind)[0]).motion_shift))
            };
            add(10, status);
        }
        _ => (),
    }
}

pub async fn refresh(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    bound: CoverPeer,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mut record: impl FnMut(crate::observed::Observation),
) -> Result<()> {
    let peer = bound.device;
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let reads = axes(bound.kind)
        .iter()
        .map(|&axis| (CLUSTER, paths(axis).percent, 0x20))
        .chain([(CLUSTER, 7, 0x18), (CLUSTER, 0x17, 0x18), (SHADE, 2, 0x18)]);
    for (cl, id, ty) in reads {
        if Instant::now() >= until {
            break;
        }
        let Ok(value) = crate::controls::read_attr(
            radio,
            directory,
            &member,
            peer,
            (cl, id, ty),
            seq,
            until,
            other,
        )
        .await
        else {
            continue;
        };
        project(bound.kind, cl, id, ty, &value.value, |attr, v| {
            record(crate::observed::Observation {
                cluster: u32::from(CLUSTER),
                attr,
                value: v.map(i64::from),
                received: value.received,
            })
        });
    }
    Ok(())
}

fn request(
    kind: CoverType,
    endpoint: u8,
    command: CoverCommand,
) -> Result<(Vec<u8>, Vec<(u32, u16)>)> {
    // Use the shared, generated Zigbee command codecs. The interview already
    // established these axes/percentage commands; neither protocol reverses a
    // coordinate again when the installed motor direction is reversed.
    let ep = Endpoint {
        id: endpoint,
        profile: 0x104,
        servers: &[CLUSTER],
        clients: &[],
    };
    let cover = Cover::resolve(&ep, Some(kind as u8), Some(0x18), &[5, 8])
        .ok_or_else(|| anyhow::anyhow!("unsupported cover endpoint"))?;
    let (key, value, targets) = match command {
        CoverCommand::Open | CoverCommand::Close => {
            let closed = if matches!(command, CoverCommand::Open) {
                0
            } else {
                10000
            };
            (
                "state",
                serde_json::json!(if closed == 0 { "OPEN" } else { "CLOSE" }),
                axes(kind)
                    .iter()
                    .map(|&axis| (paths(axis).target, closed))
                    .collect(),
            )
        }
        CoverCommand::Stop => ("state", serde_json::json!("STOP"), vec![]),
        CoverCommand::Position(value) | CoverCommand::TiltPosition(value) => {
            ensure!(value <= 10000, "invalid cover percentage");
            let axis = if matches!(command, CoverCommand::TiltPosition(_)) {
                Axis::Tilt
            } else {
                axes(kind)[0]
            };
            ensure!(axes(kind).contains(&axis), "unsupported cover axis");
            let closed = (value + 50) / 100;
            (
                axis.property(),
                serde_json::json!(100 - closed),
                vec![(paths(axis).target, closed * 100)],
            )
        }
        CoverCommand::Mode(_) => anyhow::bail!("Mode uses the attribute write path"),
    };
    let mut frame = cover.set(endpoint, 0, key, &value)?.frame;
    frame[0] &= !0x10;
    Ok((frame, targets))
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    bound: CoverPeer,
    op: CoverCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Vec<crate::observed::Observation>> {
    use crate::controls::{command_ack, read_attr, write_attr};
    let peer = bound.device;
    // Reject invalid percentages and unsupported axes before any radio request.
    let prepared = if matches!(op, CoverCommand::Mode(_)) {
        None
    } else {
        Some(request(bound.kind, peer.1, op)?)
    };
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    if let CoverCommand::Mode(bits) = op {
        ensure!(bits <= 15, "reserved cover mode bits");
        let attr = (CLUSTER, 0x17, 0x18);
        let old = read_attr(radio, directory, &member, peer, attr, seq, until, other).await?;
        let [previous @ 0..=15] = old.value.as_slice() else {
            anyhow::bail!("unusable cover mode")
        };
        ensure!(
            previous & 2 == 0 || bits & 2 != 0,
            "calibration must finish at the device"
        );
        write_attr(
            radio,
            directory,
            &member,
            peer,
            attr,
            &[bits],
            seq,
            until,
            other,
            mutation,
        )
        .await?;
        let value = read_attr(radio, directory, &member, peer, attr, seq, until, other).await?;
        ensure!(value.value == [bits], "mode write not confirmed");
        let mut updates = vec![crate::observed::Observation::known(
            u32::from(CLUSTER),
            23,
            i32::from(bits),
            value.received,
        )];
        let admitted = mutation.admitted_at().unwrap_or(value.received);
        updates.extend(
            affected(bound.kind, op)
                .into_iter()
                .filter(|&attr| attr != 23)
                .map(|attr| crate::observed::Observation {
                    cluster: u32::from(CLUSTER),
                    attr,
                    value: None,
                    received: admitted,
                }),
        );
        return Ok(updates);
    }
    if !matches!(op, CoverCommand::Stop) {
        let value = read_attr(
            radio,
            directory,
            &member,
            peer,
            (CLUSTER, 0x17, 0x18),
            seq,
            until,
            other,
        )
        .await?;
        let [mode @ 0..=15] = value.value.as_slice() else {
            anyhow::bail!("unusable cover mode")
        };
        if mode & 4 != 0 {
            return Err(matter_frontend::CommandError::Busy.into());
        }
        ensure!(mode & 2 == 0, "device is calibrating");
    }
    let (mut frame, targets) = prepared.unwrap();
    let accepted = command_ack(
        radio, directory, &member, peer, CLUSTER, &mut frame, seq, until, other, mutation,
    )
    .await?;
    let admitted = mutation.admitted_at().unwrap_or(accepted);
    let mut observed = vec![crate::observed::Observation {
        cluster: u32::from(CLUSTER),
        attr: 10,
        value: None,
        received: admitted,
    }];
    if !targets.is_empty() {
        // The acknowledged command establishes its target. Only a later device
        // report or read can establish that the motor has arrived.
        observed.extend(targets.into_iter().map(|(attr, target)| {
            crate::observed::Observation::known(
                u32::from(CLUSTER),
                attr,
                i32::from(target),
                accepted,
            )
        }));
        return Ok(observed);
    }
    // Stop applies to both motors. A missing read on one axis cannot reuse that
    // axis's cached position as its target or erase the other axis's fresh read.
    for &axis in axes(bound.kind) {
        let axis = paths(axis);
        observed.push(crate::observed::Observation {
            cluster: u32::from(CLUSTER),
            attr: axis.target,
            value: None,
            received: admitted,
        });
        if Instant::now() >= until {
            continue;
        }
        if let Ok(value) = read_attr(
            radio,
            directory,
            &member,
            peer,
            (CLUSTER, axis.percent, 0x20),
            seq,
            until,
            other,
        )
        .await
        {
            project(
                bound.kind,
                CLUSTER,
                axis.percent,
                0x20,
                &value.value,
                |attr, v| {
                    observed.push(crate::observed::Observation {
                        cluster: u32::from(CLUSTER),
                        attr,
                        value: v.map(i64::from),
                        received: value.received,
                    });
                    if attr == axis.hundredths {
                        observed.push(crate::observed::Observation {
                            cluster: u32::from(CLUSTER),
                            attr: axis.target,
                            value: v.map(i64::from),
                            received: value.received,
                        });
                    }
                },
            );
        }
    }
    if Instant::now() < until
        && let Ok(value) = read_attr(
            radio,
            directory,
            &member,
            peer,
            (SHADE, 2, 0x18),
            seq,
            until,
            other,
        )
        .await
    {
        project(bound.kind, SHADE, 2, 0x18, &value.value, |attr, v| {
            observed.push(crate::observed::Observation {
                cluster: u32::from(CLUSTER),
                attr,
                value: v.map(i64::from),
                received: value.received,
            })
        });
    }
    Ok(observed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn interview(product: u8) -> InterviewReport {
        let tilt = matches!(product, 6 | 7);
        let mut entries: Vec<_> = [
            (CLUSTER, 0, 0x30, product),
            (CLUSTER, 7, 0x18, if tilt { 17 } else { 9 }),
            (CLUSTER, if tilt { 9 } else { 8 }, 0x20, 30),
            (CLUSTER, 0x17, 0x18, 0),
            (SHADE, 2, 0x18, 1),
        ]
        .into_iter()
        .map(|(cluster, attribute, data_type, value)| Entry {
            unix_ms: 0,
            observation: Observation::Attribute {
                sequence: 1,
                endpoint: 1,
                cluster,
                attribute,
                result: AttributeResult::Value {
                    data_type,
                    bytes: vec![value],
                },
            },
        })
        .collect();
        entries.push(Entry {
            unix_ms: 0,
            observation: Observation::CoverCommandsReviewed {
                endpoint: 1,
                commands: vec![if tilt { 8 } else { 5 }],
            },
        });
        InterviewReport {
            entries,
            finished: true,
        }
    }

    #[test]
    fn each_single_axis_type_requires_all_its_own_evidence() {
        let ep = Endpoint {
            id: 1,
            profile: 0x0104,
            servers: &[SHADE, CLUSTER],
            clients: &[],
        };
        for code in [0, 1, 2, 3, 4, 5, 6, 7, 9] {
            let report = interview(code);
            assert_eq!(classify(&report, &ep).map(|kind| kind as u8), Some(code));
            for dropped in 0..report.entries.len() {
                let mut altered = interview(code);
                altered.entries.remove(dropped);
                assert!(classify(&altered, &ep).is_none());
            }
        }
        for code in [8, 0xff] {
            assert!(classify(&interview(code), &ep).is_none());
        }
    }
    #[test]
    fn wire_position_and_observed_motion_are_independent() {
        for (cl, raw, expected) in [
            (
                CLUSTER,
                vec![0x18, 1, 10, 8, 0, 0x20, 49, 7, 0, 0x18, 0x7f],
                vec![(8, 49), (14, 4900), (7, 45)],
            ),
            (SHADE, vec![0x18, 1, 10, 2, 0, 0x18, 3], vec![(10, 10)]),
            (SHADE, vec![0x18, 1, 10, 2, 0, 0x18, 7], vec![(10, 5)]),
            (SHADE, vec![0x18, 1, 10, 2, 0, 0x18, 5], vec![(10, 0)]),
        ] {
            let observed = observe(CoverType::RollerShade, 21, cl, Frame::decode(&raw).unwrap());
            assert_eq!(
                observed,
                expected
                    .into_iter()
                    .map(|(attr, val)| ((21, 0x102, attr), Some(val)))
                    .collect::<Vec<_>>()
            );
        }
    }
    #[test]
    fn combined_requires_independent_evidence_for_both_axes() {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[SHADE, CLUSTER],
            clients: &[],
        };
        let mut report = interview(8);
        for row in &mut report.entries {
            match &mut row.observation {
                Observation::Attribute {
                    cluster: CLUSTER,
                    attribute: 7,
                    result: AttributeResult::Value { bytes, .. },
                    ..
                } => bytes[0] = 0x19,
                Observation::CoverCommandsReviewed { commands, .. } => commands.push(8),
                _ => (),
            }
        }
        report.entries.push(Entry {
            unix_ms: 0,
            observation: Observation::Attribute {
                sequence: 1,
                endpoint: 1,
                cluster: CLUSTER,
                attribute: 9,
                result: AttributeResult::Value {
                    data_type: 0x20,
                    bytes: vec![60],
                },
            },
        });
        assert_eq!(
            classify(&report, &ep),
            Some(CoverType::TiltBlindLiftAndTilt)
        );
        for index in 0..report.entries.len() {
            let missing = report.entries.remove(index);
            assert!(classify(&report, &ep).is_none(), "missing entry {index}");
            report.entries.insert(index, missing);
        }
    }
    #[test]
    fn combined_commands_do_not_move_or_change_the_other_axis() {
        let kind = CoverType::TiltBlindLiftAndTilt;
        for (op, wire, target) in [
            (CoverCommand::Position(7360), vec![5, 74], vec![(11, 7400)]),
            (
                CoverCommand::TiltPosition(2100),
                vec![8, 21],
                vec![(12, 2100)],
            ),
            (CoverCommand::Open, vec![0], vec![(11, 0), (12, 0)]),
            (CoverCommand::Close, vec![1], vec![(11, 10000), (12, 10000)]),
            (CoverCommand::Stop, vec![2], vec![]),
        ] {
            let (frame, targets) = request(kind, 1, op).unwrap();
            assert_eq!(&frame[2..], wire);
            assert_eq!(frame[0] & 0x10, 0);
            assert_eq!(targets, target);
        }
        assert!(request(kind, 1, CoverCommand::TiltPosition(10001)).is_err());
        assert!(request(CoverType::RollerShade, 1, CoverCommand::TiltPosition(50)).is_err());
        assert_eq!(affected(kind, CoverCommand::Position(10)), vec![10, 11]);
        assert_eq!(affected(kind, CoverCommand::TiltPosition(10)), vec![10, 12]);
    }
    #[test]
    fn accepted_targets_match_wire_resolution_and_survive_admission_invalidation() {
        use crate::observed::{Latest, Observation};
        use matter_frontend::Samples;
        use std::time::Duration;
        let before = Instant::now();
        let admitted = before + Duration::from_millis(1);
        let accepted = admitted + Duration::from_millis(20);
        for (value, percent) in [
            (0, 0),
            (49, 0),
            (50, 1),
            (1550, 16),
            (9950, 100),
            (10000, 100),
        ] {
            for (command, target) in [
                (CoverCommand::Position(value), 11),
                (CoverCommand::TiltPosition(value), 12),
            ] {
                let (frame, targets) =
                    request(CoverType::TiltBlindLiftAndTilt, 1, command).unwrap();
                assert_eq!(u16::from(frame[3]), percent);
                assert_eq!(targets, vec![(target, percent * 100)]);
                let mut latest = Latest::default();
                let mut samples = Samples::new();
                latest.merge(
                    &mut samples,
                    180,
                    Observation::known(0x102, target, 3000, before),
                );
                latest.invalidate_older(&mut samples, [(180, 0x102, target)], admitted, admitted);
                for (attr, value) in targets {
                    latest.merge(
                        &mut samples,
                        180,
                        Observation::known(0x102, attr, value, accepted),
                    );
                }
                assert_eq!(
                    samples[&(180, 0x102, target)].value,
                    Some(i64::from(percent * 100))
                );
                latest.merge(
                    &mut samples,
                    180,
                    Observation::known(0x102, target, 4000, accepted + Duration::from_millis(1)),
                );
                latest.merge(
                    &mut samples,
                    180,
                    Observation::known(0x102, target, 2000, accepted),
                );
                assert_eq!(samples[&(180, 0x102, target)].value, Some(4000));
            }
        }
    }
    #[test]
    fn combined_feedback_keeps_axes_independent_and_never_copies_global_motion_to_both() {
        let kind = CoverType::TiltBlindLiftAndTilt;
        let report = [
            0x18, 1, 10, 8, 0, 0x20, 25, 9, 0, 0x20, 75, 7, 0, 0x18, 0x7f,
        ];
        assert_eq!(
            observe(kind, 180, CLUSTER, Frame::decode(&report).unwrap()),
            vec![
                ((180, 0x102, 8), Some(25)),
                ((180, 0x102, 14), Some(2500)),
                ((180, 0x102, 9), Some(75)),
                ((180, 0x102, 15), Some(7500)),
                ((180, 0x102, 7), Some(0x7d)),
            ]
        );
        for status in [3, 7] {
            let frame = [0x18, 1, 10, 2, 0, 0x18, status];
            assert_eq!(
                observe(kind, 180, SHADE, Frame::decode(&frame).unwrap()),
                vec![((180, 0x102, 10), None)]
            );
        }
        assert_eq!(
            observe(
                kind,
                180,
                SHADE,
                Frame::decode(&[0x18, 1, 10, 2, 0, 0x18, 1]).unwrap()
            ),
            vec![((180, 0x102, 10), Some(0))]
        );
        let unknown = [0x18, 1, 10, 9, 0, 0x20, 255];
        assert_eq!(
            observe(kind, 180, CLUSTER, Frame::decode(&unknown).unwrap()),
            vec![((180, 0x102, 9), None), ((180, 0x102, 15), None)]
        );
    }
}
