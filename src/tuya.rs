//! Reviewed datapoint semantics projected into typed Matter functions. The shared
//! device profile remains the only owner of DP IDs, wire types and write encoding.
use crate::{controls::Mutation, observed::Observation};
use anyhow::{Result, bail, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{self, Activity, Directory, Member, Report},
};
use matter_frontend::{Kind, PowerCommand, Technology, configuration as config};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Instant};
use zigbee_devices::{
    Endpoint,
    tuya::household::{CLUSTER, Device, Family},
};
use zigbee_zcl::Frame;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub property: String,
    #[serde(default)]
    pub radar_hold_time_default: Option<u16>,
}
impl Binding {
    pub fn component(&self) -> Option<&str> {
        component(&self.property)
    }
}
/// The device-wide power-on setting of the metered families: off, on, previous.
const STARTUP: &str = "power_on_behavior";
const STARTUP_PREVIOUS: i64 = 2;
fn component(property: &str) -> Option<&str> {
    match property {
        "configuration" => Some("configuration"),
        "state_left" => Some("left"),
        "state_right" => Some("right"),
        "temperature_unit" | "power_on_behavior" | "child_lock" | "backlight_mode" => {
            Some(property)
        }
        _ => None,
    }
}
#[derive(Clone)]
pub struct Projection {
    pub peer: (u64, u8),
    pub device: Device,
    pub property: String,
    pub kind: Kind,
    pub radar: Option<matter_frontend::radar::Settings>,
    pub cover: Option<std::rc::Rc<std::cell::RefCell<crate::tuya_cover::Reports>>>,
}
impl Projection {
    pub fn new(
        peer: (u64, u8),
        ep: &Endpoint<'_>,
        maker: &str,
        model: &str,
        binding: &Binding,
        kind: Kind,
    ) -> Result<Self> {
        let device = Device::resolve(maker, model, ep)?
            .ok_or_else(|| anyhow::anyhow!("no reviewed Tuya profile"))?;
        ensure!(
            binding.property == "configuration"
                || (binding.property == "position" && device.family() == Family::Cover)
                || device.fields().iter().any(|f| f.key == binding.property),
            "property absent from reviewed Tuya profile"
        );
        ensure!(
            binding.radar_hold_time_default.is_none()
                || (binding.property == "presence"
                    && binding
                        .radar_hold_time_default
                        .is_some_and(|v| (1..=1500).contains(&v))),
            "invalid radar hold-time default"
        );
        ensure!(
            binding.property != "backlight_mode" || kind != Kind::OnOffLight,
            "Tuya backlight_mode is a setting, not a Matter luminaire. Use kind mode_select; if this endpoint was commissioned as on_off_light, allocate a new Matter endpoint ID and reassign its automation before retiring the old tile"
        );
        let eligible = match (binding.property.as_str(), kind, device.family()) {
            ("configuration", Kind::DeviceConfiguration(mask), _) => {
                mask != 0 && mask == configuration_mask(device)
            }
            ("position", Kind::PositionAwareCover(t), Family::Cover) => !t.tilt() && !t.combined(),
            ("temperature_unit", Kind::ModeSelect, Family::Soil)
            | (
                "power_on_behavior",
                Kind::ModeSelect,
                Family::MeteredSwitch | Family::DoubleSocket,
            )
            | ("child_lock", Kind::ModeSelect, Family::DoubleSocket)
            | ("backlight_mode", Kind::ModeSelect, Family::MeteredSwitch | Family::DoubleSocket) => {
                true
            }
            ("state", Kind::Outlet, Family::MeteredSwitch)
            | ("state_left" | "state_right", Kind::Outlet, Family::DoubleSocket) => true,
            ("temperature", Kind::Temperature, Family::Soil) => true,
            ("soil_moisture", Kind::SoilMoisture(a), Family::Soil) => {
                a.valid() && a.minimum >= 0 && a.maximum <= 100 && a.fixed_max <= 100
            }
            ("presence", Kind::Occupancy(Technology::Radar), Family::Radar) => true,
            ("illuminance", Kind::Illuminance, Family::Radar) => true,
            ("power", Kind::AcActivePower(a), Family::MeteredSwitch | Family::DoubleSocket) => {
                a.valid()
            }
            ("voltage", Kind::AcVoltage(a), Family::MeteredSwitch | Family::DoubleSocket) => {
                a.valid()
            }
            ("energy", Kind::CumulativeImportedEnergy(a), Family::DoubleSocket) => {
                a.valid() && a.minimum == 0
            }
            _ => false,
        };
        ensure!(
            eligible,
            "Tuya property has no compatible reviewed Matter projection"
        );
        Ok(Self {
            peer,
            device,
            property: binding.property.clone(),
            kind,
            cover: matches!(kind, Kind::PositionAwareCover(_)).then(|| Default::default()),
            radar: (binding.property == "presence" && device.family() == Family::Radar)
                .then_some(crate::tuya_radar::settings(binding.radar_hold_time_default)),
        })
    }
    pub fn component(&self) -> Option<&str> {
        component(&self.property)
    }
    pub fn mode_definition(&self) -> Option<matter_frontend::modes::Definition> {
        if self.kind != Kind::ModeSelect {
            return None;
        }
        let field = self
            .device
            .fields()
            .iter()
            .find(|f| f.key == self.property)?;
        let labels = field
            .switch
            .as_ref()
            .map(|s| s.as_slice())
            .unwrap_or(&field.choices)
            .to_vec();
        let description = match self.property.as_str() {
            "temperature_unit" => "Display temperature unit",
            "power_on_behavior" => "Power-on behaviour",
            "child_lock" => "Child lock",
            "backlight_mode" => "Indicator light",
            _ => return None,
        }
        .into();
        Some(matter_frontend::modes::Definition {
            description,
            labels,
        })
    }
    pub fn setting_field(&self) -> Option<u32> {
        config::FIELDS
            .iter()
            .position(|f| f.name == self.property)
            .map(|i| i as u32)
    }
    /// The setting that is this outlet's Matter StartUpOnOff. The device keeps
    /// it and applies it itself; the sockets of a double socket share it.
    pub fn startup_field(&self) -> Option<u32> {
        (matches!(self.kind, Kind::Outlet | Kind::OnOffLight)
            && self.device.fields().iter().any(|f| f.key == STARTUP && f.writable))
        .then(|| config::FIELDS.iter().position(|f| f.name == STARTUP))
        .flatten()
        .map(|id| id as u32)
    }
    /// The ZCL StartUpOnOff of a power_on_behavior value: previous is null.
    fn startup(value: i64) -> i64 {
        if value == STARTUP_PREVIOUS { 255 } else { value }
    }
    pub fn value(&self, value: &serde_json::Value) -> Option<i64> {
        let scaled = |factor: f64| {
            let n = value.as_f64()? * factor;
            (n.is_finite() && n >= -(1i64 << 62) as f64 && n < (1i64 << 62) as f64)
                .then(|| n.round() as i64)
        };
        match self.kind {
            Kind::SoilMoisture(a) => scaled(1.).filter(|n| a.contains(*n)),
            Kind::ModeSelect => {
                let field = self
                    .device
                    .fields()
                    .iter()
                    .find(|f| f.key == self.property)?;
                field
                    .switch
                    .as_ref()
                    .map(|s| s.as_slice())
                    .unwrap_or(&field.choices)
                    .iter()
                    .position(|s| Some(s.as_str()) == value.as_str())
                    .map(|i| i as i64)
            }
            Kind::Outlet | Kind::OnOffLight => match value.as_str()? {
                "ON" => Some(1),
                "OFF" => Some(0),
                _ => None,
            },
            Kind::Temperature => scaled(100.).filter(|n| (-27315..=32767).contains(n)),
            Kind::Occupancy(_) => value.as_bool().map(i64::from),
            Kind::Illuminance => {
                let lux = value.as_f64()?;
                if lux == 0. {
                    Some(0)
                } else if lux > 0. {
                    let n = (10000. * lux.log10() + 1.).round();
                    (1. ..=65534.).contains(&n).then_some(n as i64)
                } else {
                    None
                }
            }
            Kind::AcVoltage(a) => crate::tuya_sensors::voltage(value, a),
            Kind::AcActivePower(a) => scaled(1000.).filter(|n| a.contains(*n)),
            Kind::CumulativeImportedEnergy(a) => scaled(1_000_000.).filter(|n| a.contains(*n)),
            _ => None,
        }
    }
    pub fn observation(
        &self,
        values: &serde_json::Map<String, serde_json::Value>,
        at: Instant,
    ) -> Option<Observation> {
        let value = values.get(&self.property)?;
        Some(Observation {
            cluster: self.kind.cluster(),
            attr: match self.kind {
                Kind::ModeSelect => 3,
                Kind::AcVoltage(_) => 4,
                Kind::AcActivePower(_) => 8,
                Kind::CumulativeImportedEnergy(_) | Kind::SoilMoisture(_) => 1,
                _ => 0,
            },
            value: self.value(value),
            received: at,
        })
    }
    fn report(&self, r: &Report) -> Result<Option<Observation>> {
        if (r.ieee, r.endpoint, r.profile, r.destination, r.cluster)
            != (self.peer.0, self.peer.1, 0x104, 1, CLUSTER)
        {
            return Ok(None);
        }
        let frame = Frame::decode(&r.body)?;
        Ok(self.observation(&observed_values(self.device, frame)?, r.received))
    }
    pub async fn power(
        &self,
        radio: &mut Ezsp<'_>,
        directory: &mut Directory,
        op: PowerCommand,
        seq: &mut u8,
        until: Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
        mutation: &mut Mutation,
    ) -> Result<Vec<Observation>> {
        ensure!(
            matches!(self.kind, Kind::Outlet | Kind::OnOffLight),
            "not a Tuya On/Off function"
        );
        let member = crate::controls::resolve(radio, directory, self.peer.0, seq, until, other)
            .await?;
        let value = match op {
            PowerCommand::Off => 0,
            PowerCommand::On => 1,
            PowerCommand::Toggle => {
                // Tuya has no native Toggle here. Query all state before choosing
                // one absolute write; never toggle an imported or expired cache.
                let queried = Instant::now();
                self.query(radio, &member, seq, until).await?;
                let fresh = self
                    .wait(radio, directory, &member, queried, None, until, other)
                    .await?;
                1 - fresh
                    .value
                    .ok_or_else(|| anyhow::anyhow!("unknown toggle state"))?
            }
        };
        let mut requests = self.device.set(
            &self.property,
            &serde_json::json!(if value == 1 { "ON" } else { "OFF" }),
            0,
        )?;
        ensure!(requests.len() == 1, "outlet write must be one operation");
        let request = &mut requests[0];
        ensure!(
            Instant::now() < until && member.current(radio),
            "expired Tuya command"
        );
        let sent = Instant::now();
        mutation.admit()?;
        member
            .send(radio, self.peer.1, CLUSTER, &mut request.frame, seq)
            .await?;
        // A read-all also recovers a lost write report, without a duplicate mutation.
        self.query(radio, &member, seq, until).await?;
        Ok(vec![
            self.wait(radio, directory, &member, sent, Some(value), until, other)
                .await?,
        ])
    }
    async fn query(
        &self,
        radio: &mut Ezsp<'_>,
        member: &Member,
        seq: &mut u8,
        until: Instant,
    ) -> Result<()> {
        ensure!(
            Instant::now() < until && member.current(radio),
            "expired Tuya query"
        );
        let mut frame = ember_coordinator::services::datapoint_query(self.device, 0)
            .ok_or_else(|| anyhow::anyhow!("Tuya read-all not enabled for this profile"))?;
        member
            .send(radio, self.peer.1, CLUSTER, &mut frame, seq)
            .await?;
        Ok(())
    }
    async fn wait(
        &self,
        radio: &mut Ezsp<'_>,
        directory: &Directory,
        member: &Member,
        since: Instant,
        target: Option<i64>,
        until: Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
    ) -> Result<Observation> {
        loop {
            ensure!(Instant::now() < until, "Tuya report timed out");
            let Activity::Report(r) = device_reports::next_or(
                radio,
                directory,
                |_, _| true,
                tokio::time::sleep_until(until.into()),
            )
            .await?
            else {
                bail!("Tuya report timed out")
            };
            ensure!(
                member.current(radio),
                "device membership changed during Tuya command"
            );
            // Always deliver sibling DPs and unrelated devices, including on the
            // report that confirms this operation. Malformed frames confirm nothing.
            other(&r)?;
            if r.received >= since
                && let Ok(Some(value)) = self.report(&r)
                && value.value.is_some()
                && target.is_none_or(|t| value.value == Some(t))
            {
                return Ok(value);
            }
        }
    }
}
#[derive(Default)]
pub struct Routes(pub BTreeMap<u16, Vec<Projection>>);
impl Routes {
    pub fn insert(&mut self, id: u16, p: Projection) -> Result<()> {
        ensure!(
            !self
                .0
                .values()
                .flatten()
                .any(|old| old.peer == p.peer && old.property == p.property),
            "duplicate Tuya physical function"
        );
        let entries = self.0.entry(id).or_default();
        ensure!(
            entries.iter().all(|old| old.peer == p.peer
                && (old.kind.cluster() != p.kind.cluster()
                    || matches!(
                        (old.kind, p.kind),
                        (Kind::AcActivePower(_), Kind::AcVoltage(_))
                            | (Kind::AcVoltage(_), Kind::AcActivePower(_))
                    ))
                && component(&old.property) == component(&p.property)),
            "incompatible Tuya endpoint composition"
        );
        entries.push(p);
        Ok(())
    }
    pub fn configuration(&self, id: u16) -> Option<&Projection> {
        self.0
            .get(&id)?
            .iter()
            .find(|p| matches!(p.kind, Kind::DeviceConfiguration(_)))
    }
    pub fn cover(&self, id: u16) -> Option<&Projection> {
        self.0.get(&id)?.iter().find(|p| p.cover.is_some())
    }
    pub fn setting(&self, id: u16) -> Option<&Projection> {
        self.0
            .get(&id)?
            .iter()
            .find(|p| matches!(p.kind, Kind::ModeSelect | Kind::Occupancy(_)))
    }
    pub fn power(&self, id: u16) -> Option<&Projection> {
        self.0
            .get(&id)?
            .iter()
            .find(|p| matches!(p.kind, Kind::Outlet | Kind::OnOffLight))
    }
    pub fn endpoints(&self, ieee: u64) -> Vec<u16> {
        self.0
            .iter()
            .filter(|(_, ports)| ports.iter().any(|p| p.peer.0 == ieee))
            .map(|(&id, _)| id)
            .collect()
    }
    pub fn reset(&self, ieee: u64) {
        for p in self.0.values().flatten().filter(|p| p.peer.0 == ieee) {
            if let Some(cover) = &p.cover {
                *cover.borrow_mut() = Default::default();
            }
        }
    }
    /// A well-formed observation or response proves this physical peer is alive,
    /// without renewing any sibling value. Unsupported or malformed DP payloads
    /// cannot refresh reachability merely because their ZCL header decoded.
    pub fn activity(&self, report: &Report) -> Vec<u16> {
        if report.profile != 0x104 || report.destination != 1 {
            return vec![];
        }
        let Some(p) = self
            .0
            .values()
            .flatten()
            .find(|p| p.peer == (report.ieee, report.endpoint))
        else {
            return vec![];
        };
        let Ok(frame) = Frame::decode(&report.body) else {
            return vec![];
        };
        let valid = if report.cluster == CLUSTER && p.device.accepts(frame) {
            observed_values(p.device, frame).is_ok()
        } else {
            zigbee_zcl::foundation::Payload::decode(frame).is_ok()
        };
        if valid {
            self.endpoints(report.ieee)
        } else {
            vec![]
        }
    }
    /// Every standard/development view of a setting shares uncertainty after a
    /// possibly-applied write. A fresh contrary report remains authoritative.
    pub fn affected_setting(
        &self,
        endpoint: u16,
        operation: matter_frontend::Operation,
    ) -> Vec<matter_frontend::AttributePath> {
        use matter_frontend::{LightingCommand, Operation};
        let source = match operation {
            Operation::Power(_) => self.power(endpoint),
            Operation::Configure { .. } => self.configuration(endpoint),
            Operation::Lighting(LightingCommand::Startup(_)) => self.power(endpoint),
            _ => self.setting(endpoint),
        };
        let Some(source) = source else {
            return vec![];
        };
        let name = match operation {
            Operation::Power(_) => source.property.as_str(),
            Operation::Lighting(_) => STARTUP,
            Operation::SelectMode(_) if source.kind == Kind::ModeSelect => source.property.as_str(),
            Operation::Sensitivity(_) => "radar_sensitivity",
            Operation::HoldTime(_) => "fading_time",
            Operation::Configure { field, .. } => match config::field(field) {
                Some(f) if !f.action => f.name,
                _ => return vec![],
            },
            _ => return vec![],
        };
        let mut paths = Vec::new();
        for (&id, ports) in &self.0 {
            for p in ports.iter().filter(|p| p.peer == source.peer) {
                match p.kind {
                    Kind::Outlet | Kind::OnOffLight if p.property == name => paths.push((id, 6, 0)),
                    Kind::Outlet | Kind::OnOffLight
                        if name == STARTUP && p.startup_field().is_some() =>
                    {
                        paths.push((id, 6, 0x4003))
                    }
                    Kind::ModeSelect if p.property == name => paths.push((id, 0x50, 3)),
                    Kind::DeviceConfiguration(mask) => {
                        if let Some((index, _)) = config::FIELDS
                            .iter()
                            .enumerate()
                            .find(|(i, f)| f.name == name && config::enabled(mask, *i as u32))
                        {
                            paths.push((id, config::CLUSTER_ID, index as u32));
                        }
                    }
                    Kind::Occupancy(_) if p.radar.is_some() => match name {
                        "radar_sensitivity" => paths.push((id, 0x80, 0)),
                        "fading_time" if p.radar.is_some_and(|r| r.hold_time.is_some()) => {
                            paths.push((id, 0x406, 3))
                        }
                        _ => (),
                    },
                    _ => (),
                }
            }
        }
        paths
    }
    pub fn interested(&self, ep: u8, cl: u16) -> bool {
        cl == CLUSTER && self.0.values().flatten().any(|p| p.peer.1 == ep)
    }
    /// What a cover sent that says nothing of its position, for the log: a
    /// motor reports its arrival once, so when that is lost, whatever did
    /// come from it is the only trace of why. `None` for any other device.
    pub fn unused_cover(&self, r: &Report) -> Option<(u16, String)> {
        let (&id, p) = self.0.iter().find_map(|(id, ports)| {
            ports
                .iter()
                .find(|p| p.cover.is_some() && p.peer.0 == r.ieee)
                .map(|p| (id, p))
        })?;
        let why = if r.cluster != CLUSTER {
            "not a datapoint message".to_owned()
        } else if r.endpoint != p.peer.1 || r.profile != 0x104 || r.destination != 1 {
            "not addressed as this motor's reports are".to_owned()
        } else {
            match Frame::decode(&r.body) {
                Err(e) => format!("malformed: {e}"),
                Ok(frame) if !p.device.accepts(frame) => "not a datapoint report".to_owned(),
                Ok(frame) => match crate::tuya_cover::arrived(frame) {
                    Err(e) => format!("rejected: {e:#}"),
                    Ok(None) => "no position in it".to_owned(),
                    Ok(Some(open)) => {
                        format!("{open}% open, but older than what is already known")
                    }
                },
            }
        };
        let body: String = r.body.iter().take(64).map(|b| format!("{b:02x}")).collect();
        let cut = if r.body.len() > 64 { "..." } else { "" };
        Some((
            id,
            format!(
                "{why} (profile {:#06x}, cluster {:#06x}, endpoint {} to {}): {body}{cut}",
                r.profile, r.cluster, r.endpoint, r.destination
            ),
        ))
    }
    pub fn observe(&self, r: &Report) -> Vec<(u16, Observation)> {
        if r.cluster != CLUSTER || r.profile != 0x104 || r.destination != 1 {
            return vec![];
        }
        let Ok(frame) = Frame::decode(&r.body) else {
            return vec![];
        };
        let mut decoded = BTreeMap::new();
        let mut result = vec![];
        for (&id, ports) in &self.0 {
            for p in ports.iter().filter(|p| p.peer == (r.ieee, r.endpoint)) {
                let values = decoded
                    .entry(p.peer)
                    .or_insert_with(|| observed_values(p.device, frame).ok());
                if let Some(values) = values {
                    if let Some(cover) = &p.cover {
                        if let Ok(obs) = cover.borrow_mut().observe(p.device, frame, r.received) {
                            result.extend(obs.into_iter().map(|o| (id, o)));
                        }
                        continue;
                    }
                    result.extend(
                        crate::tuya_sensors::battery_observations(
                            p.device,
                            &p.property,
                            values,
                            r.received,
                        )
                        .into_iter()
                        .map(|o| (id, o)),
                    );
                    if let Some(radar) = p.radar {
                        result.extend(
                            crate::tuya_radar::observations(values, r.received, radar)
                                .into_iter()
                                .map(|o| (id, o)),
                        );
                    }
                    if let Kind::DeviceConfiguration(mask) = p.kind {
                        for (attr, field) in config::FIELDS.iter().enumerate() {
                            if config::enabled(mask, attr as u32)
                                && !field.action
                                && let Some(value) = values.get(field.name)
                            {
                                result.push((
                                    id,
                                    Observation {
                                        cluster: config::CLUSTER_ID,
                                        attr: attr as u32,
                                        value: configuration_value(p.device, attr as u32, value),
                                        received: r.received,
                                    },
                                ));
                            }
                        }
                    } else {
                        result.extend(p.observation(values, r.received).map(|o| (id, o)));
                        if let Some(field) = p.startup_field()
                            && let Some(value) = values.get(STARTUP)
                        {
                            result.push((
                                id,
                                Observation {
                                    cluster: 6,
                                    attr: 0x4003,
                                    value: configuration_value(p.device, field, value)
                                        .map(Projection::startup),
                                    received: r.received,
                                },
                            ));
                        }
                    }
                }
            }
        }
        result
    }
}

/// Every reviewed field receives a disposition. No DP wire catalogue is copied.
pub fn coverage(device: Device) -> Vec<serde_json::Value> {
    use serde_json::json;
    let mask = configuration_mask(device);
    let mut properties: Vec<(String, bool)> = device
        .fields()
        .iter()
        .map(|f| (f.key.clone(), f.writable))
        .collect();
    if device.family() == Family::Cover {
        properties = config::FIELDS
            .iter()
            .enumerate()
            .filter(|(id, _)| config::enabled(mask, *id as u32))
            .map(|(_, f)| (f.name.into(), f.writable))
            .collect();
    }
    let mut seen = std::collections::BTreeSet::new();
    properties.into_iter().filter(|(key,_)|seen.insert(key.clone())).map(|(key,writable)| {
        let standard = match (device.family(),key.as_str()) {
            (Family::Soil, "temperature") => Some("Temperature Measurement"),
            (Family::Soil, "soil_moisture") => Some("Soil Measurement"),
            (Family::Soil, "battery" | "battery_state") => Some("Power Source: percentage and advisory charge level"),
            (Family::Soil, "temperature_unit") | (Family::MeteredSwitch | Family::DoubleSocket, "power_on_behavior")
                | (Family::DoubleSocket, "child_lock") => Some("Mode Select"),
            (Family::MeteredSwitch | Family::DoubleSocket, "backlight_mode") => Some("Mode Select: indicator off/on"),
            (Family::Radar, "presence" | "fading_time") => Some("Occupancy Sensing; whole-second HoldTime requires an evidenced default"),
            (Family::Radar, "radar_sensitivity") => Some("Boolean State Configuration"),
            (Family::Radar, "illuminance") => Some("Illuminance Measurement"),
            (Family::MeteredSwitch, "state") | (Family::DoubleSocket, "state_left" | "state_right") => Some("On/Off outlet"),
            (Family::MeteredSwitch | Family::DoubleSocket, "power" | "voltage") => Some("Electrical Power Measurement; calibrated instrument range required"),
            (Family::DoubleSocket, "energy") => Some("Electrical Energy Measurement"),
            (Family::Cover, "position" | "state" | "reverse_direction") => Some("Window Covering; arrival and configuration-readback limitations apply"),
            _ => None,
        };
        let extension = config::FIELDS.iter().enumerate().any(|(id,f)|config::enabled(mask,id as u32) && f.name==key);
        json!({"property":key,"writable":writable,
            "status":if standard.is_some(){"standard_projection"}else if extension{"development_api_only"}else{"unmapped"},
            "projection":standard,
            "development_api":extension,
            "qualification":"See TUYA-DATAPOINTS.md: implementation, native protocol tests and consumer interoperability are separate"})
    }).collect()
}

// The legacy shared decoder retains upstream's low-byte position mask. A corrupt
// value such as 256 must not become a believable zero-percent position here.
fn observed_values(
    device: Device,
    frame: Frame<'_>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let arrival = if device.family() == Family::Cover && device.accepts(frame) {
        crate::tuya_cover::arrived(frame)?
    } else {
        None
    };
    let mut values = device.observe(frame)?;
    if device.family() == Family::Cover {
        values.remove("position");
        values.remove("state");
        if let Some(position) = arrival {
            values.insert("position".into(), serde_json::json!(position));
        }
    }
    Ok(values)
}
/// Capability bits describe semantic fields, never physical DP numbers.
fn configuration_mask(device: Device) -> u32 {
    config::FIELDS
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            if device.family() == Family::Cover {
                matches!(
                    f.name,
                    "position" | "motor_speed" | "state" | "reverse_direction"
                )
            } else {
                device.fields().iter().any(|df| df.key == f.name) && !f.action
            }
        })
        .fold(0, |mask, (id, _)| mask | (1 << id))
}
fn configuration_value(device: Device, id: u32, value: &serde_json::Value) -> Option<i64> {
    let field = config::field(id)?;
    if let Some(df) = device.fields().iter().find(|f| f.key == field.name) {
        if !df.choices.is_empty() {
            return df
                .choices
                .iter()
                .position(|s| Some(s.as_str()) == value.as_str())
                .map(|i| i as i64);
        }
        if let Some(labels) = &df.switch {
            return labels
                .iter()
                .position(|s| Some(s.as_str()) == value.as_str())
                .map(|i| i as i64);
        }
        let n = value.as_f64()?;
        if n < df.min && !matches!(field.name, "current" | "voltage")
            || df.max.is_some_and(|m| n > m)
        {
            return None;
        }
    }
    let n = value.as_f64()? * field.scale as f64;
    (n.is_finite() && n.abs() < (1i64 << 53) as f64 && (n - n.round()).abs() < 1e-5)
        .then(|| n.round() as i64)
}
/// The power_on_behavior value of a Matter StartUpOnOff.
fn startup_request(value: Option<u8>) -> Result<i64> {
    match value {
        None => Ok(STARTUP_PREVIOUS),
        Some(value @ (0 | 1)) => Ok(value.into()),
        Some(_) => bail!("the outlet cannot toggle at power-on"),
    }
}
fn configuration_request(
    device: Device,
    id: u32,
    value: i64,
    seq: u8,
) -> Result<Vec<zigbee_devices::lighting::Request>> {
    let f = config::field(id).ok_or_else(|| anyhow::anyhow!("unknown configuration field"))?;
    ensure!(
        config::enabled(configuration_mask(device), id) && f.writable,
        "unsupported or read-only configuration"
    );
    let (key, v) = if device.family() == Family::Cover {
        match f.name {
            "state" => (
                "state",
                serde_json::json!(
                    ["CLOSE", "OPEN", "STOP"]
                        .get(usize::try_from(value)?)
                        .ok_or_else(|| anyhow::anyhow!("invalid cover action"))?
                ),
            ),
            "reverse_direction" => {
                ensure!((0..=1).contains(&value), "invalid direction");
                ("options", serde_json::json!({"reverse_direction":value==1}))
            }
            "motor_speed" => ("options", serde_json::json!({"motor_speed":value})),
            "position" => ("position", serde_json::json!(value)),
            _ => bail!("unsupported cover setting"),
        }
    } else {
        let df = device
            .fields()
            .iter()
            .find(|df| df.key == f.name)
            .ok_or_else(|| anyhow::anyhow!("unreviewed configuration field"))?;
        let labels = df
            .switch
            .as_ref()
            .map(|s| s.as_slice())
            .unwrap_or(&df.choices);
        let v = if !labels.is_empty() {
            serde_json::json!(
                labels
                    .get(usize::try_from(value)?)
                    .ok_or_else(|| anyhow::anyhow!("invalid configuration choice"))?
            )
        } else {
            serde_json::json!(value as f64 / f.scale as f64)
        };
        (f.name, v)
    };
    device.set(key, &v, seq)
}
impl Projection {
    /// Write Matter StartUpOnOff. The device has no Toggle to apply, so that
    /// value is refused and StartUpOnOff stays what the device holds.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_startup(
        &self,
        radio: &mut Ezsp<'_>,
        directory: &mut Directory,
        value: Option<u8>,
        seq: &mut u8,
        until: Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
        mutation: &mut Mutation,
    ) -> Result<Vec<Observation>> {
        let field = self
            .startup_field()
            .ok_or_else(|| anyhow::anyhow!("the outlet has no power-on setting"))?;
        let value = startup_request(value)?;
        self.configure(radio, directory, field, value, seq, until, other, mutation)
            .await
    }
    pub async fn configure(
        &self,
        radio: &mut Ezsp<'_>,
        directory: &mut Directory,
        id: u32,
        value: i64,
        seq: &mut u8,
        until: Instant,
        other: &mut impl FnMut(&Report) -> Result<()>,
        mutation: &mut Mutation,
    ) -> Result<Vec<Observation>> {
        ensure!(
            matches!(self.kind, Kind::DeviceConfiguration(_))
                || (self.kind == Kind::ModeSelect
                    && config::field(id).is_some_and(|f| f.name == self.property))
                || self.startup_field() == Some(id)
                || (matches!(self.kind, Kind::Occupancy(Technology::Radar)) && matches!(id, 4 | 7)),
            "setting is not bound to this endpoint"
        );
        // Validate before resolving or sending anything. The shared profile owns encoding and bounds.
        if let Some(radar) = self.radar {
            ensure!(
                id == 4
                    || (id == 7
                        && radar.hold_time.is_some()
                        && value % 1000 == 0
                        && (1000..=1_500_000).contains(&value)),
                "radar setting unavailable"
            );
        }
        let mut requests = configuration_request(self.device, id, value, *seq)?;
        ensure!(requests.len() == 1, "configuration must be one operation");
        let field = config::field(id).unwrap();
        let member = crate::controls::resolve(radio, directory, self.peer.0, seq, until, other)
            .await?;
        let frame = &mut requests[0].frame;
        if field.action {
            // Request explicit ZCL command acceptance, not a fictitious motion report.
            frame[0] &= !0x10;
            crate::controls::command_ack(
                radio, directory, &member, self.peer, CLUSTER, frame, seq, until, other, mutation,
            )
            .await?;
            return Ok(vec![]);
        }
        ensure!(
            Instant::now() < until && member.current(radio),
            "expired configuration command"
        );
        let sent = Instant::now();
        mutation.admit()?;
        member.send(radio, self.peer.1, CLUSTER, frame, seq).await?;
        // No retries, optimistic cache, or query to a sleepy device. A new report must confirm the value.
        loop {
            ensure!(Instant::now() < until, "configuration report timed out");
            let Activity::Report(r) = device_reports::next_or(
                radio,
                directory,
                |_, _| true,
                tokio::time::sleep_until(until.into()),
            )
            .await?
            else {
                bail!("configuration report timed out")
            };
            ensure!(
                member.current(radio),
                "membership changed during configuration"
            );
            other(&r)?;
            if r.received < sent
                || (r.ieee, r.endpoint, r.profile, r.destination, r.cluster)
                    != (self.peer.0, self.peer.1, 0x104, 1, CLUSTER)
            {
                continue;
            }
            let Ok(frame) = Frame::decode(&r.body) else {
                continue;
            };
            let Ok(values) = observed_values(self.device, frame) else {
                continue;
            };
            if values
                .get(field.name)
                .and_then(|v| configuration_value(self.device, id, v))
                == Some(value)
            {
                if self.startup_field().is_some() {
                    return Ok(vec![Observation::known(
                        6,
                        0x4003,
                        Self::startup(value),
                        r.received,
                    )]);
                }
                return Ok(vec![Observation::known(
                    if self.kind == Kind::ModeSelect {
                        0x50
                    } else if self.radar.is_some() {
                        if id == 4 { 0x80 } else { 0x406 }
                    } else {
                        config::CLUSTER_ID
                    },
                    if self.kind == Kind::ModeSelect {
                        3
                    } else if self.radar.is_some() {
                        if id == 4 { 0 } else { 3 }
                    } else {
                        id
                    },
                    if self.radar.is_some() && id == 7 {
                        value / 1000
                    } else {
                        value
                    },
                    r.received,
                )]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn p(maker: &str, key: &str, kind: Kind) -> Projection {
        Projection::new(
            (1, 1),
            &Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[0, CLUSTER],
                clients: &[],
            },
            maker,
            "TS0601",
            &Binding {
                property: key.into(),
                radar_hold_time_default: None,
            },
            kind,
        )
        .unwrap()
    }
    #[test]
    fn peer_activity_spans_functions_and_uncertainty_spans_setting_views() {
        let mut routes = Routes::default();
        routes
            .insert(10, p("_TZE284_lq0ffndf", "state_left", Kind::Outlet))
            .unwrap();
        routes
            .insert(11, p("_TZE284_lq0ffndf", "child_lock", Kind::ModeSelect))
            .unwrap();
        routes
            .insert(
                12,
                p(
                    "_TZE284_lq0ffndf",
                    "configuration",
                    Kind::DeviceConfiguration(24064),
                ),
            )
            .unwrap();
        let mut report = Report {
            received: Instant::now(),
            ieee: 1,
            endpoint: 1,
            profile: 0x104,
            destination: 1,
            cluster: CLUSTER,
            body: vec![0x19, 1, 2, 0, 1, 1, 1, 0, 1, 0],
        };
        assert_eq!(routes.activity(&report), vec![10, 11, 12]);
        report.body.pop();
        assert!(routes.activity(&report).is_empty());
        let expected = vec![(11, 0x50, 3), (12, config::CLUSTER_ID, 14)];
        assert_eq!(
            routes.affected_setting(11, matter_frontend::Operation::SelectMode(1)),
            expected
        );
        assert_eq!(
            routes.affected_setting(
                12,
                matter_frontend::Operation::Configure {
                    field: 14,
                    value: 1
                }
            ),
            expected
        );
    }
    /// power_on_behavior is StartUpOnOff of every socket of the device, as well
    /// as a Mode Select or configuration field where one is bound.
    #[test]
    fn the_power_on_setting_is_the_startup_on_off_of_each_socket() {
        use matter_frontend::{LightingCommand, Operation};
        let maker = "_TZE284_lq0ffndf";
        let mut routes = Routes::default();
        for (ep, property, kind) in [
            (10, "state_left", Kind::Outlet),
            (11, "state_right", Kind::Outlet),
            (12, STARTUP, Kind::ModeSelect),
        ] {
            routes.insert(ep, p(maker, property, kind)).unwrap();
        }
        let report = |choice: u8| Report {
            received: Instant::now(),
            ieee: 1,
            endpoint: 1,
            profile: 0x104,
            destination: 1,
            cluster: CLUSTER,
            body: vec![0x19, 1, 2, 0, 1, 14, 4, 0, 1, choice],
        };
        // Matter and ZCL: 0 off, 1 on, null (255) previous.
        for (choice, startup) in [(0, 0), (1, 1), (2, 255)] {
            let seen: Vec<_> = routes
                .observe(&report(choice))
                .into_iter()
                .map(|(ep, o)| ((ep, o.cluster, o.attr), o.value))
                .collect();
            assert_eq!(
                seen,
                [
                    ((10, 6, 0x4003), Some(startup)),
                    ((11, 6, 0x4003), Some(startup)),
                    ((12, 0x50, 3), Some(i64::from(choice))),
                ]
            );
        }
        // A switch report says nothing about the setting.
        let mut switched = report(0);
        switched.body = vec![0x19, 1, 2, 0, 1, 1, 1, 0, 1, 1];
        assert_eq!(routes.observe(&switched).len(), 1);

        assert_eq!(startup_request(None).unwrap(), STARTUP_PREVIOUS);
        assert_eq!(startup_request(Some(0)).unwrap(), 0);
        assert_eq!(startup_request(Some(1)).unwrap(), 1);
        assert!(startup_request(Some(2)).is_err(), "the device cannot toggle");
        let device = routes.power(10).unwrap().device;
        let field = routes.power(10).unwrap().startup_field().unwrap();
        for value in 0..=STARTUP_PREVIOUS {
            assert!(configuration_request(device, field, value, 1).is_ok());
        }

        // An uncertain write leaves every view of it unknown.
        let views = vec![(10, 6, 0x4003), (11, 6, 0x4003), (12, 0x50, 3)];
        for (ep, operation) in [
            (11, Operation::Lighting(LightingCommand::Startup(Some(0)))),
            (12, Operation::SelectMode(0)),
        ] {
            assert_eq!(routes.affected_setting(ep, operation), views);
        }
    }

    #[test]
    fn indicator_uncertainty_spans_standard_and_configuration_views_only() {
        let maker = "_TZE284_lq0ffndf";
        let mut routes = Routes::default();
        routes
            .insert(10, p(maker, "state_left", Kind::Outlet))
            .unwrap();
        routes
            .insert(11, p(maker, "backlight_mode", Kind::ModeSelect))
            .unwrap();
        let device = p(maker, "backlight_mode", Kind::ModeSelect).device;
        routes
            .insert(
                12,
                p(
                    maker,
                    "configuration",
                    Kind::DeviceConfiguration(configuration_mask(device)),
                ),
            )
            .unwrap();
        let mut other = p(maker, "backlight_mode", Kind::ModeSelect);
        other.peer.0 = 2;
        routes.insert(13, other).unwrap();
        let expected = vec![(11, 0x50, 3), (12, config::CLUSTER_ID, 10)];
        assert_eq!(
            routes.affected_setting(11, matter_frontend::Operation::SelectMode(1)),
            expected
        );
        assert_eq!(
            routes.affected_setting(
                12,
                matter_frontend::Operation::Configure {
                    field: 10,
                    value: 1
                }
            ),
            expected
        );
        assert_eq!(
            routes.affected_setting(10, matter_frontend::Operation::Power(PowerCommand::On)),
            vec![(10, 6, 0)]
        );
    }
    #[test]
    fn indicator_is_a_reviewed_setting_and_rejects_a_false_luminaire_contract() {
        for maker in ["_TZE284_lq0ffndf", "_TZE200_gbagoilo"] {
            let ep = Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[CLUSTER],
                clients: &[],
            };
            // Only the reviewed family-specific DP profile determines support.
            let device = Device::resolve(maker, "TS0601", &ep).unwrap().unwrap();
            assert!(matches!(
                device.family(),
                Family::MeteredSwitch | Family::DoubleSocket
            ));
            let binding = Binding {
                property: "backlight_mode".into(),
                radar_hold_time_default: None,
            };
            assert!(
                Projection::new((1, 1), &ep, maker, "TS0601", &binding, Kind::OnOffLight).is_err()
            );
            let projection =
                Projection::new((1, 1), &ep, maker, "TS0601", &binding, Kind::ModeSelect).unwrap();
            let definition = projection.mode_definition().unwrap();
            assert_eq!(definition.description, "Indicator light");
            assert_eq!(definition.labels, ["OFF", "ON"]);
            assert_eq!(projection.value(&json!("OFF")), Some(0));
            assert_eq!(projection.value(&json!("ON")), Some(1));
            assert_eq!(projection.value(&json!("status")), None);
        }
    }

    #[test]
    fn projections_preserve_units_and_reject_misleading_aliases() {
        let soil = p(
            "_TZE284_oitavov2",
            "soil_moisture",
            Kind::SoilMoisture(matter_frontend::Accuracy {
                minimum: 0,
                maximum: 100,
                fixed_max: 5,
            }),
        );
        assert_eq!(soil.value(&json!(45)), Some(45));
        assert_eq!(soil.value(&json!(101)), None);
        assert_eq!(
            p("_TZE284_oitavov2", "temperature", Kind::Temperature).value(&json!(-6)),
            Some(-600)
        );
        let light = p("_TZE204_qasjif9e", "illuminance", Kind::Illuminance);
        assert_eq!(light.value(&json!(0)), Some(0));
        assert_eq!(light.value(&json!(100)), Some(20001));
        assert_eq!(light.value(&json!(-1)), None);
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, CLUSTER],
            clients: &[],
        };
        for (maker, key, kind) in [
            ("unlisted", "state", Kind::Outlet),
            ("_TZE284_oitavov2", "soil_moisture", Kind::Humidity),
            (
                "_TZE204_qasjif9e",
                "presence",
                Kind::Occupancy(Technology::Pir),
            ),
            ("_TZE284_lq0ffndf", "child_lock", Kind::Outlet),
        ] {
            assert!(
                Projection::new(
                    (1, 1),
                    &ep,
                    maker,
                    "TS0601",
                    &Binding {
                        property: key.into(),
                        radar_hold_time_default: None
                    },
                    kind
                )
                .is_err()
            );
        }
    }
    #[test]
    fn malformed_batch_is_atomic_and_sibling_channels_are_independent() {
        let mut routes = Routes::default();
        routes
            .insert(10, p("_TZE284_lq0ffndf", "state_left", Kind::Outlet))
            .unwrap();
        routes
            .insert(11, p("_TZE284_lq0ffndf", "state_right", Kind::Outlet))
            .unwrap();
        let mut report = Report {
            received: Instant::now(),
            ieee: 1,
            endpoint: 1,
            destination: 1,
            profile: 0x104,
            cluster: CLUSTER,
            body: vec![0x19, 1, 2, 0, 1, 1, 1, 0, 1, 0, 2, 1, 0, 1, 1],
        };
        let values = routes.observe(&report);
        assert_eq!(
            values
                .iter()
                .map(|(ep, o)| (*ep, o.value))
                .collect::<Vec<_>>(),
            vec![(10, Some(0)), (11, Some(1))]
        );
        report.body.pop();
        assert!(routes.observe(&report).is_empty());
        report.body.push(1);
        report.ieee = 2;
        assert!(routes.observe(&report).is_empty());
        assert!(
            routes
                .insert(12, p("_TZE284_lq0ffndf", "state_left", Kind::Outlet))
                .is_err()
        );
    }

    #[test]
    fn reviewed_fields_distinguish_standard_projections_from_development_only_controls() {
        for (maker, count) in [
            ("_TZE284_oitavov2", 5),
            ("_TZE204_qasjif9e", 8),
            ("_TZE200_gbagoilo", 7),
            ("_TZE284_xnwxmj8z", 7),
            ("_TZE284_lq0ffndf", 9),
            ("_TZE200_rddyvrci", 4),
            ("_TZE200_cowvfni3", 4),
        ] {
            let ep = Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[CLUSTER],
                clients: &[],
            };
            let device = Device::resolve(maker, "TS0601", &ep).unwrap().unwrap();
            let fields = coverage(device);
            assert_eq!(fields.len(), count, "{maker}");
            assert!(
                fields.iter().all(|f| matches!(
                    f["status"].as_str(),
                    Some("standard_projection" | "development_api_only")
                )),
                "{maker}: {fields:?}"
            );
            let mask = configuration_mask(device);
            let projection = Projection::new(
                (1, 1),
                &ep,
                maker,
                "TS0601",
                &Binding {
                    property: "configuration".into(),
                    radar_hold_time_default: None,
                },
                Kind::DeviceConfiguration(mask),
            )
            .unwrap();
            assert!(configuration_request(projection.device, 31, 0, 1).is_err());
            for (id, field) in config::FIELDS.iter().enumerate() {
                if !field.writable || !config::enabled(mask, id as u32) {
                    assert!(configuration_request(device, id as u32, 0, 1).is_err());
                }
            }
            assert!(
                Projection::new(
                    (1, 1),
                    &ep,
                    maker,
                    "TS0601",
                    &Binding {
                        property: "configuration".into(),
                        radar_hold_time_default: None
                    },
                    Kind::DeviceConfiguration(mask ^ (1 << 30))
                )
                .is_err()
            );
        }
    }
    #[test]
    fn legacy_cover_rejects_truncated_position_aliases_without_discarding_the_model() {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[CLUSTER],
            clients: &[],
        };
        let device = Device::resolve("_TZE200_rddyvrci", "TS0601", &ep)
            .unwrap()
            .unwrap();
        for raw in [256u32, 512, 0xffff_ffff] {
            let mut bytes = vec![0x19, 1, 2, 0, 1, 2, 2, 0, 4];
            bytes.extend(raw.to_be_bytes());
            assert!(observed_values(device, Frame::decode(&bytes).unwrap()).is_err());
        }
        let wrong_kind = [0x19, 1, 2, 0, 1, 3, 4, 0, 1, 100];
        assert!(observed_values(device, Frame::decode(&wrong_kind).unwrap()).is_err());
        let normal = [0x19, 1, 2, 0, 1, 3, 2, 0, 4, 0, 0, 0, 100];
        assert_eq!(
            observed_values(device, Frame::decode(&normal).unwrap()).unwrap()["position"],
            100
        );
        for (id, value) in [(15, -1), (15, 101), (16, 256), (17, 3), (18, 2)] {
            assert!(configuration_request(device, id, value, 1).is_err());
        }
    }
}
