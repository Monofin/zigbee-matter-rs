//! Coalesce report readiness without delaying observed state or owning a task.
//!
//! Matter 1.4.2 Application Cluster Specification, 2.13.6.5 and 2.13.6.9,
//! limits electrical readiness to once per second (maximum delay
//! 60 seconds). This is a protocol reporting rule, not a device settling delay.
//! https://csa-iot.org/wp-content/uploads/2025/08/3-27350_matter-1-4-2-adopted-application-cluster-specification.pdf
use crate::AttributePath;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(1);

fn color_coordinate(cluster: u32, attribute: u32) -> bool {
    cluster == 0x300 && matches!(attribute, 0 | 1 | 3 | 4 | 7 | 0x4000)
}

#[derive(Default)]
struct ColorTimer {
    value: Option<i64>,
    received: Option<Instant>,
    long: bool,
    command: Option<Instant>,
    command_baseline: Option<i64>,
    awaiting_command_sample: bool,
}

#[derive(Default)]
struct Slot {
    last: Option<Instant>,
    pending: bool,
}

/// All storage is allocated from the immutable endpoint inventory at startup.
/// Only dirty markers are retained: a pending notification always reads the
/// current projection, including unknown values after expiry, never an old sample.
pub(crate) struct Readiness {
    slots: BTreeMap<AttributePath, Slot>,
    color_timers: BTreeMap<u16, ColorTimer>,
}

impl Readiness {
    pub fn new(paths: impl IntoIterator<Item = AttributePath>) -> Self {
        let paths: Vec<_> = paths.into_iter().collect();
        Self {
            slots: paths
                .iter()
                .copied()
                .filter(|(_, cluster, attribute)| {
                    *cluster == 0x90 && matches!(*attribute, 4..=14 | 17)
                        || color_coordinate(*cluster, *attribute)
                })
                .map(|path| (path, Slot::default()))
                .collect(),
            color_timers: paths
                .into_iter()
                .filter(|&(_, cl, attr)| cl == 0x300 && attr == 2)
                .map(|(ep, _, _)| (ep, ColorTimer::default()))
                .collect(),
        }
    }

    /// Colour RemainingTime is not a countdown subscription. Report starts and
    /// command-induced changes over one second, and completion of a transition
    /// lasting at least one second (Application Cluster Spec 3.2.7.4).
    /// The admission stamp distinguishes a new command from a physical countdown.
    pub fn color_timer(
        &mut self,
        ep: u16,
        value: Option<i64>,
        received: Option<Instant>,
        command: Option<Instant>,
    ) -> (bool, bool) {
        let Some(slot) = self.color_timers.get_mut(&ep) else {
            return (false, false);
        };
        if command != slot.command {
            slot.command = command;
            slot.command_baseline = slot.value.map(|value| {
                if value == i64::from(u16::MAX) {
                    return value;
                }
                let elapsed = command
                    .zip(slot.received)
                    .map(|(at, received)| at.saturating_duration_since(received).as_millis() / 100)
                    .unwrap_or(0);
                value
                    .saturating_sub(i64::try_from(elapsed).unwrap_or(i64::MAX))
                    .max(0)
            });
            slot.awaiting_command_sample = command.is_some();
        }
        let previous = slot.value;
        let mut command_delta = false;
        if let (Some(value), Some(received), Some(command)) = (value, received, command)
            && slot.awaiting_command_sample
            && received >= command
        {
            command_delta = slot
                .command_baseline
                .is_some_and(|old| (value - old).abs() > 10);
            slot.awaiting_command_sample = false;
        }
        let completed = value == Some(0) && previous.is_some_and(|old| old > 0);
        let report = match (previous, value) {
            (Some(old), Some(new)) if old != new => {
                old == 0 && new > 10 || command_delta || new == 0 && slot.long
            }
            (None, Some(new)) => new > 10 || command_delta,
            (Some(_), None) => true,
            _ => command_delta,
        };
        if value.is_some_and(|v| v >= 10) {
            slot.long = true;
        }
        if value == Some(0) {
            slot.long = false;
        }
        slot.value = value;
        slot.received = received;
        (report, completed)
    }

    pub fn changed_at_completion(
        &mut self,
        path: AttributePath,
        now: Instant,
        completed: bool,
    ) -> bool {
        if completed && color_coordinate(path.1, path.2) {
            if let Some(slot) = self.slots.get_mut(&path) {
                slot.last = Some(now);
                slot.pending = false;
            }
            true
        } else {
            self.changed(path, now)
        }
    }

    /// A final timer report may arrive after the final coordinate. Flush the
    /// pending marker then; do not retain an obsolete intermediate sample.
    pub fn complete_color(
        &mut self,
        endpoint: u16,
        now: Instant,
        mut notify: impl FnMut(AttributePath),
    ) {
        for (&path, slot) in &mut self.slots {
            if path.0 == endpoint && color_coordinate(path.1, path.2) && slot.pending {
                slot.pending = false;
                slot.last = Some(now);
                notify(path);
            }
        }
    }

    /// Record a projected change, returning whether to notify immediately.
    pub fn changed(&mut self, path: AttributePath, now: Instant) -> bool {
        let Some(slot) = self.slots.get_mut(&path) else {
            return true;
        };
        if slot.last.is_none_or(|last| now >= last + INTERVAL) {
            slot.last = Some(now);
            slot.pending = false;
            true
        } else {
            slot.pending = true;
            false
        }
    }

    /// Flush due markers in the caller's existing event loop. No spawned timer
    /// or callback can outlive that loop or retain a previous controller.
    pub fn flush(&mut self, now: Instant, mut notify: impl FnMut(AttributePath)) {
        for (&path, slot) in &mut self.slots {
            if slot.pending && slot.last.is_some_and(|last| now >= last + INTERVAL) {
                slot.pending = false;
                slot.last = Some(now);
                notify(path);
            }
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.slots
            .values()
            .filter(|slot| slot.pending)
            .filter_map(|slot| slot.last.map(|last| last + INTERVAL))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_countdown_is_quiet_but_commands_and_long_completion_are_reportable() {
        let at = Instant::now();
        let mut r = Readiness::new([(2, 0x300, 2)]);
        assert_eq!(r.color_timer(2, Some(0), Some(at), None), (false, false));
        let command = at + Duration::from_millis(1);
        assert_eq!(
            r.color_timer(2, Some(0), Some(at), Some(command)),
            (false, false)
        );
        assert_eq!(
            r.color_timer(2, Some(50), Some(command), Some(command)),
            (true, false)
        );
        for value in [40, 20, 10, 1] {
            assert_eq!(
                r.color_timer(2, Some(value), Some(command), Some(command)),
                (false, false)
            );
        }
        assert_eq!(
            r.color_timer(2, Some(0), Some(command), Some(command)),
            (true, true)
        );
        assert_eq!(
            r.color_timer(2, Some(0), Some(command), Some(command)),
            (false, false)
        );
        // A half-second transition changes real state but is not a timer report.
        assert_eq!(
            r.color_timer(2, Some(5), Some(command), Some(command)),
            (false, false)
        );
        assert_eq!(
            r.color_timer(2, Some(0), Some(command), Some(command)),
            (false, true)
        );
        assert_eq!(
            r.color_timer(2, Some(60), Some(command), Some(command)),
            (true, false)
        );
        assert_eq!(
            r.color_timer(2, Some(30), Some(command), Some(command)),
            (false, false)
        );
        let next = command + Duration::from_secs(1);
        assert_eq!(
            r.color_timer(2, Some(30), Some(command), Some(next)),
            (false, false)
        );
        assert_eq!(
            r.color_timer(2, Some(70), Some(next), Some(next)),
            (true, false)
        );
    }

    #[test]
    fn a_new_command_compares_against_the_aged_physical_timer() {
        let at = Instant::now();
        let mut r = Readiness::new([(2, 0x300, 2)]);
        r.color_timer(2, Some(50), Some(at), None);
        let command = at + Duration::from_secs(3);
        assert_eq!(
            r.color_timer(2, Some(50), Some(at), Some(command)),
            (false, false)
        );
        // The previous physical timer is now20, not its original50. Replacing
        // it with40 changes remaining duration by two seconds.
        assert_eq!(
            r.color_timer(2, Some(40), Some(command), Some(command)),
            (true, false)
        );
    }
    #[test]
    fn color_completion_flushes_only_current_dirty_coordinates() {
        let at = Instant::now();
        let path = (2, 0x300, 3);
        let other = (3, 0x300, 3);
        let mut r = Readiness::new([path, other]);
        for p in [path, other] {
            assert!(r.changed(p, at));
            assert!(!r.changed(p, at));
        }
        let mut sent = Vec::new();
        r.complete_color(2, at + Duration::from_millis(10), |p| sent.push(p));
        assert_eq!(sent, [path]);
        r.complete_color(2, at + Duration::from_millis(20), |_| {
            panic!("duplicate completion")
        });
        r.flush(at + INTERVAL, |p| sent.push(p));
        assert_eq!(sent, [path, other]);
        assert!(r.changed_at_completion(path, at + Duration::from_millis(30), true));
    }

    #[test]
    fn burst_and_expiry_share_one_due_notification_without_a_saved_value() {
        let at = Instant::now();
        let path = (2, 0x90, 4);
        let mut readiness = Readiness::new([path]);
        assert!(readiness.changed(path, at));
        for offset in [10, 50, 100, 999] {
            assert!(!readiness.changed(path, at + Duration::from_millis(offset)));
        }
        assert_eq!(readiness.next_deadline(), Some(at + INTERVAL));
        let mut ready = Vec::new();
        readiness.flush(at + Duration::from_millis(999), |p| ready.push(p));
        assert!(ready.is_empty());
        readiness.flush(at + INTERVAL, |p| ready.push(p));
        assert_eq!(ready, vec![path]);
        assert_eq!(readiness.next_deadline(), None);
        readiness.flush(at + 10 * INTERVAL, |_| panic!("duplicate readiness"));
        // Expiry and explicit unknown are ordinary changes, with the same cap.
        assert!(!readiness.changed(path, at + Duration::from_millis(1500)));
        assert_eq!(readiness.next_deadline(), Some(at + 2 * INTERVAL));
    }

    #[test]
    fn separate_quantities_and_endpoints_do_not_block_each_other_or_sensors() {
        let at = Instant::now();
        let voltage = (2, 0x90, 4);
        let power = (2, 0x90, 8);
        let other = (3, 0x90, 8);
        let ordinary = (2, 0x402, 0);
        let mut readiness = Readiness::new([voltage, power, other, ordinary]);
        assert!(readiness.changed(voltage, at));
        assert!(!readiness.changed(voltage, at));
        for path in [power, other, ordinary, ordinary] {
            assert!(readiness.changed(path, at));
        }
        let count = readiness.slots.len();
        for i in 0..10000 {
            readiness.changed(voltage, at + Duration::from_micros(i));
        }
        assert_eq!(readiness.slots.len(), count);
        assert_eq!(count, 3);
    }

    #[test]
    fn late_wakeup_flushes_once_and_does_not_catch_up_with_replays() {
        let at = Instant::now();
        let path = (2, 0x90, 8);
        let mut readiness = Readiness::new([path]);
        assert!(readiness.changed(path, at));
        assert!(!readiness.changed(path, at));
        let late = at + 5 * INTERVAL;
        let mut sent = 0;
        readiness.flush(late, |_| sent += 1);
        assert_eq!(sent, 1);
        assert_eq!(readiness.next_deadline(), None);
        assert!(!readiness.changed(path, late));
        assert_eq!(readiness.next_deadline(), Some(late + INTERVAL));
        // A new owner has no inherited deadline or delayed callback.
        let mut restarted = Readiness::new([path]);
        assert!(restarted.changed(path, late));
        assert_eq!(restarted.next_deadline(), None);
    }
}
