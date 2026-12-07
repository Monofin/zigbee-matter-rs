//! Last-known values and sightings carried across a restart.
//!
//! The bridge checkpoints its observation snapshot to `state-cache.json` every
//! 30 seconds while it changes, and again on an orderly stop. On start it puts
//! the values back with their original observation times, so a controller sees
//! the last state and the endpoint stays reachable until its normal freshness
//! timeout, as if the bridge had never stopped. A crash loses at most one
//! checkpoint interval. Entries are keyed by Matter endpoint and the device's
//! IEEE address, so a renumbered or replaced endpoint never inherits another
//! device's state.
use anyhow::{Context, Result, ensure};
use matter_frontend::{Sample, Samples};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const FILE: &str = "state-cache.json";
pub const CHECKPOINT: Duration = Duration::from_secs(30);
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Value {
    ieee: String,
    endpoint: u16,
    cluster: u32,
    attribute: u32,
    value: Option<i64>,
    unix_ms: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Active {
    ieee: String,
    endpoint: u16,
    unix_ms: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct Snapshot {
    version: u32,
    values: Vec<Value>,
    active: Vec<Active>,
}

/// One instant on both clocks, used to translate between them.
#[derive(Clone, Copy)]
pub struct Clock {
    pub now: Instant,
    pub unix_ms: u64,
}
impl Clock {
    pub fn current() -> Result<Self> {
        Ok(Self {
            now: Instant::now(),
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?,
        })
    }
    fn unix_ms(&self, at: Instant) -> u64 {
        let age: u64 = self
            .now
            .saturating_duration_since(at)
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        self.unix_ms.saturating_sub(age)
    }
    /// The instant for a wall-clock time. `None` when the time is in the future
    /// (the wall clock moved backwards) or cannot be placed on this host's clock.
    fn instant(&self, unix_ms: u64) -> Option<Instant> {
        self.now
            .checked_sub(Duration::from_millis(self.unix_ms.checked_sub(unix_ms)?))
    }
}

/// A sample that must not be replayed after a restart because the bridge's own
/// timer, which did not survive, was going to clear it.
fn transient(path: (u16, u32, u32), sample: &Sample) -> bool {
    // Occupancy is cleared by the motion hold timer.
    matches!((path.1, path.2), (0x0406, 0)) && sample.value != Some(0)
}

/// Write the snapshot for the given endpoint owners. Only endpoints with an
/// owner are saved.
pub fn save(
    dir: &Path,
    samples: &Samples,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
) -> Result<()> {
    let snapshot = Snapshot {
        version: VERSION,
        values: samples
            .iter()
            .filter(|(path, sample)| !transient(**path, sample))
            .filter_map(|(&(endpoint, cluster, attribute), sample)| {
                Some(Value {
                    ieee: format!("{:016x}", owners.get(&endpoint)?),
                    endpoint,
                    cluster,
                    attribute,
                    value: sample.value,
                    unix_ms: clock.unix_ms(sample.received),
                })
            })
            .collect(),
        active: samples
            .activity()
            .filter_map(|(endpoint, at)| {
                Some(Active {
                    ieee: format!("{:016x}", owners.get(&endpoint)?),
                    endpoint,
                    unix_ms: clock.unix_ms(at),
                })
            })
            .collect(),
    };
    let staged = dir.join(format!("{FILE}.tmp"));
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&staged)
            .with_context(|| format!("writing {}", staged.display()))?;
        file.write_all(&serde_json::to_vec(&snapshot)?)?;
        file.sync_all()?;
    }
    std::fs::rename(&staged, dir.join(FILE))?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Put saved values back for endpoints that still belong to the same device.
/// Returns how many values were restored. A missing file restores nothing; an
/// unreadable one is reported and ignored, because the cache is only a head
/// start and live reports replace it.
pub fn restore(
    dir: &Path,
    samples: &mut Samples,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
) -> usize {
    let path = dir.join(FILE);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            eprintln!("Ignoring {}: {e}", path.display());
            return 0;
        }
    };
    match parse(&text) {
        Ok(snapshot) => apply(snapshot, samples, owners, clock),
        Err(e) => {
            eprintln!("Ignoring {}: {e:#}", path.display());
            0
        }
    }
}

fn parse(text: &[u8]) -> Result<Snapshot> {
    let snapshot: Snapshot = serde_json::from_slice(text)?;
    ensure!(
        snapshot.version == VERSION,
        "unknown cache version {}",
        snapshot.version
    );
    Ok(snapshot)
}

fn apply(
    snapshot: Snapshot,
    samples: &mut Samples,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
) -> usize {
    let owned = |ieee: &str, endpoint: u16| {
        u64::from_str_radix(ieee, 16).is_ok_and(|ieee| owners.get(&endpoint) == Some(&ieee))
    };
    let mut restored = 0;
    for v in snapshot.values {
        if !owned(&v.ieee, v.endpoint) {
            continue;
        }
        let Some(received) = clock.instant(v.unix_ms) else {
            continue;
        };
        let path = (v.endpoint, v.cluster, v.attribute);
        let sample = Sample {
            value: v.value,
            received,
        };
        if transient(path, &sample) {
            continue;
        }
        samples.insert(path, sample);
        restored += 1;
    }
    for a in snapshot.active {
        if owned(&a.ieee, a.endpoint)
            && let Some(at) = clock.instant(a.unix_ms)
        {
            samples.mark_active(a.endpoint, at);
        }
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock() -> Clock {
        Clock {
            now: Instant::now() + Duration::from_secs(10_000),
            unix_ms: 2_000_000_000_000,
        }
    }

    #[test]
    fn values_and_sightings_return_with_their_original_times() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let before = clock();
        let owners = BTreeMap::from([(3, 0xa4c1381f7de33ba8), (4, 0xccccccfffe2c4376)]);
        let mut samples = Samples::new();
        let seen = before.now - Duration::from_secs(60);
        for (path, value) in [
            ((4, 6, 0), Some(1)),
            ((4, 8, 0), Some(200)),
            ((4, 0x300, 7), None),
            ((3, 0x406, 0), Some(1)),
            ((9, 6, 0), Some(1)),
        ] {
            samples.insert(
                path,
                Sample {
                    value,
                    received: seen,
                },
            );
        }
        samples.mark_active(4, seen);
        save(dir.path(), &samples, &owners, before)?;

        // Two minutes later, on a fresh process.
        let after = Clock {
            now: before.now + Duration::from_secs(120),
            unix_ms: before.unix_ms + 120_000,
        };
        let mut restored = Samples::new();
        assert_eq!(restore(dir.path(), &mut restored, &owners, after), 3);
        assert_eq!(restored.get(&(4, 6, 0)).and_then(|s| s.value), Some(1));
        assert_eq!(
            restored.get(&(4, 6, 0)).map(|s| after.now - s.received),
            Some(Duration::from_secs(180))
        );
        assert_eq!(restored.get(&(4, 0x300, 7)).map(|s| s.value), Some(None));
        assert!(
            restored.get(&(3, 0x406, 0)).is_none(),
            "occupied is not replayed"
        );
        assert!(
            restored.get(&(9, 6, 0)).is_none(),
            "endpoint without an owner"
        );
        assert_eq!(
            restored.activity().collect::<Vec<_>>(),
            [(4, after.now - Duration::from_secs(180))]
        );
        Ok(())
    }

    #[test]
    fn an_endpoint_now_owned_by_another_device_starts_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let c = clock();
        let mut samples = Samples::new();
        samples.insert(
            (4, 6, 0),
            Sample {
                value: Some(1),
                received: c.now,
            },
        );
        save(dir.path(), &samples, &BTreeMap::from([(4, 1)]), c)?;
        let mut restored = Samples::new();
        assert_eq!(
            restore(dir.path(), &mut restored, &BTreeMap::from([(4, 2)]), c),
            0
        );
        assert!(restored.is_empty());
        Ok(())
    }

    #[test]
    fn unoccupied_is_kept_and_a_future_time_is_dropped() {
        let c = clock();
        let owners = BTreeMap::from([(5, 7)]);
        let snapshot = Snapshot {
            version: VERSION,
            values: vec![
                Value {
                    ieee: "0000000000000007".into(),
                    endpoint: 5,
                    cluster: 0x406,
                    attribute: 0,
                    value: Some(0),
                    unix_ms: c.unix_ms - 5,
                },
                Value {
                    ieee: "0000000000000007".into(),
                    endpoint: 5,
                    cluster: 0x402,
                    attribute: 0,
                    value: Some(2100),
                    unix_ms: c.unix_ms + 60_000,
                },
            ],
            active: vec![],
        };
        let mut samples = Samples::new();
        assert_eq!(apply(snapshot, &mut samples, &owners, c), 1);
        assert_eq!(samples.get(&(5, 0x406, 0)).and_then(|s| s.value), Some(0));
    }

    #[test]
    fn reachability_lasts_until_the_freshness_timeout_of_the_last_sighting() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let before = clock();
        let owners = BTreeMap::from([(5, 7)]);
        let mut samples = Samples::new();
        let seen = before.now - Duration::from_secs(50 * 60);
        samples.insert(
            (5, 0x402, 0),
            Sample {
                value: Some(2100),
                received: seen,
            },
        );
        samples.mark_active(5, seen);
        save(dir.path(), &samples, &owners, before)?;
        let after = Clock {
            now: before.now + Duration::from_secs(5 * 60),
            unix_ms: before.unix_ms + 5 * 60 * 1000,
        };
        let hour = Duration::from_secs(3600);
        let mut restored = Samples::new();
        restore(dir.path(), &mut restored, &owners, after);
        assert!(
            restored.reachable(5, after.now, hour),
            "55 minutes after the sighting"
        );
        assert!(!restored.reachable(5, after.now + Duration::from_secs(6 * 60), hour));
        Ok(())
    }

    #[test]
    fn an_unreadable_cache_is_ignored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join(FILE), b"{")?;
        let mut samples = Samples::new();
        assert_eq!(
            restore(dir.path(), &mut samples, &BTreeMap::new(), clock()),
            0
        );
        std::fs::write(
            dir.path().join(FILE),
            br#"{"version":9,"values":[],"active":[]}"#,
        )?;
        assert_eq!(
            restore(dir.path(), &mut samples, &BTreeMap::new(), clock()),
            0
        );
        Ok(())
    }
}
