//! The bridge's Matter side on Weft: serves the endpoints described by
//! `matter-api` as a Matter bridge (an Aggregator with a Bridged Node per
//! endpoint), with values taken from the device side's [`Samples`].
//!
//! Weft is sans-IO. This crate drives its node from the bridge's own tokio
//! task: the Matter and mDNS sockets, the node's timers, the device side's
//! samples and gestures all wake the same loop.
//!
//! What this host serves so far: the measurement sensors, contact and leak
//! detectors, occupancy, buttons and batteries. Kinds that need commands
//! carried out on the device are refused by [`check_endpoints`] until Weft
//! can answer a command after the device has acted (see the port plan).
mod commands;
mod endpoints;
mod net;

use anyhow::{Context as _, Result};
pub use matter_api::*;
use std::collections::BTreeMap;
use std::path::Path;
use tokio::sync::watch;

pub use endpoints::verify_restored_state;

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
/// `updates` while it serves. The node's factory data and state live in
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
) -> Result<()> {
    check_endpoints(kinds, features)?;
    let dir = fabric_dir.join("weft");
    std::fs::create_dir_all(&dir).with_context(|| format!("{}", dir.display()))?;
    let factory = endpoints::factory(&settings, &dir)?;
    net::serve(
        settings, &dir, factory, kinds, features, rx, gestures, requests, updates, &STOP,
    )
    .await
}
