//! Changes to the bridged endpoints while the bridge serves.
//!
//! The bridge owner sends the whole new set of bridged endpoints ([`Update`]);
//! the bridge works out what changed and applies it, all of it or none of it,
//! with the same result as a restart on the new set:
//!
//! - An endpoint that is new is added. Subscribers get its attributes and the
//!   new Descriptor PartsList of the root and the aggregator.
//! - An endpoint that is gone is retired: removed from the node, out of every
//!   group, its scenes and its controller-assigned name forgotten.
//! - An endpoint whose shape (device types, clusters, features) changed is
//!   removed and added back under the same ID.
//!
//! Any of these bumps ConfigurationVersion, as a restart on the new set would,
//! so a controller that watches it rather than PartsList reads the node again.
//! A new endpoint is listed in the PartsLists, and ConfigurationVersion
//! bumped, only once every subscriber has been sent its attributes: Apple
//! Home builds a bridged accessory's details (maker, model, serial) when it
//! sees the endpoint listed, and does not update them later. Retirements in
//! the same update go out first, in a report of their own: Home adds no
//! accessory from a PartsList change that also removes one.
//! - An endpoint whose shape is the same but whose values changed (its name,
//!   for example) has every attribute reported again.
//!
//! Every other endpoint is untouched. Nothing here waits on a timer: the wait
//! for subscribers ends with their reports.
use crate::{EndpointFeatures, Kind};
use anyhow::Result;
use std::collections::BTreeMap;

/// The bridged endpoints the bridge is to serve from now on.
#[derive(Clone, Debug, Default)]
pub struct Update {
    pub kinds: BTreeMap<u16, Kind>,
    pub features: EndpointFeatures,
    /// Let an endpoint take another device type or cluster set under its ID.
    /// The bridge then bumps its ConfigurationVersion, as the specification
    /// asks, but a controller that only follows PartsList keeps the old
    /// shape: the Home Assistant Matter Server (8.1) does. Without this, such
    /// an update is refused, so the caller can retire the endpoint and add a
    /// new one, which every controller follows.
    pub same_id_reshape: bool,
}

/// What an [`Update`] changed, by endpoint ID.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: Vec<u16>,
    pub retired: Vec<u16>,
    /// Same shape, new values (a new name, for example).
    pub updated: Vec<u16>,
    /// New shape under the same ID.
    pub reshaped: Vec<u16>,
    /// The new ConfigurationVersion, when an endpoint was added, retired or
    /// reshaped.
    pub configuration_version: Option<u32>,
}

impl Applied {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.retired.is_empty()
            && self.updated.is_empty()
            && self.reshaped.is_empty()
    }
}

/// Where the bridge answers one [`Update`]. An error means nothing changed,
/// unless the store failed, which stops the bridge as any failed write does.
pub type Reply = tokio::sync::oneshot::Sender<Result<Applied>>;

/// The changes a serving bridge applies, in order.
pub type Updates = tokio::sync::mpsc::Receiver<(Update, Reply)>;
