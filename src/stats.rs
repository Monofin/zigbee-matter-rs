//! Always-on delivery statistics, per Matter controller and per Zigbee device.
//!
//! Every measurement lands in the current wall-clock hour. At the end of the
//! hour the bridge logs a digest and appends it to `stats-digest.jsonl` in
//! the state directory, so trends outlive the container's rotated logs.
//!
//! Latencies are skewed: most are quick and a few are very slow. So a spread
//! is summarised by its geometric mean and geometric standard deviation (a
//! factor: about two thirds of values lie within mean ÷ factor and mean ×
//! factor), with the fastest and slowest and when they happened. The five
//! worst events of each measure are kept whole, so an outlier can be traced.
//!
//! Measures:
//! - Matter ack: from the first transmission of a reliable message to a
//!   controller until it acknowledged, with resends; or never acknowledged.
//! - Update wait and update ack: how long a state change waited for its report
//!   to a controller, and how long that report took. Weft does not give these,
//!   so they appear only in digests stored by the bridge before it used Weft.
//! - Zigbee delivery: from sending a frame to a device until the network
//!   confirmed delivery (or the device answered, if that came first), or
//!   failed to.
//! - Command: from taking up a controller's command until the device
//!   confirmed the new state, or the command failed.
//! - Send slot wait: how long a frame to a Zigbee device waited in the
//!   radio loop's queue for one of the pipelined send slots, counted for the
//!   radio as a whole; its worst events say how many slots were on air.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The digest file in the state directory, and its predecessor once full.
pub const DIGEST: &str = "stats-digest.jsonl";
const DIGEST_OLD: &str = "stats-digest.1.jsonl";
/// The digest file is rolled over at this size, keeping one predecessor.
/// Daniels' first hour, with 19 controllers and the house's devices, took
/// 26 KB: two files of 256 MB keep about two years.
const DIGEST_MAX: u64 = 256 << 20;
/// Whole events kept for each measure in an hour.
const WORST: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Measure {
    MatterAck,
    UpdateWait,
    UpdateAck,
    ZigbeeDelivery,
    Command,
    SlotWait,
}

impl Measure {
    const ALL: [Measure; 6] =
        [Self::MatterAck, Self::UpdateWait, Self::UpdateAck, Self::ZigbeeDelivery, Self::Command, Self::SlotWait];

    fn name(self) -> &'static str {
        match self {
            Self::MatterAck => "Matter ack",
            Self::UpdateWait => "update wait",
            Self::UpdateAck => "update ack",
            Self::ZigbeeDelivery => "Zigbee delivery",
            Self::Command => "command",
            Self::SlotWait => "send slot wait",
        }
    }

    fn failure(self) -> &'static str {
        match self {
            Self::MatterAck | Self::UpdateAck => "not acknowledged",
            Self::UpdateWait => "failed",
            Self::ZigbeeDelivery => "not delivered",
            Self::Command | Self::SlotWait => "failed",
        }
    }
}

/// Whom a measurement is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subject {
    /// A Matter controller: its fabric index and node ID.
    Controller { fabric: u8, node: u64 },
    /// A Zigbee device, by IEEE address.
    Device(u64),
    /// The coordinator radio as a whole.
    Radio,
}

/// A spread of latencies, in microseconds.
#[derive(Clone, Debug, Default)]
struct Spread {
    count: u64,
    sum_ln: f64,
    sum_ln2: f64,
    fastest: Option<(u64, SystemTime)>,
    slowest: Option<(u64, SystemTime)>,
    failed: u64,
    /// Messages that needed at least one resend, and resends in all.
    resent: u64,
    resends: u64,
    /// Where the subject was last reached, for a controller.
    address: Option<String>,
    /// For update waits: how often each gate held the change longest.
    held: BTreeMap<&'static str, u64>,
}

impl Spread {
    fn add(&mut self, micros: u64, at: SystemTime) {
        let ln = (micros.max(1) as f64).ln();
        self.count += 1;
        self.sum_ln += ln;
        self.sum_ln2 += ln * ln;
        if self.fastest.is_none_or(|(f, _)| micros < f) {
            self.fastest = Some((micros, at));
        }
        if self.slowest.is_none_or(|(s, _)| micros > s) {
            self.slowest = Some((micros, at));
        }
    }

    /// The geometric mean, and the geometric standard deviation as a factor
    /// (1 when there are fewer than two values).
    fn geometric(&self) -> Option<(f64, f64)> {
        if self.count == 0 {
            return None;
        }
        let n = self.count as f64;
        let mean = self.sum_ln / n;
        let sd = if self.count > 1 {
            ((self.sum_ln2 - self.sum_ln * self.sum_ln / n) / (n - 1.0)).max(0.0).sqrt()
        } else {
            0.0
        };
        Some((mean.exp(), sd.exp()))
    }
}

#[derive(Clone, Debug)]
struct Event {
    subject: Subject,
    micros: u64,
    failed: bool,
    at: SystemTime,
    detail: String,
}

impl Event {
    /// Failures rank worst, then the slowest.
    fn rank(&self) -> (bool, u64) {
        (self.failed, self.micros)
    }
}

#[derive(Default)]
struct Hour {
    start: Option<SystemTime>,
    spreads: BTreeMap<(Subject, Measure), Spread>,
    worst: BTreeMap<Measure, Vec<Event>>,
}

impl Hour {
    fn record(&mut self, subject: Subject, measure: Measure, event: Measurement) -> &mut Spread {
        let Measurement { micros, failed, at, detail } = event;
        let spread = self.spreads.entry((subject, measure)).or_default();
        if failed {
            spread.failed += 1;
        } else {
            spread.add(micros, at);
        }
        let worst = self.worst.entry(measure).or_default();
        let event = Event { subject, micros, failed, at, detail };
        if worst.len() < WORST || worst.last().is_some_and(|w| event.rank() > w.rank()) {
            let at = worst.partition_point(|w| w.rank() >= event.rank());
            worst.insert(at, event);
            worst.truncate(WORST);
        }
        self.spreads.get_mut(&(subject, measure)).expect("inserted above")
    }
}

struct Measurement {
    micros: u64,
    failed: bool,
    at: SystemTime,
    detail: String,
}

#[derive(Default)]
struct State {
    hour: Hour,
    names: BTreeMap<u64, String>,
    endpoints: BTreeMap<u16, u64>,
    dir: Option<PathBuf>,
    last: Option<Digest>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(State::default))
}

/// One row of a digest: a measure of one subject over the hour.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Row {
    pub subject: String,
    pub measure: String,
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geo_mean_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geo_sd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fastest: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slowest: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub resent: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub resends: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held: BTreeMap<String, u64>,
}

/// One of the worst events of an hour.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Worst {
    pub measure: String,
    pub subject: String,
    pub us: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// Unix seconds.
    pub at: u64,
    pub detail: String,
}

/// An hour's digest, as logged and as stored.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Digest {
    /// Unix seconds of the start and end of the period.
    pub from: u64,
    pub to: u64,
    pub rows: Vec<Row>,
    pub worst: Vec<Worst>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn micros(d: Duration) -> u64 {
    d.as_micros().min(u128::from(u64::MAX)) as u64
}

/// The Home names of the bridged devices, and which device each bridged
/// endpoint belongs to.
pub fn set_names(names: BTreeMap<u64, String>, endpoints: BTreeMap<u16, u64>) {
    with(|s| {
        s.names = names;
        s.endpoints = endpoints;
    });
}

fn label(names: &BTreeMap<u64, String>, subject: Subject) -> String {
    match subject {
        Subject::Controller { fabric, node } => format!("controller fab {fabric} node {node:x}"),
        Subject::Device(ieee) => match names.get(&ieee) {
            Some(name) => format!("{name} ({ieee:016x})"),
            None => format!("{ieee:016x}"),
        },
        Subject::Radio => "radio".to_owned(),
    }
}

fn record(subject: Subject, measure: Measure, micros: u64, failed: bool, detail: impl FnOnce(&BTreeMap<u64, String>) -> String) {
    with(|s| {
        let at = SystemTime::now();
        s.hour.start.get_or_insert(at);
        let detail = detail(&s.names);
        s.hour.record(subject, measure, Measurement { micros, failed, at, detail });
    });
}

/// Reliable messages to a Matter controller were acknowledged or given up
/// on. Weft counts them per controller, without addresses or report waits.
pub fn on_delivery(d: &matter_frontend::Delivery) {
    let subject = Subject::Controller { fabric: d.fabric, node: d.node };
    let who = format!("fab {} node {:x}", d.fabric, d.node);
    if d.retransmissions > 0 || d.failed > 0 {
        log::info!(
            target: "latency",
            "Matter messages to {who}: {} acknowledged, {} given up ({} reports, {} subscriptions ended), {} resends",
            d.acknowledged.len(), d.failed, d.reports_failed, d.subscriptions_ended, d.retransmissions
        );
    }
    with(|s| {
        let at = SystemTime::now();
        s.hour.start.get_or_insert(at);
        let mut spread = None;
        for &elapsed in &d.acknowledged {
            let us = micros(elapsed);
            let detail = format!("Matter message to {who}: acknowledged after {}", show(us));
            spread = Some(s.hour.record(subject, Measure::MatterAck, Measurement { micros: us, failed: false, at, detail }));
        }
        for _ in 0..d.failed {
            let detail = format!("Matter message to {who}: not acknowledged, given up");
            spread = Some(s.hour.record(subject, Measure::MatterAck, Measurement { micros: 0, failed: true, at, detail }));
        }
        if let Some(spread) = spread
            && d.retransmissions > 0
        {
            spread.resent += 1;
            spread.resends += d.retransmissions;
        }
    });
}

/// A frame to a Zigbee device was delivered (`status` 0) or not.
pub fn zigbee_delivery(ieee: u64, endpoint: u8, cluster: u16, elapsed: Duration, status: u8) {
    let us = micros(elapsed);
    record(Subject::Device(ieee), Measure::ZigbeeDelivery, us, status != 0, |names| {
        let who = label(names, Subject::Device(ieee));
        if status == 0 {
            format!("frame to {who} ep {endpoint:#04x} cluster {cluster:#06x}: delivered after {}", show(us))
        } else {
            format!("frame to {who} ep {endpoint:#04x} cluster {cluster:#06x}: not delivered (status {status:#04x}) after {}", show(us))
        }
    });
}

/// A frame to a Zigbee device was answered before the network confirmed its
/// delivery: delivered within `elapsed`, which counts as its delivery time.
pub fn zigbee_answered(ieee: u64, endpoint: u8, cluster: u16, elapsed: Duration) {
    let us = micros(elapsed);
    record(Subject::Device(ieee), Measure::ZigbeeDelivery, us, false, |names| {
        format!(
            "frame to {} ep {endpoint:#04x} cluster {cluster:#06x}: answered after {}, before its delivery confirmation",
            label(names, Subject::Device(ieee)),
            show(us)
        )
    });
}

/// A controller's command on a bridged endpoint finished.
pub fn command(endpoint: u16, operation: &dyn std::fmt::Debug, queued: Duration, done: Duration, ok: bool) {
    let Some(ieee) = with(|s| s.endpoints.get(&endpoint).copied()) else { return };
    let us = micros(done);
    record(Subject::Device(ieee), Measure::Command, us, !ok, |names| {
        format!(
            "command {operation:?} on {} endpoint {endpoint}: {} after {} (queued {})",
            label(names, Subject::Device(ieee)),
            if ok { "done" } else { "failed" },
            show(us),
            show(micros(queued)),
        )
    });
}

/// A frame to a Zigbee device took a send slot after `waited` in the queue,
/// leaving `on_air` of `limit` slots taken and `waiting` sends behind it.
#[allow(clippy::too_many_arguments)]
pub fn slot_wait(ieee: u64, endpoint: u8, cluster: u16, waited: Duration, on_air: usize, limit: usize, waiting: usize, resends: u8) {
    let us = micros(waited);
    record(Subject::Radio, Measure::SlotWait, us, false, |names| {
        format!(
            "frame to {} ep {endpoint:#04x} cluster {cluster:#06x}: waited {} for a send slot, {on_air} of {limit} on air, {waiting} waiting{}",
            label(names, Subject::Device(ieee)),
            show(us),
            if resends > 0 { " (resend)" } else { "" }
        )
    });
}

/// A duration in microseconds, for people.
fn show(us: u64) -> String {
    if us < 1_000 {
        format!("{us} us")
    } else if us < 1_000_000 {
        format!("{:.1} ms", us as f64 / 1e3)
    } else {
        format!("{:.2} s", us as f64 / 1e6)
    }
}

/// Close the hour: its digest, with the period ending `now`.
fn close(s: &mut State, now: SystemTime) -> Option<Digest> {
    let hour = std::mem::take(&mut s.hour);
    let from = hour.start?;
    let names = &s.names;
    let rows = hour
        .spreads
        .iter()
        .map(|(&(subject, measure), spread)| {
            let geometric = spread.geometric();
            Row {
                subject: label(names, subject),
                measure: measure.name().to_owned(),
                count: spread.count,
                geo_mean_us: geometric.map(|(m, _)| m.round() as u64),
                geo_sd: geometric.map(|(_, sd)| (sd * 100.0).round() / 100.0),
                fastest: spread.fastest.map(|(us, at)| (us, unix(at))),
                slowest: spread.slowest.map(|(us, at)| (us, unix(at))),
                failed: spread.failed,
                resent: spread.resent,
                resends: spread.resends,
                address: spread.address.clone(),
                held: spread.held.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect(),
            }
        })
        .collect();
    let worst = Measure::ALL
        .iter()
        .flat_map(|m| hour.worst.get(m).into_iter().flatten().map(move |e| (m, e)))
        .map(|(m, e)| Worst { measure: m.name().to_owned(), subject: label(names, e.subject), us: e.micros, failed: e.failed, at: unix(e.at), detail: e.detail.clone() })
        .collect();
    Some(Digest { from: unix(from), to: unix(now), rows, worst })
}

/// "HH:MM:SS" in UTC.
fn clock(unix: u64) -> String {
    let t = unix % 86_400;
    format!("{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

/// "YYYY-MM-DD" in UTC.
fn date(unix: u64) -> String {
    // Howard Hinnant's days-to-civil.
    let z = (unix / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

impl Digest {
    /// The digest as lines for the log and for `--matter-stats`.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "{} {}–{} UTC: {} spreads, {} worst events",
            date(self.from),
            clock(self.from),
            clock(self.to),
            self.rows.len(),
            self.worst.len()
        )];
        for row in &self.rows {
            let mut line = format!("  {}, {}: {}", row.subject, row.measure, row.count);
            if let (Some(mean), Some(sd)) = (row.geo_mean_us, row.geo_sd) {
                line += &format!(", geo mean {} ×{sd:.2}", show(mean));
            }
            if let Some((us, at)) = row.fastest {
                line += &format!(", fastest {} at {}", show(us), clock(at));
            }
            if let Some((us, at)) = row.slowest {
                line += &format!(", slowest {} at {}", show(us), clock(at));
            }
            if row.failed > 0 {
                let failure = Measure::ALL.iter().find(|m| m.name() == row.measure).map_or("failed", |m| m.failure());
                line += &format!(", {} {failure}", row.failed);
            }
            if row.resent > 0 {
                line += &format!(", {} resent ({} resends)", row.resent, row.resends);
            }
            if !row.held.is_empty() {
                let held: Vec<_> = row.held.iter().map(|(k, v)| format!("{k} {v}")).collect();
                line += &format!(", held by {}", held.join(", "));
            }
            if let Some(address) = &row.address {
                line += &format!(", at {address}");
            }
            lines.push(line);
        }
        for w in &self.worst {
            lines.push(format!("  worst {} at {}: {}", w.measure, clock(w.at), w.detail));
        }
        lines
    }
}

/// Keep digests in `dir`.
pub fn start(dir: &Path) {
    with(|s| s.dir = Some(dir.to_owned()));
    matter_frontend::set_delivery_observer(on_delivery);
    tokio::spawn(async {
        loop {
            // Until the next wall-clock hour.
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            let next = Duration::from_secs((now.as_secs() / 3600 + 1) * 3600);
            tokio::time::sleep(next.saturating_sub(now)).await;
            digest_now();
        }
    });
}

/// Close the current hour: log its digest and store it.
pub fn digest_now() {
    let (digest, dir) = with(|s| {
        let digest = close(s, SystemTime::now());
        if let Some(digest) = &digest {
            s.last = Some(digest.clone());
        }
        (digest, s.dir.clone())
    });
    let Some(digest) = digest else { return };
    for line in digest.lines() {
        log::info!(target: "stats", "{line}");
    }
    if let Some(dir) = dir
        && let Err(e) = store(&dir, &digest)
    {
        log::error!(target: "stats", "Statistics digest not stored: {e:#}");
    }
}

fn store(dir: &Path, digest: &Digest) -> Result<()> {
    let path = dir.join(DIGEST);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= DIGEST_MAX) {
        std::fs::rename(&path, dir.join(DIGEST_OLD)).context("rolling the digest file over")?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path).with_context(|| format!("opening {}", path.display()))?;
    let mut line = serde_json::to_vec(digest)?;
    line.push(b'\n');
    file.write_all(&line)?;
    Ok(())
}

/// The current hour so far, and the last full hour.
pub fn current() -> Vec<String> {
    let (so_far, last) = with(|s| {
        let start = s.hour.start;
        let so_far = start.and_then(|_| {
            // A copy of the hour, closed now without disturbing it.
            let mut copy = State { hour: Hour { start, spreads: s.hour.spreads.clone(), worst: s.hour.worst.clone() }, names: s.names.clone(), ..Default::default() };
            close(&mut copy, SystemTime::now())
        });
        (so_far, s.last.clone())
    });
    let mut lines = Vec::new();
    match so_far {
        Some(d) => lines.extend(std::iter::once("This hour so far:".to_owned()).chain(d.lines())),
        None => lines.push("This hour so far: nothing measured".to_owned()),
    }
    if let Some(d) = last {
        lines.push("Last hour:".to_owned());
        lines.extend(d.lines());
    }
    lines
}

/// The stored digests of the last `hours` hours, oldest first.
pub fn history(hours: usize) -> Result<Vec<String>> {
    let dir = with(|s| s.dir.clone()).context("no state directory")?;
    let mut digests = std::collections::VecDeque::new();
    for name in [DIGEST_OLD, DIGEST] {
        let file = match std::fs::File::open(dir.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for line in std::io::BufReader::new(file).lines() {
            let line = line?;
            if let Ok(digest) = serde_json::from_str::<Digest>(&line) {
                digests.push_back(digest);
                if digests.len() > hours {
                    digests.pop_front();
                }
            }
        }
    }
    Ok(digests.iter().flat_map(Digest::lines).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_765_000_000 + secs)
    }

    fn measure(hour: &mut Hour, subject: Subject, us: u64, failed: bool, secs: u64) {
        hour.start.get_or_insert(at(0));
        hour.record(subject, Measure::ZigbeeDelivery, Measurement { micros: us, failed, at: at(secs), detail: format!("{us}") });
    }

    #[test]
    fn slot_waits_are_counted_for_the_radio() {
        let mut s = State::default();
        s.hour.start = Some(at(0));
        s.hour.record(
            Subject::Radio,
            Measure::SlotWait,
            Measurement { micros: 250_000, failed: false, at: at(5), detail: "32 of 32 on air".into() },
        );
        let digest = close(&mut s, at(3600)).unwrap();
        assert_eq!((digest.rows[0].subject.as_str(), digest.rows[0].measure.as_str()), ("radio", "send slot wait"));
        assert_eq!(digest.worst[0].detail, "32 of 32 on air");
    }

    #[test]
    fn the_spread_is_geometric() {
        let mut spread = Spread::default();
        for us in [1_000, 10_000, 100_000] {
            spread.add(us, at(0));
        }
        let (mean, sd) = spread.geometric().unwrap();
        assert!((mean - 10_000.0).abs() < 1e-6, "{mean}");
        // ln-values 6.9, 9.2, 11.5: their SD is ln(10).
        assert!((sd - 10.0).abs() < 1e-9, "{sd}");
        assert_eq!(spread.fastest, Some((1_000, at(0))));
        assert_eq!(spread.slowest.map(|s| s.0), Some(100_000));
    }

    #[test]
    fn one_value_has_no_spread() {
        let mut spread = Spread::default();
        spread.add(500, at(0));
        let (mean, sd) = spread.geometric().unwrap();
        assert!((mean - 500.0).abs() < 1e-9, "{mean}");
        assert_eq!(sd, 1.0);
    }

    #[test]
    fn failures_and_the_slowest_are_the_worst_kept() {
        let mut hour = Hour::default();
        let device = Subject::Device(1);
        for (i, us) in [5, 90, 10, 70, 30, 80, 20].into_iter().enumerate() {
            measure(&mut hour, device, us, false, i as u64);
        }
        measure(&mut hour, device, 1, true, 9);
        let worst: Vec<_> = hour.worst[&Measure::ZigbeeDelivery].iter().map(|e| (e.failed, e.micros)).collect();
        assert_eq!(worst, [(true, 1), (false, 90), (false, 80), (false, 70), (false, 30)]);
        let spread = &hour.spreads[&(device, Measure::ZigbeeDelivery)];
        assert_eq!((spread.count, spread.failed), (7, 1));
    }

    #[test]
    fn a_digest_round_trips_and_reads_for_people() {
        let mut state = State::default();
        state.names.insert(1, "Hall Light".into());
        measure(&mut state.hour, Subject::Device(1), 2_000, false, 5);
        measure(&mut state.hour, Subject::Device(1), 8_000, false, 65);
        let digest = close(&mut state, at(3600)).unwrap();
        assert!(state.hour.start.is_none(), "the next hour starts empty");
        let stored: Digest = serde_json::from_str(&serde_json::to_string(&digest).unwrap()).unwrap();
        assert_eq!(stored, digest);
        let lines = digest.lines();
        assert!(lines[1].starts_with("  Hall Light (0000000000000001), Zigbee delivery: 2, geo mean 4.0 ms ×2.67, fastest 2.0 ms at "), "{}", lines[1]);
        assert_eq!(lines.len(), 1 + 1 + 2);
    }

    #[test]
    fn dates_are_civil() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_797_379_200), "2026-12-16");
        assert_eq!(clock(1_797_379_200 + 3_723), "01:02:03");
    }
}
