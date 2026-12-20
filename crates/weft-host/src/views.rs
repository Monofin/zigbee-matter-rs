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
}

struct Wanted {
    views: Views,
    /// A [`set_views`] the serving loop has not applied yet.
    fresh: bool,
    replies: Vec<oneshot::Sender<Vec<FabricInfo>>>,
}

static WANTED: Mutex<Wanted> = Mutex::new(Wanted { views: BTreeMap::new(), fresh: false, replies: Vec::new() });
pub(crate) static CHANGED: Notify = Notify::const_new();
static FABRICS: Mutex<Vec<FabricInfo>> = Mutex::new(Vec::new());

/// Ask the serving node to show each fabric everything but its endpoints in
/// `views`; the answer is the fabric table once the node has applied it.
/// Before the node serves, the views wait for it.
pub fn set_views(views: Views) -> oneshot::Receiver<Vec<FabricInfo>> {
    let (tx, rx) = oneshot::channel();
    {
        let mut w = WANTED.lock().unwrap();
        w.views = views;
        w.fresh = true;
        w.replies.push(tx);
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

/// Gives each fabric of `node` its view, logs what changed, and answers
/// whoever asked for the views.
pub(crate) fn apply(node: &mut N) {
    let (views, replies) = {
        let mut w = WANTED.lock().unwrap();
        w.fresh = false;
        (w.views.clone(), std::mem::take(&mut w.replies))
    };
    let fabrics: Vec<(u8, u64, u16, String, u64)> = {
        let c = node.core();
        c.fabrics
            .iter()
            .map(|f| (f.index, u64::from_be_bytes(f.compressed_fabric_id()), f.vendor_id, f.label.clone(), f.node_id))
            .collect()
    };
    let mut seen = Vec::new();
    for (index, cfid, vendor_id, label, node_id) in fabrics {
        let wanted = views.get(&cfid).cloned().unwrap_or_default();
        // An endpoint the node has never had has no address yet: it is hidden
        // when it is exposed and the views are applied again.
        let numbers: BTreeSet<u16> = wanted.iter().filter_map(|&ep| node.endpoint_of(&key(ep))).collect();
        match node.set_hidden(index, numbers.clone(), Instant::now()) {
            Ok(true) => eprintln!(
                "Matter: fabric {index} ({cfid:016X}) now has hidden bridge endpoints {wanted:?} (node endpoints {numbers:?})"
            ),
            Ok(false) => {}
            Err(e) => eprintln!("Matter: hiding endpoints from fabric {index} ({cfid:016X}): {e}"),
        }
        seen.push(FabricInfo { index, compressed_id: cfid, vendor_id, label, node_id, hidden: wanted });
    }
    for cfid in views.keys().filter(|c| !seen.iter().any(|f| f.compressed_id == **c)) {
        eprintln!("Matter: no fabric {cfid:016X} on this bridge yet; its hidden endpoints wait for it");
    }
    *FABRICS.lock().unwrap() = seen.clone();
    for r in replies {
        let _ = r.send(seen.clone());
    }
}
