//! Preserve radio arrival order when individual reads finish as a batch.
use matter_frontend::{AttributePath, Sample, Samples};
use std::{collections::BTreeMap, time::Instant};

pub struct Reply<T> {
    pub value: T,
    pub received: Instant,
}
impl<T> Reply<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Reply<U> {
        Reply {
            value: f(self.value),
            received: self.received,
        }
    }
}

/// Physical state kept through a membership change: a curtain or blind does not
/// move because its address changed, and an unknown position makes controllers
/// show the cover as unavailable until it next travels. Only the current
/// positions are kept, never targets, motion or settings.
const CARRIED: [(u32, u32); 4] = [
    (0x0102, 0x0008), // CurrentPositionLiftPercentage
    (0x0102, 0x0009), // CurrentPositionTiltPercentage
    (0x0102, 0x000e), // CurrentPositionLiftPercent100ths
    (0x0102, 0x000f), // CurrentPositionTiltPercent100ths
];

#[derive(Clone, Copy)]
pub struct Observation {
    pub cluster: u32,
    pub attr: u32,
    pub value: Option<i64>,
    pub received: Instant,
}
impl Observation {
    pub fn known(cluster: u32, attr: u32, value: impl Into<i64>, received: Instant) -> Self {
        Self {
            cluster,
            attr,
            value: Some(value.into()),
            received,
        }
    }
}

/// A null reading still has an observation time, so an older read cannot revive it.
#[derive(Default)]
pub struct Latest(BTreeMap<AttributePath, Instant>);
impl Latest {
    pub fn merge(&mut self, samples: &mut Samples, endpoint: u16, observation: Observation) {
        if !samples.accepts(endpoint, observation.received) {
            return;
        }
        let path = (endpoint, observation.cluster, observation.attr);
        if self
            .0
            .get(&path)
            .is_some_and(|&at| at >= observation.received)
        {
            return;
        }
        self.0.insert(path, observation.received);
        samples.insert(
            path,
            Sample {
                value: observation.value,
                received: observation.received,
            },
        );
    }
    /// Drop everything known about endpoints whose sources a live inventory
    /// change replaced or retired; nothing is carried.
    pub fn forget(&mut self, samples: &mut Samples, endpoints: impl IntoIterator<Item = u16>, at: Instant) {
        for ep in endpoints {
            samples.invalidate_endpoint(ep, at);
            self.0.retain(|&(endpoint, _, _), seen| endpoint != ep || *seen > at);
        }
    }
    pub fn invalidate(
        &mut self,
        samples: &mut Samples,
        endpoints: impl IntoIterator<Item = u16>,
        at: Instant,
    ) {
        for ep in endpoints {
            let mut carried: Vec<_> = CARRIED
                .iter()
                .filter_map(|&(cluster, attr)| {
                    let value = samples.get(&(ep, cluster, attr))?.value?;
                    Some(Observation::known(cluster, attr, value, at))
                })
                .collect();
            // A cover stationary at its carried position stays stationary: the
            // status travels with the position, stamped together, because a
            // controller keeps a position only beside a stationary status of
            // the same instant (validity::retained). A moving or unknown status
            // is not carried, so the position then lapses as before.
            if let Some(status) = samples.get(&(ep, 0x0102, 0x000a))
                && status.value == Some(0)
                && [0x000e, 0x000f].iter().any(|&attr| {
                    samples
                        .get(&(ep, 0x0102, attr))
                        .is_some_and(|p| p.value.is_some() && p.received == status.received)
                })
            {
                carried.push(Observation::known(0x0102, 0x000a, 0, at));
            }
            samples.invalidate_endpoint(ep, at);
            // The endpoint floor rejects every old path, including previously
            // unseen ones. Drop old per-path stamps so the first report from a
            // new membership may share the retirement callback's timestamp.
            self.0
                .retain(|&(endpoint, _, _), seen| endpoint != ep || *seen > at);
            if !carried.is_empty() {
                for observation in carried {
                    self.merge(samples, ep, observation);
                }
                // A carried position is not evidence that the device is there.
                samples.mark_unreachable(ep, at);
            }
        }
    }
    pub fn invalidate_older(
        &mut self,
        samples: &mut Samples,
        paths: impl IntoIterator<Item = AttributePath>,
        since: Instant,
        at: Instant,
    ) {
        for (ep, cluster, attr) in paths {
            if samples
                .get(&(ep, cluster, attr))
                .is_some_and(|sample| sample.received >= since)
            {
                continue;
            }
            self.merge(
                samples,
                ep,
                Observation {
                    cluster,
                    attr,
                    value: None,
                    received: at,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_membership_change_keeps_a_covers_position_but_not_its_reachability() {
        let before = Instant::now();
        let retired = before + Duration::from_secs(1);
        let mut latest = Latest::default();
        let mut samples = Samples::new();
        samples.set_quiet([7]);
        for (attr, value) in [(8, 80), (14, 8000), (11, 2000), (10, 0)] {
            latest.merge(&mut samples, 7, Observation::known(0x0102, attr, value, before));
        }
        latest.merge(&mut samples, 7, Observation::known(0x0006, 0, 1, before));
        latest.invalidate(&mut samples, [7], retired);
        let value = |samples: &Samples, attr| samples.get(&(7, 0x0102, attr)).and_then(|s| s.value);
        assert_eq!(value(&samples, 8), Some(80));
        assert_eq!(value(&samples, 14), Some(8000));
        assert_eq!(value(&samples, 11), None, "a target is not carried");
        assert_eq!(value(&samples, 10), Some(0), "a stationary cover stays stationary");
        let stamp = |samples: &Samples, attr| samples.get(&(7, 0x0102, attr)).map(|s| s.received);
        assert_eq!(stamp(&samples, 10), stamp(&samples, 14), "status and position stamped together");
        assert!(samples.get(&(7, 0x0006, 0)).is_none());
        let freshness = Duration::from_secs(3600);
        assert!(!samples.reachable(7, retired, freshness));
        // A newer report replaces the carried value and proves the device is there.
        let heard = retired + Duration::from_secs(1);
        latest.merge(&mut samples, 7, Observation::known(0x0102, 14, 5000, heard));
        assert_eq!(value(&samples, 14), Some(5000));
        assert!(samples.reachable(7, heard, freshness));
    }

    #[test]
    fn a_membership_change_does_not_carry_motion_or_a_status_beside_another_position() {
        let before = Instant::now();
        let moved = before + Duration::from_secs(1);
        let retired = before + Duration::from_secs(2);
        let mut latest = Latest::default();
        let mut samples = Samples::new();
        for (attr, value) in [(8, 80), (14, 8000), (11, 8000), (10, 0)] {
            latest.merge(&mut samples, 7, Observation::known(0x0102, attr, value, before));
        }
        // An accepted move: a new target and a moving status.
        latest.merge(&mut samples, 7, Observation::known(0x0102, 11, 2000, moved));
        latest.merge(&mut samples, 7, Observation::known(0x0102, 10, 5, moved));
        latest.invalidate(&mut samples, [7], retired);
        assert_eq!(samples.get(&(7, 0x0102, 14)).and_then(|s| s.value), Some(8000));
        assert!(samples.get(&(7, 0x0102, 10)).is_none(), "motion is not carried");
    }

    #[test]
    fn an_accepted_partial_reply_cannot_keep_old_values_or_hide_newer_readbacks() {
        let before = Instant::now();
        let sent = before + Duration::from_secs(1);
        let received = sent + Duration::from_millis(50);
        let mut latest = Latest::default();
        let mut samples = Samples::new();
        for attr in [0, 1, 3, 4] {
            latest.merge(
                &mut samples,
                10,
                Observation::known(0x300, attr, 100, before),
            );
        }
        latest.merge(
            &mut samples,
            10,
            Observation::known(0x300, 4, 200, received),
        );
        latest.invalidate_older(
            &mut samples,
            [0, 1, 3, 4].map(|attr| (10, 0x300, attr)),
            sent,
            sent,
        );
        latest.merge(
            &mut samples,
            10,
            Observation::known(0x300, 3, 300, received),
        );
        assert_eq!(samples[&(10, 0x300, 0)].value, None);
        assert_eq!(samples[&(10, 0x300, 1)].value, None);
        assert_eq!(samples[&(10, 0x300, 3)].value, Some(300));
        assert_eq!(samples[&(10, 0x300, 4)].value, Some(200));
        latest.merge(&mut samples, 10, Observation::known(0x300, 0, 50, before));
        assert_eq!(samples[&(10, 0x300, 0)].value, None);
    }
    #[test]
    fn membership_floor_accepts_first_new_report_but_never_an_old_unseen_path() {
        let first = Instant::now();
        let retired = first + Duration::from_secs(1);
        let mut latest = Latest::default();
        let mut samples = Samples::new();
        latest.merge(&mut samples, 10, Observation::known(0x50, 3, 1, first));
        latest.invalidate(&mut samples, [10], retired);
        latest.merge(&mut samples, 10, Observation::known(0x50, 3, 0, first));
        latest.merge(&mut samples, 10, Observation::known(0x402, 0, 2100, first));
        assert!(samples.is_empty());
        latest.merge(&mut samples, 10, Observation::known(0x50, 3, 0, retired));
        assert_eq!(samples[&(10, 0x50, 3)].value, Some(0));
    }
    #[test]
    fn uncertain_write_retires_old_aliases_but_keeps_a_new_contrary_report() {
        let first = Instant::now();
        let sent = first + Duration::from_secs(1);
        let received = sent + Duration::from_secs(1);
        let failed = received + Duration::from_secs(1);
        let mut latest = Latest::default();
        let mut samples = Samples::new();
        let paths = [(10, 0x50, 3), (11, 0xfff1_fc00, 14)];
        latest.merge(&mut samples, 10, Observation::known(0x50, 3, 1, first));
        latest.merge(
            &mut samples,
            11,
            Observation::known(0xfff1_fc00, 14, 0, received),
        );
        latest.invalidate_older(&mut samples, paths, sent, failed);
        assert_eq!(samples[&paths[0]].value, None);
        assert_eq!(samples[&paths[1]].value, Some(0));
        assert_eq!(samples[&paths[1]].received, received);
    }
    #[test]
    fn an_older_batch_cannot_restore_a_cleared_measurement_or_refresh_its_age() {
        let first = Instant::now();
        let last = first + Duration::from_secs(1);
        let old = Observation::known(0x90, 8, 100, first);
        let mut order = Latest::default();
        let mut values = Samples::new();
        order.merge(
            &mut values,
            2,
            Observation {
                value: None,
                received: last,
                ..old
            },
        );
        order.merge(&mut values, 2, old);
        assert_eq!(values[&(2, 0x90, 8)].value, None);
        order.merge(&mut values, 3, old);
        assert_eq!(values[&(3, 0x90, 8)].received, first);
        order.merge(
            &mut values,
            2,
            Observation {
                received: last + Duration::from_secs(1),
                ..old
            },
        );
        assert_eq!(values[&(2, 0x90, 8)].value, Some(100));
    }
}
