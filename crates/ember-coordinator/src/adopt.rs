//! Adopt devices that already belong to the coordinator's network.
//!
//! Joining stays closed. Each candidate is re-identified on the existing
//! network by `interview::probe_observed` and receives the same interview
//! record as a join-time admission. Sleepy devices are interviewed when they
//! next send a frame, while they are still awake.
use crate::{
    ash::Ezsp,
    coordinator::request,
    interview::{self, incoming},
    interview_log::{InterviewReport, Observation},
    store::Interviews,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::Instant;

/// Interview attempts per device in one run. A sleepy device that dozes off
/// mid-interview gets another chance on its next wake.
const ATTEMPTS: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub ieee: u64,
    /// Last known short address, if the source recorded one.
    pub short: Option<u16>,
    /// Whether the device keeps its receiver on (a router or mains device).
    /// Known-awake and unknown devices are tried at once; a sleepy or silent
    /// device is interviewed when it next sends a frame.
    pub awake: Option<bool>,
}

fn merge_awake(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => None,
    }
}

#[derive(Default)]
struct Found(BTreeMap<u64, Candidate>);
impl Found {
    fn add(&mut self, c: Candidate) {
        let entry = self.0.entry(c.ieee).or_insert(c.clone());
        entry.awake = merge_awake(entry.awake, c.awake);
        entry.short = entry.short.or(c.short);
    }
}

fn hex_u64(text: &str) -> Result<u64> {
    let digits: String = text
        .trim_start_matches("0x")
        .chars()
        .filter(|c| *c != ':' && *c != '-')
        .collect();
    ensure!(digits.len() == 16, "IEEE address {text:?} is not 64 bits");
    Ok(u64::from_str_radix(&digits, 16)?)
}

fn short_value(value: Option<&Value>) -> Result<Option<u16>> {
    Ok(match value {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .context("short address out of range")?,
        ),
        Some(Value::String(s)) => Some(u16::from_str_radix(s.trim_start_matches("0x"), 16)?),
        Some(other) => bail!("unrecognised short address {other}"),
    })
}

/// Read candidates from an Open Coordinator Backup JSON (Z2M's
/// `coordinator_backup.json`), a Z2M `database.db`, or a plain JSON list of
/// `{"ieee": "...", "short": n, "awake": bool}` objects.
pub fn parse_candidates(text: &str) -> Result<Vec<Candidate>> {
    let mut found = Found::default();
    let mut add = |c: Candidate| found.add(c);
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(backup)) => {
            let devices = backup
                .get("devices")
                .and_then(Value::as_array)
                .context("backup has no devices list")?;
            for d in devices {
                let ieee = d
                    .get("ieee_address")
                    .and_then(Value::as_str)
                    .context("backup device without ieee_address")?;
                add(Candidate {
                    ieee: hex_u64(ieee)?,
                    short: short_value(d.get("nwk_address"))?,
                    awake: None,
                });
            }
        }
        Ok(Value::Array(list)) => {
            for d in list {
                let ieee = d
                    .get("ieee")
                    .and_then(Value::as_str)
                    .context("candidate without ieee")?;
                add(Candidate {
                    ieee: hex_u64(ieee)?,
                    short: short_value(d.get("short"))?,
                    awake: d.get("awake").and_then(Value::as_bool),
                });
            }
        }
        Ok(_) => bail!("unrecognised candidate file"),
        // Z2M database.db holds one JSON object per line.
        Err(_) => {
            for (n, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let d: Value = serde_json::from_str(line)
                    .with_context(|| format!("candidate file line {}", n + 1))?;
                let kind = d.get("type").and_then(Value::as_str).unwrap_or_default();
                if kind == "Coordinator" {
                    continue;
                }
                let Some(ieee) = d.get("ieeeAddr").and_then(Value::as_str) else {
                    continue;
                };
                let mains = d
                    .get("powerSource")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.starts_with("Mains") || p == "DC Source");
                add(Candidate {
                    ieee: hex_u64(ieee)?,
                    short: short_value(d.get("nwkAddr"))?,
                    awake: Some(kind == "Router" || mains),
                });
            }
        }
    }
    Ok(found.0.into_values().collect())
}

/// Read one interview or member record: its target and, when the original
/// admission recorded the announcement capability, whether it stays awake.
fn record_candidate(text: &str) -> Option<(u64, Candidate)> {
    let mut latest: Option<(u64, Candidate)> = None;
    let mut awake = None;
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let at = entry.get("unix_ms").and_then(Value::as_u64).unwrap_or(0);
        match entry.get("event").and_then(Value::as_str) {
            Some("target") => {
                let Some(ieee) = entry.get("ieee").and_then(Value::as_str) else {
                    continue;
                };
                let (Ok(ieee), Ok(short)) = (hex_u64(ieee), short_value(entry.get("short"))) else {
                    continue;
                };
                latest = Some((
                    at,
                    Candidate {
                        ieee,
                        short,
                        awake: None,
                    },
                ));
            }
            Some("receiver_on_when_idle") => {
                awake = entry.get("enabled").and_then(Value::as_bool);
            }
            _ => {}
        }
    }
    latest.map(|(at, mut c)| {
        c.awake = awake;
        (at, c)
    })
}

/// Interview records in a state directory: a zigbee-bridge-rs
/// `members/*.member` set or this bridge's own `interview-v1-*.jsonl` files.
fn record_files(path: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for dir in [path.to_path_buf(), path.join("members")] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let file = entry?.path();
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.ends_with(".member")
                || (name.starts_with("interview-v1-") && name.ends_with(".jsonl"))
            {
                files.push(file);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Read candidates from a file (see `parse_candidates`) or from a state
/// directory (see `record_files`). The newest record supplies the short address.
pub fn load_candidates(path: &Path) -> Result<Vec<Candidate>> {
    if !path.is_dir() {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        return parse_candidates(&text);
    }
    let files = record_files(path)?;
    let mut newest = BTreeMap::<u64, (u64, Candidate)>::new();
    let mut awake = BTreeMap::<u64, Option<bool>>::new();
    for file in files {
        let Some((at, c)) = record_candidate(&std::fs::read_to_string(&file)?) else {
            continue;
        };
        let known = awake.entry(c.ieee).or_default();
        *known = merge_awake(*known, c.awake);
        if newest.get(&c.ieee).is_none_or(|(t, _)| at >= *t) {
            newest.insert(c.ieee, (at, c));
        }
    }
    ensure!(
        !newest.is_empty(),
        "no device records in {}",
        path.display()
    );
    Ok(newest
        .into_values()
        .map(|(_, mut c)| {
            c.awake = awake[&c.ieee];
            c
        })
        .collect())
}

/// A finished record is a complete adoption only when the device answered
/// Active_EP and every listed endpoint returned a simple descriptor.
fn complete(report: &InterviewReport) -> Option<u64> {
    if !report.finished {
        return None;
    }
    let mut ieee = None;
    let mut active = None;
    let mut described = BTreeSet::new();
    for e in &report.entries {
        match &e.observation {
            Observation::Target { ieee: id, .. } => ieee = u64::from_str_radix(id, 16).ok(),
            Observation::ActiveEndpoints { endpoints, .. } => active = Some(endpoints.clone()),
            Observation::SimpleDescriptor { endpoint, .. } => {
                described.insert(*endpoint);
            }
            _ => {}
        }
    }
    let active = active?;
    (!active.is_empty() && active.iter().all(|ep| described.contains(ep)))
        .then_some(ieee)
        .flatten()
}

/// An On/Off server endpoint whose record lacks the attribute-access and
/// received-command discovery that a native interview performs. Lights and
/// plugs need that evidence before they can serve Lighting and Identify, so
/// such a record is interviewed by radio instead of copied.
fn lacks_switch_evidence(report: &InterviewReport) -> Option<u8> {
    let mut switching = BTreeSet::new();
    let mut evidenced = BTreeSet::new();
    for e in &report.entries {
        match &e.observation {
            Observation::SimpleDescriptor {
                endpoint,
                descriptor,
                ..
            } if descriptor.servers.contains(&6) => {
                switching.insert(*endpoint);
            }
            Observation::AttributeAccess {
                endpoint,
                cluster: 6,
                ..
            }
            | Observation::CommandsReceived {
                endpoint,
                cluster: 6,
                ..
            } => {
                evidenced.insert(*endpoint);
            }
            _ => {}
        }
    }
    switching.difference(&evidenced).next().copied()
}

/// Devices with a complete interview already in this state directory.
pub fn interviewed(dir: &Path) -> Result<BTreeSet<u64>> {
    let mut done = BTreeSet::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !(name.starts_with("interview-v1-") && name.ends_with(".jsonl")) {
            continue;
        }
        if let Some(ieee) = complete(&InterviewReport::open(&path)?) {
            done.insert(ieee);
        }
    }
    Ok(done)
}

/// What an offline import did with each record it found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    /// Devices whose finished record was copied into the state directory.
    pub copied: Vec<u64>,
    /// Devices that already had a complete record here.
    pub present: Vec<u64>,
    /// Records that cannot stand in for an interview, with the reason. These
    /// devices still need an interview over the radio.
    pub unusable: Vec<(PathBuf, String)>,
}

/// Copy finished, fully described interview records from another state
/// directory into this one without using the radio.
///
/// zigbee-bridge-rs keeps one `members/<ieee>.member` per admitted device in
/// the same observation format this bridge writes, so each entry is copied
/// with its original observation time. The short address inside is historical:
/// the runtime resolves the current address from the IEEE address in every
/// session. Like zigbee-bridge-rs's own staging, this sends no Zigbee traffic
/// and can run while the old bridge still owns the coordinator.
pub fn import_records(source: &Path, store: &Interviews) -> Result<Imported> {
    let mut imported = Imported::default();
    if !source.is_dir() {
        return Ok(imported);
    }
    let same = source.canonicalize()? == store.root().canonicalize()?;
    if same {
        return Ok(imported);
    }
    let mut done = interviewed(store.root())?;
    // The newest complete record per device wins.
    let mut best = BTreeMap::<u64, (u64, PathBuf, InterviewReport)>::new();
    for file in record_files(source)? {
        let report = match InterviewReport::open(&file) {
            Ok(report) => report,
            Err(error) => {
                imported.unusable.push((file, format!("{error:#}")));
                continue;
            }
        };
        let Some(ieee) = complete(&report) else {
            let why = if report.finished {
                "endpoints were not all described"
            } else {
                "interview did not finish"
            };
            imported.unusable.push((file, why.into()));
            continue;
        };
        if let Some(endpoint) = lacks_switch_evidence(&report) {
            imported.unusable.push((
                file,
                format!(
                    "endpoint {endpoint} switches power but the record has no writable-access or \
                     received-command evidence (a record copied from another bridge); it needs a \
                     radio interview"
                ),
            ));
            continue;
        }
        let at = report.entries.first().map_or(0, |e| e.unix_ms);
        if best.get(&ieee).is_none_or(|(t, _, _)| at >= *t) {
            best.insert(ieee, (at, file, report));
        }
    }
    // A device with a usable record no longer needs its incomplete ones.
    imported.unusable.retain(|(file, _)| {
        record_candidate(&std::fs::read_to_string(file).unwrap_or_default())
            .is_none_or(|(_, c)| !best.contains_key(&c.ieee))
    });
    for (ieee, (_, _, report)) in best {
        if done.contains(&ieee) {
            imported.present.push(ieee);
            continue;
        }
        let mut log = store.begin()?;
        for entry in &report.entries {
            log.record_entry(entry)?;
        }
        ensure!(
            complete(&InterviewReport::open(log.path())?) == Some(ieee),
            "copied record for {ieee:016x} did not read back complete"
        );
        done.insert(ieee);
        imported.copied.push(ieee);
    }
    Ok(imported)
}

/// A NWK_addr_rsp to one of this run's requests: the device and its address.
fn address_reply(payload: &[u8], asked: &BTreeSet<u8>) -> Option<(u64, u16)> {
    let msg = incoming(payload).ok()?;
    let [token, 0, rest @ ..] = msg.body else {
        return None;
    };
    let ieee = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
    asked.contains(token).then_some(())?;
    crate::device_reports::confirmed_node(&msg, None, ieee, *token).map(|node| (ieee, node))
}

struct Pending {
    candidate: Candidate,
    attempts: u8,
}

/// Ask the network for an awake device's current short address. Routers and
/// mains devices answer a broadcast ZDO NWK_addr_req at once; the reply is
/// matched in the waiting loop. A recorded short address may be stale.
async fn ask_address(link: &mut Ezsp<'_>, ieee: u64, seq: u8) -> Result<()> {
    let mut args = 0xfffd_u16.to_le_bytes().to_vec();
    args.extend([0; 12]); // ZDO network address request, default radius
    args.extend([0xff, 11, seq]);
    args.extend(ieee.to_le_bytes());
    args.extend([0, 0]);
    ensure!(
        matches!(request(link, 0x36, &args).await?.as_slice(), [0, _]),
        "address request rejected"
    );
    Ok(())
}

/// Interview one candidate into a fresh record. Returns whether it is complete.
async fn attempt(link: &mut Ezsp<'_>, store: &Interviews, p: &mut Pending) -> Result<bool> {
    p.attempts += 1;
    let c = &p.candidate;
    let mut log = store.begin()?;
    println!(
        "ADOPT {:016x}: interview attempt {} -> {}",
        c.ieee,
        p.attempts,
        log.path().display()
    );
    let previous = c.short.unwrap_or(0);
    let result =
        interview::probe_observed(link, previous, c.ieee.to_le_bytes(), |obs| log.record(obs))
            .await;
    if let Err(error) = result {
        println!("ADOPT {:016x}: not adopted yet: {error:#}", c.ieee);
        return Ok(false);
    }
    let done = complete(&InterviewReport::open(log.path())?) == Some(c.ieee);
    if done {
        println!("ADOPTED {:016x}", c.ieee);
    } else {
        println!(
            "ADOPT {:016x}: record incomplete (device went quiet); will retry on its next frame",
            c.ieee
        );
    }
    Ok(done)
}

/// Interview every candidate without a complete record. Awake devices go
/// first; sleepy ones are interviewed on their next frame within `window`.
/// Returns the IEEE addresses still waiting when the window closed.
pub async fn run(
    link: &mut Ezsp<'_>,
    store: &Interviews,
    candidates: Vec<Candidate>,
    window: Duration,
) -> Result<Vec<u64>> {
    let own = u64::from_le_bytes(
        request(link, 0x26, &[])
            .await?
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid coordinator IEEE reply"))?,
    );
    let done = interviewed(store.root())?;
    let mut pending: BTreeMap<u64, Pending> = candidates
        .into_iter()
        .filter(|c| c.ieee != own)
        .filter(|c| {
            let skip = done.contains(&c.ieee);
            if skip {
                println!("ADOPT {:016x}: already has a complete interview", c.ieee);
            }
            !skip
        })
        .map(|candidate| {
            (
                candidate.ieee,
                Pending {
                    candidate,
                    attempts: 0,
                },
            )
        })
        .collect();
    // Known routers first; devices of unknown type get one immediate try.
    let mut awake: Vec<(bool, u64)> = pending
        .values()
        .filter(|p| p.candidate.awake != Some(false))
        .map(|p| (p.candidate.awake.is_none(), p.candidate.ieee))
        .collect();
    awake.sort_unstable();
    let awake = awake.into_iter().map(|(_, ieee)| ieee);
    // An awake device that fails here stays pending: its next frame retries it.
    for ieee in awake {
        let p = pending.get_mut(&ieee).expect("listed");
        if attempt(link, store, p).await? {
            pending.remove(&ieee);
        }
    }
    let mut asked = BTreeSet::new();
    let mut seq = 0x80u8;
    for p in pending
        .values()
        .filter(|p| p.candidate.awake != Some(false))
    {
        seq = seq.wrapping_add(1);
        // The adapter has a small broadcast table: when it is full, ask again at the next reminder.
        if let Err(e) = ask_address(link, p.candidate.ieee, seq).await {
            println!("ADOPT address requests deferred: {e}");
            break;
        }
        asked.insert(seq);
    }
    let mut gave_up = Vec::new();
    let deadline = Instant::now() + window;
    let mut reminder = Instant::now();
    while !pending.is_empty() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if now >= reminder {
            println!(
                "ADOPT WAITING ({}s left) for a frame from: {}. Wake each device (press a button, trigger a sensor).",
                (deadline - now).as_secs(),
                pending
                    .keys()
                    .map(|k| format!("{k:016x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            reminder = now + Duration::from_secs(60);
            for p in pending
                .values()
                .filter(|p| p.candidate.awake != Some(false))
            {
                seq = seq.wrapping_add(1);
                if let Err(e) = ask_address(link, p.candidate.ieee, seq).await {
                    println!("ADOPT address requests deferred: {e}");
                    break;
                }
                asked.insert(seq);
            }
        }
        let Some(cb) = interview::next(link, deadline.min(reminder)).await? else {
            continue;
        };
        let woke = if let Some((ieee, short, _)) = cb.member_update() {
            pending.get_mut(&ieee).map(|p| {
                p.candidate.short = Some(short);
                ieee
            })
        } else if cb.id == 0x45
            && let Some((ieee, short)) = address_reply(&cb.payload, &asked)
            && pending.contains_key(&ieee)
        {
            let p = pending.get_mut(&ieee).expect("matched");
            println!("ADOPT {ieee:016x}: answered at {short:#06x}");
            p.candidate.short = Some(short);
            Some(ieee)
        } else if cb.id == 0x45 {
            let sender = incoming(&cb.payload)?.sender;
            let known = pending
                .values()
                .find(|p| p.candidate.short == Some(sender))
                .map(|p| p.candidate.ieee);
            match known {
                Some(ieee) => Some(ieee),
                None => match request(link, 0x61, &sender.to_le_bytes()).await?.as_slice() {
                    [0, id @ ..] if id.len() == 8 => {
                        let ieee = u64::from_le_bytes(id.try_into()?);
                        pending.get_mut(&ieee).map(|p| {
                            p.candidate.short = Some(sender);
                            ieee
                        })
                    }
                    _ => None,
                },
            }
        } else {
            None
        };
        let Some(ieee) = woke else { continue };
        let p = pending.get_mut(&ieee).expect("matched");
        if attempt(link, store, p).await? {
            pending.remove(&ieee);
        } else if p.attempts >= ATTEMPTS {
            println!("ADOPT {ieee:016x}: giving up after {ATTEMPTS} attempts in this run");
            gave_up.push(ieee);
            pending.remove(&ieee);
        }
    }
    gave_up.extend(pending.into_keys());
    gave_up.sort_unstable();
    Ok(gave_up)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[test]
    fn reads_open_coordinator_backup_devices() -> Result<()> {
        let text = r#"{"metadata":{"format":"zigpy/open-coordinator-backup","version":1},
            "coordinator_ieee":"00124b0000000001",
            "devices":[{"nwk_address":"5205","ieee_address":"ccccccfffe2c4376","is_child":false},
                       {"nwk_address":null,"ieee_address":"00:0d:6f:ff:fe:4a:8c:35","is_child":true}]}"#;
        let c = parse_candidates(text)?;
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].ieee, 0x000d6ffffe4a8c35);
        assert_eq!(c[0].short, None);
        assert_eq!(c[1].ieee, 0xccccccfffe2c4376);
        assert_eq!(c[1].short, Some(0x5205));
        assert!(c.iter().all(|c| c.awake.is_none()));
        Ok(())
    }

    #[test]
    fn reads_z2m_database_lines_and_skips_the_coordinator() -> Result<()> {
        let text = concat!(
            r#"{"id":1,"type":"Coordinator","ieeeAddr":"0x00124b0000000001","nwkAddr":0}"#,
            "\n",
            r#"{"id":2,"type":"Router","ieeeAddr":"0xccccccfffe2c4376","nwkAddr":20997,"powerSource":"Mains (single phase)"}"#,
            "\n",
            r#"{"id":3,"type":"EndDevice","ieeeAddr":"0xa4c1381f7de33ba8","nwkAddr":23745,"powerSource":"Battery"}"#,
            "\n"
        );
        let c = parse_candidates(text)?;
        assert_eq!(
            c,
            [
                Candidate {
                    ieee: 0xa4c1381f7de33ba8,
                    short: Some(23745),
                    awake: Some(false)
                },
                Candidate {
                    ieee: 0xccccccfffe2c4376,
                    short: Some(20997),
                    awake: Some(true)
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn reads_a_plain_list_and_merges_duplicates() -> Result<()> {
        let text = r#"[{"ieee":"000d6ffffe4a8c35","short":34611},
                       {"ieee":"000d6ffffe4a8c35","awake":true}]"#;
        assert_eq!(
            parse_candidates(text)?,
            [Candidate {
                ieee: 0x000d6ffffe4a8c35,
                short: Some(34611),
                awake: Some(true)
            }]
        );
        assert!(parse_candidates(r#"[{"ieee":"1234"}]"#).is_err());
        Ok(())
    }

    #[test]
    fn reads_bridge_member_records_and_keeps_the_newest_address() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("members"))?;
        std::fs::write(
            dir.path().join("members/a4c1381f7de33ba8.member"),
            concat!(
                r#"{"unix_ms":5,"event":"target","ieee":"a4c1381f7de33ba8","short":23745,"identity_source":"announcement"}"#,
                "\n",
                r#"{"unix_ms":5,"event":"receiver_on_when_idle","enabled":false}"#,
                "\n",
                r#"{"unix_ms":9,"event":"finished"}"#,
                "\n"
            ),
        )?;
        std::fs::write(
            dir.path().join("interview-v1-old.jsonl"),
            r#"{"unix_ms":1,"event":"target","ieee":"a4c1381f7de33ba8","short":111,"identity_source":"announcement"}"#,
        )?;
        std::fs::write(
            dir.path().join("interview-v1-bulb.jsonl"),
            r#"{"unix_ms":1,"event":"target","ieee":"ccccccfffe2c4376","short":20997,"identity_source":"announcement"}"#,
        )?;
        std::fs::write(dir.path().join("bench.json"), "{}")?;
        assert_eq!(
            load_candidates(dir.path())?,
            [
                Candidate {
                    ieee: 0xa4c1381f7de33ba8,
                    short: Some(23745),
                    awake: Some(false)
                },
                Candidate {
                    ieee: 0xccccccfffe2c4376,
                    short: Some(20997),
                    awake: None
                },
            ]
        );
        assert!(load_candidates(tempfile::tempdir()?.path()).is_err());
        Ok(())
    }

    #[test]
    fn only_a_fully_described_finished_record_counts_as_adopted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        let target = Observation::Target {
            ieee: "ccccccfffe2c4376".into(),
            short: 20997,
            identity_source: crate::interview_log::IdentitySource::AdapterLookup,
        };
        let descriptor = |endpoint| Observation::SimpleDescriptor {
            sequence: 2,
            endpoint,
            descriptor: crate::interview_log::Descriptor {
                profile: 0x0104,
                device: 0x0101,
                version: 1,
                servers: vec![0, 6],
                clients: vec![],
            },
        };
        let mut partial = store.begin_interview()?;
        for o in [
            target.clone(),
            Observation::ActiveEndpoints {
                sequence: 1,
                endpoints: vec![1, 242],
            },
            descriptor(1),
            Observation::Timeout { sequence: 3 },
            Observation::Finished,
        ] {
            partial.record(o)?;
        }
        assert!(interviewed(dir.path())?.is_empty());
        let mut full = store.begin_interview()?;
        for o in [
            target,
            Observation::ActiveEndpoints {
                sequence: 1,
                endpoints: vec![1],
            },
            descriptor(1),
        ] {
            full.record(o)?;
        }
        assert!(interviewed(dir.path())?.is_empty(), "not finished yet");
        full.record(Observation::Finished)?;
        assert_eq!(
            interviewed(dir.path())?,
            BTreeSet::from([0xccccccfffe2c4376])
        );
        Ok(())
    }

    #[test]
    fn finished_member_records_are_copied_without_the_radio() -> Result<()> {
        let source = tempfile::tempdir()?;
        let members = source.path().join("members");
        std::fs::create_dir(&members)?;
        // A zigbee-bridge-rs member record, as written on the bench.
        let sensor = concat!(
            r#"{"unix_ms":1795630517579,"event":"target","ieee":"b0e8e8fffeea85ac","short":55429,"identity_source":"announcement"}"#,
            "\n",
            r#"{"unix_ms":1795630517579,"event":"request","sequence":1,"profile":0,"endpoint":0,"cluster":5,"payload":[1,133,216]}"#,
            "\n",
            r#"{"unix_ms":1795630517791,"event":"active_endpoints","sequence":1,"endpoints":[1]}"#,
            "\n",
            r#"{"unix_ms":1795630518062,"event":"simple_descriptor","sequence":2,"endpoint":1,"descriptor":{"profile":260,"device":770,"version":1,"servers":[0,1,3,32,1026,1029],"clients":[25]}}"#,
            "\n",
            r#"{"unix_ms":1795630518316,"event":"receiver_on_when_idle","enabled":false}"#,
            "\n",
            r#"{"unix_ms":1795630518316,"event":"finished"}"#,
            "\n"
        );
        std::fs::write(members.join("b0e8e8fffeea85ac.member"), sensor)?;
        // Interrupted: endpoint 2 was never described.
        std::fs::write(
            members.join("a4c1381f7de33ba8.member"),
            concat!(
                r#"{"unix_ms":5,"event":"target","ieee":"a4c1381f7de33ba8","short":23745,"identity_source":"announcement"}"#,
                "\n",
                r#"{"unix_ms":6,"event":"active_endpoints","sequence":1,"endpoints":[1,2]}"#,
                "\n",
                r#"{"unix_ms":7,"event":"simple_descriptor","sequence":2,"endpoint":1,"descriptor":{"profile":260,"device":0,"version":1,"servers":[0],"clients":[]}}"#,
                "\n",
                r#"{"unix_ms":9,"event":"finished"}"#,
                "\n"
            ),
        )?;
        std::fs::write(members.join("ccccccfffe2c4376.member"), "not json\n")?;

        let state = tempfile::tempdir()?;
        let store = Store::open(state.path())?;
        let interviews = store.interviews();
        let first = import_records(source.path(), &interviews)?;
        assert_eq!(first.copied, [0xb0e8e8fffeea85ac]);
        assert!(first.present.is_empty());
        assert_eq!(first.unusable.len(), 2);
        assert_eq!(
            interviewed(state.path())?,
            BTreeSet::from([0xb0e8e8fffeea85ac])
        );
        // Entries and their times are carried over unchanged.
        let copied = std::fs::read_dir(state.path())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| p.to_string_lossy().contains("interview-v1-"))
            .expect("copied record");
        let report = InterviewReport::open(&copied)?;
        assert_eq!(report.entries.len(), 6);
        assert_eq!(report.entries[0].unix_ms, 1795630517579);

        // A second run copies nothing new.
        let again = import_records(source.path(), &interviews)?;
        assert!(again.copied.is_empty());
        assert_eq!(again.present, [0xb0e8e8fffeea85ac]);
        // Importing a state directory into itself is a no-op.
        assert_eq!(
            import_records(state.path(), &interviews)?,
            Imported::default()
        );
        Ok(())
    }

    #[test]
    fn a_copied_light_record_without_switch_evidence_needs_a_radio_interview() -> Result<()> {
        let light = |extra: &str| {
            format!(
                "{}\n{}\n{}\n{extra}{}\n",
                r#"{"unix_ms":1,"event":"target","ieee":"14b457fffef69b75","short":62375,"identity_source":"z2m_database"}"#,
                r#"{"unix_ms":2,"event":"active_endpoints","sequence":1,"endpoints":[1]}"#,
                r#"{"unix_ms":3,"event":"simple_descriptor","sequence":2,"endpoint":1,"descriptor":{"profile":260,"device":269,"version":1,"servers":[0,3,4,5,6,8,768],"clients":[]}}"#,
                r#"{"unix_ms":5,"event":"finished"}"#,
            )
        };
        let source = tempfile::tempdir()?;
        std::fs::write(source.path().join("14b457fffef69b75.member"), light(""))?;
        let state = tempfile::tempdir()?;
        let store = Store::open(state.path())?;
        let imported = import_records(source.path(), &store.interviews())?;
        assert!(imported.copied.is_empty());
        assert!(imported.unusable[0].1.contains("needs a radio interview"));
        // The member record still names the device and its last address.
        assert_eq!(
            load_candidates(source.path())?,
            [Candidate {
                ieee: 0x14b457fffef69b75,
                short: Some(62375),
                awake: None
            }]
        );

        let evidenced = concat!(
            r#"{"unix_ms":4,"event":"commands_received","endpoint":1,"cluster":6,"commands":[0,1,2]}"#,
            "\n"
        );
        std::fs::write(
            source.path().join("14b457fffef69b75.member"),
            light(evidenced),
        )?;
        let imported = import_records(source.path(), &store.interviews())?;
        assert_eq!(imported.copied, [0x14b457fffef69b75]);
        Ok(())
    }
}
