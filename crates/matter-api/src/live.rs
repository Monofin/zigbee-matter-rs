//! The bridged endpoints as the running bridge serves them. Each table can
//! change while the bridge serves, so the cluster handlers read through it
//! instead of holding a borrowed map. A read returns a copy: nothing is
//! borrowed across an `.await`, so a change never meets a reader mid-way.
use crate::{EndpointFeatures, Kind};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

/// A per-endpoint value the bridge can change while it serves.
pub struct Table<V>(RefCell<BTreeMap<u16, V>>);

impl<V: Clone> Table<V> {
    pub fn new(values: BTreeMap<u16, V>) -> Self {
        Self(RefCell::new(values))
    }
    pub fn get(&self, ep: &u16) -> Option<V> {
        self.0.borrow().get(ep).cloned()
    }
    pub fn contains_key(&self, ep: &u16) -> bool {
        self.0.borrow().contains_key(ep)
    }
    pub fn keys(&self) -> Vec<u16> {
        self.0.borrow().keys().copied().collect()
    }
    pub fn snapshot(&self) -> BTreeMap<u16, V> {
        self.0.borrow().clone()
    }
    pub fn set(&self, ep: u16, value: Option<V>) {
        let mut values = self.0.borrow_mut();
        match value {
            Some(value) => values.insert(ep, value),
            None => values.remove(&ep),
        };
    }
}

/// A set of endpoints the bridge can change while it serves.
pub struct Set(RefCell<BTreeSet<u16>>);

impl Set {
    pub fn new(values: BTreeSet<u16>) -> Self {
        Self(RefCell::new(values))
    }
    pub fn contains(&self, ep: &u16) -> bool {
        self.0.borrow().contains(ep)
    }
    pub fn snapshot(&self) -> BTreeSet<u16> {
        self.0.borrow().clone()
    }
    pub fn set(&self, ep: u16, present: bool) {
        let mut values = self.0.borrow_mut();
        if present {
            values.insert(ep);
        } else {
            values.remove(&ep);
        }
    }
}

macro_rules! composition {
    (tables { $($table:ident: $value:ty),* $(,)? } sets { $($set:ident),* $(,)? }) => {
        /// Every per-endpoint table of [`EndpointFeatures`], live.
        pub struct Features {
            $(pub $table: Table<$value>,)*
            $(pub $set: Set,)*
        }

        impl Features {
            pub fn new(features: &EndpointFeatures) -> Self {
                Self {
                    $($table: Table::new(features.$table.clone()),)*
                    $($set: Set::new(features.$set.clone()),)*
                }
            }
            /// What `features` says about `ep`, and nothing else.
            pub fn snapshot(&self, ep: u16) -> EndpointFeatures {
                let mut only = EndpointFeatures::default();
                $(if let Some(value) = self.$table.get(&ep) {
                    only.$table.insert(ep, value);
                })*
                $(if self.$set.contains(&ep) {
                    only.$set.insert(ep);
                })*
                only
            }
            /// Make `ep` what `features` says about it; `None` forgets it.
            pub fn set(&self, ep: u16, features: Option<&EndpointFeatures>) {
                $(self.$table.set(ep, features.and_then(|f| f.$table.get(&ep).cloned()));)*
                $(self.$set.set(ep, features.is_some_and(|f| f.$set.contains(&ep)));)*
            }
        }

        impl EndpointFeatures {
            /// What these features say about `ep`, and nothing else.
            pub fn only(&self, ep: u16) -> EndpointFeatures {
                let mut only = EndpointFeatures::default();
                $(if let Some(value) = self.$table.get(&ep) {
                    only.$table.insert(ep, value.clone());
                })*
                $(if self.$set.contains(&ep) {
                    only.$set.insert(ep);
                })*
                only
            }
            /// What these features say about the endpoints `keep` accepts,
            /// and nothing else.
            pub fn retained(&self, keep: impl Fn(u16) -> bool) -> EndpointFeatures {
                let mut out = EndpointFeatures::default();
                $(out.$table = self.$table.iter().filter(|(ep, _)| keep(**ep)).map(|(&ep, v)| (ep, v.clone())).collect();)*
                $(out.$set = self.$set.iter().copied().filter(|ep| keep(*ep)).collect();)*
                out
            }
        }
    };
}

composition! {
    tables {
        labels: String,
        names: (String, String),
        serials: String,
        modes: crate::modes::Definition,
        radar: crate::radar::Settings,
        batteries: crate::Battery,
        measurements: BTreeSet<u32>,
        meters: BTreeMap<(u32, u32), crate::Accuracy>,
        voltages: crate::Accuracy,
        power_modes: crate::PowerMode,
        cover_mode_masks: u8,
        identification: crate::Presentation,
        concentrations: Vec<crate::AirSubstance>,
        unique_ids: String,
        deadbands: i8,
        versions: crate::Versions,
        wired: bool,
        thermostat_ui: bool,
        door_locks: crate::DoorLock,
        pumps: crate::Pump,
    }
    sets {
        lighting,
        identification_effects,
        minimal_basic,
        local_identify,
        false_when_unknown,
    }
}

/// The bridged endpoints the running bridge serves.
pub struct Composition {
    pub kinds: Table<Kind>,
    pub features: Features,
    /// Bumped by every applied change, so a task that keeps per-endpoint state
    /// can catch up.
    pub generation: tokio::sync::watch::Sender<u64>,
}

impl Composition {
    pub fn new(kinds: &BTreeMap<u16, Kind>, features: &EndpointFeatures) -> Self {
        Self {
            kinds: Table::new(kinds.clone()),
            features: Features::new(features),
            generation: tokio::sync::watch::channel(0).0,
        }
    }
    /// One endpoint as it is served now.
    pub fn endpoint(&self, ep: u16) -> Option<(Kind, EndpointFeatures)> {
        Some((self.kinds.get(&ep)?, self.features.snapshot(ep)))
    }
    /// Make `ep` what `kind` and `features` say, or forget it.
    pub fn set(&self, ep: u16, endpoint: Option<(Kind, &EndpointFeatures)>) {
        self.kinds.set(ep, endpoint.map(|(kind, _)| kind));
        self.features
            .set(ep, endpoint.map(|(_, features)| features));
    }
    pub fn changed(&self) {
        self.generation.send_modify(|generation| *generation += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_is_replaced_whole_and_others_are_untouched() {
        let mut features = EndpointFeatures::default();
        features.labels.insert(2, "Hall".into());
        features.labels.insert(3, "Porch".into());
        features.lighting.insert(2);
        features.local_identify.insert(3);
        let kinds = BTreeMap::from([(2, Kind::DimmableLight), (3, Kind::Contact)]);
        let live = Composition::new(&kinds, &features);
        assert_eq!(
            live.endpoint(2),
            Some((Kind::DimmableLight, features.only(2)))
        );

        let mut next = EndpointFeatures::default();
        next.labels.insert(2, "Landing".into());
        live.set(2, Some((Kind::OnOffLight, &next)));
        assert_eq!(live.endpoint(2), Some((Kind::OnOffLight, next.only(2))));
        assert!(!live.features.lighting.contains(&2));
        assert_eq!(live.endpoint(3), Some((Kind::Contact, features.only(3))));

        live.set(3, None);
        assert_eq!(live.endpoint(3), None);
        assert!(!live.features.local_identify.contains(&3));
        assert_eq!(live.kinds.keys(), vec![2]);
    }
}
