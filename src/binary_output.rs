//! A Binary Output or Value (ZCL 3.14.6, 3.14.7) as an On/Off Plug-in Unit:
//! its PresentValue is OnOff. Only a PresentValue the interview found
//! writable and in service is served, because On/Off always accepts On and
//! Off. Toggle reads PresentValue and writes its opposite. Polarity needs no
//! handling: PresentValue is the logical state (ZCL 3.14.11.13).
//!
//! Not carried over: the priority array and RelinquishDefault (a write is
//! at the default priority), MinimumOn/OffTime (the device enforces them and
//! the readback shows what it did), and OutOfService taken during service
//! (a later write fails as the device refuses or ignores it, and the
//! readback shows that).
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
use matter_frontend::PowerCommand;
use std::time::Instant;
use zigbee_devices::{Endpoint, basic_io::Channel};
use zigbee_zcl::{Direction, Frame, foundation::Payload};

pub const OUTPUT: u16 = 0x0010;
pub const VALUE: u16 = 0x0011;
const PRESENT: u16 = zigbee_devices::basic_io::PRESENT;
const BOOL: u8 = 0x10;

/// The settable binary server on `ep`, Binary Output first.
pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<u16> {
    if ep.profile != 0x0104 {
        return None;
    }
    [OUTPUT, VALUE].into_iter().find(|&cluster| {
        if !ep.servers.contains(&cluster) {
            return false;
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
            Interviewed::AttributeAccess { endpoint, cluster: c, attribute: PRESENT, data_type, access }
                if *endpoint == ep.id && *c == cluster =>
            {
                Some((*data_type, *access))
            }
            _ => None,
        });
        Channel::resolve(cluster, access, attribute).is_some_and(|c| c.layout.writable)
    })
}

fn on(data_type: u8, bytes: &[u8]) -> Option<i32> {
    match (data_type, bytes) {
        (BOOL, [v @ 0..=1]) => Some(i32::from(*v)),
        _ => None,
    }
}

pub fn reports(endpoint: u16, body: &[u8]) -> Vec<(matter_frontend::AttributePath, Option<i32>)> {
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
        .filter(|a| a.id == PRESENT && a.value.data_type().id() == BOOL)
        .map(|a| ((endpoint, 6, 0), on(BOOL, a.value.as_bytes())))
        .collect()
}

pub async fn read(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    (peer, cluster): ((u64, u8), u16),
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<Vec<Observation>> {
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let raw =
        read_attr(radio, directory, &member, peer, (cluster, PRESENT, BOOL), seq, until, other)
            .await?;
    Ok(vec![Observation {
        cluster: 6,
        attr: 0,
        value: on(BOOL, &raw.value).map(i64::from),
        received: raw.received,
    }])
}

/// Write PresentValue, then read it back. Toggle writes the opposite of
/// what the device holds now.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    (peer, cluster): ((u64, u8), u16),
    op: PowerCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Vec<Observation>> {
    let wanted = match op {
        PowerCommand::On => true,
        PowerCommand::Off => false,
        PowerCommand::Toggle => {
            let now = read(radio, directory, (peer, cluster), seq, until, other).await?;
            match now[0].value {
                Some(v) => v == 0,
                None => anyhow::bail!("binary output holds no valid PresentValue to toggle"),
            }
        }
    };
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    write_attr(
        radio,
        directory,
        &member,
        peer,
        (cluster, PRESENT, BOOL),
        &[u8::from(wanted)],
        seq,
        until,
        other,
        mutation,
    )
    .await?;
    let observed = read(radio, directory, (peer, cluster), seq, until, other).await?;
    ensure!(
        observed[0].value == Some(i64::from(wanted)),
        "device did not confirm PresentValue"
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
    fn report(cluster: u16, writable: bool, out_of_service: bool) -> InterviewReport {
        InterviewReport {
            finished: true,
            entries: vec![
                value(cluster, PRESENT, BOOL, &[1]),
                value(cluster, 0x51, BOOL, &[u8::from(out_of_service)]),
                entry(Interviewed::AttributeAccess {
                    endpoint: 1,
                    cluster,
                    attribute: PRESENT,
                    data_type: BOOL,
                    access: if writable { 7 } else { 5 },
                }),
            ],
        }
    }

    #[test]
    fn only_a_writable_in_service_output_is_served() {
        let servers = [0, OUTPUT];
        let ep = Endpoint { id: 1, profile: 0x0104, servers: &servers, clients: &[] };
        assert_eq!(classify(&report(OUTPUT, true, false), &ep), Some(OUTPUT));
        assert_eq!(classify(&report(OUTPUT, false, false), &ep), None);
        assert_eq!(classify(&report(OUTPUT, true, true), &ep), None);
        let servers = [0, 0x000F];
        let input = Endpoint { id: 1, profile: 0x0104, servers: &servers, clients: &[] };
        assert_eq!(classify(&report(0x000F, true, false), &input), None);
        let servers = [VALUE];
        let value_ep = Endpoint { id: 1, profile: 0x0104, servers: &servers, clients: &[] };
        assert_eq!(classify(&report(VALUE, true, false), &value_ep), Some(VALUE));
    }

    #[test]
    fn present_value_reports_are_on_off() {
        // Report Attributes: PresentValue bool true.
        let body = [0x18, 1, 0x0a, 0x55, 0x00, BOOL, 1];
        assert_eq!(reports(4, &body), vec![((4, 6, 0), Some(1))]);
        let body = [0x18, 1, 0x0a, 0x55, 0x00, BOOL, 0xff];
        assert_eq!(reports(4, &body), vec![((4, 6, 0), None)]);
    }
}
