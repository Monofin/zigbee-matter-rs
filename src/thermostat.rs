//! Standard thermostat operations with evidence-gated heating/cooling features.
use crate::{
    controls::{Mutation, command_ack, exchange, write_attr},
    observed::Observation,
};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Member, Report},
    interview_log::{AttributeResult, InterviewReport, Observation as InterviewObservation},
};
use matter_frontend::{CalibrationRange, HeatCommand, HeatLimits, ThermostatCapabilities};
use std::{collections::BTreeMap, time::Instant};
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, attributes::Status, foundation::Payload};
const CLUSTER: u16 = 0x201;
/// These are standard R8 attributes, with exact Zigbee wire types. Probe all of
/// them; UnsupportedAttribute is evidence of absence, never a reason to invent it.
pub const ATTRS: &[(u16, u8)] = &[
    (0, 0x29),
    (2, 0x18),
    (3, 0x29),
    (4, 0x29),
    (5, 0x29),
    (6, 0x29),
    (7, 0x20),
    (8, 0x20),
    (0x10, 0x28),
    (0x11, 0x29),
    (0x12, 0x29),
    (0x13, 0x29),
    (0x14, 0x29),
    (0x15, 0x29),
    (0x16, 0x29),
    (0x17, 0x29),
    (0x18, 0x29),
    (0x19, 0x28),
    (0x1b, 0x30),
    (0x1c, 0x30),
    (0x1e, 0x30),
    (0x29, 0x19),
];
fn decode(ty: u8, bytes: &[u8]) -> Option<i16> {
    match (ty, bytes) {
        (0x29 | 0x19, [lo, hi]) => Some(i16::from_le_bytes([*lo, *hi])),
        (0x28, [value]) => Some(i16::from(*value as i8)),
        (0x18 | 0x20 | 0x30, [value]) => Some(i16::from(*value)),
        _ => None,
    }
}
fn valid_source_value(attribute: u16, value: i16) -> bool {
    // ZCL Thermostat §6.3.2.2.2.10: 1..2.5 °C, in tenths. Matter permits
    // a wider deadband; that must not relax validation of incoming Zigbee data.
    attribute != 0x19 || (10..=25).contains(&value)
}
/// The standard thermostat values the interview read, each consistent.
fn interviewed(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<BTreeMap<u16, i16>> {
    if ep.profile != 0x104 || !ep.servers.contains(&CLUSTER) {
        return None;
    }
    let mut values = BTreeMap::new();
    for entry in &report.entries {
        let InterviewObservation::Attribute {
            endpoint,
            cluster: CLUSTER,
            attribute,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } = &entry.observation
        else {
            continue;
        };
        if *endpoint != ep.id || !ATTRS.contains(&(*attribute, *data_type)) {
            continue;
        }
        let value = decode(*data_type, bytes)?;
        if !valid_source_value(*attribute, value) {
            return None;
        }
        if values
            .insert(*attribute, value)
            .is_some_and(|old| old != value)
        {
            return None;
        }
    }
    Some(values)
}
/// The thermostat's MinSetpointDeadBand, in tenths of a degree, when it has
/// one.
pub fn deadband(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<i8> {
    interviewed(report, ep)?
        .get(&0x19)
        .and_then(|v| i8::try_from(*v).ok())
}
pub fn classify_extended(
    report: &InterviewReport,
    ep: &Endpoint<'_>,
) -> Option<ThermostatCapabilities> {
    let values = interviewed(report, ep)?;
    let sequence = u8::try_from(*values.get(&0x1b)?).ok()?;
    if sequence > 5 {
        return None;
    }
    let heating = if sequence >= 2 {
        Some(HeatLimits {
            minimum: *values.get(&3)?,
            maximum: *values.get(&4)?,
        })
    } else {
        None
    };
    let cooling = if matches!(sequence, 0 | 1 | 4 | 5) {
        Some(HeatLimits {
            minimum: *values.get(&5)?,
            maximum: *values.get(&6)?,
        })
    } else {
        None
    };
    let occupancy = values.contains_key(&2)
        && (heating.is_none() || values.contains_key(&0x14))
        && (cooling.is_none() || values.contains_key(&0x13));
    let cap = ThermostatCapabilities {
        control_sequence: sequence,
        heating,
        cooling,
        occupancy,
        auto_mode: heating.is_some() && cooling.is_some() && values.contains_key(&0x19),
        // Standard Zigbee calibration uses tenths of a degree, limited to
        // -2.5..2.5 °C. Keep that backend constraint out of the Matter frontend.
        calibration: values.contains_key(&0x10).then_some(CalibrationRange {
            minimum: -25,
            maximum: 25,
        }),
        running_mode: heating.is_some()
            && cooling.is_some()
            && values.contains_key(&0x19)
            && values.contains_key(&0x1e),
        running_state: values.contains_key(&0x29),
        heating_demand: heating.is_some() && values.contains_key(&8),
        cooling_demand: cooling.is_some() && values.contains_key(&7),
    };
    (values.contains_key(&0) && cap.valid_state(&values)).then_some(cap)
}
/// Preserve the existing manifest shape for explicitly heat-only endpoints.
pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<HeatLimits> {
    let cap = classify_extended(report, ep)?;
    (cap.control_sequence == 2 && cap.cooling.is_none()).then_some(cap.heating?)
}
pub fn reports(
    ep: u16,
    cap: impl Into<ThermostatCapabilities>,
    body: &[u8],
) -> Vec<(matter_frontend::AttributePath, Option<i32>)> {
    let cap = cap.into();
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
            let ty = a.value.data_type().id();
            if !ATTRS.contains(&(a.id, ty)) || !cap.supports(a.id) {
                return None;
            }
            let value = decode(ty, a.value.as_bytes())?;
            Some((
                (ep, 0x201, u32::from(a.id)),
                (valid_source_value(a.id, value) && cap.valid_value(a.id, value))
                    .then_some(i32::from(value)),
            ))
        })
        .collect()
}
pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    cap: impl Into<ThermostatCapabilities>,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    read_member(
        radio,
        directory,
        &member,
        peer,
        cap.into(),
        seq,
        until,
        other,
    )
    .await
}
async fn read_member(
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    member: &Member,
    peer: (u64, u8),
    cap: ThermostatCapabilities,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let mut values = BTreeMap::new();
    let mut result = Vec::new();
    let requested: Vec<_> = ATTRS
        .iter()
        .copied()
        .filter(|(attr, _)| cap.supports(*attr))
        .collect();
    // Six bounded scalar attributes fit one unfragmented read response. Keep
    // each response's arrival time; finishing the batch cannot freshen it.
    for batch in requested.chunks(6) {
        let mut frame = vec![0x10, 0, 0];
        for &(attr, _) in batch {
            frame.extend_from_slice(&attr.to_le_bytes());
        }
        let raw = exchange(
            radio, directory, member, peer, CLUSTER, &mut frame, 1, seq, until, other,
        )
        .await?;
        for (attr, value) in decode_batch(batch, &raw.value)? {
            values.insert(attr, value);
            result.push(Observation {
                cluster: u32::from(CLUSTER),
                attr: u32::from(attr),
                value: cap.valid_value(attr, value).then_some(i64::from(value)),
                received: raw.received,
            });
        }
    }
    ensure!(
        cap.valid_state(&values),
        "thermostat capability, bounds or setpoint separation changed"
    );
    Ok(result)
}
fn decode_batch(requested: &[(u16, u8)], body: &[u8]) -> Result<BTreeMap<u16, i16>> {
    let mut bytes = vec![0x18, 0, 1];
    bytes.extend_from_slice(body);
    let frame = Frame::decode(&bytes)?;
    let Payload::ReadAttributesResponse(records) = Payload::decode(frame)? else {
        anyhow::bail!("unexpected thermostat read response");
    };
    ensure!(
        records.len() == requested.len(),
        "thermostat read omitted or added attributes"
    );
    let mut values = BTreeMap::new();
    for record in records {
        let Some(&(_, ty)) = requested.iter().find(|(attr, _)| *attr == record.id) else {
            anyhow::bail!("thermostat read returned an unrequested attribute");
        };
        let Status::Success(value) = record.result else {
            anyhow::bail!("thermostat refused an attribute read");
        };
        ensure!(
            value.data_type().id() == ty,
            "unexpected thermostat attribute type"
        );
        let value = decode(ty, value.as_bytes())
            .ok_or_else(|| anyhow::anyhow!("invalid thermostat attribute width"))?;
        ensure!(
            valid_source_value(record.id, value),
            "thermostat attribute is outside the Zigbee range"
        );
        ensure!(
            values.insert(record.id, value).is_none(),
            "duplicate thermostat read attribute"
        );
    }
    Ok(values)
}

fn plan(
    command: HeatCommand,
    observed: &[Observation],
    cap: impl Into<ThermostatCapabilities>,
) -> Result<Vec<(u16, i16)>> {
    let cap = cap.into();
    let (attr, value) = match command {
        HeatCommand::Mode(mode) => (0x1c, i16::from(mode)),
        HeatCommand::Setpoint(value) => (0x12, value),
        HeatCommand::Attribute { attribute, value } => (attribute, value),
        HeatCommand::Raise(_) | HeatCommand::RaiseMode { .. } => {
            anyhow::bail!("relative changes use the native device command")
        }
    };
    let state: BTreeMap<_, _> = observed
        .iter()
        .filter_map(|o| Some((u16::try_from(o.attr).ok()?, i16::try_from(o.value?).ok()?)))
        .collect();
    cap.write_plan(&state, attr, value).ok_or_else(|| {
        anyhow::anyhow!("thermostat write lacks valid state or violates user limits")
    })
}
/// Observations made before an unconfirmed mutation cannot remain authoritative.
/// Coupled setpoints and diagnostics may change inside the physical thermostat.
pub fn affected(cap: ThermostatCapabilities, command: HeatCommand) -> Vec<u32> {
    let (attribute, relative) = match command {
        HeatCommand::Mode(_) => (Some(0x1c), None),
        HeatCommand::Setpoint(_) => (Some(0x12), None),
        HeatCommand::Attribute { attribute, .. } => (Some(attribute), None),
        HeatCommand::Raise(_) => (None, Some(0)),
        HeatCommand::RaiseMode { mode, .. } => (None, Some(mode)),
    };
    let mut paths = Vec::new();
    if let Some(attr) = attribute {
        paths.push(attr);
    }
    if matches!(attribute, Some(0x10)) {
        paths.push(0);
    }
    if matches!(attribute, Some(0x12 | 0x14 | 0x15 | 0x16 | 0x19))
        || matches!(relative, Some(0 | 2))
    {
        paths.extend([0x12, 0x14]);
    }
    if matches!(attribute, Some(0x11 | 0x13 | 0x17 | 0x18 | 0x19))
        || matches!(relative, Some(1 | 2))
    {
        paths.extend([0x11, 0x13]);
    }
    // A controller may enforce heat/cool separation by moving the other target.
    if cap.auto_mode && paths.iter().any(|a| matches!(a, 0x11..=0x18)) {
        paths.extend([0x11, 0x12, 0x13, 0x14]);
    }
    paths.extend([7, 8, 0x1e, 0x29]);
    paths.retain(|a| cap.supports(*a));
    paths.sort_unstable();
    paths.dedup();
    paths.into_iter().map(u32::from).collect()
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    cap: impl Into<ThermostatCapabilities>,
    command: HeatCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    let cap = cap.into();
    // One member generation covers all reads and mutations. A rejoin
    // cannot redirect an in-flight operation to a replacement identity.
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let before = read_member(radio, directory, &member, peer, cap, seq, until, other).await?;
    let relative = match command {
        HeatCommand::Raise(amount) => Some((0, amount)),
        HeatCommand::RaiseMode { mode, amount } => Some((mode, amount)),
        _ => None,
    };
    if let Some((mode, amount)) = relative {
        ensure!(
            mode <= 2
                && (mode != 0 || cap.heating.is_some())
                && (mode != 1 || cap.cooling.is_some()),
            "unsupported raise/lower mode"
        );
        // The device applies this to its current setpoint, so an intervening knob
        // or schedule change cannot be replaced by a stale absolute host target.
        command_ack(
            radio,
            directory,
            &member,
            peer,
            CLUSTER,
            &mut [1, 0, 0, mode, amount as u8],
            seq,
            until,
            other,
            mutation,
        )
        .await?;
        return read_member(radio, directory, &member, peer, cap, seq, until, other).await;
    }
    let steps = plan(command, &before, cap)?;
    let mut observed = before;
    let mut confirmed = false;
    for (attr, wanted) in steps {
        let ty = ATTRS.iter().find(|(id, _)| *id == attr).unwrap().1;
        let bytes = if ty == 0x29 {
            wanted.to_le_bytes().to_vec()
        } else {
            vec![wanted as u8]
        };
        let step = Instant::now();
        let changed = write_attr(
            radio,
            directory,
            &member,
            peer,
            (CLUSTER, attr, ty),
            &bytes,
            seq,
            until,
            other,
            mutation,
        )
        .await;
        if changed.is_err() && confirmed {
            // A refusal applies only to this step. It cannot undo a previous
            // distinct write; the caller must invalidate all coupled old state.
            mutation.preserve_partial_change(step);
        }
        changed?;
        let after = read_member(radio, directory, &member, peer, cap, seq, until, other).await?;
        ensure!(
            after
                .iter()
                .any(|o| o.attr == u32::from(attr) && o.value == Some(i64::from(wanted))),
            "thermostat did not confirm requested state"
        );
        // A knob, schedule or another controller may change constraints between
        // steps. Stop instead of applying the remaining plan to different state.
        for previous in &observed {
            if matches!(previous.attr, 2..=6 | 0x11..=0x19 | 0x1b | 0x1c)
                && previous.attr != u32::from(attr)
            {
                ensure!(
                    after
                        .iter()
                        .any(|o| o.attr == previous.attr && o.value == previous.value),
                    "thermostat constraints changed during coupled write"
                );
            }
        }
        confirmed = true;
        observed = after;
    }
    Ok(observed)
}
#[cfg(test)]
fn validate(values: &BTreeMap<u16, i16>, limits: HeatLimits) -> bool {
    ThermostatCapabilities::from(limits).valid_state(values)
}
#[cfg(test)]
fn raise_frame(amount: i8) -> [u8; 5] {
    [1, 0, 0, 0, amount as u8]
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zigbee_deadband_reads_and_reports_keep_the_source_range() {
        let cap = ThermostatCapabilities {
            control_sequence: 4,
            cooling: Some(HeatLimits {
                minimum: 1600,
                maximum: 3500,
            }),
            auto_mode: true,
            ..HeatLimits {
                minimum: 500,
                maximum: 3000,
            }
            .into()
        };
        for value in [0, 5, 9, 10, 20, 25, 26, 127, -1] {
            let valid = (10..=25).contains(&value);
            let raw = value as u8;
            let result = decode_batch(&[(0x19, 0x28)], &[0x19, 0, 0, 0x28, raw]);
            assert_eq!(result.is_ok(), valid);
            assert_eq!(
                reports(1, cap, &[0x18, 0, 0x0a, 0x19, 0, 0x28, raw]),
                vec![((1, 0x201, 0x19), valid.then_some(value))]
            );
        }
    }
    #[test]
    fn omitted_calibration_does_not_invent_a_physical_range() {
        let cap = ThermostatCapabilities::from(HeatLimits {
            minimum: 500,
            maximum: 3000,
        });
        let mut json = serde_json::to_value(cap).unwrap();
        json.as_object_mut().unwrap().remove("calibration");
        let decoded: ThermostatCapabilities = serde_json::from_value(json).unwrap();
        assert!(decoded.valid());
        assert_eq!(decoded.calibration, None);
        assert!(!decoded.supports(0x10));
    }
    #[test]
    fn batched_reads_require_every_correlated_attribute_exactly_once() {
        let requested = [(0x10, 0x28), (0x12, 0x29)];
        let correct = [0x10, 0, 0, 0x28, 0xfb, 0x12, 0, 0, 0x29, 0xd0, 7];
        assert_eq!(
            decode_batch(&requested, &correct).unwrap(),
            BTreeMap::from([(0x10, -5), (0x12, 2000)])
        );
        for malformed in [
            vec![0x10, 0, 0, 0x28, 0xfb],                         // missing result
            vec![0x10, 0, 0, 0x28, 0xfb, 0x10, 0, 0, 0x28, 0xfb], // duplicate
            vec![0x10, 0, 0, 0x28, 0xfb, 0x11, 0, 0, 0x29, 0xd0, 7], // unrequested
            vec![0x10, 0, 0, 0x20, 0xfb, 0x12, 0, 0, 0x29, 0xd0, 7], // wrong signedness
            vec![0x10, 0, 0x86, 0x12, 0, 0, 0x29, 0xd0, 7],       // refusal
            vec![0x10, 0, 0, 0x28, 0xfb, 0x12, 0, 0, 0x29, 0xd0], // truncated
        ] {
            assert!(decode_batch(&requested, &malformed).is_err());
        }
        let cap = ThermostatCapabilities::from(HeatLimits {
            minimum: 500,
            maximum: 3000,
        });
        assert_eq!(
            affected(cap, HeatCommand::RaiseMode { mode: 2, amount: 1 }),
            vec![0x12]
        );
    }
    #[test]
    fn bounds_and_capability_changes_are_not_silently_accepted() {
        let limits = HeatLimits {
            minimum: 500,
            maximum: 3000,
        };
        let base = BTreeMap::from([
            (3, 500),
            (4, 3000),
            (0x12, 2000),
            (0x15, 700),
            (0x16, 2800),
            (0x1b, 2),
            (0x1c, 4),
        ]);
        assert!(validate(&base, limits));
        for (attr, value) in [
            (3, 400),
            (0x1b, 4),
            (0x1c, 1),
            (0x15, 2900),
            (0x16, 600),
            (0x12, 3000),
        ] {
            let mut changed = base.clone();
            changed.insert(attr, value);
            assert!(!validate(&changed, limits));
        }
        assert_eq!(decode(0x29, &[0x00, 0x80]), Some(i16::MIN));
        assert_eq!(decode(0x29, &[0]), None);
        assert_eq!(decode(0x21, &[0, 0]), None);
    }
    #[test]
    fn relative_changes_are_native_and_cannot_replay_a_stale_absolute_target() {
        let limits = HeatLimits {
            minimum: 500,
            maximum: 3000,
        };
        let state = [(0x12u16, 2100), (0x15, 700), (0x16, 2800)]
            .into_iter()
            .map(|(attr, value)| Observation {
                cluster: u32::from(CLUSTER),
                attr: u32::from(attr),
                value: Some(value),
                received: Instant::now(),
            })
            .collect::<Vec<_>>();
        assert_eq!(raise_frame(1), [1, 0, 0, 0, 1]);
        assert_eq!(raise_frame(-128), [1, 0, 0, 0, 128]);
        assert!(plan(HeatCommand::Raise(1), &state, limits).is_err());
        assert!(plan(HeatCommand::Setpoint(2900), &state, limits).is_err());
        assert!(plan(HeatCommand::Mode(3), &state, limits).is_err());
    }
}
