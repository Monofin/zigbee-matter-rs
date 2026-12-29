//! The interface between a bridge's device side and its Matter side: what
//! each bridged endpoint is ([`Kind`], [`EndpointFeatures`]), the values the
//! device side observes ([`Samples`]), the commands the Matter side asks the
//! device side to carry out ([`Request`]) and live changes to the endpoint
//! set ([`Update`]). It holds no Matter stack; `weft-host` serves it.
//!
//! Taken from matter-bridge-rs (Monofin/matter-bridge-rs 1a50fac), with the
//! rs-matter handlers left behind.
mod air;
mod battery;
pub use battery::{Battery, PrimaryCell, SourceStatus};
mod fan;
mod thermostat;
pub use fan::FanSequence;
pub use thermostat::{CalibrationRange, HeatCommand, HeatLimits, ThermostatCapabilities};
pub mod configuration;
mod meter;
pub mod modes;
pub mod radar;
pub use air::AirSubstance;
pub use meter::{Accuracy, Calibrations, ElectricalMeasurement, ElectricalQuantity, PowerMode};
mod button;
mod cover;
pub use cover::{CoverCommand, CoverType};
mod detectors;
pub use detectors::Technology;
mod color;
pub use color::{ColorCommand, ColorFeatures, ColorLimits};
mod changes;
pub mod live;
pub use changes::{Applied, Reply, Update, Updates};
mod level;
pub use level::{LevelAction, LevelCommand};
mod identify;
pub use identify::Presentation;
mod command_scope;
mod power;
pub use command_scope::{CommandPermit, Commands};
use anyhow::{Result, ensure};
pub use button::Gesture;
pub use power::{CommandError, LightingCommand, Operation, PowerCommand, Receipt, Request};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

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
    source_driven: std::collections::BTreeSet<u16>,
    unknown: std::collections::BTreeSet<u16>,
    /// Endpoints of peers that report only on change, so their silence is
    /// normal. They become unreachable only through a network
    /// membership event (leave or retirement), never through quiet time.
    quiet: std::collections::BTreeSet<u16>,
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
    pub fn transition(&self, endpoint: u16, cluster: u32) -> Option<Instant> {
        self.transitions.get(&(endpoint, cluster)).copied()
    }
    /// Liveness of `endpoint` follows its source instead of a freshness timeout:
    /// it is reachable while it has a value and is not marked unknown, and its
    /// values never expire. Used where the source reports loss explicitly (an
    /// alarm panel's zone status, for example).
    pub fn set_source_driven(&mut self, endpoint: u16) {
        self.source_driven.insert(endpoint);
    }
    pub fn is_source_driven(&self, endpoint: u16) -> bool {
        self.source_driven.contains(&endpoint)
    }
    /// The source no longer knows a source-driven endpoint's state. It becomes
    /// unreachable and keeps its last values until the next insert for it.
    pub fn mark_unknown(&mut self, endpoint: u16) {
        if self.unknown.insert(endpoint) {
            self.revision = self
                .revision
                .checked_add(1)
                .expect("observation revision exhausted");
        }
    }
    pub fn insert(&mut self, path: AttributePath, sample: Sample) -> Option<Sample> {
        if !self.accepts(path.0, sample.received) {
            return None;
        }
        self.unknown.remove(&path.0);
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
    /// Endpoints whose peer missed a frame and has not been heard since, with
    /// when that was.
    pub fn unreachable(&self) -> impl Iterator<Item = (u16, Instant)> + '_ {
        self.unreachable
            .iter()
            .map(|(&ep, &at)| (ep, at))
            .filter(|&(ep, at)| !self.heard_since(ep, at))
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
        if self.source_driven.contains(&endpoint) {
            return !self.unknown.contains(&endpoint)
                && self.values.keys().any(|&(ep, _, _)| ep == endpoint);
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
    pub fn activity_deadline(&self, now: Instant, freshness: Duration) -> Option<Instant> {
        let explicit = self
            .activity
            .iter()
            .filter(|(ep, _)| !self.quiet.contains(ep))
            .map(|(_, &at)| at);
        let inferred = self.values.iter().filter_map(|(&(ep, _, _), sample)| {
            (!self.activity.contains_key(&ep)
                && !self.invalidated.contains_key(&ep)
                && !self.source_driven.contains(&ep)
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
    /// An IAS fire sensor: smoke.
    SmokeAlarm,
    /// An IAS carbon monoxide sensor.
    CoAlarm,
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
    /// A ZCL Door Lock (its shape in [`EndpointFeatures::door_locks`]).
    DoorLock,
    /// A ZCL Barrier Control (a garage door or gate), served as a Closure.
    Barrier,
    /// A ZCL pump: On/Off and Pump Configuration and Control (its shape in
    /// [`EndpointFeatures::pumps`]).
    Pump,
    /// A valve switched by On/Off, served as a Water Valve. Apple Home
    /// does not take the device type; an Outlet serves the same valve
    /// to it.
    WaterValve,
}

impl Kind {
    pub fn supports_scenes(self) -> bool {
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
    /// Whether this build carries the handlers this kind needs.
    pub fn available(self) -> bool {
        match self {
            Self::Contact
            | Self::WaterLeak
            | Self::SmokeAlarm
            | Self::CoAlarm
            | Self::Occupancy(_) => true,
            Self::ModeSelect => cfg!(feature = "modes"),
            Self::DeviceConfiguration(_) => cfg!(feature = "configuration"),
            Self::SoilMoisture(_)
            | Self::Temperature
            | Self::Humidity
            | Self::Illuminance
            | Self::Pressure
            | Self::Flow => cfg!(feature = "measurements"),
            Self::HeatThermostat(_) | Self::Thermostat(_) | Self::Fan(_) => {
                cfg!(feature = "climate")
            }
            Self::AcActivePower(_)
            | Self::AcVoltage(_)
            | Self::CumulativeImportedEnergy(_)
            | Self::CumulativeExportedEnergy(_)
            | Self::ElectricalMeasurement(_) => cfg!(feature = "energy"),
            Self::Air(_) => cfg!(feature = "air"),
            Self::PositionAwareCover(_) | Self::DoorLock | Self::Barrier => {
                cfg!(feature = "covers")
            }
            Self::Button => cfg!(feature = "buttons"),
            Self::OnOffLight
            | Self::DimmableLight
            | Self::ColorTemperatureLight(_)
            | Self::ExtendedColorLight(_)
            | Self::DimmableOutlet
            | Self::Outlet
            | Self::WaterValve
            | Self::Pump => cfg!(feature = "lighting"),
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
            Self::DoorLock => 0x0101,
            Self::Barrier => 0x0103,
            Self::Contact | Self::WaterLeak => 0x0045,
            Self::SmokeAlarm | Self::CoAlarm => 0x005C,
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
            | Self::Outlet
            | Self::WaterValve
            | Self::Pump => 6,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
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
    /// A thermostat's MinSetpointDeadBand, in tenths of a degree, as its
    /// interview read it.
    pub deadbands: BTreeMap<u16, i8>,
    /// Bridged VendorID, versions and manufacturing date, from the Zigbee
    /// node descriptor and Basic cluster.
    pub versions: BTreeMap<u16, Versions>,
    /// Devices powered by a wire, by current type (true for AC), as their
    /// Basic PowerSource says; never one with a battery source here.
    pub wired: BTreeMap<u16, bool>,
    /// Thermostats with Thermostat User Interface Configuration, and
    /// whether they have its ScheduleProgrammingVisibility.
    pub thermostat_ui: BTreeMap<u16, bool>,
    /// Door locks, as their interview found them.
    pub door_locks: BTreeMap<u16, DoorLock>,
    /// Pumps, as their interview found them.
    pub pumps: BTreeMap<u16, Pump>,
    /// Bridged UniqueID per endpoint. Without an entry it is the first 28
    /// characters of the instance ID followed by `-{endpoint:x}`.
    pub unique_ids: BTreeMap<u16, String>,
    /// Bridged Basic Information with only UniqueID and Reachable.
    pub minimal_basic: std::collections::BTreeSet<u16>,
    /// Identify handled on the bridge itself (IdentifyType None, local
    /// countdown) for endpoints without a physical identification method.
    pub local_identify: std::collections::BTreeSet<u16>,
    /// Contact, leak and occupancy detectors that read false instead of
    /// failing when no value is known.
    pub false_when_unknown: std::collections::BTreeSet<u16>,
}

/// A Zigbee door lock as its interview found it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DoorLock {
    /// LockType: ZCL's values are Matter's LockTypeEnum, 0 to 10.
    pub lock_type: u8,
    /// Whether it has the optional DoorState attribute: a door sensor.
    pub door: bool,
}

/// A Zigbee pump as its interview found it: ZCL's Pump Configuration and
/// Control attributes are Matter's, of the same IDs, values and units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pump {
    /// Matter's FeatureMap: a control mode for each Min/Max pair the pump
    /// has (PRSCONST, PRSCOMP, SPD, FLW, TEMP), else the one it runs in.
    pub features: u32,
    /// MaxPressure (0.1 kPa), MaxSpeed (RPM), MaxFlow (0.1 m³/h); `None`
    /// for one the pump does not know.
    pub max_pressure: Option<i16>,
    pub max_speed: Option<u16>,
    pub max_flow: Option<u16>,
    /// The Min and Max of each constant mode, with its feature.
    pub const_pressure: (Option<i16>, Option<i16>),
    pub comp_pressure: (Option<i16>, Option<i16>),
    pub const_speed: (Option<u16>, Option<u16>),
    pub const_flow: (Option<u16>, Option<u16>),
    pub const_temp: (Option<i16>, Option<i16>),
    /// The optional attributes it has: PumpStatus, Speed,
    /// LifetimeRunningHours, Power, LifetimeEnergyConsumed, ControlMode.
    pub status: bool,
    pub speed: bool,
    pub running_hours: bool,
    pub power: bool,
    pub energy: bool,
    pub control_mode: bool,
}

/// What a Zigbee device says of its make and versions, in Matter's terms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Versions {
    /// The Zigbee manufacturer code: the Alliance assigns Zigbee
    /// manufacturer codes and Matter Vendor IDs from one registry.
    pub vendor_id: Option<u16>,
    /// Basic ApplicationVersion.
    pub software: Option<u32>,
    /// Basic SWBuildID.
    pub software_string: Option<String>,
    /// Basic HWVersion.
    pub hardware: Option<u16>,
    /// Basic DateCode, when it starts with a date as YYYYMMDD.
    pub manufacturing_date: Option<String>,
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



/// The most bridged endpoints one bridge serves.
pub const MAX_BRIDGED_ENDPOINTS: usize = 500;




/// Check the configured endpoints and their physical evidence before serving.
/// Offline configuration checks run this too, so a manifest that cannot serve
/// fails before the radio is handed over.
pub fn check_endpoints(kinds: &BTreeMap<u16, Kind>, features: &EndpointFeatures) -> Result<()> {
    ensure!(
        !kinds.is_empty() && kinds.keys().all(|ep| (2..=0xfffe).contains(ep)),
        "invalid bridged endpoints"
    );
    ensure!(
        kinds.len() <= MAX_BRIDGED_ENDPOINTS,
        "more than {MAX_BRIDGED_ENDPOINTS} bridged endpoints"
    );
    ensure!(
        kinds.values().all(|kind| kind.available())
            && (cfg!(feature = "modes") || features.modes.is_empty())
            && (cfg!(feature = "covers") || features.door_locks.is_empty())
            && (cfg!(feature = "lighting") || features.pumps.is_empty())
            && (cfg!(feature = "radar") || features.radar.is_empty())
            && (cfg!(feature = "lighting") || features.lighting.is_empty())
            && (cfg!(feature = "battery") || features.batteries.is_empty())
            && (cfg!(feature = "measurements") || features.measurements.is_empty())
            && (cfg!(feature = "energy")
                || features.meters.is_empty()
                    && features.voltages.is_empty()
                    && features.power_modes.is_empty())
            && (cfg!(feature = "air") || features.concentrations.is_empty())
            && (cfg!(feature = "covers") || features.cover_mode_masks.is_empty()),
        "endpoint needs a cluster family this build leaves out"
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
        features.unique_ids.keys().all(|id| kinds.contains_key(id))
            && features
                .unique_ids
                .values()
                .all(|u| !u.is_empty() && u.len() <= 32)
            && features
                .minimal_basic
                .iter()
                .all(|id| kinds.contains_key(id)),
        "invalid bridged identity"
    );
    ensure!(
        features
            .local_identify
            .iter()
            .all(|id| kinds.contains_key(id) && !features.identification.contains_key(id)),
        "local Identify requires a bound endpoint without a physical method"
    );
    ensure!(
        features.false_when_unknown.iter().all(|id| matches!(
            kinds.get(id),
            Some(Kind::Contact | Kind::WaterLeak | Kind::Occupancy(_))
        )),
        "false_when_unknown applies to detectors only"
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
    ensure!(
        features.door_locks.iter().all(|(id, l)| kinds.get(id) == Some(&Kind::DoorLock)
            && l.lock_type <= 10)
            && kinds.iter().all(|(id, k)| *k != Kind::DoorLock || features.door_locks.contains_key(id)),
        "invalid door lock"
    );
    ensure!(
        features.pumps.iter().all(|(id, p)| kinds.get(id) == Some(&Kind::Pump)
            && p.features & 0x1F != 0
            && p.features & !0x7F == 0)
            && kinds.iter().all(|(id, k)| *k != Kind::Pump || features.pumps.contains_key(id)),
        "invalid pump"
    );
    Ok(())
}
