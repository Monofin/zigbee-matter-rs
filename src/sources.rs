//! Persistent manifest IDs bind each function to one physical Zigbee endpoint.
use anyhow::{Result, ensure};
use ember_coordinator::buttons::Button;
use matter_frontend::Kind;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    #[serde(default)]
    pub motion_hold_seconds: Option<u16>,
    #[serde(default)]
    pub tuya: Option<crate::tuya::Binding>,
    #[serde(default)]
    pub battery: Option<crate::battery::Installation>,
    pub ieee: String,
    pub endpoint: u8,
    pub matter_endpoint: u16,
    pub kind: Kind,
    #[serde(default)]
    pub phase: crate::meter::Phase,
    #[serde(default)]
    pub interview: Option<String>,
    #[serde(default)]
    pub identify: Option<matter_frontend::Presentation>,
    /// The physical key of a reviewed multi-key remote, such as "on" or "left".
    #[serde(default)]
    pub button: Option<String>,
    /// Kept so existing configurations still load. The bridge now always owns
    /// the Matter Lighting services (timers, global scene, power-on settings,
    /// Identify effects) a light's or outlet's interview did not establish,
    /// because Matter requires them on both.
    #[serde(default)]
    pub emulate_lighting: bool,
}
pub struct Routes {
    pub motion: crate::motion::Motion,
    pub tuya: crate::tuya::Routes,
    pub lighting: BTreeMap<u16, (u64, u8)>,
    /// Lighting parts the bridge owns. An endpoint here but not in `lighting`
    /// is an outlet without On/Off, so it has no Lighting attributes to read.
    pub emulated: BTreeMap<u16, crate::emulation::Parts>,
    /// Endpoints whose Identify TriggerEffect the bridge plays as timed Identify.
    pub emulated_effects: BTreeSet<u16>,
    pub thermostats: BTreeMap<u16, ((u64, u8), matter_frontend::ThermostatCapabilities)>,
    pub fans: BTreeMap<u16, ((u64, u8), matter_frontend::FanSequence)>,
    /// Thermostats' display settings, and whether ScheduleProgrammingVisibility is there.
    pub thermostat_ui: BTreeMap<u16, ((u64, u8), bool)>,
    /// Measurements an Analog Input gives, by Matter endpoint.
    inputs: BTreeMap<u16, Kind>,
    /// Settable multistate servers, as Mode Select.
    pub multistate: BTreeMap<u16, ((u64, u8), crate::multistate::Multistate)>,
    /// Door locks.
    pub door_locks: BTreeMap<u16, ((u64, u8), matter_frontend::DoorLock)>,
    /// Barriers.
    pub barriers: BTreeMap<u16, (u64, u8)>,
    /// Outlets that are a settable Binary Output or Value, and its cluster.
    pub binary_outputs: BTreeMap<u16, ((u64, u8), u16)>,
    /// Pumps' Pump Configuration and Control.
    pub pumps: BTreeMap<u16, ((u64, u8), matter_frontend::Pump)>,
    pub meters: BTreeMap<(u16, u32, u32), crate::meter::Probe>,
    pub features: matter_frontend::EndpointFeatures,
    pub identify_peers: BTreeMap<u16, (u64, u8)>,
    pub covers: BTreeMap<u16, crate::covers::CoverPeer>,
    pub level_quirks: BTreeMap<u16, zigbee_devices::lighting::LightingQuirk>,
    pub power: BTreeMap<u16, (u64, u8)>,
    buttons: BTreeMap<(u64, u8), Vec<(u16, Button)>>,
    pub kinds: BTreeMap<u16, Kind>,
    routes: BTreeMap<(u64, u8, u16), u16>,
    /// The Matter endpoints that carry the battery of each Power
    /// Configuration server.
    batteries: BTreeMap<(u64, u8), Vec<u16>>,
    wanted: BTreeSet<(u8, u16)>,
    profiles: BTreeMap<(u64, u8), u16>,
    /// Devices whose settings `--config` reads and sets.
    pub parameters: std::rc::Rc<crate::parameters::Peers>,
}
impl Routes {
    pub fn new(sources: &[Source], dir: &std::path::Path) -> Result<Self> {
        let mut motion = crate::motion::Motion::default();
        let mut tuya = crate::tuya::Routes::default();
        let mut lighting = BTreeMap::new();
        let mut emulated = BTreeMap::new();
        let mut emulated_effects = BTreeSet::new();
        let mut thermostats = BTreeMap::new();
        let mut fans = BTreeMap::new();
        let mut thermostat_ui = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        let mut multistate = BTreeMap::new();
        let mut door_locks = BTreeMap::new();
        let mut pumps = BTreeMap::new();
        let mut barriers = BTreeMap::new();
        let mut binary_outputs = BTreeMap::new();
        let mut features = matter_frontend::EndpointFeatures::default();
        let mut measurement_peers = BTreeMap::new();
        let mut electrical_peers = BTreeMap::new();
        let mut electrical_ids = BTreeMap::new();
        let mut air_peers = BTreeMap::new();
        let mut air_ids = BTreeMap::new();
        let mut identify_peers = BTreeMap::new();
        let mut covers = BTreeMap::new();
        let mut level_quirks = BTreeMap::new();
        let mut meters = BTreeMap::new();
        let mut parameters = crate::parameters::Peers::default();
        let mut power = BTreeMap::new();
        let mut buttons = BTreeMap::new();
        let mut kinds = BTreeMap::new();
        let mut routes = BTreeMap::new();
        let mut batteries = BTreeMap::<(u64, u8), Vec<u16>>::new();
        let seen = crate::battery::load_seen(dir)?;
        let mut wanted = BTreeSet::new();
        let mut profiles = BTreeMap::new();
        for s in sources {
            let ieee = u64::from_str_radix(&s.ieee, 16)?;
            ensure!(
                ieee != 0
                    && ieee != u64::MAX
                    && (1..=240).contains(&s.endpoint)
                    && (2..=0xfffe).contains(&s.matter_endpoint),
                "invalid source or endpoint"
            );
            features
                .serials
                .entry(s.matter_endpoint)
                .or_insert_with(|| format!("{ieee:016x}-{:02x}", s.endpoint));
            ensure!(
                !matches!(
                    s.kind,
                    Kind::SoilMoisture(_) | Kind::DeviceConfiguration(_) | Kind::AcVoltage(_)
                ) || s.tuya.is_some(),
                "function requires reviewed Tuya evidence"
            );
            ensure!(
                s.phase == crate::meter::Phase::A || s.kind.meter().is_some() && s.tuya.is_none(),
                "phase selection requires a standard meter"
            );
            ensure!(
                s.button.is_none() || s.kind == Kind::Button,
                "\"button\" selects a key of a button source"
            );
            let mut motion_cluster = None;
            let mut lux_cluster = None;
            let mut input_cluster = None;
            let mut button_cluster = None;
            let mut binary_cluster = None;
            let mut profile = 0x0104;
            let cluster = if s.tuya.is_some()
                || s.battery.is_some()
                || s.identify.is_some()
                || matches!(
                    s.kind,
                    Kind::HeatThermostat(_)
                        | Kind::Thermostat(_)
                        | Kind::Fan(_)
                        | Kind::AcActivePower(_)
                        | Kind::ElectricalMeasurement(_)
                        | Kind::CumulativeImportedEnergy(_)
                        | Kind::CumulativeExportedEnergy(_)
                        | Kind::Air(_)
                        | Kind::Button
                        | Kind::PositionAwareCover(_)
                        | Kind::ColorTemperatureLight(_)
                        | Kind::ExtendedColorLight(_)
                        | Kind::DimmableOutlet
                        | Kind::DimmableLight
                        | Kind::OnOffLight
                        | Kind::Outlet
                        | Kind::WaterValve
                        | Kind::Contact
                        | Kind::WaterLeak
                        | Kind::SmokeAlarm
                        | Kind::CoAlarm
                        | Kind::Occupancy(_)
                        | Kind::ModeSelect
                        | Kind::DoorLock
                        | Kind::Pump
                        | Kind::Barrier
                )
                // A measurement with its interview: a standard server, or
                // an Analog Input naming the quantity.
                || (Kind::measurement(s.kind.cluster()) == Some(s.kind) && s.interview.is_some())
            {
                let name = s
                    .interview
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("function requires interview evidence"))?;
                ensure!(
                    std::path::Path::new(name).file_name() == Some(name.as_ref()),
                    "invalid interview filename"
                );
                let report =
                    ember_coordinator::interview_log::InterviewReport::open(&dir.join(name))?;
                use ember_coordinator::interview_log::Observation;
                ensure!(report.finished && report.entries.iter().any(|entry|matches!(&entry.observation, Observation::Target{ieee:target,..} if u64::from_str_radix(target,16).ok()==Some(ieee))),"interview belongs to another device");
                let descriptor = ember_coordinator::catalogue_evidence::evidence(&report)?;
                let observed = descriptor
                    .endpoints
                    .iter()
                    .find(|e| e.id == s.endpoint)
                    .ok_or_else(|| anyhow::anyhow!("missing interviewed endpoint"))?;
                let servers: Vec<_> = observed.servers.iter().flatten().copied().collect();
                let clients: Vec<_> = observed.clients.iter().flatten().copied().collect();
                let ep = Endpoint {
                    id: s.endpoint,
                    profile: observed.profile.unwrap_or_default(),
                    servers: &servers,
                    clients: &clients,
                };
                profile = ep.profile;
                // The battery: as the installation assertion describes it,
                // or as the device's own answers show it. Every Matter
                // endpoint of the device carries it, as each is a bridged
                // device of its own.
                let found = match s.battery {
                    Some(installation) => Some((
                        s.endpoint,
                        crate::battery::classify(&report, &ep, installation)?.ok_or_else(|| {
                            anyhow::anyhow!("interview did not establish battery profile")
                        })?,
                    )),
                    // A Tuya device's battery is in its reviewed datapoints.
                    None if s.tuya.is_some() => None,
                    None => {
                        let described: Vec<_> = descriptor
                            .endpoints
                            .iter()
                            .filter_map(|e| {
                                Some((e.id, e.profile?, e.servers.iter().flatten().copied().collect::<Vec<u16>>()))
                            })
                            .collect();
                        let described: Vec<_> = described
                            .iter()
                            .map(|(id, profile, servers)| crate::battery::Described { id: *id, profile: *profile, servers })
                            .collect();
                        crate::battery::discover(&report, &described, s.endpoint, seen.get(&ieee))
                    }
                };
                if let Some((server, battery)) = found {
                    ensure!(
                        features
                            .batteries
                            .insert(s.matter_endpoint, battery)
                            .is_none_or(|old| old == battery),
                        "conflicting battery profile"
                    );
                    let served = batteries.entry((ieee, server)).or_insert_with(Vec::new);
                    if !served.contains(&s.matter_endpoint) {
                        served.push(s.matter_endpoint);
                    }
                    let server_profile = descriptor
                        .endpoints
                        .iter()
                        .find(|e| e.id == server)
                        .and_then(|e| e.profile)
                        .unwrap_or(ep.profile);
                    ensure!(
                        profiles
                            .insert((ieee, server), server_profile)
                            .is_none_or(|old| old == server_profile),
                        "conflicting profiles for one physical endpoint"
                    );
                    wanted.insert((server, 1));
                }
                if let Some(method) = s.identify {
                    ensure!(
                        matches!(ep.profile, 0x0104 | 0xc05e) && servers.contains(&3),
                        "missing interviewed Identify server"
                    );
                    ensure!(
                        routes
                            .insert((ieee, s.endpoint, 3), s.matter_endpoint)
                            .is_none_or(|old| old == s.matter_endpoint),
                        "duplicate physical Identify server"
                    );
                    ensure!(
                        features
                            .identification
                            .insert(s.matter_endpoint, method)
                            .is_none_or(|old| old == method),
                        "conflicting Identify methods"
                    );
                    identify_peers.insert(s.matter_endpoint, (ieee, s.endpoint));
                    if report.entries.iter().any(|entry| {
                        matches!(&entry.observation,
                        Observation::CommandsReceived {endpoint,cluster:3,commands}
                        if *endpoint==s.endpoint && commands.contains(&0x40))
                    }) || crate::lighting::silent_discovery(&report, s.endpoint)
                    {
                        features.identification_effects.insert(s.matter_endpoint);
                    } else {
                        // TriggerEffect is mandatory on lights and plug-in
                        // units: a device without effects identifies for
                        // the effect's length instead.
                        features.identification_effects.insert(s.matter_endpoint);
                        emulated_effects.insert(s.matter_endpoint);
                    }
                    wanted.insert((s.endpoint, 3));
                }
                let maker = descriptor.manufacturer.as_deref().unwrap_or_default();
                let model = descriptor.model.as_deref().unwrap_or_default();
                parameters.add(
                    ieee,
                    s.matter_endpoint,
                    maker,
                    model,
                    descriptor.endpoints.iter().map(|e| {
                        (e.id, e.servers.iter().flatten().copied().collect())
                    }),
                    report.entries.iter().rev().find_map(|entry| match entry.observation {
                        Observation::ReceiverOnWhenIdle { enabled } => Some(enabled),
                        _ => None,
                    }),
                )?;
                let ota = ember_coordinator::ota::live::CLUSTER;
                if let Some(e) = descriptor.endpoints.iter().find(|e| e.clients.iter().flatten().any(|&c| c == ota)) {
                    parameters.takes_firmware(ieee, e.id);
                }
                features
                    .names
                    .entry(s.matter_endpoint)
                    .or_insert_with(|| (bounded_name(vendor_display(maker)), bounded_name(model)));
                features
                    .versions
                    .entry(s.matter_endpoint)
                    .or_insert_with(|| versions(&report, s.endpoint, maker, descriptor.manufacturer_id));
                if let Some(ac) = wired(&report, s.endpoint) {
                    features.wired.insert(s.matter_endpoint, ac);
                }
                let device_type = observed
                    .device
                    .ok_or_else(|| anyhow::anyhow!("missing endpoint device type"))?;
                if let Some(binding) = &s.tuya {
                    ensure!(
                        s.identify.is_none() && s.battery.is_none(),
                        "Tuya auxiliary features need separate reviewed evidence"
                    );
                    let projection = crate::tuya::Projection::new(
                        (ieee, s.endpoint),
                        &ep,
                        maker,
                        model,
                        binding,
                        s.kind,
                    )?;
                    if projection.cover.is_some() {
                        features.cover_mode_masks.insert(s.matter_endpoint, 1);
                    }
                    if let Some(battery) =
                        crate::tuya_sensors::battery(projection.device, &projection.property)
                    {
                        features.batteries.insert(s.matter_endpoint, battery);
                    }
                    if let Kind::AcVoltage(a) = s.kind {
                        features.voltages.insert(s.matter_endpoint, a);
                    }
                    if let Some(radar) = projection.radar {
                        features.radar.insert(s.matter_endpoint, radar);
                    }
                    if let Some(definition) = projection.mode_definition() {
                        features.modes.insert(s.matter_endpoint, definition);
                    }
                    // As for any plug-in unit (see below): the device keeps its
                    // own power-on setting, and the bridge emulates the rest.
                    if matches!(s.kind, Kind::Outlet | Kind::OnOffLight) {
                        features.lighting.insert(s.matter_endpoint);
                        emulated.insert(
                            s.matter_endpoint,
                            crate::emulation::Parts {
                                timers: true,
                                startup: projection.startup_field().is_none(),
                                ..Default::default()
                            },
                        );
                    }
                    tuya.insert(s.matter_endpoint, projection)?;
                    if let Some((path, a)) = s.kind.meter() {
                        features
                            .meters
                            .entry(s.matter_endpoint)
                            .or_default()
                            .insert(path, a);
                    }
                } else {
                    match s.kind {
                        Kind::HeatThermostat(limits) => {
                            ensure!(
                                s.identify.is_some(),
                                "thermostat requires an evidenced Identify server"
                            );
                            ensure!(
                                crate::thermostat::classify(&report, &ep) == Some(limits),
                                "missing standard heat-only thermostat evidence"
                            );
                            thermostats
                                .insert(s.matter_endpoint, ((ieee, s.endpoint), limits.into()));
                        }
                        Kind::Thermostat(cap) => {
                            ensure!(s.identify.is_some(), "thermostat requires Identify");
                            ensure!(
                                crate::thermostat::classify_extended(&report, &ep) == Some(cap),
                                "missing thermostat capability evidence"
                            );
                            if let Some(band) = crate::thermostat::deadband(&report, &ep) {
                                features.deadbands.insert(s.matter_endpoint, band);
                            }
                            thermostats.insert(s.matter_endpoint, ((ieee, s.endpoint), cap));
                        }
                        _ => (),
                    }
                    // Either thermostat kind may have its display settings.
                    if matches!(s.kind, Kind::HeatThermostat(_) | Kind::Thermostat(_))
                        && let Some(visibility) = crate::thermostat_ui::classify(&report, &ep)
                    {
                        features.thermostat_ui.insert(s.matter_endpoint, visibility);
                        thermostat_ui.insert(s.matter_endpoint, ((ieee, s.endpoint), visibility));
                        ensure!(
                            routes
                                .insert((ieee, s.endpoint, crate::thermostat_ui::CLUSTER), s.matter_endpoint)
                                .is_none(),
                            "duplicate thermostat display function"
                        );
                        wanted.insert((s.endpoint, crate::thermostat_ui::CLUSTER));
                    }
                    match s.kind {
                        Kind::Fan(sequence) => {
                            ensure!(
                                s.identify.is_some(),
                                "fan device requires an evidenced Identify server"
                            );
                            ensure!(
                                crate::fan::classify(&report, &ep) == Some(sequence),
                                "missing manual fan mode evidence"
                            );
                            fans.insert(s.matter_endpoint, ((ieee, s.endpoint), sequence));
                        }
                        Kind::AcActivePower(_)
                        | Kind::ElectricalMeasurement(_)
                        | Kind::CumulativeImportedEnergy(_)
                        | Kind::CumulativeExportedEnergy(_) => {
                            let probe =
                            crate::meter::Probe::new(s.kind, ieee, &ep,s.phase).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "meter needs an interviewed server and valid calibrated range"
                                )
                            })?;
                            ensure!(
                                meters
                                    .insert(
                                        (s.matter_endpoint, probe.output.0, probe.output.1),
                                        probe
                                    )
                                    .is_none(),
                                "duplicate meter function"
                            );
                            features
                                .meters
                                .entry(s.matter_endpoint)
                                .or_default()
                                .insert(probe.output, probe.limits);
                            if probe.output.0 == 0x90 {
                                let mode = match s.kind {
                                    Kind::ElectricalMeasurement(m) => m.power_mode,
                                    _ => matter_frontend::PowerMode::Ac,
                                };
                                ensure!(
                                    features
                                        .power_modes
                                        .insert(s.matter_endpoint, mode)
                                        .is_none_or(|old| old == mode),
                                    "one electrical endpoint cannot mix AC and DC measurements"
                                );
                            }
                        }
                        Kind::Air(substance) => {
                            if let Some(cluster) = crate::inputs::source(&report, &ep, s.kind)
                                .filter(|_| !crate::air::supported(substance, &ep, maker, model))
                            {
                                input_cluster = Some(cluster);
                                inputs.insert(s.matter_endpoint, s.kind);
                            } else {
                                ensure!(
                                    crate::air::supported(substance, &ep, maker, model),
                                    "interview did not establish the air measurement or its wire unit"
                                );
                            }
                        }
                        Kind::Contact
                        | Kind::WaterLeak
                        | Kind::SmokeAlarm
                        | Kind::CoAlarm
                        | Kind::Occupancy(_) => {
                            // Any frame shows the sensor awake (see `first_state`).
                            wanted.extend(servers.iter().map(|&cluster| (s.endpoint, cluster)));
                            ensure!(
                                s.phase == crate::meter::Phase::A
                                    || s.kind.meter().is_some() && s.tuya.is_none(),
                                "phase selection requires a standard meter"
                            );
                            let profile = if let Kind::Occupancy(technology) = s.kind {
                                crate::motion::Decoder::resolve(
                                    &report,
                                    &ep,
                                    device_type,
                                    maker,
                                    model,
                                )?
                                .filter(|decoder| decoder.technology() == technology)
                            } else {
                                None
                            };
                            if let Some(profile) = profile {
                                motion_cluster = Some(profile.cluster());
                                motion.add(
                                    (ieee, s.endpoint),
                                    crate::motion::Peer::new(
                                        s.matter_endpoint,
                                        profile,
                                        s.motion_hold_seconds,
                                    )?,
                                )?;
                            } else if let Some(cluster) = crate::inputs::source(&report, &ep, s.kind)
                                .filter(|_| !servers.contains(&zigbee_devices::ias::CLUSTER))
                            {
                                input_cluster = Some(cluster);
                                inputs.insert(s.matter_endpoint, s.kind);
                            } else {
                                let cluster = if matches!(s.kind, Kind::Occupancy(_)) {
                                    0x0406
                                } else {
                                    zigbee_devices::ias::CLUSTER
                                };
                                ensure!(
                                    crate::detectors::classify(&report, &ep, cluster)?
                                        == Some(s.kind),
                                    "interview did not establish the selected detector type"
                                );
                            }
                        }
                        // On/Off and its Pump Configuration and Control.
                        Kind::Pump => {
                            let p = crate::pump::classify(&report, &ep).ok_or_else(|| {
                                anyhow::anyhow!("missing pump evidence")
                            })?;
                            features.pumps.insert(s.matter_endpoint, p);
                            pumps.insert(s.matter_endpoint, ((ieee, s.endpoint), p));
                            ensure!(
                                routes
                                    .insert((ieee, s.endpoint, crate::pump::CLUSTER), s.matter_endpoint)
                                    .is_none(),
                                "duplicate pump function"
                            );
                            wanted.insert((s.endpoint, crate::pump::CLUSTER));
                            power.insert(s.matter_endpoint, (ieee, s.endpoint));
                        }
                        Kind::Barrier => {
                            ensure!(
                                crate::barrier::classify(&report, &ep),
                                "missing barrier evidence"
                            );
                            barriers.insert(s.matter_endpoint, (ieee, s.endpoint));
                        }
                        Kind::DoorLock => {
                            let lock = crate::door_lock::classify(&report, &ep).ok_or_else(|| {
                                anyhow::anyhow!("missing door lock evidence at network security")
                            })?;
                            features.door_locks.insert(s.matter_endpoint, lock);
                            door_locks.insert(s.matter_endpoint, ((ieee, s.endpoint), lock));
                        }
                        // A settable Multistate Output or Value.
                        Kind::ModeSelect => {
                            let m = crate::multistate::classify(&report, &ep).ok_or_else(|| {
                                anyhow::anyhow!("missing settable multistate evidence")
                            })?;
                            input_cluster = Some(m.cluster);
                            features.modes.insert(s.matter_endpoint, m.definition.clone());
                            multistate.insert(s.matter_endpoint, ((ieee, s.endpoint), m));
                        }
                        Kind::PositionAwareCover(kind) => {
                            ensure!(
                                crate::covers::classify(&report, &ep) == Some(kind),
                                "missing position-aware lift or shade motion evidence"
                            );
                            covers.insert(
                                s.matter_endpoint,
                                crate::covers::CoverPeer {
                                    device: (ieee, s.endpoint),
                                    kind,
                                },
                            );
                            ensure!(
                                routes
                                    .insert((ieee, s.endpoint, 0x0100), s.matter_endpoint)
                                    .is_none(),
                                "duplicate shade motion function"
                            );
                            wanted.insert((s.endpoint, 0x0100));
                        }
                        Kind::Button => {
                            let btn = Button::resolve_key(
                                maker,
                                model,
                                &ep,
                                device_type,
                                s.button.as_deref(),
                            )?
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "button fingerprint does not match{}",
                                    match ember_coordinator::buttons::keys(maker, model) {
                                        keys if keys.is_empty() => String::new(),
                                        keys => format!("; choose \"button\" from {keys:?}"),
                                    }
                                )
                            })?;
                            button_cluster = Some(btn.cluster());
                            for cluster in btn.clusters() {
                                wanted.insert((s.endpoint, cluster));
                            }
                            let keys: &mut Vec<(u16, Button)> =
                                buttons.entry((ieee, s.endpoint)).or_default();
                            ensure!(
                                keys.is_empty() || s.button.is_some(),
                                "duplicate button source"
                            );
                            keys.push((s.matter_endpoint, btn));
                        }
                        Kind::OnOffLight
                        | Kind::ColorTemperatureLight(_)
                        | Kind::ExtendedColorLight(_)
                        | Kind::DimmableLight => {
                            ensure!(
                                zigbee_devices::StandardLights::builtin()?
                                    .matches(&ep, device_type)
                                    && Button::resolve(maker, model, &ep, device_type)?.is_none(),
                                "not an interviewed light"
                            );
                            if let Some(limits) = s.kind.color() {
                                let physical = crate::color::classify_features(&report, &ep);
                                // The lamp's own startup colour temperature, or
                                // the bridge's when the source asks for it.
                                let own = physical.is_some_and(|p| colour_subset(limits, p));
                                let emulated_startup = !own
                                    && physical.is_some_and(|p| {
                                        colour_subset(
                                            limits,
                                            matter_frontend::ColorFeatures {
                                                startup_temperature: p.temperature.is_some(),
                                                ..p
                                            },
                                        )
                                    });
                                ensure!(
                                    own || emulated_startup,
                                    "selected colour capabilities or physical startup setting were not established by interview"
                                );
                                if emulated_startup {
                                    emulated
                                        .entry(s.matter_endpoint)
                                        .or_insert_with(crate::emulation::Parts::default)
                                        .startup_temperature = true;
                                }
                                ensure!(
                                    routes
                                        .insert((ieee, s.endpoint, 0x300), s.matter_endpoint)
                                        .is_none(),
                                    "duplicate colour function"
                                );
                                wanted.insert((s.endpoint, 0x300));
                            }
                            if s.kind.dimmable() {
                                ensure!(
                                    servers.contains(&8) && servers.contains(&6),
                                    "dimmable light needs On/Off and Level Control servers"
                                );
                                ensure!(
                                    routes
                                        .insert((ieee, s.endpoint, 8), s.matter_endpoint)
                                        .is_none(),
                                    "duplicate light level function"
                                );
                                wanted.insert((s.endpoint, 8));
                                if let Some(quirk) =
                                    zigbee_devices::lighting::LightingQuirk::resolve(
                                        maker,
                                        model,
                                        &ep,
                                        device_type,
                                    )
                                {
                                    level_quirks.insert(s.matter_endpoint, quirk);
                                }
                            }
                            let physical = crate::lighting::physical(&report, &ep);
                            if physical.all() {
                                lighting.insert(s.matter_endpoint, (ieee, s.endpoint));
                                features.lighting.insert(s.matter_endpoint);
                            } else {
                                // Matter requires the Lighting feature on every
                                // light (DEV 4.1-4.4): the bridge owns what the
                                // lamp lacks.
                                ensure!(
                                    physical.base,
                                    "emulated Lighting needs an interviewed typed OnOff value"
                                );
                                lighting.insert(s.matter_endpoint, (ieee, s.endpoint));
                                features.lighting.insert(s.matter_endpoint);
                                let parts = emulated
                                    .entry(s.matter_endpoint)
                                    .or_insert_with(crate::emulation::Parts::default);
                                *parts = crate::emulation::Parts {
                                    startup_temperature: parts.startup_temperature,
                                    ..physical.missing(s.kind.dimmable())
                                };
                            }
                            power.insert(s.matter_endpoint, (ieee, s.endpoint));
                        }
                        // A reviewed valve, opened and closed with On/Off.
                        Kind::WaterValve => {
                            ensure!(
                                zigbee_devices::outlet::Outlets::builtin()?
                                    .resolve(maker, model, &ep, device_type)
                                    .is_some_and(|o| o.kind() == zigbee_devices::outlet::Kind::Valve),
                                "not an interviewed valve"
                            );
                            power.insert(s.matter_endpoint, (ieee, s.endpoint));
                        }
                        // An outlet without On/Off: a settable Binary Output
                        // or Value is its OnOff, and the bridge owns all its
                        // Lighting.
                        Kind::Outlet
                            if !servers.contains(&6)
                                && let Some(cluster) =
                                    crate::binary_output::classify(&report, &ep) =>
                        {
                            binary_cluster = Some(cluster);
                            binary_outputs.insert(s.matter_endpoint, ((ieee, s.endpoint), cluster));
                            features.lighting.insert(s.matter_endpoint);
                            emulated.insert(
                                s.matter_endpoint,
                                crate::emulation::Parts {
                                    timers: true,
                                    startup: true,
                                    ..Default::default()
                                },
                            );
                        }
                        Kind::Outlet | Kind::DimmableOutlet => {
                            ensure!(
                                zigbee_devices::outlet::Outlets::builtin()?
                                    .resolve(maker, model, &ep, device_type)
                                    .or_else(|| zigbee_devices::outlet::Outlet::standard(
                                        &ep,
                                        device_type
                                    ))
                                    .is_some()
                                    || s.kind == Kind::DimmableOutlet
                                        && crate::dimming::is_outlet(&ep, device_type),
                                "not an interviewed outlet"
                            );
                            if s.kind == Kind::DimmableOutlet {
                                ensure!(
                                    servers.contains(&8),
                                    "dimmable outlet requires Level Control"
                                );
                                ensure!(
                                    zigbee_devices::outlet::Outlets::builtin()?
                                        .resolve(maker, model, &ep, device_type)
                                        .is_none(),
                                    "this product's reviewed profile is a plain outlet: it advertises Level Control but does not dim"
                                );
                                ensure!(
                                    routes
                                        .insert((ieee, s.endpoint, 8), s.matter_endpoint)
                                        .is_none(),
                                    "duplicate outlet level function"
                                );
                                wanted.insert((s.endpoint, 8));
                            }
                            // Matter plug-in units require the same Lighting
                            // feature as lights (DEV 5.1, 5.2). The outlet owns
                            // the parts it has; the bridge emulates the rest.
                            let physical = crate::lighting::physical(&report, &ep);
                            if physical.all() {
                                lighting.insert(s.matter_endpoint, (ieee, s.endpoint));
                                features.lighting.insert(s.matter_endpoint);
                            } else if physical.base {
                                lighting.insert(s.matter_endpoint, (ieee, s.endpoint));
                                features.lighting.insert(s.matter_endpoint);
                                emulated.insert(
                                    s.matter_endpoint,
                                    physical.missing(s.kind.dimmable()),
                                );
                            }
                            power.insert(s.matter_endpoint, (ieee, s.endpoint));
                        }
                        // A standard server keeps the standard path. Without one,
                        // only a reviewed motion profile that reports light level
                        // elsewhere (Aqara P1 in its Lumi cluster, VALLHORN on an
                        // endpoint whose descriptor omits the server) qualifies.
                        Kind::Illuminance if !servers.contains(&0x0400) => {
                            let input = zigbee_devices::input::Inputs::builtin()?
                                .resolve(maker, model, &ep, device_type)
                                .filter(|input| input.publishes("illuminance"))
                                .ok_or_else(|| {
                                    anyhow::anyhow!("missing interviewed measurement server")
                                })?;
                            let cluster = [0x0400, 0xfcc0]
                                .into_iter()
                                .find(|&cluster| input.handles(cluster))
                                .ok_or_else(|| {
                                    anyhow::anyhow!("reviewed profile reports no light level")
                                })?;
                            lux_cluster = Some(cluster);
                            motion.add_lux(
                                (ieee, s.endpoint),
                                crate::motion::Lux::new(s.matter_endpoint, input, cluster),
                            )?;
                        }
                        // Without the standard server, an Analog Input whose
                        // ApplicationType names this quantity.
                        kind if !servers.contains(&u16::try_from(kind.cluster())?)
                            && crate::inputs::measurement(&report, &ep) == Some(kind) =>
                        {
                            input_cluster = Some(crate::inputs::ANALOG);
                            inputs.insert(s.matter_endpoint, kind);
                        }
                        _ => ensure!(
                            servers.contains(&u16::try_from(s.kind.cluster())?),
                            "missing interviewed measurement server"
                        ),
                    }
                }
                if s.tuya.is_some() {
                    0xef00
                } else {
                    match s.kind {
                        Kind::AcActivePower(_) | Kind::ElectricalMeasurement(_) => {
                            zigbee_devices::metering::ELECTRICAL_MEASUREMENT
                        }
                        Kind::CumulativeImportedEnergy(_) | Kind::CumulativeExportedEnergy(_) => {
                            zigbee_devices::metering::METERING
                        }
                        Kind::Air(substance) => input_cluster.unwrap_or(substance.cluster() as u16),
                        Kind::Contact | Kind::WaterLeak | Kind::SmokeAlarm | Kind::CoAlarm => {
                            input_cluster.unwrap_or(zigbee_devices::ias::CLUSTER)
                        }
                        Kind::Occupancy(_) => motion_cluster.unwrap_or(0x0406),
                        Kind::Illuminance => lux_cluster.unwrap_or(0x0400),
                        Kind::PositionAwareCover(_) => 0x0102,
                        Kind::Button => button_cluster.expect("validated button"),
                        Kind::Outlet if binary_cluster.is_some() => binary_cluster.expect("checked"),
                        Kind::OnOffLight
                        | Kind::ColorTemperatureLight(_)
                        | Kind::ExtendedColorLight(_)
                        | Kind::DimmableOutlet
                        | Kind::DimmableLight
                        | Kind::Outlet
                        | Kind::WaterValve
                        | Kind::Pump => 6,
                        _ => match input_cluster {
                            Some(cluster) => cluster,
                            None => u16::try_from(s.kind.cluster())?,
                        },
                    }
                }
            } else {
                u16::try_from(s.kind.cluster())?
            };
            ensure!(
                s.motion_hold_seconds.is_none() || motion_cluster.is_some(),
                "motion_hold_seconds requires a reviewed pulse-only IAS profile"
            );
            ensure!(
                profiles
                    .insert((ieee, s.endpoint), profile)
                    .is_none_or(|old| old == profile),
                "conflicting profiles for one physical endpoint"
            );
            if Kind::measurement(s.kind.cluster()) == Some(s.kind) {
                ensure!(
                    measurement_peers
                        .insert(s.matter_endpoint, (ieee, s.endpoint))
                        .is_none_or(|peer| peer == (ieee, s.endpoint)),
                    "cannot combine measurements from different physical endpoints"
                );
                let primary = kinds.entry(s.matter_endpoint).or_insert(s.kind);
                ensure!(
                    Kind::measurement(primary.cluster()) == Some(*primary),
                    "incompatible environmental endpoint functions"
                );
                // Manifest ordering must not change the primary device type.
                if s.kind.cluster() < primary.cluster() {
                    *primary = s.kind;
                }
                features
                    .measurements
                    .entry(s.matter_endpoint)
                    .or_default()
                    .insert(s.kind.cluster());
            } else if let Kind::Air(substance) = s.kind {
                let peer = (ieee, s.endpoint);
                ensure!(
                    air_peers
                        .insert(peer, s.matter_endpoint)
                        .is_none_or(|old| old == s.matter_endpoint),
                    "air measurements on one physical endpoint must share a Matter endpoint"
                );
                ensure!(
                    air_ids
                        .insert(s.matter_endpoint, peer)
                        .is_none_or(|old| old == peer),
                    "one air endpoint cannot combine different physical sensors"
                );
                ensure!(
                    matches!(
                        kinds.entry(s.matter_endpoint).or_insert(s.kind),
                        Kind::Air(_)
                    ),
                    "incompatible Matter endpoint functions"
                );
                features
                    .concentrations
                    .entry(s.matter_endpoint)
                    .or_default()
                    .push(substance);
            } else if s.kind.electrical() {
                let peer = (ieee, s.endpoint, s.phase);
                if s.tuya.is_none() {
                    ensure!(
                        electrical_peers
                            .insert(peer, s.matter_endpoint)
                            .is_none_or(|old| old == s.matter_endpoint),
                        "meter and outlet on the same physical endpoint must share a Matter endpoint"
                    );
                }
                ensure!(
                    electrical_ids
                        .insert(s.matter_endpoint, peer)
                        .is_none_or(|old| old == peer),
                    "cannot combine meters from different physical endpoints"
                );
                let primary = kinds.entry(s.matter_endpoint).or_insert(s.kind);
                ensure!(
                    primary.electrical(),
                    "incompatible electrical endpoint functions"
                );
                if matches!(s.kind, Kind::Outlet | Kind::DimmableOutlet)
                    || (matches!(primary, Kind::CumulativeImportedEnergy(_))
                        && matches!(s.kind, Kind::AcActivePower(_)))
                {
                    *primary = s.kind;
                }
            } else {
                ensure!(
                    kinds.insert(s.matter_endpoint, s.kind).is_none(),
                    "duplicate Matter endpoint"
                );
            }
            // The keys of one remote share its command clusters.
            // Profile light level is decoded by the motion module, not by
            // attribute routes, and the bridge never reads or binds it.
            if s.tuya.is_none() && s.button.is_none() && lux_cluster.is_none() {
                ensure!(
                    routes
                        .insert((ieee, s.endpoint, cluster), s.matter_endpoint)
                        .is_none_or(|_| s.kind.meter().is_some()),
                    "duplicate physical function"
                );
            }
            wanted.insert((s.endpoint, cluster));
        }
        ensure!(
            tuya.0
                .keys()
                .all(|id| !routes.values().any(|other| other == id)),
            "cannot mix standard and Tuya observations on one Matter endpoint"
        );
        // Several Matter endpoints can come from one Zigbee endpoint, such as one switch per
        // remote key. Those also carry their Matter endpoint so each bridged identity is unique.
        let mut uses = BTreeMap::<String, usize>::new();
        for serial in features.serials.values() {
            *uses.entry(serial.clone()).or_default() += 1;
        }
        for (ep, serial) in features.serials.iter_mut() {
            if uses[serial.as_str()] > 1 {
                serial.push_str(&format!("-{ep:x}"));
            }
        }
        ensure!(
            sources.iter().all(|s| !s.emulate_lighting
                || matches!(
                    s.kind,
                    Kind::OnOffLight
                        | Kind::DimmableLight
                        | Kind::ColorTemperatureLight(_)
                        | Kind::ExtendedColorLight(_)
                )),
            "\"emulate_lighting\" applies to lights"
        );
        // Answers and reports of the settings `--config` shows.
        wanted.extend(parameters.interest());
        Ok(Self {
            motion,
            tuya,
            lighting,
            emulated,
            emulated_effects,
            thermostats,
            fans,
            thermostat_ui,
            inputs,
            multistate,
            door_locks,
            pumps,
            barriers,
            binary_outputs,
            meters,
            features,
            identify_peers,
            kinds,
            routes,
            batteries,
            wanted,
            buttons,
            level_quirks,
            covers,
            power,
            profiles,
            parameters: std::rc::Rc::new(parameters),
        })
    }
    pub fn meter_report(
        &self,
        report: &ember_coordinator::device_reports::Report,
    ) -> Vec<(u16, u32, u32)> {
        self.meters
            .iter()
            .filter(|(_, probe)| probe.relevant(report))
            .map(|(&key, _)| key)
            .collect()
    }
    /// Whether the bridge serves a battery from this Power Configuration
    /// server. A bridged device whose battery it does not serve yet is
    /// one whose levels are worth recording.
    pub fn serves_battery(&self, ieee: u64, ep: u8) -> bool {
        self.batteries.contains_key(&(ieee, ep))
    }
    /// Whether some Matter endpoint comes from this device.
    pub fn bridges(&self, ieee: u64) -> bool {
        self.profiles.keys().any(|&(i, _)| i == ieee)
    }
    /// Where the bridge-owned Lighting of `id` is kept (see `emulation`).
    pub fn emulation_key(&self, id: u16) -> String {
        if let Some(outlet) = self.tuya.power(id) {
            return crate::emulation::Emulation::key(outlet.peer, outlet.component());
        }
        let peer = match self.binary_outputs.get(&id) {
            Some(&(peer, _)) => peer,
            None => self.lighting[&id],
        };
        crate::emulation::Emulation::key(peer, None)
    }
    /// What to ask the sensor behind `id` for its state, if it reports only
    /// changes and has an attribute that holds it. A motion sensor whose
    /// profile decides when it clears is left to that profile.
    pub fn first_state(&self, id: u16) -> Option<crate::first_state::Question> {
        let kind = *self.kinds.get(&id)?;
        if !matches!(kind, Kind::Contact | Kind::WaterLeak | Kind::SmokeAlarm | Kind::CoAlarm | Kind::Occupancy(_)) {
            return None;
        }
        self.routes
            .iter()
            .filter(|&(_, &to)| to == id)
            .map(|(&(ieee, ep, cluster), _)| crate::first_state::Question { peer: (ieee, ep), cluster, kind })
            .find(|q| q.is_state() && self.motion.state_is_plain(q.peer))
    }
    pub fn interested(&self, ep: u8, cl: u16) -> bool {
        self.wanted.contains(&(ep, cl)) || self.tuya.interested(ep, cl)
    }
    pub fn accepts(&self, report: &ember_coordinator::device_reports::Report) -> bool {
        self.profiles
            .get(&(report.ieee, report.endpoint))
            .is_some_and(|&profile| {
                // ZLL endpoints also support ordinary HA cluster traffic; our
                // actuator commands deliberately use that compatibility profile.
                profile == report.profile || profile == 0xc05e && report.profile == 0x0104
            })
            && report.local_destination()
    }
    pub fn gesture(
        &self,
        report: &ember_coordinator::device_reports::Report,
    ) -> Option<(u16, matter_frontend::Gesture)> {
        use matter_frontend::Gesture;
        use zigbee_devices::tuya::ButtonAction;
        // Every key sees the frame, so a press of one key ends a hold of another.
        let mut gesture = None;
        for (id, button) in self.buttons.get(&(report.ieee, report.endpoint))? {
            let action = button.action(
                report.profile,
                report.cluster,
                report.endpoint,
                report.destination,
                Frame::decode(&report.body).ok()?,
                report.received,
            );
            if gesture.is_none() {
                gesture = action.map(|action| (*id, action));
            }
        }
        let (id, action) = gesture?;
        Some((
            id,
            match action {
                ButtonAction::Single => Gesture::Single,
                ButtonAction::Double => Gesture::Double,
                ButtonAction::Hold => Gesture::Hold,
            },
        ))
    }
    pub fn observe(
        &self,
        ieee: u64,
        ep: u8,
        cl: u16,
        body: &[u8],
    ) -> Vec<(matter_frontend::AttributePath, Option<i32>)> {
        if cl == 6
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && self.lighting.contains_key(&id)
        {
            return crate::lighting::reports(
                id,
                self.emulated.get(&id).copied().unwrap_or_default(),
                body,
            );
        }
        if cl == crate::battery::CLUSTER
            && let Some(ids) = self.batteries.get(&(ieee, ep))
        {
            return ids
                .iter()
                .filter_map(|id| Some((*id, *self.features.batteries.get(id)?)))
                .flat_map(|(id, battery)| crate::battery::reports(id, battery, body))
                .collect();
        }
        if cl == 0x201
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Some(limits) =
                matter_frontend::ThermostatCapabilities::from_kind(self.kinds[&id])
        {
            return crate::thermostat::reports(id, limits, body);
        }
        if matches!(cl, crate::multistate::OUTPUT | crate::multistate::VALUE)
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Some((_, m)) = self.multistate.get(&id)
        {
            return crate::multistate::reports(id, m, body);
        }
        if matches!(cl, crate::binary_output::OUTPUT | crate::binary_output::VALUE)
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && self.binary_outputs.get(&id).is_some_and(|&(_, c)| c == cl)
        {
            return crate::binary_output::reports(id, body);
        }
        if cl == crate::barrier::CLUSTER
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && self.barriers.contains_key(&id)
        {
            return crate::barrier::reports(id, body);
        }
        if cl == crate::pump::CLUSTER
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Some(&(_, p)) = self.pumps.get(&id)
        {
            return crate::pump::reports(id, p, body);
        }
        if cl == crate::door_lock::CLUSTER
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Some(&(_, lock)) = self.door_locks.get(&id)
        {
            return crate::door_lock::reports(id, lock, body);
        }
        if cl == crate::thermostat_ui::CLUSTER
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Some(&(_, visibility)) = self.thermostat_ui.get(&id)
        {
            return crate::thermostat_ui::reports(id, visibility, body);
        }
        if cl == 0x202
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Kind::Fan(sequence) = self.kinds[&id]
        {
            return crate::fan::reports(id, sequence, body);
        }
        if cl == 0x300
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Some(limits) = self.kinds[&id].color()
        {
            return crate::color::reports(id, limits, body)
                .into_iter()
                .map(|(path, value)| (path, Some(value)))
                .collect();
        }
        if cl == 8
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && self.kinds[&id].dimmable()
        {
            return crate::dimming::reports(id, body)
                .into_iter()
                .map(|(path, value)| (path, Some(value)))
                .collect();
        }
        if matches!(cl, 0x0100 | 0x0102)
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && let Kind::PositionAwareCover(kind) = self.kinds[&id]
        {
            return Frame::decode(body)
                .map(|frame| crate::covers::observe(kind, id, cl, frame))
                .unwrap_or_default();
        }
        if cl == zigbee_devices::ias::CLUSTER
            && let Some(&id) = self.routes.get(&(ieee, ep, cl))
            && matches!(self.kinds[&id], Kind::SmokeAlarm | Kind::CoAlarm)
        {
            return Frame::decode(body)
                .ok()
                .and_then(|f| zigbee_devices::ias::observe(f, None).status)
                .map(|status| alarm(id, self.kinds[&id], status))
                .unwrap_or_default();
        }
        self.observe_one(ieee, ep, cl, body).into_iter().collect()
    }

    fn observe_one(
        &self,
        ieee: u64,
        ep: u8,
        cl: u16,
        body: &[u8],
    ) -> Option<(matter_frontend::AttributePath, Option<i32>)> {
        let id = *self.routes.get(&(ieee, ep, cl))?;
        if matches!(self.kinds[&id], Kind::Occupancy(_)) && cl != 0x0406 {
            return None;
        }
        let f = Frame::decode(body).ok()?;
        if f.header.direction != Direction::ServerToClient || f.header.manufacturer.is_some() {
            return None;
        }
        if cl == 3 {
            let Payload::ReportAttributes(attrs) = Payload::decode(f).ok()? else {
                return None;
            };
            let attr = attrs
                .iter()
                .find(|a| a.id == 0 && a.value.data_type().id() == 0x21)?;
            let seconds = u16::from_le_bytes(attr.value.as_bytes().try_into().ok()?);
            return Some(((id, 3, 0), Some(i32::from(seconds))));
        }
        // Meter reporting and scaling use their own correlated read path. Never pass
        // a meter attribute through the primary outlet's On/Off decoder.
        if self
            .meters
            .iter()
            .any(|((ep, _, _), p)| *ep == id && p.cluster == cl)
        {
            return None;
        }
        if matches!(cl, crate::inputs::ANALOG | crate::inputs::BINARY) {
            let kind = *self.inputs.get(&id)?;
            let Payload::ReportAttributes(attrs) = Payload::decode(f).ok()? else {
                return None;
            };
            let a = attrs.iter().find(|a| a.id == crate::inputs::PRESENT_VALUE)?;
            let (ty, bytes) = (a.value.data_type().id(), a.value.as_bytes());
            let value = if cl == crate::inputs::ANALOG {
                crate::inputs::value(kind, ty, bytes)?
            } else {
                crate::inputs::state(kind, ty, bytes)?
            };
            return Some(((id, kind.cluster(), 0), value));
        }
        let kind = match self.kinds[&id] {
            Kind::Air(_) => Kind::Air(
                *self
                    .features
                    .concentrations
                    .get(&id)?
                    .iter()
                    .find(|gas| gas.cluster() == u32::from(cl))?,
            ),
            kind if Kind::measurement(kind.cluster()) == Some(kind) => {
                Kind::measurement(u32::from(cl))?
            }
            kind => kind,
        };
        let path = (id, kind.cluster(), 0);
        if matches!(kind, Kind::Contact | Kind::WaterLeak) {
            let observed = zigbee_devices::ias::observe(f, None);
            let status = observed.status?;
            // Alarm1 describes the primary detector; tamper and Alarm2 are separate.
            let active = status & 1 != 0;
            return Some((
                path,
                Some(i32::from(if kind == Kind::Contact {
                    !active
                } else {
                    active
                })),
            ));
        }
        let Payload::ReportAttributes(attrs) = Payload::decode(f).ok()? else {
            return None;
        };
        let attr = attrs.iter().find(|a| a.id == 0)?;
        if matches!(kind, Kind::Occupancy(_)) && cl == 0x0406 {
            return match (attr.value.data_type().id(), attr.value.as_bytes()) {
                (0x18, [v @ 0..=1]) => Some((path, Some(i32::from(*v)))),
                _ => None,
            };
        }
        if matches!(
            self.kinds[&id],
            Kind::OnOffLight
                | Kind::ColorTemperatureLight(_)
                | Kind::ExtendedColorLight(_)
                | Kind::DimmableLight
                | Kind::Outlet
                | Kind::DimmableOutlet
                | Kind::WaterValve
                | Kind::Pump
        ) {
            return match (attr.value.data_type().id(), attr.value.as_bytes()) {
                (0x10, [v @ 0..=1]) => Some((path, Some(i32::from(*v)))),
                _ => None,
            };
        }
        if let Kind::Air(substance) = kind {
            return crate::air::measured_value(
                substance,
                attr.value.data_type().id(),
                attr.value.as_bytes(),
            )
            .map(|value| (path, Some(value)));
        }
        let value = measurement_value(kind, attr.value.data_type().id(), attr.value.as_bytes())?;
        Some((path, value))
    }
}

/// A manifest may choose a strict subset of physically evidenced colour modes.
/// In particular, missing power-on CT support must not hide otherwise usable
/// HS/XY controls, nor may it be replaced with a host-side startup guess.
fn colour_subset(
    selected: matter_frontend::ColorFeatures,
    physical: matter_frontend::ColorFeatures,
) -> bool {
    selected.bits() != 0
        && selected.bits() & !physical.bits() == 0
        && (!selected.enhanced_hue || selected.hue_saturation)
        && selected
            .temperature
            .is_none_or(|limits| physical.temperature == Some(limits))
        && selected.startup_temperature == selected.temperature.is_some()
        && (!selected.startup_temperature || physical.startup_temperature)
}

/// Where the state of a sensor of this kind is kept once it is known.
pub fn state_path(id: u16, kind: Kind) -> matter_frontend::AttributePath {
    let attribute = match kind {
        Kind::SmokeAlarm => 1,
        Kind::CoAlarm => 2,
        _ => 0,
    };
    (id, kind.cluster(), attribute)
}

/// The outer option rejects malformed values. The inner option represents a
/// correctly typed Zigbee unknown, which must clear the previous measurement.
/// A smoke or CO alarm's IAS ZoneStatus (ZCL 8.2.2.2.1.3) as Smoke CO Alarm
/// state (App 2.11.6): Alarm1 is the detector's alarm, Critical while
/// active; Battery is a low battery, a Warning; Trouble a hardware fault;
/// Test the self-test in progress.
pub(crate) fn alarm(id: u16, kind: Kind, status: u16) -> Vec<(matter_frontend::AttributePath, Option<i32>)> {
    let bit = |b: u16| i32::from(status & (1 << b) != 0);
    let state = if kind == Kind::SmokeAlarm { 1 } else { 2 };
    vec![
        ((id, 0x005C, state), Some(2 * bit(0))),
        ((id, 0x005C, 3), Some(bit(3))),
        ((id, 0x005C, 5), Some(bit(8))),
        ((id, 0x005C, 6), Some(bit(6))),
    ]
}

fn measurement_value(kind: Kind, ty: u8, bytes: &[u8]) -> Option<Option<i32>> {
    let b = bytes.try_into().ok()?;
    match kind {
        Kind::Temperature | Kind::Pressure if ty == 0x29 => {
            let value = i16::from_le_bytes(b);
            if value == i16::MIN {
                return Some(None);
            }
            if kind == Kind::Temperature && value < -27315 {
                return None;
            }
            Some(Some(i32::from(value)))
        }
        Kind::Humidity | Kind::Illuminance | Kind::Flow if ty == 0x21 => {
            let value = u16::from_le_bytes(b);
            if value == u16::MAX {
                return Some(None);
            }
            if kind == Kind::Humidity && value > 10000 {
                return None;
            }
            Some(Some(i32::from(value)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ias_alarms_become_smoke_co_state() {
        // Alarm1, Battery and Test.
        let smoke = alarm(5, Kind::SmokeAlarm, 0b1_0000_1001);
        assert_eq!(
            smoke,
            vec![
                ((5, 0x5C, 1), Some(2)),
                ((5, 0x5C, 3), Some(1)),
                ((5, 0x5C, 5), Some(1)),
                ((5, 0x5C, 6), Some(0))
            ]
        );
        assert_eq!(alarm(5, Kind::CoAlarm, 1 << 6)[0], ((5, 0x5C, 2), Some(0)));
        assert_eq!(alarm(5, Kind::CoAlarm, 1 << 6)[3], ((5, 0x5C, 6), Some(1)));
    }

    #[test]
    fn selected_colour_modes_are_a_real_subset_without_invented_startup() {
        let physical = matter_frontend::ColorFeatures {
            hue_saturation: true,
            enhanced_hue: false,
            xy: true,
            temperature: Some(matter_frontend::ColorLimits {
                min_mireds: 153,
                max_mireds: 500,
            }),
            startup_temperature: false,
        };
        assert!(!colour_subset(physical, physical));
        let selected = matter_frontend::ColorFeatures {
            temperature: None,
            ..physical
        };
        assert!(colour_subset(selected, physical));
        assert!(!colour_subset(
            matter_frontend::ColorFeatures {
                enhanced_hue: true,
                ..selected
            },
            physical
        ));
        assert!(!colour_subset(
            matter_frontend::ColorFeatures {
                startup_temperature: true,
                ..physical
            },
            physical
        ));
        assert!(!colour_subset(
            matter_frontend::ColorFeatures {
                hue_saturation: false,
                xy: false,
                ..selected
            },
            physical
        ));
        let complete = matter_frontend::ColorFeatures {
            startup_temperature: true,
            ..physical
        };
        assert!(colour_subset(complete, complete));
    }

    fn source(kind: Kind, ieee: &str) -> Source {
        Source {
            motion_hold_seconds: None,
            button: None,
            emulate_lighting: false,
            phase: crate::meter::Phase::A,
            tuya: None,
            ieee: ieee.into(),
            endpoint: 1,
            matter_endpoint: 2,
            kind,
            interview: None,
            identify: None,
            battery: None,
        }
    }

    #[test]
    fn every_endpoint_of_a_battery_device_carries_its_battery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        // A temperature and humidity sensor adopted with only its battery
        // reporting known, and a sensor with no battery evidence.
        let rows = |ieee: &str, servers: &[u16], battery: bool| {
            let mut rows = vec![
                serde_json::json!({"unix_ms":0,"event":"target","ieee":ieee,"short":9,"identity_source":"z2m_database"}),
                serde_json::json!({"unix_ms":0,"event":"simple_descriptor","sequence":0,"endpoint":1,
                    "descriptor":{"profile":260,"device":0x0302,"version":1,"servers":servers,"clients":[]}}),
                serde_json::json!({"unix_ms":0,"event":"active_endpoints","sequence":0,"endpoints":[1]}),
            ];
            if battery {
                rows.push(serde_json::json!({"unix_ms":0,"event":"reporting_configured","endpoint":1,"cluster":1,"attribute":33}));
            }
            rows.push(serde_json::json!({"unix_ms":0,"event":"finished"}));
            rows.iter().map(|r| format!("{r}\n")).collect::<String>()
        };
        std::fs::write(dir.join("sensor.jsonl"), rows("1122334455660020", &[0, 1, 0x402, 0x405], true))?;
        std::fs::write(dir.join("motion.jsonl"), rows("1122334455660021", &[0, 1, 0x402], false))?;
        let sources = || {
            vec![
                Source { interview: Some("sensor.jsonl".into()), ..source(Kind::Temperature, "1122334455660020") },
                Source {
                    interview: Some("sensor.jsonl".into()),
                    matter_endpoint: 3,
                    ..source(Kind::Humidity, "1122334455660020")
                },
                Source {
                    interview: Some("motion.jsonl".into()),
                    matter_endpoint: 4,
                    ..source(Kind::Temperature, "1122334455660021")
                },
            ]
        };
        let routes = Routes::new(&sources(), dir)?;
        let battery = matter_frontend::Battery {
            cell: matter_frontend::PrimaryCell::Unspecified,
            quantity: 0,
            voltage: false,
            percentage: true,
            status: matter_frontend::SourceStatus::Unspecified,
        };
        assert_eq!(routes.features.batteries, BTreeMap::from([(2, battery), (3, battery)]));
        let report = [0x18, 1, 0x0a, 0x21, 0, 0x20, 150];
        assert_eq!(
            routes.observe(0x1122334455660020, 1, 1, &report),
            vec![((2, 0x2f, 12), Some(150)), ((3, 0x2f, 12), Some(150))]
        );
        assert!(routes.serves_battery(0x1122334455660020, 1));
        assert!(routes.bridges(0x1122334455660021) && !routes.serves_battery(0x1122334455660021, 1));
        assert!(routes.observe(0x1122334455660021, 1, 1, &report).is_empty());
        // Once the other sensor has sent its level, the next start serves it.
        crate::battery::record_seen(
            dir,
            0x1122334455660021,
            &crate::battery::Levels { endpoint: 1, attributes: BTreeSet::from([0x21]) },
        )?;
        let routes = Routes::new(&sources(), dir)?;
        assert_eq!(routes.features.batteries.get(&4), Some(&battery));
        assert_eq!(routes.observe(0x1122334455660021, 1, 1, &report), vec![((4, 0x2f, 12), Some(150))]);
        Ok(())
    }

    /// The check the bridge makes of its configuration before it starts.
    fn served(routes: &Routes) -> Result<()> {
        let settings = matter_frontend::Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: std::time::Duration::from_secs(3600),
            bridge_name: "Test",
        };
        matter_frontend::check_served(&settings, &routes.kinds, &routes.features)
    }

    /// Matter requires the Lighting feature on every plug-in unit, so an
    /// outlet without it is refused when the bridge starts.
    #[test]
    fn reviewed_tuya_outlets_are_served_and_keep_their_own_power_on_setting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let text = |s: &str| {
            let mut b = vec![s.len() as u8];
            b.extend(s.bytes());
            b
        };
        let sockets = |maker: &str, properties: &[&str]| -> Result<Routes> {
            let rows = [
                serde_json::json!({"unix_ms":0,"event":"target","ieee":"1122334455660010","short":9,"identity_source":"announcement"}),
                serde_json::json!({"unix_ms":0,"event":"active_endpoints","sequence":1,"endpoints":[1]}),
                serde_json::json!({"unix_ms":0,"event":"simple_descriptor","sequence":2,"endpoint":1,
                    "descriptor":{"profile":260,"device":0x0051,"version":1,"servers":[0,0xef00],"clients":[]}}),
                serde_json::json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0,"attribute":4,
                    "result":"value","data_type":0x42,"bytes":text(maker)}),
                serde_json::json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0,"attribute":5,
                    "result":"value","data_type":0x42,"bytes":text("TS0601")}),
                serde_json::json!({"unix_ms":0,"event":"finished"}),
            ]
            .iter()
            .map(|r| format!("{r}\n"))
            .collect::<String>();
            std::fs::write(dir.join("tuya.jsonl"), rows)?;
            let sources: Vec<_> = (2..)
                .zip(properties)
                .map(|(id, property)| Source {
                    matter_endpoint: id,
                    interview: Some("tuya.jsonl".into()),
                    tuya: Some(crate::tuya::Binding {
                        property: (*property).into(),
                        radar_hold_time_default: None,
                    }),
                    ..source(Kind::Outlet, "1122334455660010")
                })
                .collect();
            Routes::new(&sources, dir)
        };
        let timers = crate::emulation::Parts { timers: true, ..Default::default() };
        let double = sockets("_TZE284_lq0ffndf", &["state_left", "state_right"])?;
        served(&double)?;
        assert_eq!(double.emulated, BTreeMap::from([(2, timers), (3, timers)]));
        // Two outlets on one Zigbee endpoint each keep their own timers.
        assert_eq!(double.emulation_key(2), "1122334455660010-01-left");
        assert_eq!(double.emulation_key(3), "1122334455660010-01-right");
        // There are no Lighting attributes to read or to expect in reports.
        assert!(double.lighting.is_empty() && double.power.is_empty());
        for maker in ["_TZE200_gbagoilo", "_TZE284_xnwxmj8z"] {
            let single = sockets(maker, &["state"])?;
            served(&single)?;
            assert_eq!(single.emulated, BTreeMap::from([(2, timers)]));
            assert_eq!(single.emulation_key(2), "1122334455660010-01");
        }
        Ok(())
    }

    #[test]
    fn a_settable_binary_output_is_an_outlet() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let rows = |access: u8| {
            [
                serde_json::json!({"unix_ms":0,"event":"target","ieee":"1122334455660010","short":9,"identity_source":"announcement"}),
                serde_json::json!({"unix_ms":0,"event":"active_endpoints","sequence":1,"endpoints":[1]}),
                serde_json::json!({"unix_ms":0,"event":"simple_descriptor","sequence":2,"endpoint":1,
                    "descriptor":{"profile":260,"device":0x0002,"version":1,"servers":[0,0x10],"clients":[]}}),
                serde_json::json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0x10,"attribute":0x55,
                    "result":"value","data_type":0x10,"bytes":[0]}),
                serde_json::json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0x10,"attribute":0x51,
                    "result":"value","data_type":0x10,"bytes":[0]}),
                serde_json::json!({"unix_ms":0,"event":"attribute_access","endpoint":1,"cluster":0x10,"attribute":0x55,
                    "data_type":0x10,"access":access}),
                serde_json::json!({"unix_ms":0,"event":"finished"}),
            ]
            .iter()
            .map(|r| format!("{r}\n"))
            .collect::<String>()
        };
        std::fs::write(dir.join("output.jsonl"), rows(7))?;
        std::fs::write(dir.join("readonly.jsonl"), rows(5))?;
        let outlet = |interview: &str| Source {
            interview: Some(interview.into()),
            ..source(Kind::Outlet, "1122334455660010")
        };
        let routes = Routes::new(&[outlet("output.jsonl")], dir)?;
        assert_eq!(routes.binary_outputs[&2], ((0x1122334455660010, 1), 0x10));
        assert!(routes.power.is_empty() && routes.interested(1, 0x10));
        // It has nothing but its OnOff, so the bridge owns all its Lighting.
        served(&routes)?;
        let all = crate::emulation::Parts { timers: true, startup: true, ..Default::default() };
        assert_eq!(routes.emulated[&2], all);
        assert!(routes.lighting.is_empty());
        assert_eq!(routes.emulation_key(2), "1122334455660010-01");
        let on = [0x18, 1, 0x0a, 0x55, 0x00, 0x10, 1];
        assert_eq!(routes.observe(0x1122334455660010, 1, 0x10, &on), vec![((2, 6, 0), Some(1))]);
        assert!(Routes::new(&[outlet("readonly.jsonl")], dir).is_err());
        Ok(())
    }

    #[test]
    fn each_key_of_a_reviewed_remote_is_its_own_switch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let text = |s: &str| {
            let mut b = vec![s.len() as u8];
            b.extend(s.bytes());
            b
        };
        let rows = [
            serde_json::json!({"unix_ms":0,"event":"target","ieee":"1122334455660009","short":9,"identity_source":"announcement"}),
            serde_json::json!({"unix_ms":0,"event":"active_endpoints","sequence":1,"endpoints":[1]}),
            serde_json::json!({"unix_ms":0,"event":"simple_descriptor","sequence":2,"endpoint":1,
                "descriptor":{"profile":260,"device":0x0820,"version":1,"servers":[0,1],"clients":[6,8]}}),
            serde_json::json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0,"attribute":4,
                "result":"value","data_type":66,"bytes":text("IKEA of Sweden")}),
            serde_json::json!({"unix_ms":0,"event":"attribute","sequence":3,"endpoint":1,"cluster":0,"attribute":5,
                "result":"value","data_type":66,"bytes":text("TRADFRI on/off switch")}),
            serde_json::json!({"unix_ms":0,"event":"finished"}),
        ];
        let lines: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(dir.join("remote.jsonl"), lines)?;
        let key = |name: Option<&str>, matter_endpoint| Source {
            button: name.map(Into::into),
            matter_endpoint,
            interview: Some("remote.jsonl".into()),
            ..source(Kind::Button, "1122334455660009")
        };
        let routes = Routes::new(&[key(Some("on"), 2), key(Some("off"), 3)], dir)?;
        let report = |cluster, body: Vec<u8>| ember_coordinator::device_reports::Report {
            received: std::time::Instant::now(),
            ieee: 0x1122334455660009,
            profile: 0x104,
            destination: 1,
            endpoint: 1,
            cluster,
            body,
        };
        assert!(routes.interested(1, 6) && routes.interested(1, 8));
        let off = routes.gesture(&report(6, vec![0x01, 1, 0]));
        assert!(matches!(off, Some((3, matter_frontend::Gesture::Single))));
        let on = routes.gesture(&report(6, vec![0x01, 2, 1]));
        assert!(matches!(on, Some((2, matter_frontend::Gesture::Single))));
        assert!(
            Routes::new(&[key(None, 2)], dir).is_err(),
            "a key is required"
        );
        assert!(Routes::new(&[key(Some("left"), 2)], dir).is_err());
        let mut light = source(Kind::Temperature, "1122334455660001");
        light.button = Some("on".into());
        assert!(Routes::new(&[light], dir).is_err());
        Ok(())
    }

    #[test]
    fn environmental_functions_share_identity_but_keep_values_independent() -> Result<()> {
        let sources = [
            source(Kind::Humidity, "1122334455660001"),
            source(Kind::Temperature, "1122334455660001"),
        ];
        let mut routes = Routes::new(&sources, std::path::Path::new("."))?;
        let mut report = ember_coordinator::device_reports::Report {
            received: std::time::Instant::now(),
            ieee: 0x1122334455660001,
            profile: 0x104,
            destination: 1,
            endpoint: 1,
            cluster: 0x405,
            body: vec![],
        };
        assert!(routes.accepts(&report));
        report.destination = 0xff;
        assert!(routes.accepts(&report));
        report.profile = 0xc05e;
        assert!(!routes.accepts(&report));
        routes
            .profiles
            .insert((report.ieee, report.endpoint), 0xc05e);
        assert!(routes.accepts(&report));
        report.profile = 0x104;
        assert!(routes.accepts(&report));
        report.endpoint = 2;
        assert!(!routes.accepts(&report));
        assert_eq!(routes.kinds[&2], Kind::Temperature);
        assert_eq!(
            routes.features.measurements[&2],
            BTreeSet::from([0x402, 0x405])
        );
        let frame = [0x18, 1, 0x0a, 0, 0, 0x21, 0x88, 0x13];
        assert_eq!(
            routes.observe(0x1122334455660001, 1, 0x405, &frame),
            vec![((2, 0x405, 0), Some(5000))]
        );
        assert!(
            Routes::new(
                &[
                    source(Kind::Temperature, "1122334455660001"),
                    source(Kind::Humidity, "1122334455660002")
                ],
                std::path::Path::new(".")
            )
            .is_err()
        );
        assert!(
            Routes::new(
                &[
                    source(Kind::Temperature, "1122334455660001"),
                    source(Kind::Temperature, "1122334455660001")
                ],
                std::path::Path::new(".")
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn explicit_unknown_clears_a_valid_sample_without_refreshing_old_state() -> Result<()> {
        for (kind, ty, raw, unknown) in [
            (Kind::Temperature, 0x29, 2150u16, 0x8000),
            (Kind::Pressure, 0x29, 1013, 0x8000),
            (Kind::Humidity, 0x21, 5000, 0xffff),
            (Kind::Illuminance, 0x21, 10000, 0xffff),
            (Kind::Flow, 0x21, 30, 0xffff),
        ] {
            let routes = Routes::new(
                &[source(kind, "1122334455660001")],
                std::path::Path::new("."),
            )?;
            let first = std::time::Instant::now();
            let mut state = matter_frontend::Samples::new();
            let mut latest = crate::observed::Latest::default();
            for (value, at) in [
                (raw, first),
                (unknown, first + std::time::Duration::from_secs(1)),
                (raw, first),
            ] {
                let mut frame = vec![0x18, 1, 0x0a, 0, 0, ty];
                frame.extend(value.to_le_bytes());
                for ((ep, cluster, attr), value) in
                    routes.observe(0x1122334455660001, 1, kind.cluster() as u16, &frame)
                {
                    latest.merge(
                        &mut state,
                        ep,
                        crate::observed::Observation {
                            cluster,
                            attr,
                            value: value.map(i64::from),
                            received: at,
                        },
                    );
                }
            }
            assert!(
                state.values().all(|sample| sample.value.is_none()),
                "{kind:?} retained an obsolete measurement"
            );
        }
        assert_eq!(
            measurement_value(Kind::Humidity, 0x21, &10001u16.to_le_bytes()),
            None
        );
        assert_eq!(
            measurement_value(Kind::Temperature, 0x21, &0x8000u16.to_le_bytes()),
            None
        );
        Ok(())
    }
}

/// Tuya white-label modules report an opaque `_TZ…`/`_TY…` manufacturer code.
/// Codes Zigbee stacks ship by default, which name the chip's maker rather
/// than the device's: Silicon Labs (Ember) and Telink; and the unset values.
const STACK_MANUFACTURER_CODES: [u16; 4] = [0x0000, 0x1002, 0x1141, 0xFFFF];

/// The device's make and versions, from its node descriptor and the Basic
/// attributes the interview read: from the function's own endpoint, or else
/// any endpoint with Basic.
fn versions(
    report: &ember_coordinator::interview_log::InterviewReport,
    endpoint: u8,
    maker: &str,
    manufacturer_id: Option<u16>,
) -> matter_frontend::Versions {
    use ember_coordinator::interview_log::{AttributeResult, Observation};
    let mut found: BTreeMap<u16, (bool, u8, &[u8])> = BTreeMap::new();
    for entry in &report.entries {
        if let Observation::Attribute {
            endpoint: ep,
            cluster: 0,
            attribute,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } = &entry.observation
        {
            let own = *ep == endpoint;
            if found.get(attribute).is_none_or(|(was_own, ..)| own && !was_own) {
                found.insert(*attribute, (own, *data_type, bytes.as_slice()));
            }
        }
    }
    let uint8 = |a: u16| match found.get(&a) {
        Some((_, 0x20, [v])) => Some(*v),
        _ => None,
    };
    let text = |a: u16| match found.get(&a) {
        Some((_, 0x42, bytes)) => {
            let (&len, text) = bytes.split_first()?;
            (len != 0xff && usize::from(len) == text.len())
                .then(|| std::str::from_utf8(text).ok())
                .flatten()
                .map(|t| t.trim_matches(|c: char| c.is_whitespace() || c == '\0'))
                .filter(|t| !t.is_empty())
                .map(|t| bounded_text(t, 64))
        }
        _ => None,
    };
    // ManufacturingDate begins with a date as YYYYMMDD (Core 11.1.5.12).
    let date = text(6).filter(|d| {
        let b = d.as_bytes();
        b.len() >= 8
            && b[..8].iter().all(u8::is_ascii_digit)
            && (1..=12).contains(&(u32::from(b[4] - b'0') * 10 + u32::from(b[5] - b'0')))
            && (1..=31).contains(&(u32::from(b[6] - b'0') * 10 + u32::from(b[7] - b'0')))
    });
    matter_frontend::Versions {
        vendor_id: manufacturer_id
            .filter(|c| !STACK_MANUFACTURER_CODES.contains(c) && vendor_display(maker) != "Tuya"),
        software: uint8(1).map(u32::from),
        software_string: text(0x4000),
        hardware: uint8(3).map(u16::from),
        manufacturing_date: date.map(|d| bounded_text(&d, 16)),
    }
}

/// Whether the device runs from a wire, by Basic PowerSource (ZCL 3.2.2.2.8):
/// Some(true) for mains, Some(false) for a DC source, None for a battery or
/// an unknown source. A battery backup (bit 7) does not change the primary.
fn wired(report: &ember_coordinator::interview_log::InterviewReport, endpoint: u8) -> Option<bool> {
    use ember_coordinator::interview_log::{AttributeResult, Observation};
    let mut source = None;
    for entry in &report.entries {
        if let Observation::Attribute {
            endpoint: ep,
            cluster: 0,
            attribute: 7,
            result: AttributeResult::Value { data_type: 0x30, bytes },
            ..
        } = &entry.observation
            && let [v] = bytes.as_slice()
            && (source.is_none() || *ep == endpoint)
        {
            source = Some(*v & 0x7f);
        }
    }
    match source? {
        1 | 2 | 5 | 6 => Some(true),
        4 => Some(false),
        _ => None,
    }
}

fn bounded_text(value: &str, n: usize) -> String {
    let mut end = value.len().min(n);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn vendor_display(maker: &str) -> &str {
    if maker.starts_with("_TZ") || maker.starts_with("_TY") {
        "Tuya"
    } else {
        maker
    }
}

/// Matter VendorName and ProductName allow at most 32 bytes; cut on a character boundary.
fn bounded_name(value: &str) -> String {
    let value = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    let mut end = value.len().min(32);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

#[cfg(test)]
mod name_tests {
    #[test]
    fn bridged_names_are_trimmed_and_bounded_on_char_boundaries() {
        assert_eq!(super::bounded_name(" IKEA of Sweden\0"), "IKEA of Sweden");
        let long = "é".repeat(20);
        let cut = super::bounded_name(&long);
        assert!(cut.len() <= 32 && cut.chars().all(|c| c == 'é'));
        assert_eq!(super::bounded_name(""), "");
        assert_eq!(super::vendor_display("_TZ3000_qgwcxxws"), "Tuya");
        assert_eq!(super::vendor_display("innr"), "innr");
    }
}

#[cfg(test)]
mod version_tests {
    use ember_coordinator::interview_log::{AttributeResult, Entry, InterviewReport, Observation};

    fn report(attrs: &[(u8, u16, u8, &[u8])]) -> InterviewReport {
        InterviewReport {
            finished: true,
            entries: attrs
                .iter()
                .map(|&(endpoint, attribute, data_type, bytes)| Entry {
                    unix_ms: 0,
                    observation: Observation::Attribute {
                        sequence: 1,
                        endpoint,
                        cluster: 0,
                        attribute,
                        result: AttributeResult::Value { data_type, bytes: bytes.to_vec() },
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn versions_come_from_basic_and_prefer_the_functions_own_endpoint() {
        let r = report(&[
            (1, 1, 0x20, &[7]),
            (2, 1, 0x20, &[9]),
            (1, 3, 0x20, &[2]),
            (1, 6, 0x42, b"\x0a20230914AB"),
            (1, 0x4000, 0x42, b"\x052.0.1"),
        ]);
        let v = super::versions(&r, 2, "IKEA of Sweden", Some(0x117C));
        assert_eq!(v.software, Some(9));
        assert_eq!(v.hardware, Some(2));
        assert_eq!(v.software_string.as_deref(), Some("2.0.1"));
        assert_eq!(v.manufacturing_date.as_deref(), Some("20230914AB"));
        assert_eq!(v.vendor_id, Some(0x117C));
    }

    #[test]
    fn a_stack_or_tuya_manufacturer_code_is_no_vendor_id() {
        let r = report(&[(1, 6, 0x42, b"\x04NULL")]);
        assert_eq!(super::versions(&r, 1, "IKEA", Some(0x1002)).vendor_id, None);
        assert_eq!(super::versions(&r, 1, "_TZ3000_abc", Some(0x1141)).vendor_id, None);
        assert_eq!(super::versions(&r, 1, "_TZ3000_abc", Some(0x1234)).vendor_id, None);
        // A DateCode that is no date is left out.
        assert_eq!(super::versions(&r, 1, "IKEA", None).manufacturing_date, None);
    }
}
