//! A zone class and occupancy technology must be read from this endpoint.
use anyhow::{Result, ensure};
use ember_coordinator::interview_log::{AttributeResult, InterviewReport, Observation};
use matter_frontend::{Kind, Technology};
use zigbee_devices::{Endpoint, ias};

pub fn type_code(report: &InterviewReport, ep: &Endpoint<'_>, cluster: u16) -> Result<Option<u16>> {
    if !(1..=240).contains(&ep.id)
        || !matches!(ep.profile, 0x0104 | 0xc05e)
        || !ep.servers.contains(&cluster)
    {
        return Ok(None);
    }
    let mut proof = None;
    for entry in &report.entries {
        let Observation::Attribute {
            endpoint,
            cluster: observed,
            attribute: 1,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } = &entry.observation
        else {
            continue;
        };
        if *endpoint != ep.id || *observed != cluster {
            continue;
        }
        let raw = match (cluster, *data_type, bytes.as_slice()) {
            (ias::CLUSTER, 0x31, [lo, hi]) => u16::from_le_bytes([*lo, *hi]),
            (0x0406, 0x30, [v]) => u16::from(*v),
            _ => continue,
        };
        ensure!(
            proof.replace(raw).is_none_or(|v| v == raw),
            "conflicting detector types in one interview"
        );
    }
    Ok(proof)
}

pub fn classify(report: &InterviewReport, ep: &Endpoint<'_>, cluster: u16) -> Result<Option<Kind>> {
    let proof = type_code(report, ep, cluster)?;
    Ok(match cluster {
        ias::CLUSTER => match proof.and_then(ias::Kind::from_type) {
            Some(ias::Kind::Contact) => Some(Kind::Contact),
            Some(ias::Kind::Water) => Some(Kind::WaterLeak),
            Some(ias::Kind::Fire) => Some(Kind::SmokeAlarm),
            Some(ias::Kind::CarbonMonoxide) => Some(Kind::CoAlarm),
            _ => None,
        },
        0x0406 => proof.and_then(|v| {
            Some(Kind::Occupancy(match v {
                0 => Technology::Pir,
                1 => Technology::Ultrasonic,
                2 => Technology::PirAndUltrasonic,
                3 => Technology::PhysicalContact,
                _ => return None,
            }))
        }),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn report(cluster: u16, values: &[(u8, u8, Vec<u8>)]) -> InterviewReport {
        InterviewReport {
            finished: true,
            entries: values
                .iter()
                .map(|(endpoint, data_type, bytes)| Entry {
                    unix_ms: 0,
                    observation: Observation::Attribute {
                        sequence: 1,
                        endpoint: *endpoint,
                        cluster,
                        attribute: 1,
                        result: AttributeResult::Value {
                            data_type: *data_type,
                            bytes: bytes.clone(),
                        },
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn detector_identity_requires_a_typed_value_on_the_declared_endpoint() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[ias::CLUSTER],
            clients: &[],
        };
        for values in [
            vec![],
            vec![(2, 0x31, vec![0x15, 0])],
            vec![(1, 0x21, vec![0x15, 0])],
            vec![(1, 0x31, vec![0x2d, 0])],
        ] {
            assert_eq!(
                classify(&report(ias::CLUSTER, &values), &ep, ias::CLUSTER)?,
                None
            );
        }
        let proof = report(ias::CLUSTER, &[(1, 0x31, vec![0x15, 0])]);
        assert_eq!(classify(&proof, &ep, ias::CLUSTER)?, Some(Kind::Contact));
        for (zone, kind) in [(0x28, Kind::SmokeAlarm), (0x2b, Kind::CoAlarm)] {
            let proof = report(ias::CLUSTER, &[(1, 0x31, vec![zone, 0])]);
            assert_eq!(classify(&proof, &ep, ias::CLUSTER)?, Some(kind));
        }
        assert_eq!(
            classify(
                &proof,
                &Endpoint {
                    servers: &[],
                    clients: &[ias::CLUSTER],
                    ..ep
                },
                ias::CLUSTER
            )?,
            None
        );
        assert!(
            classify(
                &report(
                    ias::CLUSTER,
                    &[(1, 0x31, vec![0x15, 0]), (1, 0x31, vec![0x2a, 0])]
                ),
                &ep,
                ias::CLUSTER
            )
            .is_err()
        );
        Ok(())
    }
}
