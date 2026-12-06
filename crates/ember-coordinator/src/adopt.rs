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
    path::Path,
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

/// Read candidates from a file (see `parse_candidates`) or from a state
/// directory: a zigbee-bridge-rs `members/*.member` set or this bridge's own
/// `interview-v1-*.jsonl` records. The newest record supplies the short address.
pub fn load_candidates(path: &Path) -> Result<Vec<Candidate>> {
    if !path.is_dir() {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        return parse_candidates(&text);
    }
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

struct Pending {
    candidate: Candidate,
    attempts: u8,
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
        }
        let Some(cb) = interview::next(link, deadline.min(reminder)).await? else {
            continue;
        };
        let woke = if let Some((ieee, short, _)) = cb.member_update() {
            pending.get_mut(&ieee).map(|p| {
                p.candidate.short = Some(short);
                ieee
            })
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
}
