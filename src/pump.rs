//! ZCL Pump Configuration and Control (R8 6.2) served as Matter's (App
//! 4.2), of the same attribute IDs, values and units.
//!
//! The pump's limits are fixed by its interview; what it does it reports.
//! OperationMode and ControlMode written by a client are written to the
//! pump and read back. The pump's alarms (AlarmMask and the Alarms
//! cluster) are not carried over.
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
use matter_frontend::{AttributePath, Pump};
use std::time::Instant;
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const CLUSTER: u16 = 0x0200;
const INT16: u8 = 0x29;
const UINT16: u8 = 0x21;
const UINT24: u8 = 0x22;
const UINT32: u8 = 0x23;
const ENUM8: u8 = 0x30;
const MAP16: u8 = 0x19;

/// Matter's Pump feature bits (App 4.2.4).
const PRSCONST: u32 = 1 << 0;
const PRSCOMP: u32 = 1 << 1;
const FLW: u32 = 1 << 2;
const SPD: u32 = 1 << 3;
const TEMP: u32 = 1 << 4;

/// The attributes the pump changes as it runs, with their types.
const DYNAMIC: [(u16, u8); 10] = [
    (0x10, MAP16),
    (0x11, ENUM8),
    (0x12, ENUM8),
    (0x13, INT16),
    (0x14, UINT16),
    (0x15, UINT24),
    (0x16, UINT24),
    (0x17, UINT32),
    (0x20, ENUM8),
    (0x21, ENUM8),
];

fn int16(bytes: &[u8]) -> Option<i16> {
    let v = i16::from_le_bytes(bytes.try_into().ok()?);
    (v != i16::MIN).then_some(v)
}
fn uint16(bytes: &[u8]) -> Option<u16> {
    let v = u16::from_le_bytes(bytes.try_into().ok()?);
    (v != u16::MAX).then_some(v)
}

pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<Pump> {
    if ep.profile != 0x0104 || !ep.servers.contains(&CLUSTER) || !ep.servers.contains(&6) {
        return None;
    }
    let value = |id: u16, ty: u8| {
        report.entries.iter().rev().find_map(|e| match &e.observation {
            Interviewed::Attribute {
                endpoint,
                cluster: CLUSTER,
                attribute,
                result: AttributeResult::Value { data_type, bytes },
                ..
            } if *endpoint == ep.id && *attribute == id && *data_type == ty => Some(bytes.clone()),
            _ => None,
        })
    };
    let has = |id: u16, ty: u8| value(id, ty).is_some();
    let signed = |id| value(id, INT16).and_then(|b| int16(&b));
    let unsigned = |id| value(id, UINT16).and_then(|b| uint16(&b));
    // The mandatory limits establish a pump.
    if !has(0, INT16) || !has(1, UINT16) || !has(2, UINT16) {
        return None;
    }
    let pair = |min: u16, ty: u8| has(min, ty) || has(min + 1, ty);
    let mut features = 0;
    for (min, ty, f) in [
        (3, INT16, PRSCONST),
        (5, INT16, PRSCOMP),
        (7, UINT16, SPD),
        (9, UINT16, FLW),
        (0x0B, INT16, TEMP),
    ] {
        if pair(min, ty) {
            features |= f;
        }
    }
    // Without a range, the mode the pump runs in.
    if features == 0 {
        features = match value(0x12, ENUM8).as_deref() {
            Some([0]) => SPD,
            Some([1]) => PRSCONST,
            Some([2]) => PRSCOMP,
            Some([3]) => FLW,
            Some([5]) => TEMP,
            _ => return None,
        };
    }
    Some(Pump {
        features,
        max_pressure: signed(0),
        max_speed: unsigned(1),
        max_flow: unsigned(2),
        const_pressure: (signed(3), signed(4)),
        comp_pressure: (signed(5), signed(6)),
        const_speed: (unsigned(7), unsigned(8)),
        const_flow: (unsigned(9), unsigned(0x0A)),
        const_temp: (signed(0x0B), signed(0x0C)),
        status: has(0x10, MAP16),
        speed: has(0x14, UINT16),
        running_hours: has(0x15, UINT24),
        power: has(0x16, UINT24),
        energy: has(0x17, UINT32),
        control_mode: has(0x21, ENUM8),
    })
}

fn served(p: Pump, id: u16) -> bool {
    match id {
        0x10 => p.status,
        0x14 => p.speed,
        0x15 => p.running_hours,
        0x16 => p.power,
        0x17 => p.energy,
        0x21 => p.control_mode,
        _ => true,
    }
}

/// The Matter value of a dynamic attribute: `None` for the invalid value;
/// nothing for one not served or of the wrong type.
fn value(p: Pump, id: u16, ty: u8, bytes: &[u8]) -> Option<Option<i64>> {
    let &(_, want) = DYNAMIC.iter().find(|(a, _)| *a == id)?;
    if ty != want || !served(p, id) {
        return None;
    }
    Some(match (ty, bytes) {
        (MAP16, [lo, hi]) => Some(i64::from(u16::from_le_bytes([*lo, *hi]))),
        (ENUM8, [v]) => (*v != 0xFF).then_some(i64::from(*v)),
        (INT16, b) => int16(b).map(i64::from),
        (UINT16, b) => uint16(b).map(i64::from),
        (UINT24, [a, b, c]) => {
            let v = u32::from_le_bytes([*a, *b, *c, 0]);
            (v != 0xFF_FFFF).then_some(i64::from(v))
        }
        (UINT32, b) => {
            let v = u32::from_le_bytes(b.try_into().ok()?);
            (v != u32::MAX).then_some(i64::from(v))
        }
        _ => return None,
    })
}

pub fn reports(endpoint: u16, p: Pump, body: &[u8]) -> Vec<(AttributePath, Option<i32>)> {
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
            let v = value(p, a.id, a.value.data_type().id(), a.value.as_bytes())?;
            // The back end's samples are i32: the counters beyond it are
            // left to reads.
            let v = v.map(i32::try_from).transpose().ok()?;
            Some(((endpoint, u32::from(CLUSTER), u32::from(a.id)), v))
        })
        .collect()
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    p: Pump,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let mut out = Vec::new();
    for (id, ty) in DYNAMIC.into_iter().filter(|(id, _)| served(p, *id)) {
        let raw =
            read_attr(radio, directory, &member, peer, (CLUSTER, id, ty), seq, until, other).await?;
        out.push(Observation {
            cluster: u32::from(CLUSTER),
            attr: u32::from(id),
            value: value(p, id, ty, &raw.value).flatten(),
            received: raw.received,
        });
    }
    Ok(out)
}

/// Write OperationMode or ControlMode, then read it back.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    p: Pump,
    (attribute, wanted): (u16, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    ensure!(
        matches!(attribute, 0x20 | 0x21) && served(p, attribute),
        "not a pump setting"
    );
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    write_attr(
        radio,
        directory,
        &member,
        peer,
        (CLUSTER, attribute, ENUM8),
        &[wanted],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let raw = read_attr(radio, directory, &member, peer, (CLUSTER, attribute, ENUM8), seq, until, other)
        .await?;
    ensure!(raw.value == [wanted], "pump did not confirm the setting");
    Ok(vec![Observation {
        cluster: u32::from(CLUSTER),
        attr: u32::from(attribute),
        value: Some(i64::from(wanted)),
        received: raw.received,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn entry(attribute: u16, data_type: u8, bytes: &[u8]) -> Entry {
        Entry {
            unix_ms: 0,
            observation: Interviewed::Attribute {
                sequence: 1,
                endpoint: 1,
                cluster: CLUSTER,
                attribute,
                result: AttributeResult::Value { data_type, bytes: bytes.to_vec() },
            },
        }
    }
    const EP: Endpoint<'static> =
        Endpoint { id: 1, profile: 0x0104, servers: &[0, 3, 6, CLUSTER], clients: &[] };

    fn report(extra: Vec<Entry>) -> InterviewReport {
        let mut entries = vec![
            entry(0, INT16, &[0x00, 0x80]),
            entry(1, UINT16, &3000u16.to_le_bytes()),
            entry(2, UINT16, &[0xFF, 0xFF]),
            entry(0x12, ENUM8, &[3]),
        ];
        entries.extend(extra);
        InterviewReport { finished: true, entries }
    }

    #[test]
    fn a_pump_from_its_limits() {
        let p = classify(
            &report(vec![
                entry(7, UINT16, &500u16.to_le_bytes()),
                entry(8, UINT16, &2500u16.to_le_bytes()),
                entry(0x10, MAP16, &[0x20, 0]),
                entry(0x21, ENUM8, &[0]),
            ]),
            &EP,
        )
        .unwrap();
        assert_eq!(p.features, SPD);
        assert_eq!((p.max_pressure, p.max_speed, p.max_flow), (None, Some(3000), None));
        assert_eq!(p.const_speed, (Some(500), Some(2500)));
        assert!(p.status && p.control_mode && !p.speed);
        // No range: the mode it runs in, Constant Flow.
        assert_eq!(classify(&report(vec![]), &EP).unwrap().features, FLW);
        // On/Off is part of a pump.
        let no_switch = Endpoint { servers: &[CLUSTER], ..EP };
        assert_eq!(classify(&report(vec![]), &no_switch), None);
    }

    #[test]
    fn pump_reports_become_matter_attributes() {
        let p = Pump { features: SPD, status: true, ..Default::default() };
        // PumpStatus Running, Capacity invalid, Speed (not served).
        let body = [
            0x18, 1, 0x0a, 0x10, 0, MAP16, 0x20, 0, 0x13, 0, INT16, 0, 0x80, 0x14, 0, UINT16, 1, 0,
        ];
        assert_eq!(
            reports(7, p, &body),
            vec![((7, 0x0200, 0x10), Some(0x20)), ((7, 0x0200, 0x13), None)]
        );
    }
}
