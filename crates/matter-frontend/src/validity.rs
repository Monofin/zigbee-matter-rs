//! Observation validity and physical liveness are independent. A live peer does
//! not renew a temperature sample, and a quiet configuration setting does not
//! by itself make that peer unavailable.
use crate::{AttributePath, Kind, Sample, Samples, configuration};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(crate) fn retained(path: AttributePath, input: &Samples, kinds: &BTreeMap<u16, Kind>) -> bool {
    let (endpoint, cluster, attribute) = path;
    if input.is_quiet(endpoint)
        && !matches!(kinds.get(&endpoint), Some(Kind::PositionAwareCover(_)))
        && !matches!((cluster, attribute), (0x300, 2) | (0x8, 1))
    {
        // A device that reports on change keeps its last state until it says
        // otherwise or leaves. Remaining-time countdowns still expire, and a
        // cover keeps only its stationary tuple (below).
        return true;
    }
    match kinds.get(&endpoint) {
        Some(kind) if cluster == 0x300 => {
            // Configuration does not need periodic reports. Preserve its actual
            // observation time; movement, coordinates and modes still expire.
            kind.color().is_some_and(|features| {
                attribute == 15
                    || attribute == 0x400d && features.temperature.is_some()
                    || attribute == 0x4010 && features.startup_temperature
            })
        }
        Some(Kind::ModeSelect) => cluster == 0x50 && attribute == 3,
        Some(Kind::Occupancy(_)) => matches!((cluster, attribute), (0x80, 0) | (0x406, 3)),
        Some(Kind::DeviceConfiguration(_)) if cluster == configuration::CLUSTER_ID => {
            // Persisted settings have no periodic report obligation. Countdown,
            // position and measurements remain observations rather than settings.
            matches!(attribute, 0 | 4..=10 | 14 | 16)
        }
        Some(Kind::PositionAwareCover(_))
            if cluster == 0x102 && matches!(attribute, 8 | 10 | 11 | 14) =>
        {
            // A DP3 arrival reports the complete stationary tuple together. An
            // accepted movement, target report or uncertain write invalidates its
            // status; a moving status must never be retained indefinitely.
            let Some(status) = input.get(&(endpoint, 0x102, 10)) else {
                return false;
            };
            status.value == Some(0)
                && input
                    .get(&path)
                    .is_some_and(|v| v.received == status.received)
        }
        _ => false,
    }
}

pub(crate) fn value(
    path: AttributePath,
    input: &Samples,
    kinds: &BTreeMap<u16, Kind>,
    now: Instant,
    freshness: Duration,
) -> Option<i64> {
    let sample = input.get(&path)?;
    (retained(path, input, kinds) || sample.received + freshness > now)
        .then_some(sample.value)
        .flatten()
}

pub(crate) fn deadline(
    path: AttributePath,
    sample: &Sample,
    input: &Samples,
    kinds: &BTreeMap<u16, Kind>,
    now: Instant,
    freshness: Duration,
) -> Option<Instant> {
    let expiry = sample.received + freshness;
    (!retained(path, input, kinds) && expiry > now).then_some(expiry)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_colour_settings_survive_without_refreshing_measurements() {
        let at = Instant::now();
        let freshness = Duration::from_secs(4);
        let later = at + Duration::from_secs(20);
        let kinds = [(
            10,
            Kind::ColorTemperatureLight(crate::ColorLimits {
                min_mireds: 153,
                max_mireds: 500,
            }),
        )]
        .into();
        let mut input = Samples::new();
        for (attr, value) in [
            (15, 0),
            (0x400d, 180),
            (0x4010, 65535),
            (7, 250),
            (2, 0),
            (8, 2),
        ] {
            input.insert(
                (10, 0x300, attr),
                Sample {
                    value: Some(value),
                    received: at,
                },
            );
        }
        input.mark_active(10, later);
        assert!(input.reachable(10, later, freshness));
        for (attr, expected) in [(15, 0), (0x400d, 180), (0x4010, 65535)] {
            let path = (10, 0x300, attr);
            assert_eq!(
                value(path, &input, &kinds, later, freshness),
                Some(expected)
            );
            assert_eq!(input[&path].received, at);
            assert_eq!(
                deadline(path, &input[&path], &input, &kinds, at, freshness),
                None
            );
        }
        for attr in [7, 2, 8] {
            assert_eq!(
                value((10, 0x300, attr), &input, &kinds, later, freshness),
                None
            );
        }
        // An uncertain write clears the old setting even though the peer lives.
        input.insert(
            (10, 0x300, 15),
            Sample {
                value: None,
                received: later,
            },
        );
        assert_eq!(
            value((10, 0x300, 15), &input, &kinds, later, freshness),
            None
        );
        let retired = later + Duration::from_secs(1);
        input.invalidate_endpoint(10, retired);
        input.insert(
            (10, 0x300, 0x400d),
            Sample {
                value: Some(180),
                received: at,
            },
        );
        input.mark_active(10, retired);
        for attr in [15, 0x400d, 0x4010] {
            assert_eq!(
                value((10, 0x300, attr), &input, &kinds, retired, freshness),
                None
            );
        }
        assert_eq!(
            value(
                (10, 0x300, 0x4010),
                &Samples::new(),
                &kinds,
                later,
                freshness
            ),
            None
        );
    }
    #[test]
    fn sibling_activity_keeps_settings_reachable_without_renewing_measurements() {
        let at = Instant::now();
        let later = at + Duration::from_secs(20);
        let freshness = Duration::from_secs(5);
        let kinds = [(10, Kind::ModeSelect), (11, Kind::Temperature)].into();
        let mut input = Samples::new();
        input.insert(
            (10, 0x50, 3),
            Sample {
                value: Some(1),
                received: at,
            },
        );
        input.insert(
            (11, 0x402, 0),
            Sample {
                value: Some(2100),
                received: at,
            },
        );
        for ep in [10, 11] {
            input.mark_active(ep, later);
        }
        assert!(input.reachable(10, later, freshness));
        assert!(input.reachable(11, later, freshness));
        assert_eq!(
            value((10, 0x50, 3), &input, &kinds, later, freshness),
            Some(1)
        );
        assert_eq!(
            value((11, 0x402, 0), &input, &kinds, later, freshness),
            None
        );
        assert_eq!(input[&(10, 0x50, 3)].received, at);
        assert_eq!(input[&(11, 0x402, 0)].received, at);
    }
    #[test]
    fn a_retained_setting_does_not_suppress_its_reachability_expiry() {
        let at = Instant::now();
        let freshness = Duration::from_secs(5);
        let kinds = [(10, Kind::ModeSelect)].into();
        let mut input = Samples::new();
        input.insert(
            (10, 0x50, 3),
            Sample {
                value: Some(1),
                received: at,
            },
        );
        assert_eq!(input.activity_deadline(at, freshness), Some(at + freshness));
        assert!(input.reachable(10, at, freshness));
        assert!(!input.reachable(10, at + freshness, freshness));
        assert_eq!(
            value((10, 0x50, 3), &input, &kinds, at + freshness, freshness),
            Some(1)
        );
    }
    #[test]
    fn membership_retirement_and_uncertainty_cannot_resurrect_a_setting() {
        let at = Instant::now();
        let kinds = [(10, Kind::ModeSelect)].into();
        let mut input = Samples::new();
        input.insert(
            (10, 0x50, 3),
            Sample {
                value: Some(1),
                received: at,
            },
        );
        input.mark_active(10, at);
        let retired = at + Duration::from_secs(1);
        input.invalidate_endpoint(10, retired);
        input.insert(
            (10, 0x50, 3),
            Sample {
                value: Some(0),
                received: at,
            },
        );
        input.mark_active(10, at);
        assert!(!input.reachable(10, retired, Duration::from_secs(5)));
        assert_eq!(
            value(
                (10, 0x50, 3),
                &input,
                &kinds,
                retired,
                Duration::from_secs(5)
            ),
            None
        );
        let fresh = retired + Duration::from_secs(1);
        input.mark_active(10, fresh);
        assert_eq!(
            value((10, 0x50, 3), &input, &kinds, fresh, Duration::from_secs(5)),
            None
        );
        input.insert(
            (10, 0x50, 3),
            Sample {
                value: Some(0),
                received: fresh,
            },
        );
        assert_eq!(
            value((10, 0x50, 3), &input, &kinds, fresh, Duration::from_secs(5)),
            Some(0)
        );
    }
    #[test]
    fn only_a_stationary_cover_tuple_survives_report_silence() {
        let at = Instant::now();
        let kinds = [(10, Kind::PositionAwareCover(crate::CoverType::Drapery))].into();
        let mut input = Samples::new();
        for (attribute, value) in [(8, 25), (10, 0), (11, 2500), (14, 2500)] {
            input.insert(
                (10, 0x102, attribute),
                Sample {
                    value: Some(value),
                    received: at,
                },
            );
        }
        let later = at + Duration::from_secs(20);
        assert_eq!(
            value(
                (10, 0x102, 14),
                &input,
                &kinds,
                later,
                Duration::from_secs(5)
            ),
            Some(2500)
        );
        input.insert(
            (10, 0x102, 10),
            Sample {
                value: Some(5),
                received: at + Duration::from_secs(1),
            },
        );
        assert_eq!(
            value(
                (10, 0x102, 10),
                &input,
                &kinds,
                later,
                Duration::from_secs(5)
            ),
            None
        );
        assert_eq!(
            value(
                (10, 0x102, 14),
                &input,
                &kinds,
                later,
                Duration::from_secs(5)
            ),
            None
        );
    }
    #[test]
    fn a_sleepy_sensor_stays_reachable_through_silence_until_it_leaves() {
        let at = Instant::now();
        let freshness = Duration::from_secs(5);
        let overnight = at + Duration::from_secs(12 * 3600);
        let kinds = [
            (10, Kind::Occupancy(crate::Technology::Pir)),
            (11, Kind::Illuminance),
        ]
        .into();
        let mut input = Samples::new();
        input.set_quiet([10, 11]);
        for path in [(10, 0x406, 0), (11, 0x400, 0)] {
            input.insert(
                path,
                Sample {
                    value: Some(1),
                    received: at,
                },
            );
        }
        input.mark_active(10, at);
        assert_eq!(input.activity_deadline(at, freshness), None);
        for ep in [10, 11] {
            assert!(input.reachable(ep, overnight, freshness));
        }
        for path in [(10, 0x406, 0), (11, 0x400, 0)] {
            assert_eq!(value(path, &input, &kinds, overnight, freshness), Some(1));
            assert_eq!(
                deadline(path, &input[&path], &input, &kinds, at, freshness),
                None
            );
        }
        // Only a membership event (leave or retirement) makes it unreachable.
        let left = overnight + Duration::from_secs(1);
        input.invalidate_endpoint(10, left);
        assert!(!input.reachable(10, left, freshness));
        assert_eq!(value((10, 0x406, 0), &input, &kinds, left, freshness), None);
        // It comes back with its next report after rejoining.
        let back = left + Duration::from_secs(60);
        input.insert(
            (10, 0x406, 0),
            Sample {
                value: Some(0),
                received: back,
            },
        );
        assert!(input.reachable(10, back + Duration::from_secs(86400), freshness));
    }
    #[test]
    fn a_quiet_stationary_cover_keeps_its_position_and_reachability() {
        let at = Instant::now();
        let freshness = Duration::from_secs(5);
        let later = at + Duration::from_secs(6 * 3600);
        let kinds = [(64, Kind::PositionAwareCover(crate::CoverType::Drapery))].into();
        let mut input = Samples::new();
        input.set_quiet([64]);
        for (attr, value) in [(8, 100), (10, 0), (11, 10000), (14, 10000)] {
            input.insert(
                (64, 0x102, attr),
                Sample {
                    value: Some(value),
                    received: at,
                },
            );
        }
        assert!(input.reachable(64, later, freshness));
        assert_eq!(input.activity_deadline(at, freshness), None);
        assert_eq!(
            value((64, 0x102, 14), &input, &kinds, later, freshness),
            Some(10000)
        );
    }
    #[test]
    fn a_quiet_lamp_keeps_its_state_but_not_its_countdown() {
        let at = Instant::now();
        let freshness = Duration::from_secs(5);
        let overnight = at + Duration::from_secs(8 * 3600);
        let kinds = [(4, Kind::DimmableLight)].into();
        let mut input = Samples::new();
        input.set_quiet([4]);
        for (path, v) in [((4, 6, 0), 0), ((4, 8, 0), 200), ((4, 8, 1), 10)] {
            input.insert(
                path,
                Sample {
                    value: Some(v),
                    received: at,
                },
            );
        }
        assert!(input.reachable(4, overnight, freshness));
        assert_eq!(
            value((4, 6, 0), &input, &kinds, overnight, freshness),
            Some(0)
        );
        assert_eq!(
            value((4, 8, 0), &input, &kinds, overnight, freshness),
            Some(200)
        );
        assert_eq!(value((4, 8, 1), &input, &kinds, overnight, freshness), None);
    }
    #[test]
    fn a_failed_delivery_hides_a_peer_until_it_is_heard_again() {
        let at = Instant::now();
        let freshness = Duration::from_secs(5);
        let mut input = Samples::new();
        input.set_quiet([4]);
        input.insert(
            (4, 6, 0),
            Sample {
                value: Some(1),
                received: at,
            },
        );
        let lost = at + Duration::from_secs(600);
        input.mark_unreachable(4, lost);
        assert!(!input.reachable(4, lost, freshness));
        assert_eq!(input[&(4, 6, 0)].value, Some(1), "values are kept");
        input.mark_active(4, lost + Duration::from_secs(1));
        assert!(input.reachable(4, lost + Duration::from_secs(2), freshness));
    }
}
