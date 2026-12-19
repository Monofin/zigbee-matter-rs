//! Hide bridged devices from the controllers and show them again, one by one,
//! without touching the inventory: `zigbee-matter --devices hide EP[,EP..]
//! STATE_DIR`, `--devices show EP[,EP..] STATE_DIR` and `--devices list
//! STATE_DIR`.
//!
//! A hidden device's endpoint is withdrawn: it leaves the aggregator's
//! PartsList and the ConfigurationVersion moves on, as for a retirement.
//! Unlike a retirement, nothing changes in bench.json or the endpoint ledger,
//! and the Matter node keeps the endpoint's address for the device, so
//! showing it brings it back under the same endpoint ID, with the same serial
//! and name. A controller still sees it leave and return: Apple Home deletes
//! an accessory that leaves, with its room and scene memberships, and a scene
//! or automation left with nothing in it.
//!
//! The Zigbee side carries on meanwhile; values for a hidden endpoint are
//! not served, and the latest ones are given again when it is shown. The hidden set
//! is kept in `hidden.json` in the state directory, so it survives restarts.
//! An inventory change applies to the shown endpoints and leaves hidden ones
//! hidden; retiring a hidden endpoint drops it from the set.
use anyhow::{Context, Result, anyhow, ensure};
use matter_frontend::{Applied, Kind, Reply, Update};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::mpsc::Sender;

pub const FILE: &str = "hidden.json";

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Stored {
    hidden: BTreeSet<u16>,
}

/// The endpoints hidden in `dir`, as `hidden.json` lists them.
pub fn load(dir: &Path) -> Result<BTreeSet<u16>> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice::<Stored>(&bytes)
            .with_context(|| format!("{} is not a valid hidden set", path.display()))?
            .hidden),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn store(dir: &Path, hidden: &BTreeSet<u16>) -> Result<()> {
    let path = dir.join(FILE);
    if hidden.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", path.display())),
            _ => Ok(()),
        };
    }
    let staged = dir.join(format!("{FILE}.new"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&staged)
        .with_context(|| format!("writing {}", staged.display()))?;
    file.write_all(&serde_json::to_vec_pretty(&Stored { hidden: hidden.clone() })?)?;
    file.sync_all()?;
    std::fs::rename(&staged, &path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// `kinds` without the `hidden` endpoints: what the Matter node serves.
pub fn visible(kinds: &BTreeMap<u16, Kind>, hidden: &BTreeSet<u16>) -> BTreeMap<u16, Kind> {
    kinds.iter().filter(|(ep, _)| !hidden.contains(ep)).map(|(&ep, &k)| (ep, k)).collect()
}

/// `full` without the `hidden` endpoints, in kinds and features alike.
pub fn shown(full: &Update, hidden: &BTreeSet<u16>) -> Update {
    Update {
        kinds: visible(&full.kinds, hidden),
        features: full.features.retained(|ep| !hidden.contains(&ep)),
        same_id_reshape: full.same_id_reshape,
    }
}

struct State {
    dir: PathBuf,
    updates: Sender<(Update, Reply)>,
    /// The composition the inventory gives, hidden endpoints included.
    full: Update,
    hidden: BTreeSet<u16>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The Matter server serves `full` less `hidden`, and takes updates on
/// `updates`.
pub fn serve(dir: &Path, updates: Sender<(Update, Reply)>, full: Update, hidden: BTreeSet<u16>) {
    *STATE.lock().unwrap() = Some(State { dir: dir.to_owned(), updates, full, hidden });
}

/// The update an inventory change to `full` sends: `full` less the hidden
/// endpoints.
pub fn for_inventory(full: &Update) -> Update {
    match STATE.lock().unwrap().as_ref() {
        Some(s) => shown(full, &s.hidden),
        None => full.clone(),
    }
}

/// The inventory change to `full` was applied. Hidden endpoints it retired
/// leave the hidden set.
pub fn inventory_applied(full: Update) -> Result<()> {
    let mut guard = STATE.lock().unwrap();
    let Some(s) = guard.as_mut() else {
        return Ok(());
    };
    let kept: BTreeSet<u16> = s.hidden.iter().copied().filter(|ep| full.kinds.contains_key(ep)).collect();
    s.full = full;
    if kept != s.hidden {
        s.hidden = kept;
        store(&s.dir, &s.hidden)?;
    }
    Ok(())
}

/// What the operator asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    List,
    Hide(BTreeSet<u16>),
    Show(BTreeSet<u16>),
}

impl Ask {
    /// `list`, `hide EPS` or `show EPS`, where EPS lists endpoint IDs and
    /// inclusive ranges, such as `41,106` or `2-164`.
    pub fn parse(text: &str) -> Result<Self> {
        let (word, rest) = text.trim().split_once(' ').unwrap_or((text.trim(), ""));
        let eps = || -> Result<BTreeSet<u16>> {
            let id = |s: &str| s.parse::<u16>().with_context(|| format!("not an endpoint ID: {s:?}"));
            let mut set = BTreeSet::new();
            for item in rest.split([',', ' ']).filter(|s| !s.is_empty()) {
                match item.split_once('-') {
                    Some((from, to)) => {
                        let (from, to) = (id(from)?, id(to)?);
                        ensure!(from <= to, "not a range: {item:?}");
                        set.extend(from..=to);
                    }
                    None => {
                        set.insert(id(item)?);
                    }
                }
            }
            ensure!(!set.is_empty(), "name the endpoints, such as 41,106 or 2-164");
            Ok(set)
        };
        match word {
            "list" if rest.trim().is_empty() => Ok(Self::List),
            "hide" => Ok(Self::Hide(eps()?)),
            "show" => Ok(Self::Show(eps()?)),
            _ => Err(anyhow!("expected list, hide EPS or show EPS, EPS such as 41,106 or 2-164")),
        }
    }
}

/// Carry out `ask`. Blocks until the Matter server has applied a change:
/// call it off the bridge's own thread.
pub fn ask(ask: &Ask) -> Result<Vec<String>> {
    let (eps, hide) = match ask {
        Ask::List => {
            let guard = STATE.lock().unwrap();
            let s = guard.as_ref().ok_or_else(|| anyhow!("the Matter server is not serving yet"))?;
            return Ok(vec![if s.hidden.is_empty() {
                "No bridged devices are hidden".to_owned()
            } else {
                format!("Hidden: {:?}", s.hidden)
            }]);
        }
        Ask::Hide(eps) => (eps, true),
        Ask::Show(eps) => (eps, false),
    };
    let mut guard = STATE.lock().unwrap();
    let s = guard.as_mut().ok_or_else(|| anyhow!("the Matter server is not serving yet"))?;
    let unknown: Vec<_> = eps.iter().filter(|ep| !s.full.kinds.contains_key(ep)).collect();
    ensure!(unknown.is_empty(), "not bridged endpoints: {unknown:?}");
    let next: BTreeSet<u16> = if hide { s.hidden.union(eps).copied().collect() } else { s.hidden.difference(eps).copied().collect() };
    if next == s.hidden {
        return Ok(vec![format!("Nothing to do: {eps:?} already {}", if hide { "hidden" } else { "shown" })]);
    }
    // The set is stored first, so a restart never shows what the operator
    // was told is hidden; it goes back if the server refuses the change.
    store(&s.dir, &next)?;
    let update = shown(&s.full, &next);
    let (reply, answer) = tokio::sync::oneshot::channel();
    let applied: Result<Applied> = s
        .updates
        .blocking_send((update, reply))
        .map_err(|_| anyhow!("the Matter server has stopped"))
        .and_then(|()| answer.blocking_recv().context("the Matter server has stopped")?);
    let applied = match applied {
        Ok(a) => a,
        Err(e) => {
            store(&s.dir, &s.hidden).context("putting hidden.json back")?;
            return Err(e);
        }
    };
    s.hidden = next;
    let changed = if hide { &applied.retired } else { &applied.added };
    let mut line = format!("{} {changed:?}", if hide { "Hidden" } else { "Shown" });
    if let Some(version) = applied.configuration_version {
        line.push_str(&format!("; bridge ConfigurationVersion is now {version}"));
    }
    eprintln!("Matter: {line}");
    Ok(vec![line, format!("Hidden now: {:?}", s.hidden)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_parse_and_refuse_what_they_cannot_name() {
        assert_eq!(Ask::parse("list").unwrap(), Ask::List);
        assert_eq!(Ask::parse("hide 41,106").unwrap(), Ask::Hide([41, 106].into()));
        assert_eq!(Ask::parse("show 41").unwrap(), Ask::Show([41].into()));
        assert!(Ask::parse("hide").is_err());
        assert!(Ask::parse("hide x").is_err());
        assert!(Ask::parse("hide 70000").is_err());
        assert!(Ask::parse("forget 41").is_err());
        assert_eq!(Ask::parse("hide 2-4,9").unwrap(), Ask::Hide([2, 3, 4, 9].into()));
        assert_eq!(Ask::parse("show 2-164").unwrap(), Ask::Show((2..=164).collect()));
        assert!(Ask::parse("hide 9-2").is_err());
        assert!(Ask::parse("hide 2-").is_err());
    }

    #[test]
    fn the_hidden_set_round_trips_and_an_empty_set_leaves_no_file() {
        let dir = std::env::temp_dir().join(format!("zm-hidden-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load(&dir).unwrap().is_empty());
        store(&dir, &[41, 106].into()).unwrap();
        assert_eq!(load(&dir).unwrap(), BTreeSet::from([41, 106]));
        store(&dir, &BTreeSet::new()).unwrap();
        assert!(!dir.join(FILE).exists());
        std::fs::write(dir.join(FILE), b"{\"hidden\":[1],\"extra\":2}").unwrap();
        assert!(load(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn visible_leaves_out_only_the_hidden() {
        let kinds: BTreeMap<u16, Kind> = [(2, Kind::Outlet), (3, Kind::Outlet), (4, Kind::Outlet)].into();
        assert_eq!(visible(&kinds, &[3].into()).keys().copied().collect::<Vec<_>>(), vec![2, 4]);
        assert_eq!(visible(&kinds, &[9].into()).len(), 3);
        let mut features = matter_frontend::EndpointFeatures::default();
        features.lighting.extend([2, 3, 4]);
        features.serials.insert(3, "ieee-01".into());
        let full = Update { kinds, features, same_id_reshape: false };
        let s = shown(&full, &[3].into());
        assert_eq!(s.features.lighting, BTreeSet::from([2, 4]));
        assert!(s.features.serials.is_empty());
        matter_frontend::check_endpoints(&s.kinds, &s.features).unwrap();
    }
}
