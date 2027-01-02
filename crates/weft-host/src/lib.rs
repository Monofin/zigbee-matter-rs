//! The bridge's Matter side on Weft: serves the endpoints described by
//! `matter-api` as a Matter bridge (an Aggregator with a Bridged Node per
//! endpoint), with values taken from the device side's [`Samples`].
//!
//! Weft is sans-IO. This crate drives its node from the bridge's own tokio
//! task: the Matter and mDNS sockets, the node's timers, the device side's
//! samples and gestures all wake the same loop.
//!
//! What this host serves so far: the measurement sensors, contact and leak
//! detectors, occupancy, buttons, batteries, lights and outlets. A light's
//! commands go to the device side as [`Request`]s, and the controller's
//! response waits for the device. Other kinds are refused when served.
mod commands;
mod endpoints;
mod net;
mod views;

use anyhow::{Context as _, Result};
pub use matter_api::*;
use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use tokio::sync::watch;

pub use endpoints::{check_served, verify_restored_state};
pub use views::{FabricInfo, Views, fabrics, set_views};

/// How reliable messages to one controller fared since the last
/// [`Delivery`] for it.
#[derive(Clone, Debug, Default)]
pub struct Delivery {
    pub fabric: u8,
    pub node: u64,
    /// Each acknowledged message's time from first transmission to
    /// acknowledgement. Weft keeps the latest exactly; earlier ones in the
    /// same batch are their mean.
    pub acknowledged: Vec<std::time::Duration>,
    /// Retransmissions in all.
    pub retransmissions: u64,
    /// Messages given up on, and of those, reports.
    pub failed: u64,
    pub reports_failed: u64,
    /// Subscriptions ended by a failed report.
    pub subscriptions_ended: u64,
}

static DELIVERY: std::sync::OnceLock<fn(&Delivery)> = std::sync::OnceLock::new();

/// Call `f` with each controller's deliveries as they change. Set once.
pub fn set_delivery_observer(f: fn(&Delivery)) {
    let _ = DELIVERY.set(f);
}

static STOP: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Ask the running bridge to close its controller sessions and return. One
/// bridge per process: a request made while none is serving is kept for the
/// next one.
pub fn stop() {
    STOP.notify_one();
}

/// Whether endpoint `ep` keeps the device types and clusters controllers
/// have cached when it goes from `before` to `after`.
pub fn same_shape(
    ep: u16,
    before: (Kind, &EndpointFeatures),
    after: (Kind, &EndpointFeatures),
) -> Result<bool> {
    Ok(endpoints::shape(ep, before.0, before.1)? == endpoints::shape(ep, after.0, after.1)?)
}

/// Serves `kinds` until stopped or failed, applying each [`Update`] from
/// `updates` while it serves, with `views` hiding endpoints from some
/// fabrics until [`set_views`] replaces them. The node's factory data and state live in
/// `fabric_dir/weft`.
#[allow(clippy::too_many_arguments)]
pub async fn serve_with_updates(
    settings: Instance<'_>,
    fabric_dir: &Path,
    kinds: &BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
    rx: watch::Receiver<Samples>,
    gestures: tokio::sync::mpsc::Receiver<(u16, Gesture)>,
    requests: tokio::sync::mpsc::Sender<Request>,
    updates: Option<Updates>,
    views: Views,
) -> Result<()> {
    views::initial(views);
    // Every device may be hidden (the bridge's visibility.rs).
    if !kinds.is_empty() {
        check_endpoints(kinds, features)?;
    }
    let dir = fabric_dir.join("weft");
    // It holds the node's keys.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("{}", dir.display()))?;
    let factory = endpoints::factory(&settings, &dir)?;
    net::serve(
        settings, &dir, factory, kinds, features, rx, gestures, requests, updates, &STOP,
    )
    .await
}
