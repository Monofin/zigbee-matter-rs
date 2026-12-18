//! Analog and Binary Inputs (ZCL 3.14.2, 3.14.5) whose ApplicationType
//! names something Matter has. ApplicationType (ZCL 3.14.11.19) is Index
//! (bytes 0-1), Type (byte 2) and Group (byte 3).
//!
//! Analog Input, group 0: PresentValue is a float in the type's unit. Type 0
//! temperature (°C), 1 relative humidity (%), 2 pressure (Pa) and 3 flow
//! (l/s) become those measurements; type 5 (ppm) at index 0 or 1 is carbon
//! dioxide (Table 3-92). Temperature indexes that are setpoints, offsets or
//! not temperatures at all (Table 3-87: 0x000F, 0x0031, 0x0038, 0x003A,
//! 0x003B) are left out, as are the vendor and "other" ranges, which have
//! no defined usage.
//!
//! Binary Input, group 3: PresentValue 1 is "True, On, Alarm". Door Status
//! and Window Status (Table 3-121, 0x0026 and 0x0090) are contact sensors,
//! open when active. Matter has nothing for the other HVAC alarms, glass
//! breakage, heat or CO2 detection; smoke waits on Smoke CO Alarm, and
//! occupancy and motion give no sensing technology to declare.
use ember_coordinator::interview_log::{AttributeResult, InterviewReport, Observation};
use matter_frontend::{AirSubstance, Kind};
use zigbee_devices::Endpoint;

pub const ANALOG: u16 = 0x000C;
pub const BINARY: u16 = 0x000F;
pub const PRESENT_VALUE: u16 = 0x0055;
const APPLICATION_TYPE: u16 = 0x0100;

fn attribute<'a>(
    report: &'a InterviewReport,
    ep: u8,
    cluster: u16,
    id: u16,
) -> Option<(u8, &'a [u8])> {
    report.entries.iter().rev().find_map(|e| match &e.observation {
        Observation::Attribute {
            endpoint,
            cluster: c,
            attribute,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } if *endpoint == ep && *c == cluster && *attribute == id => {
            Some((*data_type, bytes.as_slice()))
        }
        _ => None,
    })
}

/// Group, Type and Index of the input's interviewed ApplicationType, when
/// its PresentValue has the cluster's type.
fn application(report: &InterviewReport, ep: &Endpoint<'_>, cluster: u16) -> Option<(u8, u8, u16)> {
    if ep.profile != 0x0104 || !ep.servers.contains(&cluster) {
        return None;
    }
    let present = if cluster == ANALOG { 0x39 } else { 0x10 };
    if attribute(report, ep.id, cluster, PRESENT_VALUE)?.0 != present {
        return None;
    }
    let (0x23, [lo, hi, kind, group]) = attribute(report, ep.id, cluster, APPLICATION_TYPE)? else {
        return None;
    };
    Some((*group, *kind, u16::from_le_bytes([*lo, *hi])))
}

/// The measurement an Analog Input server on `ep` gives.
pub fn measurement(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<Kind> {
    let (0, kind, index) = application(report, ep, ANALOG)? else {
        return None;
    };
    if index >= 0x0200 {
        return None;
    }
    Some(match (kind, index) {
        (0, 0x000F | 0x0031 | 0x0038 | 0x003A | 0x003B) => return None,
        (0, _) => Kind::Temperature,
        (1, _) => Kind::Humidity,
        (2, _) => Kind::Pressure,
        (3, _) => Kind::Flow,
        (5, 0 | 1) => Kind::Air(AirSubstance::CarbonDioxide),
        _ => return None,
    })
}

/// The detector a Binary Input server on `ep` is.
pub fn detector(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<Kind> {
    match application(report, ep, BINARY)? {
        (3, 0, 0x0026 | 0x0090) => Some(Kind::Contact),
        _ => None,
    }
}

/// The input an endpoint offers for `kind`, if it is one of these.
pub fn source(report: &InterviewReport, ep: &Endpoint<'_>, kind: Kind) -> Option<u16> {
    if measurement(report, ep) == Some(kind) {
        Some(ANALOG)
    } else if detector(report, ep) == Some(kind) {
        Some(BINARY)
    } else {
        None
    }
}

/// A Binary Input's PresentValue as the detector's state: a contact is
/// closed while the input is inactive.
pub fn state(kind: Kind, ty: u8, bytes: &[u8]) -> Option<Option<i32>> {
    match (kind, ty, bytes) {
        (Kind::Contact, 0x10, [v @ 0..=1]) => Some(Some(i32::from(*v == 0))),
        _ => None,
    }
}

/// The Matter MeasuredValue for a PresentValue in the type's unit; `None`
/// inside for a value the device marks unknown (NaN), and `None` outside
/// for one Matter cannot carry.
pub fn value(kind: Kind, ty: u8, bytes: &[u8]) -> Option<Option<i32>> {
    if ty != 0x39 {
        return None;
    }
    let v = f64::from(f32::from_le_bytes(bytes.try_into().ok()?));
    if v.is_nan() {
        return Some(match kind {
            Kind::Air(_) => Some(f32::NAN.to_bits() as i32),
            _ => None,
        });
    }
    if !v.is_finite() {
        return None;
    }
    // A concentration goes as the float itself, in ppm.
    if let Kind::Air(_) = kind {
        return (v >= 0.0).then_some(Some((v as f32).to_bits() as i32));
    }
    let (scaled, min, max) = match kind {
        // 0.01 °C, from absolute zero (App 2.3.5.1).
        Kind::Temperature => ((v * 100.0).round(), -27315.0, 32767.0),
        // 0.01 % (App 2.6.5.1).
        Kind::Humidity => ((v * 100.0).round(), 0.0, 10000.0),
        // 0.1 kPa from Pa (App 2.4.5.1).
        Kind::Pressure => ((v / 100.0).round(), -32767.0, 32767.0),
        // 0.1 m³/h from l/s: 1 l/s is 3.6 m³/h (App 2.5.5.1).
        Kind::Flow => ((v * 36.0).round(), 0.0, 65534.0),
        _ => return None,
    };
    (min..=max).contains(&scaled).then_some(Some(scaled as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::interview_log::Entry;

    fn report(entries: &[(u16, u16, u8, Vec<u8>)]) -> InterviewReport {
        InterviewReport {
            finished: true,
            entries: entries
                .iter()
                .map(|(cluster, attribute, data_type, bytes)| Entry {
                    unix_ms: 0,
                    observation: Observation::Attribute {
                        sequence: 1,
                        endpoint: 1,
                        cluster: *cluster,
                        attribute: *attribute,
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
    fn the_application_type_names_the_measurement() {
        let ep = Endpoint {
            id: 1,
            profile: 0x0104,
            servers: &[ANALOG, BINARY],
            clients: &[],
        };
        let present = (ANALOG, PRESENT_VALUE, 0x39, 21.5f32.to_le_bytes().to_vec());
        let typed = |kind: u8, group: u8| {
            report(&[present.clone(), (ANALOG, APPLICATION_TYPE, 0x23, vec![0, 0, kind, group])])
        };
        let indexed = |kind: u8, index: u8| {
            report(&[present.clone(), (ANALOG, APPLICATION_TYPE, 0x23, vec![index, 0, kind, 0])])
        };
        assert_eq!(measurement(&typed(0, 0), &ep), Some(Kind::Temperature));
        assert_eq!(measurement(&typed(1, 0), &ep), Some(Kind::Humidity));
        assert_eq!(measurement(&typed(2, 0), &ep), Some(Kind::Pressure));
        assert_eq!(measurement(&typed(3, 0), &ep), Some(Kind::Flow));
        // ppm is CO2 at its defined indexes only; setpoints are no measurement.
        assert_eq!(measurement(&typed(5, 0), &ep), Some(Kind::Air(AirSubstance::CarbonDioxide)));
        assert_eq!(measurement(&indexed(5, 2), &ep), None);
        assert_eq!(measurement(&indexed(0, 0x3A), &ep), None);
        assert_eq!(measurement(&indexed(0, 0x3C), &ep), Some(Kind::Temperature));
        // The Analog Output group is not an input.
        assert_eq!(measurement(&typed(0, 1), &ep), None);
        assert_eq!(measurement(&report(&[present]), &ep), None);
        let binary = |index: u8| {
            report(&[
                (BINARY, PRESENT_VALUE, 0x10, vec![1]),
                (BINARY, APPLICATION_TYPE, 0x23, vec![index, 0, 0, 3]),
            ])
        };
        assert_eq!(detector(&binary(0x26), &ep), Some(Kind::Contact));
        assert_eq!(detector(&binary(0x90), &ep), Some(Kind::Contact));
        assert_eq!(detector(&binary(0x53), &ep), None);
        assert_eq!(source(&binary(0x26), &ep, Kind::Contact), Some(BINARY));
        assert_eq!(state(Kind::Contact, 0x10, &[1]), Some(Some(0)));
        assert_eq!(state(Kind::Contact, 0x10, &[0]), Some(Some(1)));
    }

    #[test]
    fn values_take_matter_units() {
        let f = |v: f32| v.to_le_bytes();
        assert_eq!(value(Kind::Temperature, 0x39, &f(21.5)), Some(Some(2150)));
        assert_eq!(value(Kind::Temperature, 0x39, &f(-300.0)), None);
        assert_eq!(value(Kind::Humidity, 0x39, &f(45.25)), Some(Some(4525)));
        assert_eq!(value(Kind::Humidity, 0x39, &f(101.0)), None);
        assert_eq!(value(Kind::Pressure, 0x39, &f(101_325.0)), Some(Some(1013)));
        assert_eq!(value(Kind::Flow, 0x39, &f(0.5)), Some(Some(18)));
        assert_eq!(value(Kind::Flow, 0x39, &f(f32::NAN)), Some(None));
        assert_eq!(value(Kind::Flow, 0x21, &[1, 0]), None);
        let co2 = Kind::Air(AirSubstance::CarbonDioxide);
        assert_eq!(value(co2, 0x39, &f(415.0)), Some(Some(415f32.to_bits() as i32)));
    }
}
