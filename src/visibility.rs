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
//!
//! Per fabric: `--devices hide-from FABRIC EP[,EP..] STATE_DIR` hides
//! endpoints from one controller's fabric only, while every other fabric
//! still sees them (Weft keeps a view per fabric; see weft-host views.rs).
//! FABRIC is the fabric's Compressed Fabric Identifier in hex, as `--devices
//! list` shows it, or its Fabric Index on this bridge, kept as the
//! identifier. To that fabric the endpoints are gone, as above, and the
//! ConfigurationVersion moves on once; the others notice nothing but that.
//! `--devices show-to FABRIC EP[,EP..]` gives them back. These sets are kept
//! in `hidden.json` too, under `hidden_from`, by identifier, so they hold
//! through restarts and apply to a fabric commissioned later.
use anyhow::{Context, Result, anyhow, ensure};
use matter_frontend::{Applied, FabricInfo, Kind, Reply, Update, Views};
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
    #[serde(default)]
    hidden: BTreeSet<u16>,
    /// By Compressed Fabric Identifier, 16 hex digits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    hidden_from: BTreeMap<String, BTreeSet<u16>>,
}

/// What `hidden.json` says: endpoints hidden from every controller, and
/// endpoints hidden from particular fabrics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hidden {
    pub all: BTreeSet<u16>,
    pub from: Views,
}

fn cfid(text: &str) -> Result<u64> {
    ensure!(text.len() == 16, "a Compressed Fabric Identifier has 16 hex digits: {text:?}");
    u64::from_str_radix(text, 16).with_context(|| format!("not a Compressed Fabric Identifier: {text:?}"))
}

/// What is hidden in `dir`, as `hidden.json` lists it.
pub fn load(dir: &Path) -> Result<Hidden> {
    let path = dir.join(FILE);
    let stored = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Stored>(&bytes)
            .with_context(|| format!("{} is not a valid hidden set", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut from = Views::new();
    for (k, eps) in stored.hidden_from {
        let id = cfid(&k).with_context(|| format!("{}", path.display()))?;
        if !eps.is_empty() {
            from.insert(id, eps);
        }
    }
    Ok(Hidden { all: stored.hidden, from })
}

fn store(dir: &Path, hidden: &Hidden) -> Result<()> {
    let path = dir.join(FILE);
    if hidden.all.is_empty() && hidden.from.values().all(BTreeSet::is_empty) {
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
    let stored = Stored {
        hidden: hidden.all.clone(),
        hidden_from: hidden
            .from
            .iter()
            .filter(|(_, eps)| !eps.is_empty())
            .map(|(id, eps)| (format!("{id:016X}"), eps.clone()))
            .collect(),
    };
    file.write_all(&serde_json::to_vec_pretty(&stored)?)?;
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
    hidden: Hidden,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The Matter server serves `full` less `hidden.all`, with `hidden.from`
/// per fabric, and takes updates on `updates`.
pub fn serve(dir: &Path, updates: Sender<(Update, Reply)>, full: Update, hidden: Hidden) {
    *STATE.lock().unwrap() = Some(State { dir: dir.to_owned(), updates, full, hidden });
}

/// Held by whatever changes the served composition or the hidden sets: a
/// live inventory change for the whole of it, an operator's hide or show
/// for the whole of theirs. They wait their turn here, a live inventory
/// change without blocking the thread the Matter server runs on, so the
/// server answers whichever goes first. (Before, a hide holding [`STATE`]
/// while it waited for the server, and an inventory change taking [`STATE`]
/// on the server's own thread, stopped the bridge for good.)
pub static COMPOSITION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Applies a live inventory change whose composition is `full`: `apply`
/// gets it less the hidden endpoints and has the server take it. Returns
/// what the server applied and whether hidden.json kept up.
pub async fn change_inventory(
    full: Update,
    apply: impl AsyncFnOnce(Update) -> Result<Applied>,
) -> Result<(Applied, Result<()>)> {
    let _composition = COMPOSITION.lock().await;
    let applied = apply(for_inventory(&full)).await?;
    Ok((applied, inventory_applied(full)))
}

/// The update an inventory change to `full` sends: `full` less the hidden
/// endpoints.
fn for_inventory(full: &Update) -> Update {
    match STATE.lock().unwrap().as_ref() {
        Some(s) => shown(full, &s.hidden.all),
        None => full.clone(),
    }
}

/// The inventory change to `full` was applied. Hidden endpoints it retired
/// leave the hidden set.
fn inventory_applied(full: Update) -> Result<()> {
    let mut guard = STATE.lock().unwrap();
    let Some(s) = guard.as_mut() else {
        return Ok(());
    };
    let mut kept = s.hidden.clone();
    kept.all.retain(|ep| full.kinds.contains_key(ep));
    for eps in kept.from.values_mut() {
        eps.retain(|ep| full.kinds.contains_key(ep));
    }
    kept.from.retain(|_, eps| !eps.is_empty());
    s.full = full;
    if kept != s.hidden {
        let views_changed = kept.from != s.hidden.from;
        s.hidden = kept;
        store(&s.dir, &s.hidden)?;
        if views_changed {
            // The node needs no answer: the retired endpoints are gone.
            drop(matter_frontend::set_views(s.hidden.from.clone()));
        }
    }
    Ok(())
}

/// What the operator asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    List,
    Hide(BTreeSet<u16>),
    Show(BTreeSet<u16>),
    HideFrom(Fabric, BTreeSet<u16>),
    ShowTo(Fabric, BTreeSet<u16>),
}

/// A fabric as the operator names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fabric {
    /// Its Compressed Fabric Identifier.
    Compressed(u64),
    /// Its Fabric Index on this bridge.
    Index(u8),
}

impl Fabric {
    fn parse(text: &str) -> Result<Self> {
        if text.len() == 16 {
            return Ok(Self::Compressed(cfid(text)?));
        }
        text.parse::<u8>()
            .ok()
            .filter(|&i| i != 0)
            .map(Self::Index)
            .ok_or_else(|| anyhow!("name the fabric by its Compressed Fabric Identifier (16 hex digits) or its Fabric Index: {text:?}"))
    }

    /// The Compressed Fabric Identifier of the fabric among `fabrics`.
    fn resolve(self, fabrics: &[FabricInfo]) -> Result<u64> {
        let found = fabrics.iter().find(|f| match self {
            Self::Compressed(id) => f.compressed_id == id,
            Self::Index(i) => f.index == i,
        });
        found.map(|f| f.compressed_id).ok_or_else(|| {
            anyhow!(
                "the bridge has no such fabric: {}",
                match self {
                    Self::Compressed(id) => format!("{id:016X}"),
                    Self::Index(i) => format!("index {i}"),
                }
            )
        })
    }
}

/// One line for each fabric: what it is and what is hidden from it.
fn fabric_lines(fabrics: &[FabricInfo]) -> Vec<String> {
    fabrics
        .iter()
        .map(|f| {
            let label = if f.label.is_empty() { String::new() } else { format!(" \"{}\"", f.label) };
            let hidden = if f.hidden.is_empty() { "nothing hidden".to_owned() } else { format!("hidden {:?}", f.hidden) };
            let refused = match &f.refused {
                Some(why) => format!(" (NOT APPLIED: the node refused it: {why})"),
                None => String::new(),
            };
            format!(
                "Fabric {} {:016X}: vendor {:#06x}{label}, bridge node {:X}, {hidden}{refused}",
                f.index, f.compressed_id, f.vendor_id, f.node_id
            )
        })
        .collect()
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
        let fabric_eps = || -> Result<(Fabric, BTreeSet<u16>)> {
            let (fabric, eps) = rest.trim().split_once(' ').ok_or_else(|| anyhow!("name the fabric, then the endpoints"))?;
            let fabric = Fabric::parse(fabric)?;
            Ok((fabric, Self::parse(&format!("hide {eps}"))?.endpoints()))
        };
        match word {
            "list" if rest.trim().is_empty() => Ok(Self::List),
            "hide" => Ok(Self::Hide(eps()?)),
            "show" => Ok(Self::Show(eps()?)),
            "hide-from" => fabric_eps().map(|(f, e)| Self::HideFrom(f, e)),
            "show-to" => fabric_eps().map(|(f, e)| Self::ShowTo(f, e)),
            _ => Err(anyhow!(
                "expected list, hide EPS, show EPS, hide-from FABRIC EPS or show-to FABRIC EPS, EPS such as 41,106 or 2-164"
            )),
        }
    }

    fn endpoints(self) -> BTreeSet<u16> {
        match self {
            Self::Hide(e) | Self::Show(e) | Self::HideFrom(_, e) | Self::ShowTo(_, e) => e,
            Self::List => BTreeSet::new(),
        }
    }
}

/// Carry out `ask`. Blocks until the Matter server has applied a change:
/// call it off the bridge's own thread.
pub fn ask(ask: &Ask) -> Result<Vec<String>> {
    // Called off the server's thread (pairing.rs), so it may block here.
    let _composition = if *ask == Ask::List { None } else { Some(COMPOSITION.blocking_lock()) };
    let (eps, hide) = match ask {
        Ask::List => {
            let guard = STATE.lock().unwrap();
            let s = guard.as_ref().ok_or_else(|| anyhow!("the Matter server is not serving yet"))?;
            let mut lines = vec![if s.hidden.all.is_empty() {
                "No bridged devices are hidden from every controller".to_owned()
            } else {
                format!("Hidden from every controller: {:?}", s.hidden.all)
            }];
            let fabrics = matter_frontend::fabrics();
            lines.extend(fabric_lines(&fabrics));
            for (id, eps) in &s.hidden.from {
                if !fabrics.iter().any(|f| f.compressed_id == *id) {
                    lines.push(format!("Fabric {id:016X} (not on this bridge now): hidden {eps:?}"));
                }
            }
            return Ok(lines);
        }
        Ask::HideFrom(fabric, eps) => return per_fabric(*fabric, eps, true),
        Ask::ShowTo(fabric, eps) => return per_fabric(*fabric, eps, false),
        Ask::Hide(eps) => (eps, true),
        Ask::Show(eps) => (eps, false),
    };
    let mut guard = STATE.lock().unwrap();
    let s = guard.as_mut().ok_or_else(|| anyhow!("the Matter server is not serving yet"))?;
    let unknown: Vec<_> = eps.iter().filter(|ep| !s.full.kinds.contains_key(ep)).collect();
    ensure!(unknown.is_empty(), "not bridged endpoints: {unknown:?}");
    let all: BTreeSet<u16> = if hide { s.hidden.all.union(eps).copied().collect() } else { s.hidden.all.difference(eps).copied().collect() };
    if all == s.hidden.all {
        return Ok(vec![format!("Nothing to do: {eps:?} already {}", if hide { "hidden" } else { "shown" })]);
    }
    let next = Hidden { all, from: s.hidden.from.clone() };
    // The set is stored first, so a restart never shows what the operator
    // was told is hidden; it goes back if the server refuses the change.
    store(&s.dir, &next)?;
    let update = shown(&s.full, &next.all);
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
    Ok(vec![line, format!("Hidden now: {:?}", s.hidden.all)])
}

/// Hides `eps` from one fabric, or shows them to it again.
fn per_fabric(fabric: Fabric, eps: &BTreeSet<u16>, hide: bool) -> Result<Vec<String>> {
    let mut guard = STATE.lock().unwrap();
    let s = guard.as_mut().ok_or_else(|| anyhow!("the Matter server is not serving yet"))?;
    per_fabric_with(s, &matter_frontend::fabrics(), fabric, eps, hide, |views| {
        matter_frontend::set_views(views).blocking_recv().map_err(|_| anyhow!("the Matter server has stopped"))
    })
}

/// [`per_fabric`], with `fabrics` the table as last seen and `give` handing
/// the node all the views and returning the table once it has applied them.
///
/// hidden.json is stored first, so a restart never shows what the operator
/// was told is hidden. It is the operator's answer only if the node gave the
/// fabric its view: if the node refused, the fabric has left the bridge or
/// the server has stopped, hidden.json and the node's views go back to what
/// they were and the ask fails.
fn per_fabric_with(
    s: &mut State,
    fabrics: &[FabricInfo],
    fabric: Fabric,
    eps: &BTreeSet<u16>,
    hide: bool,
    mut give: impl FnMut(Views) -> Result<Vec<FabricInfo>>,
) -> Result<Vec<String>> {
    let id = fabric.resolve(fabrics)?;
    let unknown: Vec<_> = eps.iter().filter(|ep| !s.full.kinds.contains_key(ep)).collect();
    ensure!(unknown.is_empty(), "not bridged endpoints: {unknown:?}");
    let before = s.hidden.from.get(&id).cloned().unwrap_or_default();
    let after: BTreeSet<u16> = if hide { before.union(eps).copied().collect() } else { before.difference(eps).copied().collect() };
    if after == before {
        return Ok(vec![format!(
            "Nothing to do: {eps:?} already {} fabric {id:016X}",
            if hide { "hidden from" } else { "shown to" }
        )]);
    }
    let mut next = s.hidden.clone();
    if after.is_empty() {
        next.from.remove(&id);
    } else {
        next.from.insert(id, after);
    }
    store(&s.dir, &next)?;
    let outcome = give(next.from.clone()).and_then(|fabrics| {
        match fabrics.iter().find(|f| f.compressed_id == id) {
            None => Err(anyhow!("fabric {id:016X} left the bridge before it was given its view")),
            Some(FabricInfo { refused: Some(why), .. }) => Err(anyhow!("the node refused fabric {id:016X} its view: {why}")),
            Some(_) => Ok(fabrics),
        }
    });
    let fabrics = match outcome {
        Ok(f) => f,
        Err(e) => {
            // The node may hold the new view in memory even when it could not
            // save it, so it is given the old views back too.
            let back = give(s.hidden.from.clone());
            let stored = store(&s.dir, &s.hidden);
            eprintln!("Matter: {e:#}");
            return Err(match (stored, back) {
                (Err(put), _) => e.context(format!("hidden.json could not be put back ({put:#}): fix it before restarting")),
                (Ok(()), Err(back)) => e.context(format!("hidden.json is unchanged; the node's views could not be put back ({back:#})")),
                (Ok(()), Ok(_)) => e.context("hidden.json and the node's views are unchanged"),
            });
        }
    };
    s.hidden = next;
    let line = format!("{} {eps:?} {} fabric {id:016X}", if hide { "Hid" } else { "Showed" }, if hide { "from" } else { "to" });
    eprintln!("Matter: {line}");
    let mut lines = vec![line];
    lines.extend(fabric_lines(&fabrics));
    Ok(lines)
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
        assert_eq!(
            Ask::parse("hide-from 89383E7117C95365 149-152").unwrap(),
            Ask::HideFrom(Fabric::Compressed(0x89383E7117C95365), [149, 150, 151, 152].into())
        );
        assert_eq!(Ask::parse("show-to 6 41,106").unwrap(), Ask::ShowTo(Fabric::Index(6), [41, 106].into()));
        assert!(Ask::parse("hide-from 6").is_err());
        assert!(Ask::parse("hide-from 0 41").is_err());
        assert!(Ask::parse("hide-from 89383E7117C9536 41").is_err());
        assert!(Ask::parse("hide-from 89383E7117C9536Z 41").is_err());
        assert!(Ask::parse("hide 2-").is_err());
    }

    const HOME: u64 = 0x89383E7117C95365;
    const AUTOMATION: u64 = 0x1111222233334444;

    fn fabric(index: u8, compressed_id: u64, hidden: &[u16], refused: Option<&str>) -> FabricInfo {
        FabricInfo {
            index,
            compressed_id,
            vendor_id: 0xFFF1,
            label: String::new(),
            node_id: 0x10,
            hidden: hidden.iter().copied().collect(),
            refused: refused.map(str::to_owned),
        }
    }

    /// A bridge of endpoints 41, 106 and 7 with 7 already hidden from the
    /// Automation fabric, its hidden.json in a fresh directory.
    fn bridge(name: &str) -> (State, Vec<FabricInfo>) {
        let dir = std::env::temp_dir().join(format!("zm-per-fabric-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hidden = Hidden { all: BTreeSet::new(), from: [(AUTOMATION, [7].into())].into() };
        store(&dir, &hidden).unwrap();
        let full = Update {
            kinds: [(41, Kind::Outlet), (106, Kind::Outlet), (7, Kind::Outlet)].into(),
            features: Default::default(),
            same_id_reshape: false,
        };
        let (updates, _) = tokio::sync::mpsc::channel(1);
        let fabrics = vec![fabric(1, HOME, &[], None), fabric(2, AUTOMATION, &[7], None)];
        (State { dir, updates, full, hidden }, fabrics)
    }

    fn on_disk(s: &State) -> String {
        std::fs::read_to_string(s.dir.join(FILE)).unwrap()
    }

    /// Runs a hide-from 1 41,106 whose first give answers `first`, and
    /// checks it failed with `why`, leaving hidden.json, the bridge's views
    /// and (by a second give of the old views) the node as they were.
    fn refused_and_put_back(name: &str, first: impl FnOnce(Views) -> Result<Vec<FabricInfo>>, why: &str) {
        let (mut s, fabrics) = bridge(name);
        let file_before = on_disk(&s);
        let views_before = s.hidden.clone();
        let mut first = Some(first);
        let mut given = Vec::new();
        let r = per_fabric_with(&mut s, &fabrics, Fabric::Index(1), &[41, 106].into(), true, |views| {
            given.push(views.clone());
            match first.take() {
                Some(f) => f(views),
                None => Ok(vec![fabric(1, HOME, &[], None), fabric(2, AUTOMATION, &[7], None)]),
            }
        });
        let e = format!("{:#}", r.unwrap_err());
        assert!(e.contains(why), "{e}");
        assert!(e.contains("hidden.json and the node's views are unchanged"), "{e}");
        assert_eq!(on_disk(&s), file_before);
        assert_eq!(s.hidden, views_before);
        assert_eq!(given.len(), 2);
        assert_eq!(given[0], Views::from([(HOME, [41, 106].into()), (AUTOMATION, [7].into())]));
        assert_eq!(given[1], views_before.from);
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn a_view_the_node_refuses_fails_the_ask_and_puts_everything_back() {
        refused_and_put_back(
            "refused",
            |_| Ok(vec![fabric(1, HOME, &[41, 106], Some("saving the node's state: No space left on device")), fabric(2, AUTOMATION, &[7], None)]),
            "the node refused fabric 89383E7117C95365 its view: saving the node's state: No space left on device",
        );
    }

    #[test]
    fn a_fabric_that_left_before_its_view_fails_the_ask_and_puts_everything_back() {
        refused_and_put_back(
            "left",
            |_| Ok(vec![fabric(2, AUTOMATION, &[7], None)]),
            "fabric 89383E7117C95365 left the bridge before it was given its view",
        );
    }

    #[test]
    fn a_stopped_server_fails_the_ask_and_puts_everything_back() {
        refused_and_put_back("stopped", |_| Err(anyhow!("the Matter server has stopped")), "the Matter server has stopped");
    }

    #[test]
    fn a_view_the_node_takes_is_kept() {
        let (mut s, fabrics) = bridge("taken");
        let lines = per_fabric_with(&mut s, &fabrics, Fabric::Compressed(HOME), &[41].into(), true, |views| {
            Ok(vec![fabric(1, HOME, &views[&HOME].iter().copied().collect::<Vec<_>>(), None), fabric(2, AUTOMATION, &[7], None)])
        })
        .unwrap();
        assert_eq!(lines[0], "Hid {41} from fabric 89383E7117C95365");
        assert_eq!(load(&s.dir).unwrap(), s.hidden);
        assert_eq!(s.hidden.from[&HOME], BTreeSet::from([41]));
        // Shown again, the fabric's entry goes and the other's stays.
        per_fabric_with(&mut s, &fabrics, Fabric::Index(1), &[41].into(), false, |_| {
            Ok(vec![fabric(1, HOME, &[], None), fabric(2, AUTOMATION, &[7], None)])
        })
        .unwrap();
        assert_eq!(load(&s.dir).unwrap().from, Views::from([(AUTOMATION, [7].into())]));
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn a_refused_fabric_shows_in_the_list() {
        let lines = fabric_lines(&[fabric(1, HOME, &[41], Some("saving the node's state: disk full"))]);
        assert!(lines[0].ends_with("hidden {41} (NOT APPLIED: the node refused it: saving the node's state: disk full)"), "{}", lines[0]);
    }

    /// The only test that touches STATE. A hide waits on the server while a
    /// live inventory change starts on the server's own (single) thread:
    /// both must finish. Before COMPOSITION the inventory change blocked that
    /// thread on STATE, the server never answered the hide, and the bridge
    /// stopped for good; the watchdog turns that into a failure, not a hang.
    #[test]
    fn a_hide_and_a_live_inventory_change_at_once_both_finish() {
        let dir = std::env::temp_dir().join(format!("zm-hide-inventory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kinds = |eps: &[u16]| -> BTreeMap<u16, Kind> { eps.iter().map(|&ep| (ep, Kind::Outlet)).collect() };
        let full = Update { kinds: kinds(&[41, 106]), features: Default::default(), same_id_reshape: false };
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let run_dir = dir.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let served = rt.block_on(async move {
                let (updates, mut server_rx) = tokio::sync::mpsc::channel::<(Update, Reply)>(4);
                serve(&run_dir, updates.clone(), full, Hidden::default());
                let first_heard = std::sync::Arc::new(tokio::sync::Notify::new());
                let heard = first_heard.clone();
                // The server: answers each update, the first only after the
                // inventory change below has started.
                let server = tokio::spawn(async move {
                    let mut served = Vec::new();
                    while let Some((update, reply)) = server_rx.recv().await {
                        if served.is_empty() {
                            heard.notify_one();
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                        served.push(update.kinds.keys().copied().collect::<Vec<u16>>());
                        let _ = reply.send(Ok(Applied::default()));
                        if served.len() == 2 {
                            break;
                        }
                    }
                    served
                });
                let hide = tokio::task::spawn_blocking(|| ask(&Ask::Hide([41].into())));
                first_heard.notified().await;
                // The hide is waiting on the server now.
                let next = Update { kinds: kinds(&[41, 106, 7]), features: Default::default(), same_id_reshape: false };
                let (applied, stored) = change_inventory(next, async |update| {
                    let (reply, answer) = tokio::sync::oneshot::channel();
                    updates.send((update, reply)).await.unwrap();
                    answer.await.unwrap()
                })
                .await
                .unwrap();
                stored.unwrap();
                let _ = applied;
                hide.await.unwrap().unwrap();
                server.await.unwrap()
            });
            let _ = done_tx.send(served);
        });
        let served = done_rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the bridge stopped: hide and inventory change deadlocked");
        // The hide went first, and the inventory change kept 41 hidden.
        assert_eq!(served, vec![vec![106], vec![7, 106]]);
        assert_eq!(load(&dir).unwrap().all, BTreeSet::from([41]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_hidden_set_round_trips_and_an_empty_set_leaves_no_file() {
        let dir = std::env::temp_dir().join(format!("zm-hidden-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(load(&dir).unwrap(), Hidden::default());
        let all = |eps: &[u16]| Hidden { all: eps.iter().copied().collect(), from: Views::new() };
        store(&dir, &all(&[41, 106])).unwrap();
        assert_eq!(load(&dir).unwrap(), all(&[41, 106]));
        // A file from before per-fabric views reads the same.
        assert_eq!(std::fs::read_to_string(dir.join(FILE)).unwrap().contains("hidden_from"), false);
        let both = Hidden { all: [41].into(), from: [(0x89383E7117C95365, [149, 150].into())].into() };
        store(&dir, &both).unwrap();
        assert!(std::fs::read_to_string(dir.join(FILE)).unwrap().contains("\"89383E7117C95365\""));
        assert_eq!(load(&dir).unwrap(), both);
        let only_views = Hidden { all: BTreeSet::new(), from: both.from.clone() };
        store(&dir, &only_views).unwrap();
        assert_eq!(load(&dir).unwrap(), only_views);
        std::fs::write(dir.join(FILE), b"{\"hidden_from\":{\"1234\":[1]}}").unwrap();
        assert!(load(&dir).is_err());
        store(&dir, &Hidden::default()).unwrap();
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
