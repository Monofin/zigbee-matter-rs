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
    pub fn invalidate(
        &mut self,
        samples: &mut Samples,
        endpoints: impl IntoIterator<Item = u16>,
        at: Instant,
    ) {
        for ep in endpoints {
            samples.invalidate_endpoint(ep, at);
            // The endpoint floor rejects every old path, including previously
            // unseen ones. Drop old per-path stamps so the first report from a
            // new membership may share the retirement callback's timestamp.
            self.0
                .retain(|&(endpoint, _, _), seen| endpoint != ep || *seen > at);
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
