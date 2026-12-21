//! Auxiliary standard measurements from the reviewed, decoded device semantics.
//! The shared profile owns the datapoint numbers and payload encoding.
use crate::observed::Observation;
use matter_frontend::{Accuracy, Battery};
use serde_json::{Map, Value};
use std::time::Instant;
use zigbee_devices::tuya::household::{Device, Family};

/// The soil sensor's battery, on each of its Matter endpoints: each is a
/// bridged device of its own.
pub fn battery(device: Device, _property: &str) -> Option<Battery> {
    (device.family() == Family::Soil).then(Battery::reported_percentage)
}

pub fn battery_observations(
    device: Device,
    property: &str,
    values: &Map<String, Value>,
    received: Instant,
) -> Vec<Observation> {
    if battery(device, property).is_none() {
        return vec![];
    }
    let mut observations = Vec::with_capacity(2);
    if let Some(value) = values.get("battery") {
        let value = value
            .as_f64()
            .filter(|v| (0.0..=100.0).contains(v) && v.fract() == 0.0)
            .map(|percent| (percent * 2.0) as i64);
        observations.push(Observation {
            cluster: 0x2f,
            attr: 12,
            value,
            received,
        });
    }
    if let Some(value) = values.get("battery_state") {
        // Low is an advisory, not proof of imminent failure or a request to
        // replace an unidentified battery. Medium/high both remain nominal.
        let value = match value.as_str() {
            Some("low") => Some(1),
            Some("medium" | "high") => Some(0),
            _ => None,
        };
        observations.push(Observation {
            cluster: 0x2f,
            attr: 14,
            value,
            received,
        });
    }
    observations
}

pub fn voltage(value: &Value, accuracy: Accuracy) -> Option<i64> {
    let mv = value.as_f64()? * 1000.0;
    if !mv.is_finite() || mv.abs() >= (1i64 << 53) as f64 || (mv - mv.round()).abs() > 1e-5 {
        return None;
    }
    let mv = mv.round() as i64;
    accuracy.contains(mv).then_some(mv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observed::Latest;
    use matter_frontend::Samples;
    use serde_json::json;
    use std::time::Duration;
    use zigbee_devices::Endpoint;

    fn soil() -> Device {
        Device::resolve(
            "_TZE284_oitavov2",
            "TS0601",
            &Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[0xef00],
                clients: &[],
            },
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn charge_is_independent_of_percentage_and_does_not_invent_replacement() {
        let at = Instant::now();
        for (state, expected) in [
            ("low", Some(1)),
            ("medium", Some(0)),
            ("high", Some(0)),
            ("other", None),
        ] {
            let observations = battery_observations(
                soil(),
                "temperature",
                json!({"battery_state":state}).as_object().unwrap(),
                at,
            );
            assert_eq!(observations.len(), 1);
            assert_eq!(
                (
                    observations[0].cluster,
                    observations[0].attr,
                    observations[0].value
                ),
                (0x2f, 14, expected)
            );
        }
        for (percent, expected) in [
            (0.0, Some(0)),
            (87.0, Some(174)),
            (100.0, Some(200)),
            (101.0, None),
            (-1.0, None),
            (87.5, None),
        ] {
            let observations = battery_observations(
                soil(),
                "temperature",
                json!({"battery":percent}).as_object().unwrap(),
                at,
            );
            assert_eq!(observations.len(), 1);
            assert_eq!(
                (observations[0].attr, observations[0].value),
                (12, expected)
            );
        }
        assert_eq!(battery(soil(), "soil_moisture"), Some(Battery::reported_percentage()));
    }

    #[test]
    fn sibling_reports_do_not_refresh_battery_and_old_reports_cannot_revive_it() {
        let mut latest = Latest::default();
        let mut samples = Samples::new();
        let at = Instant::now();
        for (time, values) in [
            (at, json!({"battery":87})),
            (at + Duration::from_secs(1), json!({"battery":255})),
            (at + Duration::from_secs(2), json!({"temperature":20})),
            (at, json!({"battery":90})),
        ] {
            for observation in
                battery_observations(soil(), "temperature", values.as_object().unwrap(), time)
            {
                latest.merge(&mut samples, 10, observation);
            }
        }
        let value = samples.get(&(10, 0x2f, 12)).unwrap();
        assert_eq!(value.value, None);
        assert_eq!(value.received, at + Duration::from_secs(1));
        assert!(!samples.contains_key(&(10, 0x2f, 14)));
        assert!(!samples.contains_key(&(10, 0x2f, 15)));
    }

    #[test]
    fn voltage_uses_millivolts_and_its_own_instrument_range() {
        let accuracy = Accuracy {
            minimum: -300000,
            maximum: 300000,
            fixed_max: 500,
        };
        assert_eq!(voltage(&json!(230.1), accuracy), Some(230100));
        assert_eq!(voltage(&json!(-1.2), accuracy), Some(-1200));
        assert_eq!(voltage(&json!(301.0), accuracy), None);
        assert_eq!(voltage(&json!(230.0001), accuracy), None);
        assert_eq!(voltage(&Value::Null, accuracy), None);
    }
}
