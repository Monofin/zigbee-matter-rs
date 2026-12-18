//! An Analog Input (ZCL 3.14.2) whose ApplicationType names a quantity
//! Matter measures: its PresentValue, a float in the type's unit, becomes
//! that measurement. ApplicationType (ZCL 3.14.11.19) is Index (bytes 0-1),
//! Type (byte 2) and Group (byte 3); the Analog Input group is 0, and the
//! types used here are 0 temperature (°C), 1 relative humidity (%),
//! 2 pressure (Pa) and 3 flow (l/s). Other types, and the vendor and
//! "other" ranges, have no Matter measurement or no fixed unit.
use ember_coordinator::interview_log::{AttributeResult, InterviewReport, Observation};
use matter_frontend::Kind;
use zigbee_devices::Endpoint;

pub const CLUSTER: u16 = 0x000C;
pub const PRESENT_VALUE: u16 = 0x0055;
const APPLICATION_TYPE: u16 = 0x0100;

fn attribute<'a>(report: &'a InterviewReport, ep: u8, id: u16) -> Option<(u8, &'a [u8])> {
    report.entries.iter().rev().find_map(|e| match &e.observation {
        Observation::Attribute {
            endpoint,
            cluster: CLUSTER,
            attribute,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } if *endpoint == ep && *attribute == id => Some((*data_type, bytes.as_slice())),
        _ => None,
    })
}

/// The measurement an Analog Input server on `ep` gives, from its
/// interviewed ApplicationType, when its PresentValue is a float.
pub fn measurement(report: &InterviewReport, ep: &Endpoint<'_>) -> Option<Kind> {
    if ep.profile != 0x0104 || !ep.servers.contains(&CLUSTER) {
        return None;
    }
    if attribute(report, ep.id, PRESENT_VALUE)?.0 != 0x39 {
        return None;
    }
    let (0x23, [_, _, kind, 0]) = attribute(report, ep.id, APPLICATION_TYPE)? else {
        return None;
    };
    Some(match kind {
        0 => Kind::Temperature,
        1 => Kind::Humidity,
        2 => Kind::Pressure,
        3 => Kind::Flow,
        _ => return None,
    })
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
        return Some(None);
    }
    if !v.is_finite() {
        return None;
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

    fn report(entries: &[(u16, u8, Vec<u8>)]) -> InterviewReport {
        InterviewReport {
            finished: true,
            entries: entries
                .iter()
                .map(|(attribute, data_type, bytes)| Entry {
                    unix_ms: 0,
                    observation: Observation::Attribute {
                        sequence: 1,
                        endpoint: 1,
                        cluster: CLUSTER,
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
            servers: &[CLUSTER],
            clients: &[],
        };
        let present = (PRESENT_VALUE, 0x39, 21.5f32.to_le_bytes().to_vec());
        let typed = |kind: u8, group: u8| {
            report(&[present.clone(), (APPLICATION_TYPE, 0x23, vec![0, 0, kind, group])])
        };
        assert_eq!(measurement(&typed(0, 0), &ep), Some(Kind::Temperature));
        assert_eq!(measurement(&typed(1, 0), &ep), Some(Kind::Humidity));
        assert_eq!(measurement(&typed(2, 0), &ep), Some(Kind::Pressure));
        assert_eq!(measurement(&typed(3, 0), &ep), Some(Kind::Flow));
        // ppm names no gas; the Analog Output group is not an input.
        assert_eq!(measurement(&typed(5, 0), &ep), None);
        assert_eq!(measurement(&typed(0, 1), &ep), None);
        assert_eq!(measurement(&report(&[present]), &ep), None);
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
    }
}
