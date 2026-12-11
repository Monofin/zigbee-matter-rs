//! ZCL Power Configuration source 1. Voltage is in 100 mV and percentage in half-percent units.
//! Replacement applies only with the separate user-replaceable-primary installation assertion.
//! A device that reports only a percentage gets a percentage-only Power Source.
use anyhow::{Result, ensure};
use ember_coordinator::interview_log::{AttributeResult, InterviewReport, Observation};
use matter_frontend::{Battery, PrimaryCell};
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

/// Explicit installation metadata; cell chemistry does not prove user access.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Installation {
    UserReplaceablePrimary,
    /// The device's only power source is a battery whose cell, quantity and
    /// alarm are unknown; only the reported percentage is projected.
    ReportedPercentage,
}

pub const CLUSTER: u16 = 1;

pub fn classify(
    report: &InterviewReport,
    ep: &Endpoint<'_>,
    installation: Installation,
) -> Result<Option<Battery>> {
    if !report.finished
        || !(1..=240).contains(&ep.id)
        || !matches!(ep.profile, 0x104 | 0xc05e)
        || !ep.servers.contains(&CLUSTER)
    {
        return Ok(None);
    }
    let mut observed = std::collections::BTreeMap::new();
    for entry in &report.entries {
        if let Observation::Attribute {
            endpoint,
            cluster,
            attribute,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } = &entry.observation
        {
            if *endpoint == ep.id && ((*cluster == 0 && *attribute == 7) || *cluster == CLUSTER) {
                let key = (*cluster, *attribute);
                let value = (*data_type, bytes.as_slice());
                if let Some(previous) = observed.insert(key, value) {
                    ensure!(
                        previous == value,
                        "conflicting battery evidence in interview"
                    );
                }
            }
        }
    }
    // This version describes one primary source, not a mains device with a backup battery.
    if observed.get(&(0, 7)) != Some(&(0x30, &[3][..])) {
        return Ok(None);
    }
    if let Installation::ReportedPercentage = installation {
        let percentage = matches!(observed.get(&(1, 0x21)), Some((0x20, [_])));
        return Ok(percentage.then(Battery::reported_percentage));
    }
    let cell = match observed.get(&(1, 0x31)) {
        Some((0x30, [3])) => PrimaryCell::Aa,
        Some((0x30, [4])) => PrimaryCell::Aaa,
        Some((0x30, [5])) => PrimaryCell::C,
        Some((0x30, [6])) => PrimaryCell::D,
        Some((0x30, [7])) => PrimaryCell::Cr2,
        Some((0x30, [8])) => PrimaryCell::Cr123a,
        _ => return Ok(None),
    };
    let quantity = match observed.get(&(1, 0x33)) {
        Some((0x20, [value @ 1..=254])) => *value,
        _ => return Ok(None),
    };
    // A percentage alone does not establish a low-battery alarm.
    if !matches!(observed.get(&(1, 0x3e)), Some((0x1b, [_, _, _, _]))) {
        return Ok(None);
    }
    if !matches!(observed.get(&(1, 0x35)), Some((0x18, [mask])) if mask & 1 != 0) {
        return Ok(None);
    }
    let valid = |attr| matches!(observed.get(&(1, attr)), Some((0x20, [_])));
    let battery = Battery {
        cell,
        quantity,
        voltage: valid(0x20),
        percentage: valid(0x21),
    };
    Ok(battery.valid().then_some(battery))
}

pub fn reports(
    endpoint: u16,
    battery: Battery,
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
    let mut values = Vec::new();
    for attr in attrs {
        let ty = attr.value.data_type().id();
        let bytes = attr.value.as_bytes();
        match (attr.id, ty, bytes) {
            (0x20, 0x20, [raw]) if battery.voltage => values.push((
                (endpoint, 0x2f, 11),
                (*raw != 255).then_some(i32::from(*raw) * 100),
            )),
            (0x21, 0x20, [raw @ 0..=200]) if battery.percentage => {
                values.push(((endpoint, 0x2f, 12), Some(i32::from(*raw))))
            }
            (0x21, 0x20, [255]) if battery.percentage => values.push(((endpoint, 0x2f, 12), None)),
            (0x3e, 0x1b, [a, b, c, d]) => {
                let state = u32::from_le_bytes([*a, *b, *c, *d]);
                let low = state & 0xf;
                let charge = if low & 1 != 0 {
                    2
                } else if low != 0 {
                    1
                } else {
                    0
                };
                values.push(((endpoint, 0x2f, 14), Some(charge)));
                values.push(((endpoint, 0x2f, 15), Some(i32::from(low & 1 != 0))));
            }
            _ => (),
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::Installation::{ReportedPercentage, UserReplaceablePrimary};
    use super::*;
    fn evidence() -> InterviewReport {
        use ember_coordinator::interview_log::Entry;
        InterviewReport {
            finished: true,
            entries: [
                (0, 7, 0x30, vec![3]),
                (1, 0x31, 0x30, vec![7]),
                (1, 0x33, 0x20, vec![1]),
                (1, 0x35, 0x18, vec![1]),
                (1, 0x3e, 0x1b, vec![0; 4]),
                (1, 0x21, 0x20, vec![255]),
            ]
            .into_iter()
            .map(|(cluster, attribute, data_type, bytes)| Entry {
                unix_ms: 0,
                observation: Observation::Attribute {
                    sequence: 1,
                    endpoint: 1,
                    cluster,
                    attribute,
                    result: AttributeResult::Value { data_type, bytes },
                },
            })
            .collect(),
        }
    }
    #[test]
    fn profile_requires_typed_single_source_evidence_without_inventing_instruments() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[],
        };
        let proof = evidence();
        let battery = classify(&proof, &ep, UserReplaceablePrimary)?.expect("complete evidence");
        assert!(battery.percentage);
        assert!(!battery.voltage);
        for index in 0..proof.entries.len() {
            let mut incomplete = evidence();
            incomplete.entries.remove(index);
            assert_eq!(classify(&incomplete, &ep, UserReplaceablePrimary)?, None, "missing entry {index}");
        }
        for index in 0..proof.entries.len() {
            let mut incorrect = evidence();
            if let Observation::Attribute { endpoint, .. } =
                &mut incorrect.entries[index].observation
            {
                *endpoint = 2;
            }
            assert_eq!(classify(&incorrect, &ep, UserReplaceablePrimary)?, None);
        }
        for (index, ty, raw) in [
            (0, 0x30, vec![1]),
            (1, 0x30, vec![2]),
            (2, 0x20, vec![0]),
            (3, 0x18, vec![2]),
            (4, 0x23, vec![0; 4]),
            (5, 0x21, vec![100, 0]),
        ] {
            let mut incorrect = evidence();
            if let Observation::Attribute { result, .. } = &mut incorrect.entries[index].observation
            {
                *result = AttributeResult::Value {
                    data_type: ty,
                    bytes: raw,
                };
            }
            assert_eq!(classify(&incorrect, &ep, UserReplaceablePrimary)?, None);
        }
        let mut conflict = evidence();
        let mut extra = evidence().entries.remove(1);
        if let Observation::Attribute {
            result: AttributeResult::Value { bytes, .. },
            ..
        } = &mut extra.observation
        {
            bytes[0] = 8;
        }
        conflict.entries.push(extra);
        assert!(classify(&conflict, &ep, UserReplaceablePrimary).is_err());
        Ok(())
    }
    #[test]
    fn percentage_only_device_needs_battery_source_and_typed_percentage() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[],
        };
        // A SONOFF SWV: cell, quantity and alarm attributes are unsupported.
        let percent_only = || {
            let mut report = evidence();
            report.entries.retain(|entry| {
                !matches!(entry.observation, Observation::Attribute { cluster: 1, attribute, .. } if attribute != 0x21)
            });
            report
        };
        let report = percent_only();
        assert_eq!(classify(&report, &ep, UserReplaceablePrimary)?, None);
        assert_eq!(
            classify(&report, &ep, ReportedPercentage)?,
            Some(Battery::reported_percentage())
        );
        for index in 0..report.entries.len() {
            let mut incomplete = percent_only();
            incomplete.entries.remove(index);
            assert_eq!(classify(&incomplete, &ep, ReportedPercentage)?, None);
        }
        let mut mains = report;
        if let Observation::Attribute { result, .. } = &mut mains.entries[0].observation {
            *result = AttributeResult::Value {
                data_type: 0x30,
                bytes: vec![1],
            };
        }
        assert_eq!(classify(&mains, &ep, ReportedPercentage)?, None);
        let ep = Endpoint {
            servers: &[0],
            ..ep
        };
        assert_eq!(classify(&evidence(), &ep, ReportedPercentage)?, None);
        Ok(())
    }
    #[test]
    fn standard_primary_sizes_share_units_without_claiming_chemistry() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[],
        };
        for (size, cell) in [
            (3, PrimaryCell::Aa),
            (4, PrimaryCell::Aaa),
            (5, PrimaryCell::C),
            (6, PrimaryCell::D),
            (7, PrimaryCell::Cr2),
            (8, PrimaryCell::Cr123a),
        ] {
            let mut report = evidence();
            if let Observation::Attribute { result, .. } = &mut report.entries[1].observation {
                *result = AttributeResult::Value {
                    data_type: 0x30,
                    bytes: vec![size],
                };
            }
            assert_eq!(classify(&report, &ep, UserReplaceablePrimary)?.unwrap().cell, cell);
        }
        Ok(())
    }
    #[test]
    fn reports_keep_wire_units_unknowns_and_source_one_alarm_separate() {
        let b = Battery {
            cell: PrimaryCell::Cr2,
            quantity: 1,
            voltage: true,
            percentage: true,
        };
        let frame = [
            0x18, 1, 0x0a, 0x20, 0, 0x20, 30, 0x21, 0, 0x20, 99, 0x3e, 0, 0x1b, 0, 4, 0, 0,
        ];
        assert_eq!(
            reports(7, b, &frame),
            vec![
                ((7, 0x2f, 11), Some(3000)),
                ((7, 0x2f, 12), Some(99)),
                ((7, 0x2f, 14), Some(0)),
                ((7, 0x2f, 15), Some(0))
            ]
        );
        assert_eq!(
            reports(7, b, &[0x18, 1, 0x0a, 0x21, 0, 0x20, 255]),
            vec![((7, 0x2f, 12), None)]
        );
        assert!(reports(7, b, &[0x18, 1, 0x0a, 0x21, 0, 0x20, 201]).is_empty());
        assert!(reports(7, b, &[0x18, 1, 0x0a, 0x21, 0, 0x21, 99, 0]).is_empty());
        for (bits, charge, replacement) in [(1, 2, 1), (2, 1, 0), (8, 1, 0), (9, 2, 1)] {
            assert_eq!(
                reports(7, b, &[0x18, 1, 0x0a, 0x3e, 0, 0x1b, bits, 0, 0, 0]),
                vec![
                    ((7, 0x2f, 14), Some(charge)),
                    ((7, 0x2f, 15), Some(replacement))
                ]
            );
        }
    }
}
