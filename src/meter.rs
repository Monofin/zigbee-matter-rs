//! Read the ratio, unit and sample in one correlated transaction. All operands
//! belong to one verified radio membership. No ratio survives a failed read.
use anyhow::Result;
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
};
use matter_frontend::{Accuracy, ElectricalQuantity, Kind, PowerMode};
use std::{collections::BTreeMap, time::Instant};
use zigbee_devices::{
    Endpoint,
    metering::{ELECTRICAL_MEASUREMENT, METERING, Meter},
};
use zigbee_zcl::{Frame, attributes::Status, foundation::Payload};

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    A,
    B,
    C,
}
impl Phase {
    pub fn secondary(self) -> Option<Self> {
        (self != Self::A).then_some(self)
    }
}

#[derive(Clone, Copy)]
pub struct Probe {
    pub peer: (u64, u8),
    pub cluster: u16,
    pub limits: Accuracy,
    pub output: (u32, u32),
    attrs: &'static [u16],
    dc: bool,
}

impl Probe {
    pub fn new(kind: Kind, ieee: u64, ep: &Endpoint<'_>, phase: Phase) -> Option<Self> {
        let (output, limits) = kind.meter()?;
        let declared = Meter::standard(ep)?;
        let dc = matches!(kind, Kind::ElectricalMeasurement(m) if m.power_mode == PowerMode::Dc);
        let (cluster, attrs): (u16, &'static [u16]) = match kind {
            Kind::AcActivePower(_) => (ELECTRICAL_MEASUREMENT, &[0x604, 0x605, 0x50b]),
            Kind::ElectricalMeasurement(m) => (
                ELECTRICAL_MEASUREMENT,
                if dc {
                    if phase != Phase::A {
                        return None;
                    }
                    match m.quantity {
                        ElectricalQuantity::Voltage => &[0, 0x200, 0x201, 0x100],
                        ElectricalQuantity::ActiveCurrent => &[0, 0x202, 0x203, 0x103],
                        ElectricalQuantity::ActivePower => &[0, 0x204, 0x205, 0x106],
                        _ => return None,
                    }
                } else {
                    match m.quantity {
                        // A declared AC Voltage/ActiveCurrent needs a source with
                        // established semantics; do not relabel RMSCurrent or
                        // RMSVoltage merely because the output units match.
                        ElectricalQuantity::Voltage | ElectricalQuantity::ActiveCurrent => {
                            return None;
                        }
                        ElectricalQuantity::ActivePower => &[0x604, 0x605, 0x50b],
                        ElectricalQuantity::ReactivePower => &[0x604, 0x605, 0x50e],
                        ElectricalQuantity::ApparentPower => &[0x604, 0x605, 0x50f],
                        ElectricalQuantity::RmsVoltage => &[0x600, 0x601, 0x505],
                        ElectricalQuantity::RmsCurrent => &[0x602, 0x603, 0x508],
                        ElectricalQuantity::Frequency => &[0x400, 0x401, 0x300],
                        ElectricalQuantity::PowerFactor => &[0x510],
                    }
                },
            ),
            Kind::CumulativeImportedEnergy(_) => (METERING, &[0x300, 0x301, 0x302, 0]),
            Kind::CumulativeExportedEnergy(_) => (METERING, &[0x300, 0x301, 0x302, 1]),
            _ => return None,
        };
        let attrs: &'static [u16] = match phase {
            Phase::A => attrs,
            phase => match (output, phase) {
                ((0x90, 8), Phase::B) => &[0x604, 0x605, 0x90b],
                ((0x90, 9), Phase::B) => &[0x604, 0x605, 0x90e],
                ((0x90, 10), Phase::B) => &[0x604, 0x605, 0x90f],
                ((0x90, 11), Phase::B) => &[0x600, 0x601, 0x905],
                ((0x90, 12), Phase::B) => &[0x602, 0x603, 0x908],
                ((0x90, 17), Phase::B) => &[0x910],
                ((0x90, 8), Phase::C) => &[0x604, 0x605, 0xa0b],
                ((0x90, 9), Phase::C) => &[0x604, 0x605, 0xa0e],
                ((0x90, 10), Phase::C) => &[0x604, 0x605, 0xa0f],
                ((0x90, 11), Phase::C) => &[0x600, 0x601, 0xa05],
                ((0x90, 12), Phase::C) => &[0x602, 0x603, 0xa08],
                ((0x90, 17), Phase::C) => &[0xa10],
                _ => return None,
            },
        };
        let valid_server = if cluster == METERING {
            declared.supports_delivered_kwh() && limits.minimum == 0
        } else {
            declared.supports_watts()
        };
        (valid_server
            && limits.valid()
            && (output != (0x90, 17) || limits.minimum >= -10_000 && limits.maximum <= 10_000)
            && (output != (0x90, 14) || limits.minimum >= 0 && limits.maximum <= 1_000_000))
            .then_some(Self {
                peer: (ieee, ep.id),
                cluster,
                limits,
                output,
                attrs,
                dc,
            })
    }
    fn attrs(self) -> &'static [u16] {
        self.attrs
    }
    pub fn relevant(self, report: &Report) -> bool {
        if report.ieee != self.peer.0
            || report.endpoint != self.peer.1
            || report.destination != 1
            || report.cluster != self.cluster
        {
            return false;
        }
        let Ok(frame) = Frame::decode(&report.body) else {
            return false;
        };
        if frame.header.direction != zigbee_zcl::Direction::ServerToClient
            || frame.header.manufacturer.is_some()
        {
            return false;
        }
        matches!(Payload::decode(frame),Ok(Payload::ReportAttributes(v)) if v.iter().any(|a|self.attrs().contains(&a.id)))
    }
    pub async fn read(
        self,
        radio: &mut Ezsp<'_>,
        directory: &mut Directory,
        seq: &mut u8,
        until: Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
    ) -> Result<crate::observed::Reply<Option<i64>>> {
        let zcl = request(self, self.attrs(), radio, directory, seq, until, other).await?;
        Ok(zcl.map(|zcl| self.decode(&zcl)))
    }
    /// The shared response names every operand of this probe.
    fn answered(self, zcl: &[u8]) -> bool {
        let Ok(frame) = Frame::decode(zcl) else {
            return false;
        };
        let Ok(Payload::ReadAttributesResponse(values)) = Payload::decode(frame) else {
            return false;
        };
        self.attrs()
            .iter()
            .all(|attr| values.iter().any(|r| r.id == *attr))
    }
    fn decode(self, zcl: &[u8]) -> Option<i64> {
        self.decode_fields(zcl, false)
    }
    /// `shared` ignores the operands of other probes read in the same transaction.
    fn decode_fields(self, zcl: &[u8], shared: bool) -> Option<i64> {
        let Payload::ReadAttributesResponse(values) =
            Payload::decode(Frame::decode(zcl).ok()?).ok()?
        else {
            return None;
        };
        let mut fields = BTreeMap::new();
        for r in values {
            if shared && !self.attrs().contains(&r.id) {
                continue;
            }
            let Status::Success(v) = r.result else {
                return None;
            };
            if fields.insert(r.id, v).is_some() {
                return None;
            }
        }
        if fields.len() != self.attrs().len() {
            return None;
        }
        let bytes = |id, ty| {
            let v = fields.get(&id)?;
            (v.data_type().id() == ty).then_some(v.as_bytes())
        };
        let unsigned = |id, ty, width| -> Option<i128> {
            let b = bytes(id, ty)?;
            if b.len() != width {
                return None;
            }
            Some(
                b.iter()
                    .enumerate()
                    .fold(0i128, |v, (i, b)| v | (i128::from(*b) << (8 * i))),
            )
        };
        let (raw, multiplier, divisor, factor) = if self.output == (0x90, 17) {
            // Zigbee's signed percent is already a ratio, not a power reading.
            // AC power multipliers/divisors do not apply to it.
            let raw = i8::from_le_bytes(bytes(self.attrs[0], 0x28)?.try_into().ok()?);
            if !(-100..=100).contains(&raw) {
                return None;
            }
            (i128::from(raw), 1, 1, 100)
        } else if self.cluster == METERING {
            if bytes(0x300, 0x30)? != [0] {
                return None;
            }
            (
                unsigned(self.attrs[3], 0x25, 6)?,
                unsigned(0x301, 0x22, 3)?,
                unsigned(0x302, 0x22, 3)?,
                1_000_000,
            )
        } else {
            let offset = usize::from(self.dc);
            if self.dc && unsigned(0, 0x1b, 4)? & 0x40 == 0 {
                return None;
            }
            let attr = self.attrs[offset + 2];
            let raw = if self.dc || matches!(self.output, (0x90, 8 | 9)) {
                let v = i16::from_le_bytes(bytes(attr, 0x29)?.try_into().ok()?);
                if v == i16::MIN {
                    return None;
                }
                i128::from(v)
            } else {
                let v = unsigned(attr, 0x21, 2)?;
                if v == 65535 {
                    return None;
                }
                v
            };
            (
                raw,
                unsigned(self.attrs[offset], 0x21, 2)?,
                unsigned(self.attrs[offset + 1], 0x21, 2)?,
                1000,
            )
        };
        if multiplier == 0 || divisor == 0 {
            return None;
        }
        let numerator = raw.checked_mul(multiplier)?.checked_mul(factor)?;
        let denominator = divisor;
        // Round to the nearest milli-unit, including negative exported power.
        let half = numerator.signum() * (denominator / 2);
        let value = i64::try_from((numerator + half) / denominator).ok()?;
        (self.limits.contains(value)
            && (self.output != (0x90, 14) || (0..=1_000_000).contains(&value)))
        .then_some(value)
    }
}

/// Eight two-byte measurements and their status fit one unfragmented reply.
const SHARED_READ_ATTRS: usize = 8;

/// Read one peer's attributes and return the response as a ZCL frame.
async fn request(
    probe: Probe,
    attrs: &[u16],
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Result<crate::observed::Reply<Vec<u8>>> {
    let member = crate::controls::resolve(radio, directory, probe.peer.0, seq, until, other)
        .await?;
    let mut request = vec![0x10, 0, 0];
    for attr in attrs {
        request.extend(attr.to_le_bytes())
    }
    let raw = crate::controls::exchange(
        radio,
        directory,
        &member,
        probe.peer,
        probe.cluster,
        &mut request,
        1,
        seq,
        until,
        other,
    )
    .await?;
    Ok(raw.map(|value| {
        let mut zcl = vec![0x18, 0, 1];
        zcl.extend(value);
        zcl
    }))
}

/// Pack whole probes into reads of at most `SHARED_READ_ATTRS` distinct attributes.
fn plan(probes: &[Probe]) -> Vec<(Vec<usize>, Vec<u16>)> {
    let mut reads: Vec<(Vec<usize>, Vec<u16>)> = Vec::new();
    for (i, probe) in probes.iter().enumerate() {
        let fits = reads.last().is_some_and(|(_, attrs)| {
            attrs.len() + probe.attrs().iter().filter(|a| !attrs.contains(a)).count()
                <= SHARED_READ_ATTRS
        });
        if !fits {
            reads.push(Default::default());
        }
        let (members, attrs) = reads.last_mut().expect("a read was just opened");
        members.push(i);
        for attr in probe.attrs() {
            if !attrs.contains(attr) {
                attrs.push(*attr);
            }
        }
    }
    reads
}

/// One report queues every quantity of a meter. Reading each one alone spends a
/// transaction number and a radio round trip per quantity, and at one report a
/// second that exhausts the 256 numbers held for late replies. Probes of one
/// peer and cluster share reads instead. Each probe still takes all its operands
/// from one response. A probe that a shared reply leaves out, for example
/// because the device truncated it, is read again alone, so truncation is
/// never mistaken for a missing operand.
pub async fn read_shared(
    probes: &[Probe],
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
) -> Vec<Result<crate::observed::Reply<Option<i64>>>> {
    let mut results: Vec<_> = probes.iter().map(|_| None).collect();
    for (members, attrs) in plan(probes) {
        let lead = probes[members[0]];
        debug_assert!(
            members
                .iter()
                .all(|&i| probes[i].peer == lead.peer && probes[i].cluster == lead.cluster)
        );
        if members.len() == 1 {
            results[members[0]] = Some(lead.read(radio, directory, seq, until, other).await);
            continue;
        }
        match request(lead, &attrs, radio, directory, seq, until, other).await {
            Ok(zcl) => {
                for i in members {
                    let probe = probes[i];
                    results[i] = Some(if probe.answered(&zcl.value) {
                        Ok(crate::observed::Reply {
                            value: probe.decode_fields(&zcl.value, true),
                            received: zcl.received,
                        })
                    } else {
                        probe.read(radio, directory, seq, until, other).await
                    });
                }
            }
            Err(error) => {
                for i in members {
                    results[i] = Some(Err(anyhow::anyhow!("{error:#}")));
                }
            }
        }
    }
    results
        .into_iter()
        .map(|r| r.expect("every probe belongs to one read"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use matter_frontend::ElectricalMeasurement;

    fn power(quantity: ElectricalQuantity, phase: Phase) -> Probe {
        let frequency = quantity == ElectricalQuantity::Frequency;
        let factor = quantity == ElectricalQuantity::PowerFactor;
        Probe::new(
            Kind::ElectricalMeasurement(ElectricalMeasurement {
                quantity,
                power_mode: PowerMode::Ac,
                accuracy: Accuracy {
                    minimum: if frequency {
                        0
                    } else if factor {
                        -10_000
                    } else {
                        -5_000_000_000
                    },
                    maximum: if frequency {
                        1_000_000
                    } else if factor {
                        10_000
                    } else {
                        5_000_000_000
                    },
                    fixed_max: 10,
                },
            }),
            1,
            &Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[ELECTRICAL_MEASUREMENT],
                clients: &[],
            },
            phase,
        )
        .unwrap()
    }
    fn response(fields: &[(u16, u8, Vec<u8>)]) -> Vec<u8> {
        let mut bytes = vec![0x18, 1, 1];
        for (id, ty, value) in fields {
            bytes.extend(id.to_le_bytes());
            bytes.extend([0, *ty]);
            bytes.extend(value);
        }
        bytes
    }
    fn electrical(
        sample: u16,
        ty: u8,
        raw: u16,
        multiplier: u16,
        divisor: u16,
        ratio: u16,
    ) -> Vec<(u16, u8, Vec<u8>)> {
        vec![
            (ratio, 0x21, multiplier.to_le_bytes().to_vec()),
            (ratio + 1, 0x21, divisor.to_le_bytes().to_vec()),
            (sample, ty, raw.to_le_bytes().to_vec()),
        ]
    }

    #[test]
    fn shared_reads_keep_each_probe_whole_and_ignore_other_probes_operands() {
        use ElectricalQuantity::*;
        let probes: Vec<_> = [Phase::A, Phase::B, Phase::C]
            .into_iter()
            .flat_map(|phase| {
                [
                    ActivePower,
                    ReactivePower,
                    ApparentPower,
                    RmsVoltage,
                    RmsCurrent,
                ]
                .map(|quantity| power(quantity, phase))
            })
            .collect();
        let reads = plan(&probes);
        assert!(reads.len() < probes.len() / 2, "{} reads", reads.len());
        let mut seen: Vec<usize> = reads.iter().flat_map(|(m, _)| m.clone()).collect();
        seen.sort();
        assert_eq!(seen, (0..probes.len()).collect::<Vec<_>>());
        for (members, attrs) in &reads {
            assert!(attrs.len() <= SHARED_READ_ATTRS);
            for &i in members {
                assert!(probes[i].attrs().iter().all(|a| attrs.contains(a)));
            }
        }
        let active = power(ActivePower, Phase::A);
        let voltage = power(RmsVoltage, Phase::A);
        let mut fields = electrical(0x50b, 0x29, 20, 3, 4, 0x604);
        fields.extend(electrical(0x505, 0x21, 230, 1, 10, 0x600));
        let zcl = response(&fields);
        assert!(active.answered(&zcl) && voltage.answered(&zcl));
        assert_eq!(active.decode_fields(&zcl, true), Some(15000));
        assert_eq!(voltage.decode_fields(&zcl, true), Some(23000));
        assert_eq!(
            active.decode(&zcl),
            None,
            "a lone read still rejects extras"
        );
        let truncated = response(&fields[..4]);
        assert!(active.answered(&truncated));
        assert!(
            !voltage.answered(&truncated),
            "truncation must trigger a lone read"
        );
    }

    #[test]
    fn every_phase_uses_its_own_sample_and_the_matching_shared_ratio() {
        use ElectricalQuantity::*;
        for (phase, offset) in [(Phase::A, 0), (Phase::B, 0x400), (Phase::C, 0x500)] {
            for (quantity, sample, ratio, ty) in [
                (ActivePower, 0x50b, 0x604, 0x29),
                (ReactivePower, 0x50e, 0x604, 0x29),
                (ApparentPower, 0x50f, 0x604, 0x21),
                (RmsVoltage, 0x505, 0x600, 0x21),
                (RmsCurrent, 0x508, 0x602, 0x21),
            ] {
                let probe = power(quantity, phase);
                let fields = electrical(sample + offset, ty, 20, 3, 4, ratio);
                assert_eq!(probe.decode(&response(&fields)), Some(15000));
                let mut wrong = fields.clone();
                wrong[2].0 = if phase == Phase::A {
                    sample + 0x400
                } else {
                    sample
                };
                assert_eq!(
                    probe.decode(&response(&wrong)),
                    None,
                    "cross-phase sample accepted"
                );
                wrong = fields.clone();
                wrong[2].1 = if ty == 0x29 { 0x21 } else { 0x29 };
                assert_eq!(
                    probe.decode(&response(&wrong)),
                    None,
                    "wrong signedness accepted"
                );
                wrong = fields;
                wrong[0].0 = 0x404;
                assert_eq!(
                    probe.decode(&response(&wrong)),
                    None,
                    "unrelated scale accepted"
                );
            }
        }
    }

    #[test]
    fn dc_quantities_require_dc_capability_and_their_own_signed_scaled_sample() {
        let legacy: ElectricalMeasurement = serde_json::from_str(
            r#"{"quantity":"active_power","accuracy":{"minimum":-1,"maximum":1,"fixed_max":0}}"#,
        )
        .unwrap();
        assert_eq!(legacy.power_mode, PowerMode::Ac);
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[ELECTRICAL_MEASUREMENT],
            clients: &[],
        };
        for (quantity, ratio, sample) in [
            (ElectricalQuantity::Voltage, 0x200, 0x100),
            (ElectricalQuantity::ActiveCurrent, 0x202, 0x103),
            (ElectricalQuantity::ActivePower, 0x204, 0x106),
        ] {
            let m = ElectricalMeasurement {
                quantity,
                power_mode: PowerMode::Dc,
                accuracy: Accuracy {
                    minimum: -1_000_000,
                    maximum: 1_000_000,
                    fixed_max: 1,
                },
            };
            let probe = Probe::new(Kind::ElectricalMeasurement(m), 1, &ep, Phase::A).unwrap();
            assert!(Probe::new(Kind::ElectricalMeasurement(m), 1, &ep, Phase::B).is_none());
            let mut fields = electrical(sample, 0x29, (-45i16) as u16, 3, 2, ratio);
            fields.push((0, 0x1b, 0x40u32.to_le_bytes().to_vec()));
            assert_eq!(probe.decode(&response(&fields)), Some(-67_500));
            fields[3].2 = 0x08u32.to_le_bytes().to_vec();
            assert_eq!(
                probe.decode(&response(&fields)),
                None,
                "AC capability cannot establish DC"
            );
            fields[3].2 = 0x40u32.to_le_bytes().to_vec();
            fields[2].1 = 0x21;
            assert_eq!(
                probe.decode(&response(&fields)),
                None,
                "unsigned DC sample accepted"
            );
            fields[2].1 = 0x29;
            fields[2].2 = i16::MIN.to_le_bytes().to_vec();
            assert_eq!(
                probe.decode(&response(&fields)),
                None,
                "invalid DC sample accepted"
            );
            fields[2].2 = 45i16.to_le_bytes().to_vec();
            fields[0].0 += 0x400;
            assert_eq!(
                probe.decode(&response(&fields)),
                None,
                "AC scale substituted for DC"
            );
        }
        for quantity in [
            ElectricalQuantity::RmsVoltage,
            ElectricalQuantity::RmsCurrent,
            ElectricalQuantity::Frequency,
            ElectricalQuantity::PowerFactor,
        ] {
            let m = ElectricalMeasurement {
                quantity,
                power_mode: PowerMode::Dc,
                accuracy: Accuracy {
                    minimum: -10_000,
                    maximum: 10_000,
                    fixed_max: 1,
                },
            };
            assert!(Probe::new(Kind::ElectricalMeasurement(m), 1, &ep, Phase::A).is_none());
        }
    }

    #[test]
    fn power_factor_keeps_sign_and_phase_without_borrowing_power_scales() {
        for (phase, attribute) in [(Phase::A, 0x510), (Phase::B, 0x910), (Phase::C, 0xa10)] {
            let probe = power(ElectricalQuantity::PowerFactor, phase);
            for raw in [-100i8, -33, 0, 45, 100] {
                assert_eq!(
                    probe.decode(&response(&[(attribute, 0x28, vec![raw as u8])])),
                    Some(i64::from(raw) * 100)
                );
            }
            for raw in [-128i8, -101, 101, 127] {
                assert_eq!(
                    probe.decode(&response(&[(attribute, 0x28, vec![raw as u8])])),
                    None
                );
            }
            assert_eq!(
                probe.decode(&response(&[(attribute, 0x20, vec![100])])),
                None
            );
            assert_eq!(
                probe.decode(&response(&[
                    (attribute, 0x28, vec![100]),
                    (0x604, 0x21, vec![1, 0])
                ])),
                None
            );
            let mut invalid = Kind::ElectricalMeasurement(ElectricalMeasurement {
                quantity: ElectricalQuantity::PowerFactor,
                accuracy: probe.limits,
                power_mode: PowerMode::Ac,
            });
            if let Kind::ElectricalMeasurement(ref mut m) = invalid {
                m.accuracy.maximum = 10001;
            }
            let ep = Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[ELECTRICAL_MEASUREMENT],
                clients: &[],
            };
            assert!(Probe::new(invalid, 1, &ep, phase).is_none());
        }
    }

    #[test]
    fn failed_operands_never_reuse_a_previously_good_ratio() {
        let probe = power(ElectricalQuantity::ActivePower, Phase::A);
        let fields = electrical(0x50b, 0x29, 100, 3, 2, 0x604);
        assert_eq!(probe.decode(&response(&fields)), Some(150000));
        for index in 0..fields.len() {
            let mut missing = fields.clone();
            missing.remove(index);
            assert_eq!(probe.decode(&response(&missing)), None);
            let mut duplicate = fields.clone();
            duplicate.push(fields[index].clone());
            assert_eq!(probe.decode(&response(&duplicate)), None);
        }
        for index in [0, 1] {
            let mut zero = fields.clone();
            zero[index].2 = vec![0, 0];
            assert_eq!(probe.decode(&response(&zero)), None);
        }
        assert_eq!(
            probe.decode(&response(&electrical(0x50b, 0x29, 100, 1, 4, 0x604))),
            Some(25000)
        );
    }

    #[test]
    fn signed_half_rounding_is_symmetric_and_sentinels_remain_unknown() {
        let probe = power(ElectricalQuantity::ReactivePower, Phase::B);
        for (raw, expected) in [(1i16, 63), (-1, -63), (3, 188), (-3, -188)] {
            assert_eq!(
                probe.decode(&response(&electrical(
                    0x90e, 0x29, raw as u16, 1, 16, 0x604
                ))),
                Some(expected)
            );
        }
        assert_eq!(
            probe.decode(&response(&electrical(0x90e, 0x29, 0x8000, 1, 1, 0x604))),
            None
        );
        let apparent = power(ElectricalQuantity::ApparentPower, Phase::C);
        assert_eq!(
            apparent.decode(&response(&electrical(0xa0f, 0x21, 0xffff, 1, 1, 0x604))),
            None
        );
        // Scaling attributes allow their full uint16 range; a sample's unknown
        // sentinel must not accidentally become a rule for its valid ratio.
        assert_eq!(
            apparent.decode(&response(&electrical(
                0xa0f, 0x21, 1, 0xffff, 0xffff, 0x604
            ))),
            Some(1000)
        );
    }

    #[test]
    fn energy_preserves_uint48_and_keeps_import_export_independent() {
        let limits = Accuracy {
            minimum: 0,
            maximum: 1 << 62,
            fixed_max: 100,
        };
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[METERING],
            clients: &[],
        };
        let imported =
            Probe::new(Kind::CumulativeImportedEnergy(limits), 1, &ep, Phase::A).unwrap();
        let exported =
            Probe::new(Kind::CumulativeExportedEnergy(limits), 1, &ep, Phase::A).unwrap();
        let raw = 0x0100_0000_0001u64;
        let mut fields = vec![
            (0x300, 0x30, vec![0]),
            (0x301, 0x22, vec![3, 0, 0]),
            (0x302, 0x22, vec![4, 0, 0]),
            (0, 0x25, raw.to_le_bytes()[..6].to_vec()),
        ];
        assert_eq!(
            imported.decode(&response(&fields)),
            Some(824_633_720_832_750_000)
        );
        assert_eq!(exported.decode(&response(&fields)), None);
        fields[3].0 = 1;
        assert_eq!(
            exported.decode(&response(&fields)),
            Some(824_633_720_832_750_000)
        );
        assert_eq!(imported.decode(&response(&fields)), None);
        fields[0].2 = vec![1];
        assert_eq!(
            exported.decode(&response(&fields)),
            None,
            "non-electric unit accepted"
        );
        assert!(Probe::new(Kind::CumulativeImportedEnergy(limits), 1, &ep, Phase::B).is_none());
    }

    #[test]
    fn frequency_checks_its_matter_range_even_with_a_permissive_internal_calibration() {
        let mut probe = power(ElectricalQuantity::Frequency, Phase::A);
        assert_eq!(
            probe.decode(&response(&electrical(0x300, 0x21, 5000, 1, 100, 0x400))),
            Some(50000)
        );
        probe.limits.maximum = 2_000_000;
        assert_eq!(
            probe.decode(&response(&electrical(0x300, 0x21, 1001, 1, 1, 0x400))),
            None
        );
        let kind = Kind::ElectricalMeasurement(ElectricalMeasurement {
            quantity: ElectricalQuantity::Frequency,
            accuracy: probe.limits,
            power_mode: PowerMode::Ac,
        });
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[ELECTRICAL_MEASUREMENT],
            clients: &[],
        };
        assert!(Probe::new(kind, 1, &ep, Phase::A).is_none());
        assert!(Probe::new(kind, 1, &ep, Phase::B).is_none());
    }
}
