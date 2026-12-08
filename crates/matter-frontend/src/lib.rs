//! Native Matter projection of a temperature observation stream from any backend.
#![recursion_limit = "256"]
mod air;
mod battery;
mod stable_waker;
pub use battery::{Battery, PrimaryCell};
mod fan;
mod thermostat;
pub use fan::FanSequence;
pub use thermostat::{CalibrationRange, HeatCommand, HeatLimits, ThermostatCapabilities};
pub mod configuration;
mod meter;
pub mod modes;
mod notifications;
pub mod radar;
mod soil;
mod storage;
pub use storage::verify_restored_state;
mod validity;
pub use air::AirSubstance;
pub use meter::{Accuracy, ElectricalMeasurement, ElectricalQuantity, PowerMode};
mod button;
mod cover;
pub use cover::{CoverCommand, CoverType};
mod detectors;
pub use detectors::Technology;
mod color;
pub use color::{ColorCommand, ColorFeatures, ColorLimits};
mod labels;
mod level;
pub use level::{LevelAction, LevelCommand};
mod identify;
pub use identify::Presentation;
mod command_scope;
mod groups;
mod groups_core;
mod model;
mod power;
pub use command_scope::{CommandPermit, Commands};
mod scenes;
mod scenes_core;
use anyhow::{Result, ensure};
pub use button::Gesture;
pub use power::{CommandError, LightingCommand, Operation, PowerCommand, Receipt, Request};
use rs_matter::{
    BasicCommData, DevCommData,
    crypto::{Crypto, default_crypto},
    dm::{
        devices::test::{DAC_PRIVKEY, TEST_DEV_ATT, TEST_DEV_DET},
        networks::{SysNetifs, eth::EthNetwork},
    },
    pairing::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef},
    stack::{MatterStack, eth::PreexistingEthernet, net::std::StdNetStack},
    transport::network::mdns::builtin::BuiltinMdns,
    utils::init::InitMaybeUninit,
};
use static_cell::StaticCell;
use std::collections::{BTreeMap, BTreeSet};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Copy)]
pub struct Sample {
    pub value: Option<i64>,
    pub received: Instant,
}

pub type AttributePath = (u16, u32, u32);
/// One ordered projection snapshot. A receipt identifies the revision that
/// contains its confirmed device observations.
#[derive(Default, Clone)]
pub struct Samples {
    revision: u64,
    values: BTreeMap<AttributePath, Sample>,
    activity: BTreeMap<u16, Instant>,
    invalidated: BTreeMap<u16, Instant>,
    transitions: BTreeMap<(u16, u32), Instant>,
    /// Endpoints of peers that report only on change, so their silence is
    /// normal. They become unreachable only through a network
    /// membership event (leave or retirement), never through quiet time.
    quiet: BTreeSet<u16>,
    /// When a delivery to the endpoint's peer last failed. Any later activity
    /// or sample is newer evidence and makes it reachable again.
    unreachable: BTreeMap<u16, Instant>,
}
impl Samples {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// A backend-admitted transition, used only to classify reporting readiness.
    /// It never establishes a physical value or schedules work.
    pub fn mark_transition(&mut self, endpoint: u16, cluster: u32, at: Instant) {
        if self.accepts(endpoint, at)
            && self
                .transitions
                .get(&(endpoint, cluster))
                .is_none_or(|old| *old < at)
        {
            self.transitions.insert((endpoint, cluster), at);
        }
    }
    pub(crate) fn transition(&self, endpoint: u16, cluster: u32) -> Option<Instant> {
        self.transitions.get(&(endpoint, cluster)).copied()
    }
    pub fn insert(&mut self, path: AttributePath, sample: Sample) -> Option<Sample> {
        if !self.accepts(path.0, sample.received) {
            return None;
        }
        self.revision = self
            .revision
            .checked_add(1)
            .expect("observation revision exhausted");
        self.values.insert(path, sample)
    }
    pub fn accepts(&self, endpoint: u16, received: Instant) -> bool {
        self.invalidated
            .get(&endpoint)
            .is_none_or(|&at| received >= at)
    }
    /// A verified physical peer can keep several endpoints alive without changing
    /// any value or its observation timestamp.
    pub fn mark_active(&mut self, endpoint: u16, at: Instant) {
        if !self.accepts(endpoint, at) || self.activity.get(&endpoint).is_some_and(|&old| old >= at)
        {
            return;
        }
        self.activity.insert(endpoint, at);
        self.revision = self
            .revision
            .checked_add(1)
            .expect("observation revision exhausted");
    }
    /// When each endpoint was last confirmed active, if it was.
    pub fn activity(&self) -> impl Iterator<Item = (u16, Instant)> + '_ {
        self.activity.iter().map(|(&ep, &at)| (ep, at))
    }
    pub fn invalidate_endpoint(&mut self, endpoint: u16, at: Instant) {
        if self
            .invalidated
            .get(&endpoint)
            .is_some_and(|&old| old >= at)
        {
            return;
        }
        self.invalidated.insert(endpoint, at);
        self.activity
            .retain(|&ep, seen| ep != endpoint || *seen > at);
        self.transitions
            .retain(|&(ep, _), seen| ep != endpoint || *seen > at);
        self.values
            .retain(|&(ep, _, _), sample| ep != endpoint || sample.received >= at);
        self.revision = self
            .revision
            .checked_add(1)
            .expect("observation revision exhausted");
    }
    /// Mark endpoints whose peer reports only on change; see `quiet`.
    pub fn set_quiet(&mut self, endpoints: impl IntoIterator<Item = u16>) {
        self.quiet.extend(endpoints);
        self.revision = self
            .revision
            .checked_add(1)
            .expect("observation revision exhausted");
    }
    pub fn is_quiet(&self, endpoint: u16) -> bool {
        self.quiet.contains(&endpoint)
    }
    /// A frame to this endpoint's peer was not delivered (no APS
    /// acknowledgement). Values are kept; only reachability changes.
    pub fn mark_unreachable(&mut self, endpoint: u16, at: Instant) {
        if self
            .unreachable
            .get(&endpoint)
            .is_some_and(|&old| old >= at)
        {
            return;
        }
        self.unreachable.insert(endpoint, at);
        self.revision = self
            .revision
            .checked_add(1)
            .expect("observation revision exhausted");
    }
    fn heard_since(&self, endpoint: u16, at: Instant) -> bool {
        self.activity.get(&endpoint).is_some_and(|&seen| seen > at)
            || self
                .values
                .iter()
                .any(|(&(ep, _, _), sample)| ep == endpoint && sample.received > at)
    }
    pub fn reachable(&self, endpoint: u16, now: Instant, freshness: Duration) -> bool {
        if let Some(&failed) = self.unreachable.get(&endpoint)
            && !self.heard_since(endpoint, failed)
        {
            return false;
        }
        if self.quiet.contains(&endpoint) {
            // Invalidation already discarded everything older than the event,
            // so anything left was heard after the peer last (re)joined.
            return self.activity.contains_key(&endpoint)
                || self.values.keys().any(|&(ep, _, _)| ep == endpoint);
        }
        if let Some(&active) = self.activity.get(&endpoint) {
            return active + freshness > now;
        }
        if self.invalidated.contains_key(&endpoint) {
            return false;
        }
        self.values
            .iter()
            .any(|(&(ep, _, _), sample)| ep == endpoint && sample.received + freshness > now)
    }
    pub(crate) fn activity_deadline(&self, now: Instant, freshness: Duration) -> Option<Instant> {
        let explicit = self
            .activity
            .iter()
            .filter(|(ep, _)| !self.quiet.contains(ep))
            .map(|(_, &at)| at);
        let inferred = self.values.iter().filter_map(|(&(ep, _, _), sample)| {
            (!self.activity.contains_key(&ep)
                && !self.invalidated.contains_key(&ep)
                && !self.quiet.contains(&ep))
            .then_some(sample.received)
        });
        explicit
            .chain(inferred)
            .map(|at| at + freshness)
            .filter(|at| *at > now)
            .min()
    }
}
impl std::ops::Deref for Samples {
    type Target = BTreeMap<AttributePath, Sample>;
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    ModeSelect,
    DeviceConfiguration(u32),
    SoilMoisture(Accuracy),
    HeatThermostat(HeatLimits),
    Thermostat(ThermostatCapabilities),
    Fan(FanSequence),
    AcActivePower(Accuracy),
    AcVoltage(Accuracy),
    CumulativeImportedEnergy(Accuracy),
    CumulativeExportedEnergy(Accuracy),
    ElectricalMeasurement(ElectricalMeasurement),
    Air(AirSubstance),
    PositionAwareCover(CoverType),
    Contact,
    WaterLeak,
    Occupancy(Technology),
    Temperature,
    Humidity,
    Illuminance,
    Pressure,
    Flow,
    Button,
    OnOffLight,
    DimmableLight,
    ColorTemperatureLight(ColorLimits),
    ExtendedColorLight(ColorFeatures),
    DimmableOutlet,
    Outlet,
}

impl Kind {
    fn supports_scenes(self) -> bool {
        matches!(
            self,
            Self::OnOffLight
                | Self::DimmableLight
                | Self::ColorTemperatureLight(_)
                | Self::ExtendedColorLight(_)
                | Self::Outlet
                | Self::DimmableOutlet
        )
    }

    pub fn measurement(cluster: u32) -> Option<Self> {
        Some(match cluster {
            0x0400 => Self::Illuminance,
            0x0402 => Self::Temperature,
            0x0403 => Self::Pressure,
            0x0404 => Self::Flow,
            0x0405 => Self::Humidity,
            _ => return None,
        })
    }
    pub fn dimmable(self) -> bool {
        matches!(
            self,
            Self::DimmableLight
                | Self::ColorTemperatureLight(_)
                | Self::ExtendedColorLight(_)
                | Self::DimmableOutlet
        )
    }
    pub fn meter(self) -> Option<((u32, u32), Accuracy)> {
        Some(match self {
            Self::AcActivePower(a) => ((0x90, 8), a),
            Self::ElectricalMeasurement(m) => ((0x90, m.quantity.attribute()), m.accuracy),
            Self::CumulativeImportedEnergy(a) => ((0x91, 1), a),
            Self::CumulativeExportedEnergy(a) => ((0x91, 2), a),
            _ => return None,
        })
    }
    pub fn electrical(self) -> bool {
        self.meter().is_some()
            || matches!(
                self,
                Self::Outlet | Self::DimmableOutlet | Self::AcVoltage(_)
            )
    }
    pub fn color(self) -> Option<ColorFeatures> {
        match self {
            Self::ColorTemperatureLight(v) => Some(v.into()),
            Self::ExtendedColorLight(v) => Some(v),
            _ => None,
        }
    }
    pub fn cluster(self) -> u32 {
        match self {
            Self::DeviceConfiguration(_) => configuration::CLUSTER_ID,
            Self::ModeSelect => 0x50,
            Self::SoilMoisture(_) => 0x430,
            Self::HeatThermostat(_) | Self::Thermostat(_) => 0x201,
            Self::Fan(_) => 0x202,
            Self::AcActivePower(_) | Self::AcVoltage(_) | Self::ElectricalMeasurement(_) => 0x90,
            Self::CumulativeImportedEnergy(_) | Self::CumulativeExportedEnergy(_) => 0x91,
            Self::Air(substance) => substance.cluster(),
            Self::PositionAwareCover(_) => 0x0102,
            Self::Contact | Self::WaterLeak => 0x0045,
            Self::Occupancy(_) => 0x0406,
            Self::Illuminance => 0x0400,
            Self::Temperature => 0x0402,
            Self::Pressure => 0x0403,
            Self::Flow => 0x0404,
            Self::Humidity => 0x0405,
            Self::Button => 0x003b,
            Self::OnOffLight
            | Self::DimmableLight
            | Self::ColorTemperatureLight(_)
            | Self::ExtendedColorLight(_)
            | Self::DimmableOutlet
            | Self::Outlet => 6,
        }
    }
}

#[derive(Default)]
pub struct EndpointFeatures {
    pub labels: BTreeMap<u16, String>,
    /// Zigbee Basic manufacturer and model names, exposed as bridged VendorName and ProductName.
    pub names: BTreeMap<u16, (String, String)>,
    /// Bridged SerialNumber: the Zigbee IEEE address and source endpoint, so a controller can match
    /// an accessory to the device it replaced. UniqueID stays the commissioned identity.
    pub serials: BTreeMap<u16, String>,
    pub modes: BTreeMap<u16, modes::Definition>,
    pub radar: BTreeMap<u16, radar::Settings>,
    pub lighting: std::collections::BTreeSet<u16>,
    pub batteries: BTreeMap<u16, Battery>,
    pub measurements: BTreeMap<u16, std::collections::BTreeSet<u32>>,
    pub meters: meter::Calibrations,
    pub voltages: BTreeMap<u16, Accuracy>,
    pub power_modes: BTreeMap<u16, PowerMode>,
    pub cover_mode_masks: BTreeMap<u16, u8>,
    pub identification: BTreeMap<u16, Presentation>,
    pub identification_effects: std::collections::BTreeSet<u16>,
    pub concentrations: BTreeMap<u16, Vec<AirSubstance>>,
}

pub struct Instance<'a> {
    pub instance_id: &'a str,
    pub passcode: u32,
    pub discriminator: u16,
    pub matter_port: u16,
    pub freshness: Duration,
    /// Root Basic Information NodeLabel/DeviceName shown by controllers for the bridge.
    pub bridge_name: &'a str,
}

const HEAP: usize = 512 * 1024;

/// Run one development-attested bridge per process. The caller owns shutdown.
pub async fn serve(
    settings: Instance<'_>,
    fabric_dir: &Path,
    kinds: &BTreeMap<u16, Kind>,
    rx: watch::Receiver<Samples>,
    gestures: tokio::sync::mpsc::Receiver<(u16, Gesture)>,
    requests: tokio::sync::mpsc::Sender<Request>,
) -> Result<()> {
    serve_with_features(
        settings,
        fabric_dir,
        kinds,
        &EndpointFeatures::default(),
        rx,
        gestures,
        requests,
    )
    .await
}

pub async fn serve_with_features(
    settings: Instance<'_>,
    fabric_dir: &Path,
    kinds: &BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
    rx: watch::Receiver<Samples>,
    gestures: tokio::sync::mpsc::Receiver<(u16, Gesture)>,
    requests: tokio::sync::mpsc::Sender<Request>,
) -> Result<()> {
    // See stable_waker: without it rs-matter's timer queue keeps the task awake.
    stable_waker::StableWaker::new(serve_matter(
        settings, fabric_dir, kinds, features, rx, gestures, requests,
    ))
    .await
}

/// Check the configured endpoints and their physical evidence before serving.
/// Offline configuration checks run this too, so a manifest that cannot serve
/// fails before the radio is handed over.
pub fn check_endpoints(kinds: &BTreeMap<u16, Kind>, features: &EndpointFeatures) -> Result<()> {
    ensure!(
        !kinds.is_empty() && kinds.keys().all(|ep| (2..=0xfffe).contains(ep)),
        "invalid bridged endpoints"
    );
    ensure!(
        features.lighting.iter().all(|id| matches!(
            kinds.get(id),
            Some(
                Kind::OnOffLight
                    | Kind::DimmableLight
                    | Kind::ColorTemperatureLight(_)
                    | Kind::ExtendedColorLight(_)
                    | Kind::Outlet
                    | Kind::DimmableOutlet
            )
        )),
        "lighting feature requires a bound light or plug-in endpoint"
    );
    ensure!(
        features
            .identification
            .keys()
            .all(|id| kinds.contains_key(id)),
        "unbound Identify endpoint"
    );
    ensure!(
        features
            .identification_effects
            .iter()
            .all(|id| features.identification.contains_key(id)),
        "Identify effects require a bound Identify endpoint"
    );
    ensure!(
        features
            .concentrations
            .keys()
            .all(|id| matches!(kinds.get(id), Some(Kind::Air(_)))),
        "unbound concentration endpoint"
    );
    for (id, kind) in kinds {
        if let Some(c) = kind.color() {
            ensure!(
                c.bits() != 0
                    && (!c.startup_temperature || c.temperature.is_some())
                    && c.temperature.is_none_or(|t| t.min_mireds > 0
                        && t.min_mireds <= t.max_mireds
                        && t.max_mireds <= 0xfeff),
                "invalid colour capabilities"
            );
            ensure!(
                !c.enhanced_hue || c.hue_saturation,
                "enhanced hue requires hue and saturation"
            );
            ensure!(
                c.temperature.is_none() || c.startup_temperature,
                "Matter colour temperature requires physical StartUpColorTemperatureMireds; select only supported HS/XY capabilities when available"
            );
        }
        if matches!(
            kind,
            Kind::DimmableLight
                | Kind::ColorTemperatureLight(_)
                | Kind::ExtendedColorLight(_)
                | Kind::DimmableOutlet
        ) {
            ensure!(
                features.lighting.contains(id),
                "dimmable Matter endpoint {id} requires physical Lighting services: its interview \
                 lacks typed OnOff values, writable access or received commands. A record copied \
                 from another bridge needs a radio interview: run --adopt with that record and it is re-interviewed. \
                 A lamp that lacks these services needs \"emulate_lighting\": true on its source"
            );
            ensure!(
                features.identification.contains_key(id),
                "dimmable Matter endpoint {id} requires an \"identify\" presentation, such as \"light_output\""
            );
            ensure!(
                features.identification_effects.contains(id),
                "dimmable Matter endpoint {id} requires interviewed Identify TriggerEffect evidence, \
                 or \"emulate_lighting\": true on its source"
            );
        }
        if let Kind::DeviceConfiguration(mask) = kind {
            ensure!(
                *mask != 0 && (*mask >> configuration::FIELDS.len()) == 0,
                "invalid configuration capabilities"
            );
        }
        if let Kind::SoilMoisture(a) = kind {
            ensure!(
                a.valid() && a.minimum >= 0 && a.maximum <= 100 && a.fixed_max <= 100,
                "invalid soil measurement limits"
            );
        }
        let primary = kind.meter();
        if let Kind::ElectricalMeasurement(m) = kind {
            ensure!(
                m.power_mode.permits(m.quantity)
                    && features.power_modes.get(id).copied().unwrap_or_default() == m.power_mode,
                "electrical quantity conflicts with endpoint power mode"
            );
        }
        if let Some((path, a)) = primary {
            ensure!(
                a.valid() && (path.0 != 0x91 || a.minimum == 0),
                "invalid primary meter calibration"
            );
        }
        if let Some(meters) = features.meters.get(id) {
            ensure!(
                !meters.is_empty() && kind.electrical(),
                "invalid metered endpoint"
            );
            for (&path, a) in meters {
                ensure!(
                    matches!(path, (0x90, 4 | 5 | 8..=12 | 14 | 17) | (0x91, 1 | 2))
                        && a.valid()
                        && (path.0 != 0x91 || a.minimum == 0),
                    "invalid electrical quantity or calibration"
                );
                ensure!(
                    !primary.is_some_and(|(p, c)| p == path && c != *a),
                    "conflicting meter calibration"
                );
            }
            if meters.keys().any(|(cl, _)| *cl == 0x90) {
                ensure!(
                    meters.contains_key(&(0x90, 8)),
                    "electrical measurements require ActivePower calibration"
                );
                if features.power_modes.get(id) == Some(&PowerMode::Dc) {
                    ensure!(
                        meters
                            .keys()
                            .all(|(cl, attr)| *cl != 0x90 || matches!(attr, 4 | 5 | 8))
                            && !features.voltages.contains_key(id),
                        "DC endpoint cannot advertise AC quantities"
                    );
                }
            }
            if let Some(a) = meters.get(&(0x90, 14)) {
                ensure!(
                    a.minimum >= 0 && a.maximum <= 1_000_000,
                    "frequency outside Matter range"
                );
            }
            if let Some(a) = meters.get(&(0x90, 17)) {
                ensure!(
                    a.minimum >= -10_000 && a.maximum <= 10_000,
                    "power factor outside Matter range"
                );
            }
            if let (Some(imported), Some(exported)) =
                (meters.get(&(0x91, 1)), meters.get(&(0x91, 2)))
            {
                ensure!(
                    imported == exported,
                    "Matter energy cluster requires one shared calibration for import and export"
                );
            }
        }
    }
    ensure!(
        features.meters.keys().all(|id| kinds.contains_key(id)),
        "unbound meter endpoint"
    );
    ensure!(
        features.power_modes.keys().all(|id| features
            .meters
            .get(id)
            .is_some_and(|m| m.contains_key(&(0x90, 8)))),
        "power mode requires a bound power meter"
    );
    ensure!(
        features.measurements.iter().all(|(ep, clusters)| kinds
            .get(ep)
            .is_some_and(|kind| Kind::measurement(kind.cluster()) == Some(*kind))
            && !clusters.is_empty()
            && clusters.iter().all(|cl| Kind::measurement(*cl).is_some())),
        "invalid environmental endpoint"
    );
    ensure!(
        features
            .batteries
            .iter()
            .all(|(ep, b)| kinds.contains_key(ep) && b.valid()),
        "invalid battery endpoint"
    );
    ensure!(
        features
            .modes
            .iter()
            .all(|(id, d)| kinds.get(id) == Some(&Kind::ModeSelect) && d.valid())
            && kinds
                .iter()
                .all(|(id, k)| *k != Kind::ModeSelect || features.modes.contains_key(id)),
        "invalid discrete setting definition"
    );
    ensure!(
        features
            .radar
            .iter()
            .all(|(id, r)| kinds.get(id) == Some(&Kind::Occupancy(Technology::Radar)) && r.valid()),
        "invalid radar configuration"
    );
    ensure!(
        features.voltages.iter().all(|(id, a)| a.valid()
            && (matches!(kinds.get(id), Some(Kind::AcActivePower(_)))
                || features
                    .meters
                    .get(id)
                    .is_some_and(|m| m.contains_key(&(0x90, 8)))))
            && kinds.iter().all(
                |(id, k)| !matches!(k, Kind::AcVoltage(a) if features.voltages.get(id) != Some(a))
            ),
        "invalid voltage calibration"
    );
    Ok(())
}

async fn serve_matter(
    settings: Instance<'_>,
    fabric_dir: &Path,
    kinds: &BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
    rx: watch::Receiver<Samples>,
    gestures: tokio::sync::mpsc::Receiver<(u16, Gesture)>,
    requests: tokio::sync::mpsc::Sender<Request>,
) -> Result<()> {
    static STACK: StaticCell<MatterStack<HEAP, EthNetwork>> = StaticCell::new();
    let comm = BasicCommData {
        password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(
            &settings.passcode.to_le_bytes(),
        )),
        discriminator: settings.discriminator,
    };
    ensure!(
        settings.instance_id.len() == 32
            && settings.instance_id.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid instance ID"
    );
    check_endpoints(kinds, features)?;
    let mut endpoints = model::endpoints(kinds, features);
    let climate_attributes: BTreeMap<_, _> = kinds
        .iter()
        .filter_map(|(&id, &kind)| {
            ThermostatCapabilities::from_kind(kind).map(|cap| (id, cap.attributes()))
        })
        .collect();
    let meter_attributes: BTreeMap<_, _> = features
        .meters
        .iter()
        .flat_map(|(&ep, quantities)| {
            [0x90, 0x91]
                .into_iter()
                .filter(move |cl| quantities.keys().any(|(c, _)| c == cl))
                .map(move |cl| {
                    (
                        (ep, cl),
                        meter::attributes(cl, quantities, features.voltages.contains_key(&ep)),
                    )
                })
        })
        .collect();
    let mut device_types = BTreeMap::new();
    let mut clusters = BTreeMap::new();
    for ep in &endpoints {
        // Root and aggregator have fixed metadata and no physical device kind.
        let Some(kind) = kinds.get(&ep.id).copied() else {
            continue;
        };
        let identify = features.identification.contains_key(&ep.id);
        let gases = features.concentrations.get(&ep.id);
        let meters = features.meters.get(&ep.id);
        let voltage = features.voltages.contains_key(&ep.id);
        let measurements = features.measurements.get(&ep.id);
        let battery = features.batteries.get(&ep.id);
        let radar = features.radar.get(&ep.id);
        let lighting = features.lighting.contains(&ep.id);
        let scenes = kinds.get(&ep.id).is_some_and(|kind| kind.supports_scenes());
        let groups = scenes
            || matches!(
                kinds.get(&ep.id),
                Some(Kind::Fan(_) | Kind::HeatThermostat(_) | Kind::Thermostat(_))
            );
        if matches!(kinds.get(&ep.id), Some(Kind::DeviceConfiguration(_)))
            || identify
            || gases.is_some()
            || meters.is_some()
            || voltage
            || measurements.is_some()
            || battery.is_some()
            || radar.is_some()
            || groups
            || lighting
            || kind.color().is_some()
            || ThermostatCapabilities::from_kind(kind).is_some()
            || matches!(kind, Kind::Fan(_))
        {
            let mut list = ep.clusters.to_vec();
            if let Some(cap) = ThermostatCapabilities::from_kind(kind) {
                ensure!(cap.valid(), "invalid thermostat capabilities");
                if let Some(c) = list.iter_mut().find(|c| c.id == 0x201) {
                    *c = cap.metadata(&climate_attributes[&ep.id]);
                }
            }
            if let Kind::Fan(sequence) = kind {
                if let Some(c) = list.iter_mut().find(|c| c.id == 0x202) {
                    *c = sequence.metadata();
                }
            }
            if let Some(features) = kind.color() {
                if let Some(cluster) = list.iter_mut().find(|c| c.id == 0x300) {
                    *cluster = color::cluster(features);
                }
            }
            if let Some(Kind::DeviceConfiguration(mask)) = kinds.get(&ep.id) {
                list.push(configuration::metadata(*mask));
            }
            if let Some(radar) = radar {
                list.push(radar::SENSITIVITY);
                for c in &mut list {
                    if c.id == 0x406 {
                        *c = radar.occupancy_metadata();
                    }
                }
            }
            if lighting {
                for cluster in &mut list {
                    if cluster.id == 6 {
                        *cluster = model::LIGHTING;
                    }
                    if cluster.id == 8 {
                        *cluster = model::LEVEL_STARTUP;
                    }
                }
            }
            if groups {
                list.push(model::GROUPS);
            }
            if scenes {
                list.push(model::SCENES);
            }
            if let Some(measurements) = measurements {
                let mut types = ep.device_types.to_vec();
                for &cluster in measurements {
                    let (device, metadata) = model::measurement_metadata(cluster)
                        .ok_or_else(|| anyhow::anyhow!("unknown measurement cluster"))?;
                    if !types.iter().any(|t| t.dtype == device.dtype) {
                        types.push(device);
                    }
                    if !list.iter().any(|c| c.id == cluster) {
                        list.push(metadata);
                    }
                }
                device_types.insert(ep.id, types);
            }
            if let Some(battery) = battery {
                list.push(battery.metadata());
                let types = device_types
                    .entry(ep.id)
                    .or_insert_with(|| ep.device_types.to_vec());
                types.push(rs_matter::dm::devices::DEV_TYPE_POWER_SOURCE);
            }
            if identify {
                list.push(if features.identification_effects.contains(&ep.id) {
                    model::IDENTIFY_EFFECTS
                } else {
                    model::IDENTIFY
                });
            }
            if let Some(meters) = meters {
                let types = device_types
                    .entry(ep.id)
                    .or_insert_with(|| ep.device_types.to_vec());
                let electrical = rs_matter::dm::devices::DEV_TYPE_ELECTRICAL_SENSOR;
                if !types.iter().any(|d| d.dtype == electrical.dtype) {
                    types.insert(types.len() - 1, electrical);
                }
                for cluster in
                    std::iter::once(0x9c).chain(meters.keys().map(|(cluster, _)| *cluster))
                {
                    if !list.iter().any(|c| c.id == cluster) {
                        list.push(
                            meter::metadata(cluster)
                                .ok_or_else(|| anyhow::anyhow!("unknown electrical cluster"))?,
                        );
                    }
                }
            }
            if let Some(quantities) = meters {
                for (&(owner, cluster), attrs) in &meter_attributes {
                    if owner == ep.id {
                        let meta = meter::with_attributes(
                            cluster,
                            attrs,
                            quantities,
                            features
                                .power_modes
                                .get(&ep.id)
                                .copied()
                                .unwrap_or_default(),
                        );
                        if let Some(existing) = list.iter_mut().find(|c| c.id == cluster) {
                            *existing = meta;
                        } else {
                            list.push(meta);
                        }
                    }
                }
            }
            if voltage && meters.is_none() {
                if let Some(c) = list.iter_mut().find(|c| c.id == 0x90) {
                    *c = meter::voltage_metadata();
                } else {
                    list.push(meter::voltage_metadata());
                }
                if !list.iter().any(|c| c.id == 0x9c) {
                    list.push(meter::metadata(0x9c).unwrap());
                }
            }
            for gas in gases.into_iter().flatten() {
                if !list.iter().any(|c| c.id == gas.cluster()) {
                    list.push(gas.metadata());
                }
            }
            clusters.insert(ep.id, list);
        }
    }
    for ep in &mut endpoints {
        if let Some(types) = device_types.get(&ep.id) {
            ep.device_types = types;
        }
        if let Some(list) = clusters.get(&ep.id) {
            ep.clusters = list;
        }
    }
    let details = Box::leak(Box::new(rs_matter::basic_info::BasicInfoConfig {
        vendor_name: "zigbee-matter-rs",
        product_name: Box::leak(settings.bridge_name.to_owned().into_boxed_str()),
        sw_ver_str: env!("CARGO_PKG_VERSION"),
        device_name: Box::leak(settings.bridge_name.to_owned().into_boxed_str()),
        serial_no: Box::leak(settings.instance_id.to_owned().into_boxed_str()),
        ..TEST_DEV_DET
    }));
    let stack = STACK
        .try_uninit()
        .ok_or_else(|| anyhow::anyhow!("Matter instance already initialized in this process"))?
        .init_with(MatterStack::init_with_port(
            details,
            DevCommData::Passcode(comm),
            &TEST_DEV_ATT,
            settings.matter_port,
        ));
    let kv_dir = fabric_dir;
    let mut store = storage::FabricStore::open(kv_dir)?;
    let mut storage_failed = store.failures();
    let labels = labels::Labels::load(&features.labels, kinds.keys().copied(), &mut store)?;
    let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
    stack.startup(&crypto, &mut store).await?;
    // Controllers cache each bridged endpoint's composition. When device types,
    // clusters or features change (a dimmable light gaining colour temperature),
    // ConfigurationVersion tells them to read it again without re-pairing.
    let composition = composition_fingerprint(&endpoints, kinds);
    let marker = kv_dir.join("composition-fingerprint");
    let previous = std::fs::read_to_string(&marker).ok();
    if previous.as_deref().map(str::trim) != Some(composition.as_str()) {
        // Advisory only: a failure here must never stop the bridge serving.
        // No record yet (first start, or an older release): bump once, since
        // the composition may already differ from what controllers saw.
        let bumped = {
            match stack
                .matter()
                .bump_configuration_version(stack.kv(&mut store), &NoSubscribers)
            {
                Ok(version) => {
                    eprintln!("Endpoint composition changed: ConfigurationVersion {version}");
                    true
                }
                Err(e) => {
                    eprintln!(
                        "Endpoint composition changed; ConfigurationVersion bump failed: {e:?}"
                    );
                    false
                }
            }
        };
        if bumped {
            let staged = kv_dir.join("composition-fingerprint.new");
            if let Err(e) = std::fs::write(&staged, &composition)
                .and_then(|()| std::fs::rename(&staged, &marker))
            {
                eprintln!("Could not record the endpoint composition: {e}");
            }
        }
    }
    eprintln!(
        "Matter operational fabrics: {}",
        stack.matter().with_state(|s| s.fabrics.iter().count())
    );
    let dm = model::handlers(
        stack.matter(),
        crypto.rand()?,
        &endpoints,
        kinds,
        &features.identification,
        labels,
        &features.names,
        &features.serials,
        &features.meters,
        &features.voltages,
        &features.power_modes,
        &features.batteries,
        &features.modes,
        &features.radar,
        &features.cover_mode_masks,
        &features.lighting,
        rx,
        gestures,
        requests,
        settings.instance_id,
        settings.freshness,
    );
    let run = stack.run_eth(
        PreexistingEthernet::new(StdNetStack::new(), SysNetifs, &(), BuiltinMdns::new()),
        &crypto,
        dm,
        stack.kv(store),
        (),
    );
    tokio::pin!(run);
    tokio::select! {
        biased;
        _ = storage_failed.wait_for(|&failed| failed) => anyhow::bail!("Matter storage write failed; reopen the saved instance before serving"),
        result = &mut run => { result?; return Ok(()); }
        () = STOP.notified() => {}
    }
    // The stack keeps running while the sessions are closed: its transport
    // sends the messages.
    tokio::select! {
        result = &mut run => { result?; }
        closed = close_sessions(stack.matter(), &crypto) => {
            eprintln!("Stopping: closed {closed} controller sessions");
        }
    }
    Ok(())
}

static STOP: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Ask [`serve`] to close its controller sessions and return.
///
/// Session keys live only in memory, so a restart leaves each controller
/// holding a session the bridge no longer has. The protocol gives the bridge no
/// way to answer a message on such a session, and a controller only gives up on
/// it once its retransmissions run out: Apple Home took about 30 s after a
/// restart on 2026-12-08, trying each old session in turn. Closing every
/// session before stopping lets each controller open a new one with its next
/// command. Nothing can be sent after a crash or power cut.
pub fn stop() {
    STOP.notify_one();
}

/// Send CloseSession on every active CASE session, each handed to the socket
/// before the next. CloseSession is not acknowledged.
async fn close_sessions<C: rs_matter::crypto::Crypto>(
    matter: &rs_matter::Matter<'_>,
    crypto: C,
) -> usize {
    use rs_matter::session::SessionMode;
    use rs_matter::transport::proto::sc::{SCStatusCodes, sc_write};
    use rs_matter::transport::session::SessionState;
    let transport = matter.transport();
    let ids: Vec<u32> = transport.with_sessions(|sessions| {
        sessions
            .iter()
            .filter(|s| {
                s.state() == SessionState::Active
                    && matches!(s.get_session_mode(), SessionMode::Case { .. })
            })
            .map(|s| s.id())
            .collect()
    });
    let mut closed = 0;
    for id in ids {
        let Ok(mut exchange) = transport.initiate_for_session(&crypto, id) else {
            continue;
        };
        if exchange
            .send_with(|_, wb| sc_write(wb, SCStatusCodes::CloseSession, &[]))
            .await
            .is_err()
        {
            continue;
        }
        // The message is queued, not yet sent: the transmit slot frees once
        // the transport has handed it to the socket.
        if exchange.init_send().await.is_ok() {
            closed += 1;
        }
    }
    closed
}

/// Nothing has subscribed before the data model runs.
struct NoSubscribers;
impl rs_matter::dm::AttrChangeNotifier for NoSubscribers {
    fn notify_attr_changed(&self, _: u16, _: u32, _: u32) {}
    fn notify_cluster_changed(&self, _: u16, _: u32) {}
    fn notify_endpoint_changed(&self, _: u16) {}
    fn notify_all_changed(&self) {}
}

/// A stable digest (FNV-1a) of what controllers cache about each endpoint.
fn composition_fingerprint(
    endpoints: &[rs_matter::dm::Endpoint<'_>],
    kinds: &BTreeMap<u16, Kind>,
) -> String {
    let mut text = String::new();
    for ep in endpoints {
        text.push_str(&format!("{}:", ep.id));
        for t in ep.device_types {
            text.push_str(&format!("d{}.{},", t.dtype, t.drev));
        }
        for c in ep.clusters {
            text.push_str(&format!("c{}.{}.{},", c.id, c.revision, c.feature_map));
        }
        text.push_str(&format!("k{:?};", kinds.get(&ep.id)));
    }
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

#[cfg(test)]
mod endpoint_check_tests {
    use super::*;

    #[test]
    fn composition_fingerprint_follows_kinds_and_endpoints() {
        let eps = [rs_matter::dm::Endpoint {
            id: 5,
            device_types: &[],
            clusters: &[],
            ..rs_matter::dm::Endpoint::new(5, &[], &[])
        }];
        let a = composition_fingerprint(&eps, &BTreeMap::from([(5, Kind::DimmableLight)]));
        let b = composition_fingerprint(&eps, &BTreeMap::from([(5, Kind::Outlet)]));
        assert_ne!(a, b);
        assert_eq!(
            a,
            composition_fingerprint(&eps, &BTreeMap::from([(5, Kind::DimmableLight)]))
        );
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn dimmable_endpoints_need_lighting_and_identify_evidence_before_serving() {
        let kinds = BTreeMap::from([(4, Kind::DimmableLight)]);
        let mut features = EndpointFeatures::default();
        let error = check_endpoints(&kinds, &features).unwrap_err().to_string();
        assert!(
            error.contains("endpoint 4 requires physical Lighting services"),
            "{error}"
        );
        features.lighting.insert(4);
        let error = check_endpoints(&kinds, &features).unwrap_err().to_string();
        assert!(error.contains("\"identify\" presentation"), "{error}");
        features.identification.insert(4, Presentation::LightOutput);
        let error = check_endpoints(&kinds, &features).unwrap_err().to_string();
        assert!(error.contains("TriggerEffect"), "{error}");
        features.identification_effects.insert(4);
        check_endpoints(&kinds, &features).unwrap();
    }
}
