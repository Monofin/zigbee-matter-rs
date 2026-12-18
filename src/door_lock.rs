//! A ZCL Door Lock (R8 7.3) served as a Matter Door Lock (App 5.2).
//!
//! The lock's LockState, ActuatorEnabled and DoorState are Matter's
//! attributes of the same IDs and values; remote Lock and Unlock go to the
//! lock's Lock Door and Unlock Door commands. A lock that requires APS
//! security (SecurityLevel) is not served: the bridge sends at network
//! security only.
//!
//! Not carried over: the lock's PIN and RFID users (Matter's credential
//! database lives on the node, the lock keeps its own), its operating modes,
//! the source and user of local operations (Operation Event Notification),
//! and its alarms (Alarms cluster).
use crate::{
    controls::{Mutation, command_response, read_attr},
    observed::Observation,
};
use anyhow::Result;
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
    interview_log::{AttributeResult, InterviewReport, Observation as Interviewed},
};
use matter_frontend::{AttributePath, DoorLock};
use std::time::Instant;
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const CLUSTER: u16 = 0x0101;
const LOCK_STATE: u16 = 0x0000;
const LOCK_TYPE: u16 = 0x0001;
const ACTUATOR_ENABLED: u16 = 0x0002;
const DOOR_STATE: u16 = 0x0003;
const SECURITY_LEVEL: u16 = 0x0034;
const ENUM8: u8 = 0x30;
const BOOL: u8 = 0x10;

/// LockType and the door sensor, from an interview that reached the lock's
/// attributes at network security (SecurityLevel 0, or absent: R8
/// 7.3.2.13.5 defaults it to network security).
pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<DoorLock> {
    if ep.profile != 0x0104 || !ep.servers.contains(&CLUSTER) {
        return None;
    }
    let attribute = |id: u16| {
        report.entries.iter().rev().find_map(|e| match &e.observation {
            Interviewed::Attribute { endpoint, cluster: CLUSTER, attribute, result, .. }
                if *endpoint == ep.id && *attribute == id =>
            {
                Some(result)
            }
            _ => None,
        })
    };
    let network = match attribute(SECURITY_LEVEL)? {
        AttributeResult::Value { data_type: ENUM8, bytes } => bytes.as_slice() == [0],
        AttributeResult::Error { status: 0x86 } => true,
        _ => false,
    };
    if !network {
        return None;
    }
    let lock_type = match attribute(LOCK_TYPE)? {
        // 0x0B and above are reserved in R8: Other.
        AttributeResult::Value { data_type: ENUM8, bytes } => match bytes.as_slice() {
            [t @ 0..=10] => *t,
            [_] => 2,
            _ => return None,
        },
        _ => return None,
    };
    let door = matches!(
        attribute(DOOR_STATE),
        Some(AttributeResult::Value { data_type: ENUM8, .. })
    );
    Some(DoorLock { lock_type, door })
}

/// The Matter value of a lock attribute, `None` for one the lock does not
/// know; nothing for one Matter does not take.
fn value(lock: DoorLock, id: u16, data_type: u8, bytes: &[u8]) -> Option<Option<i32>> {
    match (id, data_type, bytes) {
        (LOCK_STATE, ENUM8, [v @ 0..=2]) => Some(Some(i32::from(*v))),
        (LOCK_STATE, ENUM8, [0xFF]) => Some(None),
        (ACTUATOR_ENABLED, BOOL, [v @ 0..=1]) => Some(Some(i32::from(*v))),
        (DOOR_STATE, ENUM8, [v @ 0..=4]) if lock.door => Some(Some(i32::from(*v))),
        (DOOR_STATE, ENUM8, [0xFF]) if lock.door => Some(None),
        _ => None,
    }
}

pub fn reports(endpoint: u16, lock: DoorLock, body: &[u8]) -> Vec<(AttributePath, Option<i32>)> {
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
            value(lock, a.id, a.value.data_type().id(), a.value.as_bytes())
                .map(|v| ((endpoint, u32::from(CLUSTER), u32::from(a.id)), v))
        })
        .collect()
}

fn attributes(lock: DoorLock) -> Vec<(u16, u8)> {
    let mut a = vec![(LOCK_STATE, ENUM8), (ACTUATOR_ENABLED, BOOL)];
    if lock.door {
        a.push((DOOR_STATE, ENUM8));
    }
    a
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    lock: DoorLock,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let mut out = Vec::new();
    for (id, ty) in attributes(lock) {
        let raw = read_attr(radio, directory, &member, peer, (CLUSTER, id, ty), seq, until, other)
            .await?;
        out.push(Observation {
            cluster: u32::from(CLUSTER),
            attr: u32::from(id),
            value: value(lock, id, ty, &raw.value).flatten().map(i64::from),
            received: raw.received,
        });
    }
    Ok(out)
}

/// The Lock Door (0x00) or Unlock Door (0x01) frame, its PIN/RFID code
/// empty: the node has granted the operation.
fn frame(lock: bool) -> [u8; 4] {
    [0x01, 0, if lock { 0x00 } else { 0x01 }, 0]
}

/// Lock or unlock, then read LockState back. The lock reports the state it
/// reaches when it has moved; until then the node holds the operation.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    lock: bool,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    command_response(
        radio,
        directory,
        &member,
        peer,
        CLUSTER,
        &mut frame(lock),
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let raw = read_attr(
        radio,
        directory,
        &member,
        peer,
        (CLUSTER, LOCK_STATE, ENUM8),
        seq,
        until,
        other,
    )
    .await?;
    let shape = DoorLock::default();
    Ok(vec![Observation {
        cluster: u32::from(CLUSTER),
        attr: u32::from(LOCK_STATE),
        value: value(shape, LOCK_STATE, ENUM8, &raw.value).flatten().map(i64::from),
        received: raw.received,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn entry(attribute: u16, result: AttributeResult) -> Entry {
        Entry {
            unix_ms: 0,
            observation: Interviewed::Attribute {
                sequence: 1,
                endpoint: 1,
                cluster: CLUSTER,
                attribute,
                result,
            },
        }
    }
    fn v(data_type: u8, bytes: &[u8]) -> AttributeResult {
        AttributeResult::Value { data_type, bytes: bytes.to_vec() }
    }
    const EP: Endpoint<'static> =
        Endpoint { id: 1, profile: 0x0104, servers: &[0, 3, CLUSTER], clients: &[] };

    #[test]
    fn a_lock_at_network_security_with_its_type_and_door() {
        let report = |security: AttributeResult, door: bool| {
            let mut entries =
                vec![entry(SECURITY_LEVEL, security), entry(LOCK_TYPE, v(ENUM8, &[0]))];
            if door {
                entries.push(entry(DOOR_STATE, v(ENUM8, &[1])));
            }
            InterviewReport { finished: true, entries }
        };
        assert_eq!(
            classify(&report(v(ENUM8, &[0]), true), &EP),
            Some(DoorLock { lock_type: 0, door: true })
        );
        assert_eq!(
            classify(&report(AttributeResult::Error { status: 0x86 }, false), &EP),
            Some(DoorLock { lock_type: 0, door: false })
        );
        // APS security is not what the bridge sends.
        assert_eq!(classify(&report(v(ENUM8, &[1]), true), &EP), None);
        let reserved = InterviewReport {
            finished: true,
            entries: vec![
                entry(SECURITY_LEVEL, v(ENUM8, &[0])),
                entry(LOCK_TYPE, v(ENUM8, &[0x20])),
            ],
        };
        assert_eq!(classify(&reserved, &EP), Some(DoorLock { lock_type: 2, door: false }));
    }

    #[test]
    fn lock_reports_become_matter_attributes() {
        let lock = DoorLock { lock_type: 0, door: true };
        // LockState Locked, ActuatorEnabled, DoorState Undefined.
        let body = [0x18, 1, 0x0a, 0, 0, ENUM8, 1, 2, 0, BOOL, 1, 3, 0, ENUM8, 0xFF];
        assert_eq!(
            reports(5, lock, &body),
            vec![
                ((5, 0x0101, 0), Some(1)),
                ((5, 0x0101, 2), Some(1)),
                ((5, 0x0101, 3), None)
            ]
        );
        assert_eq!(reports(5, DoorLock::default(), &body).len(), 2);
        assert_eq!(frame(true), [1, 0, 0, 0]);
        assert_eq!(frame(false), [1, 0, 1, 0]);
    }
}
