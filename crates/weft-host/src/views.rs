//! Per-fabric views: bridged endpoints hidden from some controllers' fabrics
//! while every other fabric still sees them.
//!
//! The bridge names fabrics by Compressed Fabric Identifier (Core 4.3.2.2),
//! which stays the same however often a controller's fabric gets a new
//! Fabric Index, and endpoints by the bridge's own endpoint IDs. The node
//! keeps the set per Fabric Index (Weft `Node::set_hidden`), so this host
//! translates both, and applies the views again whenever the fabric table
//! changes: a fabric commissioned later gets its view as it arrives.
use crate::endpoints::key;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::{Notify, oneshot};
use weft_node::runtime::{FileStore, Node};

type N = Node<FileStore>;

/// Bridge endpoints to hide, by the Compressed Fabric Identifier of the
/// fabric they are hidden from.
pub type Views = BTreeMap<u64, BTreeSet<u16>>;

/// One fabric the node is commissioned into, as an operator picks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabricInfo {
    pub index: u8,
    pub compressed_id: u64,
    pub vendor_id: u16,
    pub label: String,
    /// The node's own Node ID on that fabric.
    pub node_id: u64,
    /// Bridge endpoints hidden from it.
    pub hidden: BTreeSet<u16>,
    /// Why the node refused this fabric's view, the last time it was given.
    /// `hidden` is then what was asked, not what the fabric sees.
    pub refused: Option<String>,
}

struct Wanted {
    views: Views,
    /// A [`set_views`] the serving loop has not applied yet.
    fresh: bool,
    replies: Vec<oneshot::Sender<Vec<FabricInfo>>>,
    /// The serving loop has ended: nobody will answer a [`set_views`].
    stopped: bool,
}

static WANTED: Mutex<Wanted> =
    Mutex::new(Wanted { views: BTreeMap::new(), fresh: false, replies: Vec::new(), stopped: false });
pub(crate) static CHANGED: Notify = Notify::const_new();
static FABRICS: Mutex<Vec<FabricInfo>> = Mutex::new(Vec::new());

/// Ask the serving node to show each fabric everything but its endpoints in
/// `views`; the answer is the fabric table once the node has applied it.
/// Before the node serves, the views wait for it; once it has stopped, the
/// receiver fails at once.
pub fn set_views(views: Views) -> oneshot::Receiver<Vec<FabricInfo>> {
    let (tx, rx) = oneshot::channel();
    {
        let mut w = WANTED.lock().unwrap();
        w.views = views;
        w.fresh = true;
        if !w.stopped {
            w.replies.push(tx);
        }
    }
    CHANGED.notify_one();
    rx
}

/// The views to start with, before the node serves.
pub(crate) fn initial(views: Views) {
    let mut w = WANTED.lock().unwrap();
    if !w.fresh {
        w.views = views;
    }
}

/// The fabrics of the serving node, as last seen.
pub fn fabrics() -> Vec<FabricInfo> {
    FABRICS.lock().unwrap().clone()
}

/// The fabric table's identity: its fabrics and the last index given out.
pub(crate) fn table(node: &N) -> Vec<(u8, u64)> {
    let c = node.core();
    c.fabrics.iter().map(|f| (f.index, u64::from_be_bytes(f.compressed_fabric_id()))).collect()
}

/// Held while the node serves: when the serving loop ends, however it ends,
/// whoever waits on [`set_views`] is told, rather than waiting for ever, and
/// the fabric table is no longer offered.
pub(crate) struct Serving(());

impl Serving {
    pub(crate) fn start() -> Self {
        WANTED.lock().unwrap().stopped = false;
        Self(())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let replies = {
            let mut w = WANTED.lock().unwrap();
            w.stopped = true;
            std::mem::take(&mut w.replies)
        };
        // Dropping the senders fails their receivers.
        drop(replies);
        FABRICS.lock().unwrap().clear();
    }
}

/// A fabric as [`views_for`] sees it: index, identifier, vendor, label, the
/// node's Node ID on it.
type Fab = (u8, u64, u16, String, u64);

/// Gives each fabric of `node` its view, logs what changed, and answers
/// whoever asked for the views.
pub(crate) fn apply(node: &mut N) {
    let (views, replies) = {
        let mut w = WANTED.lock().unwrap();
        w.fresh = false;
        (w.views.clone(), std::mem::take(&mut w.replies))
    };
    let fabrics: Vec<Fab> = {
        let c = node.core();
        c.fabrics
            .iter()
            .map(|f| (f.index, u64::from_be_bytes(f.compressed_fabric_id()), f.vendor_id, f.label.clone(), f.node_id))
            .collect()
    };
    let endpoints: BTreeMap<u16, u16> = views
        .values()
        .flatten()
        .filter_map(|&ep| node.endpoint_of(&key(ep)).map(|n| (ep, n)))
        .collect();
    let seen = views_for(fabrics, &views, &endpoints, |index, numbers| {
        node.set_hidden(index, numbers, Instant::now()).map_err(|e| e.to_string())
    });
    *FABRICS.lock().unwrap() = seen.clone();
    for r in replies {
        let _ = r.send(seen.clone());
    }
}

/// Gives each of `fabrics` its view from `views` through `set_hidden`, with
/// `endpoints` the node's address of each bridge endpoint it has, and
/// returns the fabric table, with each refusal on its fabric.
fn views_for(
    fabrics: Vec<Fab>,
    views: &Views,
    endpoints: &BTreeMap<u16, u16>,
    mut set_hidden: impl FnMut(u8, BTreeSet<u16>) -> Result<bool, String>,
) -> Vec<FabricInfo> {
    let mut seen = Vec::new();
    for (index, cfid, vendor_id, label, node_id) in fabrics {
        let wanted = views.get(&cfid).cloned().unwrap_or_default();
        // An endpoint the node has never had has no address yet: it is hidden
        // when it is exposed and the views are applied again.
        let numbers: BTreeSet<u16> = wanted.iter().filter_map(|ep| endpoints.get(ep).copied()).collect();
        let refused = match set_hidden(index, numbers.clone()) {
            Ok(true) => {
                eprintln!(
                    "Matter: fabric {index} ({cfid:016X}) now has hidden bridge endpoints {wanted:?} (node endpoints {numbers:?})"
                );
                None
            }
            Ok(false) => None,
            Err(e) => {
                eprintln!("Matter: hiding endpoints from fabric {index} ({cfid:016X}): {e}");
                Some(e)
            }
        };
        seen.push(FabricInfo { index, compressed_id: cfid, vendor_id, label, node_id, hidden: wanted, refused });
    }
    for cfid in views.keys().filter(|c| !seen.iter().any(|f| f.compressed_id == **c)) {
        eprintln!("Matter: no fabric {cfid:016X} on this bridge yet; its hidden endpoints wait for it");
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 0x89383E7117C95365;
    const B: u64 = 0x1111222233334444;

    fn two_fabrics() -> Vec<Fab> {
        vec![(1, A, 0x1349, "Home".into(), 0x10), (2, B, 0x1234, "Automation".into(), 0x20)]
    }

    #[test]
    fn a_refused_view_is_reported_on_its_fabric_and_the_others_still_get_theirs() {
        let views: Views = [(A, [41, 106].into()), (B, [7].into())].into();
        let endpoints: BTreeMap<u16, u16> = [(41, 3), (106, 4), (7, 5)].into();
        let mut given = Vec::new();
        let seen = views_for(two_fabrics(), &views, &endpoints, |index, numbers| {
            given.push((index, numbers));
            if index == 1 { Err("saving the node's state: No space left on device".into()) } else { Ok(true) }
        });
        assert_eq!(given, vec![(1, [3, 4].into()), (2, [5].into())]);
        assert_eq!(seen[0].refused.as_deref(), Some("saving the node's state: No space left on device"));
        assert_eq!(seen[0].hidden, BTreeSet::from([41, 106]));
        assert_eq!(seen[1].refused, None);
        assert_eq!(seen[1].hidden, BTreeSet::from([7]));
    }

    #[test]
    fn a_fabric_with_no_view_is_shown_everything_and_an_absent_one_is_not_in_the_table() {
        let views: Views = [(0xDEAD, [41].into())].into();
        let mut given = Vec::new();
        let seen = views_for(two_fabrics(), &views, &[(41, 3)].into(), |index, numbers| {
            given.push((index, numbers));
            Ok(false)
        });
        assert_eq!(given, vec![(1, BTreeSet::new()), (2, BTreeSet::new())]);
        assert!(seen.iter().all(|f| f.hidden.is_empty() && f.refused.is_none()));
        assert!(!seen.iter().any(|f| f.compressed_id == 0xDEAD));
    }

    #[test]
    fn an_endpoint_the_node_never_had_waits_without_a_refusal() {
        let views: Views = [(A, [41, 200].into())].into();
        let mut given = Vec::new();
        let seen = views_for(two_fabrics(), &views, &[(41, 3)].into(), |index, numbers| {
            given.push((index, numbers));
            Ok(true)
        });
        assert_eq!(given[0], (1, [3].into()));
        assert_eq!(seen[0].refused, None);
    }

    /// The only test that touches the statics.
    #[test]
    fn a_wait_ends_when_the_serving_loop_ends() {
        let serving = Serving::start();
        let mut waiting = set_views(Views::new());
        assert!(waiting.try_recv().is_err(), "nobody has answered yet");
        drop(serving);
        assert!(matches!(waiting.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
        let mut late = set_views(Views::new());
        assert!(matches!(late.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
        assert!(fabrics().is_empty());
    }
}
