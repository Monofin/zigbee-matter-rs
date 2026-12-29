//! Last-known values and sightings carried across a restart.
//!
//! On start the bridge puts saved values back with their original observation
//! times, so a controller sees the last state and the endpoint stays reachable
//! until its normal freshness timeout, as if the bridge had never stopped. An
//! endpoint that was unreachable stays so until its device is heard again.
//! Entries are keyed by Matter endpoint and the device's IEEE address, so a
//! renumbered or replaced endpoint never inherits another device's state.
//!
//! The cache is only a head start, so it is written for small boards with slow,
//! wear-limited storage, and never on the thread that carries Zigbee reports to
//! Matter. A background [`Writer`] at low CPU and I/O priority takes the newest
//! snapshot. Every [`CHECKPOINT`] while values change it copies the snapshot to
//! an optional RAM-backed `volatile_dir` (for example under `/run`), without
//! forcing it to disk; that copy survives a bridge restart or upgrade. Only every
//! `state_flush_minutes`, and on an orderly stop, does it write `state-cache.json`
//! in the state directory and sync it. On start the newer of the two copies wins,
//! so after a reboot the bridge falls back to the last flushed copy.
use anyhow::{Context, Result, ensure};
use matter_frontend::{Sample, Samples};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const FILE: &str = "state-cache.json";
pub const CHECKPOINT: Duration = Duration::from_secs(30);
pub const DEFAULT_FLUSH_MINUTES: u32 = 30;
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
    /// When this copy was written; the newer of two copies is restored.
    #[serde(default)]
    written_unix_ms: u64,
    values: Vec<Value>,
    active: Vec<Active>,
    /// Endpoints whose device missed a frame and was not heard since, and when.
    #[serde(default)]
    unreachable: Vec<Active>,
    /// Devices known to keep their receiver on when idle.
    #[serde(default)]
    listening: Vec<String>,
}

/// What a restart put back.
#[derive(Debug, Default, PartialEq)]
pub struct Restored {
    pub values: usize,
    /// The copy it came from.
    pub from: Option<PathBuf>,
    /// Devices known to keep their receiver on when idle.
    pub listening: BTreeSet<u64>,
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

/// Write and sync `state-cache.json` in `dir` for the given endpoint owners.
/// Only endpoints with an owner are saved.
#[cfg(test)]
pub fn save(
    dir: &Path,
    samples: &Samples,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
) -> Result<()> {
    save_file(&dir.join(FILE), samples, &BTreeSet::new(), owners, clock, true)
}

/// Write the snapshot to `path` through a staged file and a rename, so a reader
/// sees the old or the new copy. `durable` syncs the file and its directory;
/// a RAM-backed copy skips both.
pub fn save_file(
    path: &Path,
    samples: &Samples,
    listening: &BTreeSet<u64>,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
    durable: bool,
) -> Result<()> {
    let sighting = |(endpoint, at)| {
        Some(Active {
            ieee: format!("{:016x}", owners.get(&endpoint)?),
            endpoint,
            unix_ms: clock.unix_ms(at),
        })
    };
    let snapshot = Snapshot {
        version: VERSION,
        written_unix_ms: clock.unix_ms,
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
        active: samples.activity().filter_map(sighting).collect(),
        unreachable: samples.unreachable().filter_map(sighting).collect(),
        listening: listening.iter().map(|ieee| format!("{ieee:016x}")).collect(),
    };
    let dir = path.parent().context("cache path has no directory")?;
    let mut staged = path.as_os_str().to_owned();
    staged.push(".tmp");
    let staged = PathBuf::from(staged);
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
        if durable {
            file.sync_all()?;
        }
    }
    std::fs::rename(&staged, path)?;
    if durable {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Put saved values back for endpoints that still belong to the same device.
/// Returns how many values were restored. A missing file restores nothing; an
/// unreadable one is reported and ignored, because the cache is only a head
/// start and live reports replace it.
#[cfg(test)]
pub fn restore(
    dir: &Path,
    samples: &mut Samples,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
) -> usize {
    restore_newest(&[dir.join(FILE)], samples, owners, clock).values
}

/// Restore from the most recently written readable copy among `paths`, and
/// say which one was used.
pub fn restore_newest(
    paths: &[PathBuf],
    samples: &mut Samples,
    owners: &BTreeMap<u16, u64>,
    clock: Clock,
) -> Restored {
    let newest = paths
        .iter()
        .filter_map(|path| {
            let text = match std::fs::read(path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => {
                    eprintln!("Ignoring {}: {e}", path.display());
                    return None;
                }
            };
            match parse(&text) {
                Ok(snapshot) => Some((snapshot, path)),
                Err(e) => {
                    eprintln!("Ignoring {}: {e:#}", path.display());
                    None
                }
            }
        })
        .max_by_key(|(snapshot, _)| snapshot.written_unix_ms);
    match newest {
        Some((snapshot, path)) => Restored {
            listening: snapshot.listening.iter().filter_map(|i| u64::from_str_radix(i, 16).ok()).collect(),
            values: apply(snapshot, samples, owners, clock),
            from: Some(path.clone()),
        },
        None => Restored::default(),
    }
}

/// Where the [`Writer`] keeps its two copies.
#[derive(Clone)]
pub struct Places {
    /// The synced copy in the state directory, written rarely.
    pub durable: PathBuf,
    /// An optional copy on RAM-backed storage, refreshed every checkpoint.
    pub volatile: Option<PathBuf>,
}

#[derive(Default)]
struct Pending {
    samples: Option<(Samples, BTreeSet<u64>)>,
    durable: bool,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<Pending>,
    wake: Condvar,
}

/// Saves snapshots on a background thread so that serialising and syncing the
/// cache never delays a report. It keeps only the newest snapshot offered.
pub struct Writer {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    volatile: bool,
}

impl Writer {
    pub fn spawn(places: Places, owners: BTreeMap<u16, u64>) -> Result<Self> {
        let shared = Arc::new(Shared::default());
        let volatile = places.volatile.is_some();
        let thread = std::thread::Builder::new()
            .name("state-writer".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    lower_priority();
                    run(&shared, &places, &owners)
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
            volatile,
        })
    }

    /// Whether checkpoints have a RAM-backed copy to refresh.
    pub fn has_volatile(&self) -> bool {
        self.volatile
    }

    /// Hand over a snapshot, replacing any not yet written. `durable` also
    /// asks for the synced copy; the request sticks until written. `listening`
    /// is the devices known to keep their receiver on when idle.
    pub fn offer(&self, samples: Samples, listening: BTreeSet<u64>, durable: bool) {
        let mut pending = lock(&self.shared.pending);
        pending.samples = Some((samples, listening));
        pending.durable |= durable;
        self.shared.wake.notify_one();
    }

    /// Write a final synced copy and wait for the thread to finish.
    pub fn finish(mut self, samples: Samples, listening: BTreeSet<u64>) {
        {
            let mut pending = lock(&self.shared.pending);
            pending.samples = Some((samples, listening));
            pending.durable = true;
            pending.stop = true;
            self.shared.wake.notify_one();
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("Saving {FILE} on stop failed: writer thread panicked");
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        lock(&self.shared.pending).stop = true;
        self.shared.wake.notify_one();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn run(shared: &Shared, places: &Places, owners: &BTreeMap<u16, u64>) {
    loop {
        let (samples, durable, stop) = {
            let mut pending = lock(&shared.pending);
            while pending.samples.is_none() && !pending.stop {
                pending = shared.wake.wait(pending).unwrap_or_else(|e| e.into_inner());
            }
            let durable = std::mem::take(&mut pending.durable);
            (pending.samples.take(), durable, pending.stop)
        };
        if let Some((samples, listening)) = samples {
            match Clock::current() {
                Ok(clock) => {
                    if let Some(path) = &places.volatile
                        && let Err(e) = save_file(path, &samples, &listening, owners, clock, false)
                    {
                        eprintln!("State cache copy to {} failed: {e:#}", path.display());
                    }
                    if durable
                        && let Err(e) = save_file(&places.durable, &samples, &listening, owners, clock, true)
                    {
                        eprintln!(
                            "State cache flush to {} failed: {e:#}",
                            places.durable.display()
                        );
                    }
                }
                Err(e) => eprintln!("State cache not written: {e:#}"),
            }
        }
        if stop && lock(&shared.pending).samples.is_none() {
            return;
        }
    }
}

/// Keep the writer out of the way of the report path: lowest CPU niceness
/// that an unprivileged process may take, and the lowest best-effort I/O
/// priority. Failures leave the defaults in place.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    unsafe {
        // On Linux both calls with `who == 0` apply to the calling thread only.
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_BE: libc::c_long = 2;
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0 as libc::c_long,
            (IOPRIO_CLASS_BE << 13) | 7,
        );
    }
}

/// Whether `dir` sits on RAM-backed storage, so frequent copies cost no wear.
pub fn ram_backed(dir: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::statfs(c.as_ptr(), &mut fs) } == 0,
        "{}: {}",
        dir.display(),
        std::io::Error::last_os_error()
    );
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    #[allow(clippy::unnecessary_cast)]
    let kind = fs.f_type as i64;
    Ok(kind == TMPFS_MAGIC || kind == RAMFS_MAGIC)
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
    for a in snapshot.unreachable {
        if owned(&a.ieee, a.endpoint)
            && let Some(at) = clock.instant(a.unix_ms)
        {
            samples.mark_unreachable(a.endpoint, at);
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
            written_unix_ms: 0,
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
            unreachable: vec![],
            listening: vec![],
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
    fn an_unreachable_endpoint_stays_so_until_it_is_heard_again() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let before = clock();
        let owners = BTreeMap::from([(5, 7), (6, 8), (7, 9)]);
        let mut samples = Samples::new();
        let ago = |seconds| before.now - Duration::from_secs(seconds);
        for ep in 5..=7 {
            samples.mark_active(ep, ago(3000));
            samples.mark_unreachable(ep, ago(1000));
        }
        samples.mark_active(6, ago(500));
        let path = dir.path().join(FILE);
        save_file(&path, &samples, &[7, 8].into(), &owners, before, true)?;
        let mut restored = Samples::new();
        restored.set_quiet(5..=7);
        // Endpoint 7 is another device now.
        let owners = BTreeMap::from([(5, 7), (6, 8), (7, 10)]);
        let found = restore_newest(&[path], &mut restored, &owners, before);
        assert_eq!(found.listening, [7, 8].into());
        assert_eq!(restored.unreachable().map(|(ep, _)| ep).collect::<Vec<_>>(), [5]);
        restored.mark_active(7, before.now);
        let reachable = |s: &Samples, ep| s.reachable(ep, before.now, Duration::from_secs(3600));
        assert!(!reachable(&restored, 5) && reachable(&restored, 6) && reachable(&restored, 7));
        restored.mark_active(5, before.now);
        assert!(reachable(&restored, 5));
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

    fn one_value(at: Instant) -> Samples {
        let mut samples = Samples::new();
        samples.insert(
            (5, 0x402, 0),
            Sample {
                value: Some(2100),
                received: at,
            },
        );
        samples
    }

    #[test]
    fn the_newer_copy_wins_and_an_older_format_still_restores() -> Result<()> {
        let flash = tempfile::tempdir()?;
        let ram = tempfile::tempdir()?;
        let owners = BTreeMap::from([(5, 7)]);
        let c = clock();
        let (durable, volatile) = (flash.path().join(FILE), ram.path().join("copy.json"));
        save_file(&durable, &one_value(c.now), &BTreeSet::new(), &owners, c, true)?;
        let later = Clock {
            now: c.now + Duration::from_secs(60),
            unix_ms: c.unix_ms + 60_000,
        };
        let mut newer = one_value(later.now);
        newer.insert(
            (5, 0x405, 0),
            Sample {
                value: Some(4000),
                received: later.now,
            },
        );
        save_file(&volatile, &newer, &BTreeSet::new(), &owners, later, false)?;
        let paths = [durable.clone(), volatile.clone()];
        let mut restored = Samples::new();
        assert_eq!(
            restore_newest(&paths, &mut restored, &owners, later),
            Restored { values: 2, from: Some(volatile.clone()), listening: BTreeSet::new() }
        );
        // After a reboot the RAM copy is gone and the flushed copy is used.
        std::fs::remove_file(&volatile)?;
        let mut restored = Samples::new();
        assert_eq!(
            restore_newest(&paths, &mut restored, &owners, later),
            Restored { values: 1, from: Some(durable.clone()), listening: BTreeSet::new() }
        );
        // Files written before copies carried a time still restore.
        std::fs::write(
            &durable,
            br#"{"version":1,"values":[{"ieee":"0000000000000007","endpoint":5,"cluster":1026,"attribute":0,"value":1,"unix_ms":1999999999000}],"active":[]}"#,
        )?;
        let mut restored = Samples::new();
        assert_eq!(restore_newest(&paths, &mut restored, &owners, c).values, 1);
        Ok(())
    }

    #[test]
    fn the_writer_copies_to_ram_and_flushes_only_when_asked() -> Result<()> {
        let flash = tempfile::tempdir()?;
        let ram = tempfile::tempdir()?;
        let places = Places {
            durable: flash.path().join(FILE),
            volatile: Some(ram.path().join("copy.json")),
        };
        let (durable, volatile) = (places.durable.clone(), places.volatile.clone().unwrap());
        let owners = BTreeMap::from([(5, 7)]);
        let writer = Writer::spawn(places, owners)?;
        assert!(writer.has_volatile());
        writer.offer(one_value(Instant::now()), BTreeSet::new(), false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !volatile.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(volatile.exists(), "RAM copy written");
        assert!(!durable.exists(), "no flush without a request");
        writer.finish(one_value(Instant::now()), BTreeSet::new());
        assert!(durable.exists(), "flushed on stop");
        Ok(())
    }
}
