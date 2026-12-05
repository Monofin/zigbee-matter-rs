//! Standard Matter views of reviewed radar properties. No proprietary wire
//! encodings live here: the shared profile has already decoded physical units.
use crate::observed::Observation;
use matter_frontend::radar::{HoldLimits, Settings};
use serde_json::{Map, Value};
use std::time::Instant;

/// Reviewed TS0601 radar capabilities; device policy remains in this adapter.
pub fn settings(default: Option<u16>) -> Settings {
    Settings {
        sensitivity_levels: 10,
        hold_time: default.map(|default| HoldLimits {
            minimum: 1,
            maximum: 1500,
            default,
        }),
    }
}

pub fn observations(
    values: &Map<String, Value>,
    received: Instant,
    settings: Settings,
) -> Vec<Observation> {
    let mut result = Vec::new();
    if let Some(value) = values.get("radar_sensitivity") {
        result.push(Observation {
            cluster: 0x80,
            attr: 0,
            value: integral(value, 0, i64::from(settings.sensitivity_levels) - 1),
            received,
        });
    }
    if let Some(limits) = settings.hold_time
        && let Some(value) = values.get("fading_time")
    {
        // Matter HoldTime is a whole number of seconds. An existing fractional
        // device setting is unavailable here, not silently rounded to a lie.
        result.push(Observation {
            cluster: 0x406,
            attr: 3,
            value: integral(value, i64::from(limits.minimum), i64::from(limits.maximum)),
            received,
        });
    }
    result
}

fn integral(value: &Value, min: i64, max: i64) -> Option<i64> {
    let n = value.as_f64()?;
    (n.is_finite() && n >= min as f64 && n <= max as f64 && n.fract() == 0.).then_some(n as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn settings_keep_independent_reports_and_do_not_round_fractional_time() {
        let capabilities = settings(Some(30));
        let observed = |v: Value| {
            observations(v.as_object().unwrap(), Instant::now(), capabilities)
                .into_iter()
                .map(|v| (v.cluster, v.attr, v.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            observed(json!({"radar_sensitivity":9})),
            [(0x80, 0, Some(9))]
        );
        assert_eq!(
            observed(json!({"fading_time":1500})),
            [(0x406, 3, Some(1500))]
        );
        for value in [0.5, 2.5, 0., 1501.] {
            assert_eq!(observed(json!({"fading_time":value})), [(0x406, 3, None)]);
        }
        for value in [-1., 9.5, 10.] {
            assert_eq!(
                observed(json!({"radar_sensitivity":value})),
                [(0x80, 0, None)]
            );
        }
        assert!(observed(json!({"presence":true})).is_empty());
        assert!(
            observations(
                json!({"fading_time":30}).as_object().unwrap(),
                Instant::now(),
                settings(None)
            )
            .is_empty()
        );
    }
}
