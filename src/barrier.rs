//! ZCL Barrier Control (R8 7.5) served as a Matter Closure (App 5.4) with
//! the Positioning feature: a garage door or gate that opens and closes.
//!
//! MovingState is MainState (Stopped or Moving), BarrierPosition the
//! OverallCurrentState's position (0 fully closed, 100 fully open, between
//! partially open; unknown while it moves without PartialBarrier).
//! MoveTo goes to Go To Percent 0 or 100, Stop to Stop.
//!
//! Not carried over: positions between, which need a Closure Panel with
//! Closure Dimension beneath the Closure; SafetyStatus, whose remote
//! lockout, tamper, sensor failure and position failure have no
//! ClosureErrorEnum value of the same meaning; the event counters and
//! Open/ClosePeriod.
use crate::{
    controls::{Mutation, command_ack, read_attr},
    observed::Observation,
};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
    interview_log::{AttributeResult, InterviewReport, Observation as Interviewed},
};
use matter_frontend::AttributePath;
use std::time::Instant;
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const CLUSTER: u16 = 0x0103;
const MATTER: u32 = 0x0104;
const MOVING_STATE: u16 = 0x0001;
const POSITION: u16 = 0x000A;
const ENUM8: u8 = 0x30;
const UINT8: u8 = 0x20;

/// CurrentPositionEnum and TargetPositionEnum (App 5.4.6.1, 5.4.6.2).
const FULLY_CLOSED: i32 = 0;
const FULLY_OPENED: i32 = 1;
const PARTIALLY_OPENED: i32 = 2;

/// A barrier: a Barrier Control server whose MovingState the interview
/// read.
pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> bool {
    ep.profile == 0x0104
        && ep.servers.contains(&CLUSTER)
        && report.entries.iter().any(|e| {
            matches!(&e.observation, Interviewed::Attribute {
                endpoint,
                cluster: CLUSTER,
                attribute: MOVING_STATE,
                result: AttributeResult::Value { data_type: ENUM8, .. },
                ..
            } if *endpoint == ep.id)
        })
}

/// The Matter path and value of a barrier attribute.
fn value(id: u16, data_type: u8, bytes: &[u8]) -> Option<(u32, Option<i32>)> {
    match (id, data_type, bytes) {
        (MOVING_STATE, ENUM8, [0]) => Some((1, Some(0))),
        (MOVING_STATE, ENUM8, [1 | 2]) => Some((1, Some(1))),
        (POSITION, UINT8, [0]) => Some((3, Some(FULLY_CLOSED))),
        (POSITION, UINT8, [100]) => Some((3, Some(FULLY_OPENED))),
        (POSITION, UINT8, [1..=99]) => Some((3, Some(PARTIALLY_OPENED))),
        (POSITION, UINT8, [0xFF]) => Some((3, None)),
        _ => None,
    }
}

pub fn reports(endpoint: u16, body: &[u8]) -> Vec<(AttributePath, Option<i32>)> {
    let Ok(frame) = Frame::decode(body) else {
        return vec![];
    };
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return vec![];
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return vec![];
    };
    let mut out = Vec::new();
    for a in attrs.iter() {
        if let Some((attr, v)) = value(a.id, a.value.data_type().id(), a.value.as_bytes()) {
            out.push(((endpoint, MATTER, attr), v));
            // Stopped, the barrier has no target any more.
            if attr == 1 && v == Some(0) {
                out.push(((endpoint, MATTER, 4), None));
            }
        }
    }
    out
}

async fn observe(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    member: &ember_coordinator::device_reports::Member,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let mut out = Vec::new();
    for (id, ty) in [(MOVING_STATE, ENUM8), (POSITION, UINT8)] {
        let raw =
            read_attr(radio, directory, member, peer, (CLUSTER, id, ty), seq, until, other).await?;
        let (attr, v) = value(id, ty, &raw.value).ok_or_else(|| anyhow::anyhow!("invalid barrier value"))?;
        out.push(Observation {
            cluster: MATTER,
            attr,
            value: v.map(i64::from),
            received: raw.received,
        });
    }
    Ok(out)
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    observe(radio, directory, &member, peer, seq, until, other).await
}

/// Go To Percent (0x00) or Stop (0x01).
fn frame(percent: Option<u8>) -> Vec<u8> {
    match percent {
        Some(p) => vec![0x01, 0, 0x00, p],
        None => vec![0x01, 0, 0x01],
    }
}

/// Move to `percent` open (0 or 100), or stop; then the target the barrier
/// took and its state read back.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    percent: Option<u8>,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    ensure!(percent.is_none_or(|p| p == 0 || p == 100), "a barrier goes fully open or closed");
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let accepted = command_ack(
        radio,
        directory,
        &member,
        peer,
        CLUSTER,
        &mut frame(percent),
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let mut out = vec![Observation {
        cluster: MATTER,
        attr: 4,
        value: percent.map(|p| if p == 0 { FULLY_CLOSED } else { FULLY_OPENED }.into()),
        received: accepted,
    }];
    out.extend(observe(radio, directory, &member, peer, seq, until, other).await?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barrier_reports_become_closure_state() {
        // Opening at 40%, then stopped fully open.
        let moving = [0x18, 1, 0x0a, 1, 0, ENUM8, 2, 0x0a, 0, UINT8, 40];
        assert_eq!(
            reports(6, &moving),
            vec![((6, 0x0104, 1), Some(1)), ((6, 0x0104, 3), Some(2))]
        );
        let stopped = [0x18, 2, 0x0a, 1, 0, ENUM8, 0, 0x0a, 0, UINT8, 100];
        assert_eq!(
            reports(6, &stopped),
            vec![
                ((6, 0x0104, 1), Some(0)),
                ((6, 0x0104, 4), None),
                ((6, 0x0104, 3), Some(1))
            ]
        );
        assert_eq!(value(POSITION, UINT8, &[0xFF]), Some((3, None)));
        assert_eq!(frame(Some(100)), [1, 0, 0, 100]);
        assert_eq!(frame(None), [1, 0, 1]);
    }
}
