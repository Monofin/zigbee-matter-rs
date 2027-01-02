//! The node's identity and the bridged endpoints, built from the bridge's
//! description of them.
use anyhow::{Context as _, Result, anyhow, bail};
use matter_api::{
    Accuracy, Battery, PowerMode, ThermostatCapabilities, ColorFeatures, CoverType, EndpointFeatures, Instance, Kind, Presentation, PrimaryCell, Technology,
};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use weft_im::engine::model::Endpoint;
use weft_im::model::cluster::{InstanceConfig, Privilege};
use weft_node::app::air_quality as aq;
use weft_node::app::boolean_state as bs;
use weft_node::app::smoke_co_alarm as sca;
use weft_node::app::valve;
use weft_node::app::door_lock as dl;
use weft_node::app::pump as pu;
use weft_node::app::closure_control as clc;
use weft_node::app::boolean_state_configuration as bsc;
use weft_node::app::mode_select as mode;
use weft_node::app::concentration as cm;
use weft_node::app::ui_configuration as ui;
use weft_node::app::color as cc;
use weft_node::app::level as lvl;
use weft_node::app::on_off as oo;
use weft_node::app::scenes;
use weft_node::app::soil;
use weft_node::app::fan_control as fc;
use weft_node::app::thermostat as th;
use weft_node::app::vendor;
use weft_node::app::window_covering as wc;
use weft_node::app::accuracy::{self as acc, measurement_type as mt};
use weft_node::app::electrical_energy as eem;
use weft_node::app::electrical_power as epm;
use weft_node::clusters::power_topology as pt;
use weft_node::app::identify::{self as idf, IdentifyType};
use weft_node::app::measurement::{self as ms, Measure};
use weft_node::app::occupancy as oc;
use weft_node::app::switch as sw;
use weft_node::app::Device;
use weft_node::clusters::bridged_device::{self as bd, BridgedInfo};
use weft_node::clusters::power_source as ps;
use weft_node::factory::{FactoryData, Provision, provision};
use weft_node::runtime::{Node, Store};
use weft_node::{Attestation, DeviceInfo};
use weft_onboarding::{CommissioningFlow, Discriminator, Passcode};

/// The CSA example attestation credentials for Vendor 0xFFF1, Product
/// 0x8001 (connectedhomeip credentials/examples), the same the bridge
/// presented on rs-matter. Public test material: a commissioner accepts them
/// only with development attestation allowed.
const DAC: &[u8] = include_bytes!("../creds/dac.der");
const PAI: &[u8] = include_bytes!("../creds/pai.der");
const DAC_KEY: &[u8] = include_bytes!("../creds/dac-key.raw");
const CD: &[u8] = include_bytes!("../creds/cd.der");
const VENDOR_ID: u16 = 0xFFF1;
const PRODUCT_ID: u16 = 0x8001;

/// Seconds from the Unix epoch to the Matter epoch, 2000-01-01.
pub(crate) const MATTER_EPOCH: u64 = 946_684_800;

pub const AGGREGATOR: (u32, u16) = (bd::AGGREGATOR, 2);
const BRIDGED_NODE: (u32, u16) = (bd::BRIDGED_NODE, 3);
const POWER_SOURCE: (u32, u16) = (ps::DEVICE_TYPE, 1);
/// Electrical Sensor (DEV 2.6).
const ELECTRICAL_SENSOR: (u32, u16) = (0x0510, 1);

/// The key of the Aggregator entity.
pub const AGGREGATOR_KEY: &[u8] = b"aggregator";

/// The key of the entity for bridged endpoint `ep`: the bridge's own
/// endpoint number, which stays the device's across restarts.
pub fn key(ep: u16) -> Vec<u8> {
    format!("ep/{ep}").into_bytes()
}

/// At most `n` bytes of `s`, cut at a character boundary.
fn fit(s: &str, n: usize) -> String {
    let mut end = s.len().min(n);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// The node's configuration on network interface `interface`.
pub fn config(interface: &str) -> weft_node::runtime::Config {
    let mut cfg = weft_node::runtime::Config::new(interface);
    // Every light, outlet and covering has a Groups cluster, which needs
    // four memberships per fabric, and a fabric may use half of them
    // (11.27.6.1): room for as many as the bridge can serve.
    let memberships = u16::try_from(8 * matter_api::MAX_BRIDGED_ENDPOINTS).unwrap_or(u16::MAX);
    cfg.group_limits.memberships = memberships;
    cfg.group_limits.mcast_addrs = memberships;
    // A Door Lock endpoint needs the Access Control Extension (DEV
    // 8.1.4); offered always, so a lock can be added while serving.
    cfg.acl_extension = true;
    // A thermostat can read a bridged sensor itself (docs/CONFIGURATION.md):
    // each holds its own subscription and needs View on the bridge. Room
    // for a house of them next to the usual controllers, as the rs-matter
    // build had: 64 subscriptions, 8 entries of 16 subjects per fabric.
    cfg.engine.subscriptions_per_fabric = SUBSCRIPTIONS_PER_FABRIC;
    cfg.root.minima.subscriptions_per_fabric = SUBSCRIPTIONS_PER_FABRIC as u16;
    // About 35 in the house today (Apple Home's hubs and phones, Home
    // Assistant, two sidecars, 15 thermostats); 64 as the rs-matter build.
    cfg.max_secure_sessions = 64;
    cfg.acl_limits = weft_im::acl::Limits {
        subjects_per_entry: 16,
        targets_per_entry: 8,
        entries_per_fabric: 8,
    };
    cfg
}

/// Subscriptions each fabric may hold.
const SUBSCRIPTIONS_PER_FABRIC: usize = 64;

/// The node's factory data: kept in `dir/factory.tlv`, made on the first
/// start from the instance's passcode and discriminator.
pub fn factory(settings: &Instance<'_>, dir: &Path) -> Result<FactoryData> {
    let path = dir.join("factory.tlv");
    match std::fs::read(&path) {
        Ok(raw) => {
            return FactoryData::decode(&raw)
                .map_err(|e| anyhow!("{}: {}", path.display(), e.0));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("{}", path.display())),
    }
    let data = make_factory(settings)?;
    write_private(&path, &data.encode())?;
    Ok(data)
}

/// New factory data for `settings`: identity, attestation and onboarding.
fn make_factory(settings: &Instance<'_>) -> Result<FactoryData> {
    let unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("the clock is before 1970")?
        .as_secs();
    let info = DeviceInfo {
        vendor_name: "zigbee-matter-rs".into(),
        vendor_id: VENDOR_ID,
        product_name: fit(settings.bridge_name, 32),
        product_id: PRODUCT_ID,
        hardware_version: 1,
        hardware_version_string: "1".into(),
        software_version: 1,
        software_version_string: env!("CARGO_PKG_VERSION").into(),
        manufacturing_date: Some("20221004".into()),
        part_number: None,
        product_url: None,
        product_label: None,
        serial_number: Some(fit(settings.instance_id, 32)),
        product_appearance: None,
        local_config: false,
        build_time: u32::try_from(unix.saturating_sub(MATTER_EPOCH)).unwrap_or(u32::MAX),
    };
    let attestation = Attestation {
        dac: DAC.to_vec(),
        pai: PAI.to_vec(),
        dac_key: weft_crypto::KeyPair::from_private_bytes(DAC_KEY)
            .map_err(|e| anyhow!("test DAC key: {e:?}"))?,
        certification_declaration: CD.to_vec(),
    };
    let passcode = Passcode::new(settings.passcode)
        .map_err(|e| anyhow!("passcode {}: {e:?}", settings.passcode))?;
    let discriminator = Discriminator::new(settings.discriminator)
        .map_err(|e| anyhow!("discriminator {}: {e:?}", settings.discriminator))?;
    let mut drbg = weft_crypto::Drbg::new(b"zigbee-matter weft-host factory");
    let (data, _) = provision(
        Provision {
            info,
            attestation,
            flow: CommissioningFlow::Standard,
            passcode: Some(passcode),
            discriminator: Some(discriminator),
            iterations: 1000,
            supported_fabrics: 5,
        },
        &mut drbg,
    )
    .map_err(|e| anyhow!("factory data: {}", e.0))?;
    Ok(data)
}

/// Exposes every endpoint on a node of its own, as serving would, and
/// fails naming each one the node refuses: a configuration the Matter side
/// cannot serve fails before the radio is handed over.
pub fn check_served(
    settings: &Instance<'_>,
    kinds: &std::collections::BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
) -> Result<()> {
    let store = weft_node::runtime::MemoryStore::default();
    let mut node = Node::new(make_factory(settings)?, config("lo"), store, None, std::time::Instant::now())
        .map_err(|e| anyhow!("Matter node: {e}"))?;
    expose_all(&mut node, settings.instance_id, kinds, features)
}

/// Exposes the aggregator and every endpoint on `node`, and fails naming
/// each endpoint the node refuses.
fn expose_all<St: Store>(
    node: &mut Node<St>,
    instance_id: &str,
    kinds: &std::collections::BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
) -> Result<()> {
    let now = std::time::Instant::now();
    let aggregator = Endpoint {
        device_types: vec![AGGREGATOR],
        full_family: true,
        ..Default::default()
    };
    let parent = node
        .expose(AGGREGATOR_KEY, aggregator, now)
        .map_err(|e| anyhow!("aggregator: {e:?}"))?;
    let mut refused = Vec::new();
    for (&ep, &kind) in kinds {
        let r = endpoint(node, parent, ep, kind, features, instance_id)
            .and_then(|e| node.expose(&key(ep), e, now).map_err(|e| anyhow!("{e:?}")));
        if let Err(e) = r {
            refused.push(format!("endpoint {ep} ({kind:?}): {e:#}"));
        }
    }
    anyhow::ensure!(
        refused.is_empty(),
        "endpoints the Matter side cannot serve:\n  {}",
        refused.join("\n  ")
    );
    Ok(())
}

fn write_private(p: &Path, b: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = p.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("{}", tmp.display()))?;
    f.write_all(b)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, p).with_context(|| format!("{}", p.display()))?;
    Ok(())
}

/// The Identify cluster of a light or outlet `ep`: its presentation, and
/// TriggerEffect when the device shows effects. An endpoint identified on
/// the bridge itself has no physical presentation.
fn identify(ep: u16, features: &EndpointFeatures) -> idf::Config {
    let identify_type = if features.local_identify.contains(&ep) {
        IdentifyType::None
    } else {
        match features.identification.get(&ep) {
            None => IdentifyType::None,
            Some(Presentation::LightOutput) => IdentifyType::LightOutput,
            Some(Presentation::VisibleIndicator) => IdentifyType::VisibleIndicator,
            Some(Presentation::AudibleBeep) => IdentifyType::AudibleBeep,
            Some(Presentation::Display) => IdentifyType::Display,
            Some(Presentation::Actuator) => IdentifyType::Actuator,
        }
    };
    // TriggerEffect is mandatory on lights and plug-in units. The device
    // runs it, or identifies for its length (the bridge emulates it); with
    // no physical presentation there is nothing to show.
    let physical = identify_type != IdentifyType::None;
    idf::Config {
        identify_type,
        trigger_effect: features.identification_effects.contains(&ep) || !physical,
    }
}

/// The Level Control of a dimmable endpoint: 1 to 254, its level unknown
/// until the device reports it. The bridge's devices fade at their own
/// rate, so there are no transition-time attributes.
fn level(lighting: bool) -> lvl::Config {
    lvl::Config {
        features: lvl::feature::OO | if lighting { lvl::feature::LT } else { 0 },
        min: 1,
        max: 254,
        level: None,
        transitions: false,
    }
}

/// The Color Control of a color light with these capabilities. There is no
/// color loop, and the primaries are unknown.
fn color(c: ColorFeatures) -> cc::Config {
    let mut features = 0;
    if c.hue_saturation {
        features |= cc::feature::HS;
    }
    if c.enhanced_hue {
        features |= cc::feature::EHUE;
    }
    if c.xy {
        features |= cc::feature::XY;
    }
    let mut config = match c.temperature {
        Some(t) => cc::Config::color_temperature(t.min_mireds, t.max_mireds),
        None => cc::Config {
            temperatures: None,
            ..cc::Config::extended_color()
        },
    };
    config.features = features | if c.temperature.is_some() { cc::feature::CT } else { 0 };
    config.primaries = None;
    config.mode = if c.temperature.is_some() {
        cc::mode::CT
    } else if c.xy {
        cc::mode::XY
    } else if c.enhanced_hue {
        cc::mode::EHS
    } else {
        cc::mode::HS
    };
    config
}

/// The Window Covering of a position-aware covering of type `t`: the axes
/// the type moves, each position aware, and the Mode bits the device
/// takes (all four when its interview did not narrow them).
fn cover(t: CoverType, modes: Option<u8>) -> wc::Config {
    let features = if t.combined() {
        wc::feature::LF | wc::feature::PA_LF | wc::feature::TL | wc::feature::PA_TL
    } else if t.tilt() {
        wc::feature::TL | wc::feature::PA_TL
    } else {
        wc::feature::LF | wc::feature::PA_LF
    };
    wc::Config {
        features,
        covering_type: t as u8,
        end_product_type: wc::end_product_type::UNKNOWN,
        modes: modes.unwrap_or(0x0F),
        percentages: true,
        actuations: false,
        safety_status: false,
        encoder: false,
    }
}

/// The Soil Measurement limits of a sensor whose accuracy is `a`: whole
/// percents, its absolute error stated relative to the full range.
fn soil(a: Accuracy) -> Result<soil::Config> {
    let span = u64::try_from(a.maximum.max(1)).unwrap_or(100);
    let (Ok(min), Ok(max)) = (u8::try_from(a.minimum), u8::try_from(a.maximum)) else {
        bail!("soil moisture limits {a:?} are not percents");
    };
    let percent_max = u16::try_from(a.fixed_max.saturating_mul(10_000).div_ceil(span))
        .ok()
        .filter(|p| *p <= 1000)
        .with_context(|| format!("soil moisture accuracy {a:?} is beyond 10%"))?;
    Ok(soil::Config { min, max, percent_max, measured: true })
}

/// What endpoint `ep` of `kind` is on Matter: its application device type
/// and the device behind it.
/// A measurement accuracy from the instrument's calibration: one range,
/// within a fixed amount of the true value.
fn accuracy(measurement_type: u16, a: Accuracy) -> acc::Accuracy {
    acc::Accuracy {
        measurement_type,
        measured: true,
        min: a.minimum,
        max: a.maximum,
        ranges: vec![acc::AccuracyRange::fixed(a.minimum, a.maximum, a.fixed_max)],
    }
}

/// The MeasurementType of an Electrical Power Measurement attribute.
fn power_measurement(attribute: u32) -> Option<u16> {
    Some(match attribute {
        4 => mt::VOLTAGE,
        5 => mt::ACTIVE_CURRENT,
        8 => mt::ACTIVE_POWER,
        9 => mt::REACTIVE_POWER,
        10 => mt::APPARENT_POWER,
        11 => mt::RMS_VOLTAGE,
        12 => mt::RMS_CURRENT,
        14 => mt::FREQUENCY,
        17 => mt::POWER_FACTOR,
        _ => return None,
    })
}

/// The Electrical Power and Electrical Energy Measurement clusters of a
/// metered endpoint, from its calibrations: power, voltage and current in
/// the supply's mode, cumulative energy imported or exported.
fn electrical(ep: u16, f: &EndpointFeatures) -> Result<(Option<epm::Config>, Option<eem::Config>)> {
    let Some(meters) = f.meters.get(&ep) else {
        anyhow::ensure!(!f.voltages.contains_key(&ep), "voltage without a power meter");
        return Ok((None, None));
    };
    let mut power: Vec<acc::Accuracy> = Vec::new();
    for (&(cluster, attribute), &a) in meters.iter().filter(|m| m.0.0 == 0x90) {
        let t = power_measurement(attribute)
            .with_context(|| format!("electrical attribute {cluster:#06x}/{attribute:#06x}"))?;
        power.push(accuracy(t, a));
    }
    if let Some(&a) = f.voltages.get(&ep)
        && !meters.contains_key(&(0x90, 4))
    {
        power.push(accuracy(mt::VOLTAGE, a));
    }
    let dc = f.power_modes.get(&ep) == Some(&PowerMode::Dc);
    let power = (!power.is_empty()).then(|| epm::Config {
        direct: dc,
        alternating: !dc,
        polyphase: false,
        harmonics: false,
        power_quality: false,
        accuracy: power,
        ranges: false,
    });
    let (imported, exported) = (meters.get(&(0x91, 1)), meters.get(&(0x91, 2)));
    let energy = match imported.or(exported) {
        None => None,
        Some(&a) => {
            anyhow::ensure!(
                imported.is_none() || exported.is_none() || imported == exported,
                "imported and exported energy share one accuracy"
            );
            Some(eem::Config {
                imported: imported.is_some(),
                exported: exported.is_some(),
                cumulative: true,
                periodic: false,
                reset: false,
                accuracy: accuracy(mt::ELECTRICAL_ENERGY, a),
            })
        }
    };
    Ok((power, energy))
}

/// An occupancy sensor of technology `t`. A radar's own hold timer is
/// HoldTime, which a controller sets on the sensor.
fn occupancy(t: Technology, radar: Option<matter_api::radar::Settings>) -> oc::Config {
    let mut c = oc::Config::new(match t {
        Technology::Radar => oc::feature::RAD,
        Technology::Pir => oc::feature::PIR,
        Technology::Ultrasonic => oc::feature::US,
        Technology::PirAndUltrasonic => oc::feature::PIR | oc::feature::US,
        Technology::PhysicalContact => oc::feature::PHY,
    });
    c.hold = radar.and_then(|r| r.hold_time).map(|h| oc::HoldLimits {
        min: h.minimum,
        max: h.maximum,
        default: h.default,
    });
    c
}

/// A Concentration Measurement in the unit the back end gives: parts per
/// million for gases (ZCL's fraction), micrograms per cubic metre for
/// particles. Zigbee gives no range the Matter side could trust.
fn concentration(s: matter_api::AirSubstance) -> cm::Config {
    use matter_api::AirSubstance::Pm25Mass;
    let unit = if s == Pm25Mass { cm::unit::UGM3 } else { cm::unit::PPM };
    cm::Config::numeric(
        s.cluster(),
        cm::Numeric { min: None, max: None, ..cm::Numeric::new(unit, 0.0, 0.0) },
    )
}

/// A thermostat with the capabilities its interview established. The
/// device runs the heating and cooling; the node keeps the settings' rules
/// and hands each change to the device.
fn thermostat(c: ThermostatCapabilities, deadband: Option<i8>) -> Result<th::Config> {
    use th::attr::*;
    let base = th::Config::heat_cool();
    let mut attributes = std::collections::BTreeSet::new();
    if c.heating.is_some() {
        attributes.extend([
            ABS_MIN_HEAT_SETPOINT_LIMIT,
            ABS_MAX_HEAT_SETPOINT_LIMIT,
            MIN_HEAT_SETPOINT_LIMIT,
            MAX_HEAT_SETPOINT_LIMIT,
        ]);
    }
    if c.cooling.is_some() {
        attributes.extend([
            ABS_MIN_COOL_SETPOINT_LIMIT,
            ABS_MAX_COOL_SETPOINT_LIMIT,
            MIN_COOL_SETPOINT_LIMIT,
            MAX_COOL_SETPOINT_LIMIT,
        ]);
    }
    if c.running_mode {
        attributes.insert(THERMOSTAT_RUNNING_MODE);
    }
    if c.running_state {
        attributes.insert(THERMOSTAT_RUNNING_STATE);
    }
    // The Zigbee thermostat calibrates its own LocalTemperature; the node
    // passes the writes on and shows what the device applied. PI demand is
    // deprecated in Matter 1.6.1; ThermostatRunningState carries it.
    let calibration = match c.calibration {
        Some(r) if r.valid() => {
            attributes.insert(LOCAL_TEMPERATURE_CALIBRATION);
            (r.minimum as i8, r.maximum as i8)
        }
        _ => (0, 0),
    };
    let limits = |l: Option<matter_api::HeatLimits>, d: (i16, i16)| {
        l.map(|l| (l.minimum, l.maximum)).unwrap_or(d)
    };
    Ok(th::Config {
        // HEAT, COOL, OCC and AUTO share their bits with ThermostatCapabilities.
        features: c.features(),
        attributes,
        control_sequence: c.control_sequence,
        system_mode: if c.heating.is_some() { th::mode::HEAT } else { th::mode::COOL },
        abs_heat: limits(c.heating, base.abs_heat),
        abs_cool: limits(c.cooling, base.abs_cool),
        deadband: if c.auto_mode {
            deadband.context("a thermostat with Auto needs its MinSetpointDeadBand")?
        } else {
            base.deadband
        },
        calibration,
        presets: None,
        schedules: None,
        max_suggestions: 0,
        calibrated_by_thing: true,
    })
}

/// The configuration cluster of a device with the fields of `mask` (see
/// docs/TUYA-DATAPOINTS.md). FeatureMap bit N is field N. Attribute N is the
/// field's reported value, unknown until the device reports it; a field that
/// is only an action has none. SetField needs Manage: a setting of the device
/// is not the operation of a light.
fn configuration(mask: u32) -> vendor::VendorCluster {
    use matter_api::configuration::{CLUSTER_ID, FIELDS, enabled};
    use vendor::{VendorAttribute, VendorCommand, VendorElements, VendorField, VendorKind, VendorType};
    let fields = || (0u32..).zip(FIELDS);
    let int64 = || VendorType::of(VendorKind::Int(8));
    vendor::VendorCluster {
        features: fields()
            .map(|(id, f)| vendor::VendorFeature {
                bit: id as u8,
                code: f.name.to_uppercase().replace('_', ""),
                name: f.name.into(),
            })
            .collect(),
        feature_map: mask,
        elements: VendorElements {
            attributes: fields()
                .filter(|&(id, f)| !f.action && enabled(mask, id))
                .map(|(id, f)| {
                    VendorAttribute::read_only(id, f.name, int64().nullable())
                        .value(weft_tlv::Value::Null)
                })
                .collect(),
            commands: vec![VendorCommand {
                privilege: Privilege::Manage,
                ..VendorCommand::new(
                    0,
                    "SetField",
                    vec![
                        VendorField::new(0, "Field", VendorType::of(VendorKind::UInt(4))),
                        VendorField::new(1, "Value", int64()),
                    ],
                )
            }],
            ..VendorElements::default()
        },
        ..vendor::VendorCluster::new(CLUSTER_ID, "DeviceConfiguration")
    }
}

/// SceneTableSize of a light or outlet. Matter asks for at least 16 (App
/// 1.4.8.1) and gives one fabric less than half (App 1.4.6), so 63 of these.
const SCENE_SLOTS: u16 = 128;

fn device(ep: u16, kind: Kind, features: &EndpointFeatures) -> Result<(Vec<(u32, u16)>, Device)> {
    let sensor = || {
        Device::new().with_identify(idf::Config {
            identify_type: IdentifyType::None,
            trigger_effect: false,
        })
    };
    let measurement = |m, min, max| sensor().with_measurement(ms::Config::new(m, min, max));
    let lighting = features.lighting.contains(&ep);
    // A light or outlet: its state is what the device reports, its commands
    // go to the device, and the device applies its own StartUp settings
    // when it is powered.
    let switched = || {
        Device::new()
            .with_identify(identify(ep, features))
            .with_groups(true)
            .with_on_off(oo::Config {
                features: if lighting { oo::feature::LT } else { 0 },
                on: false,
            })
            .with_scenes(scenes::Config {
                table_size: SCENE_SLOTS,
                ..Default::default()
            })
            .following_reports()
            .powered_by_application()
    };
    let (device_type, mut device) = match kind {
        Kind::Temperature => (
            (0x0302, 3),
            measurement(Measure::Temperature, None, None),
        ),
        Kind::Humidity => (
            (0x0307, 3),
            measurement(Measure::RelativeHumidity, None, None),
        ),
        Kind::Illuminance => ((0x0106, 4), measurement(Measure::Illuminance, None, None)),
        Kind::Pressure => ((0x0305, 3), measurement(Measure::Pressure, None, None)),
        Kind::Flow => ((0x0306, 3), measurement(Measure::Flow, None, None)),
        Kind::Contact => (
            (0x0015, 2),
            sensor().with_boolean_state(bs::Config::default()),
        ),
        // Water Leak Detector (DEV 7.13): StateChange events mandatory.
        Kind::WaterLeak => (
            (0x0043, 2),
            sensor().with_boolean_state(bs::Config {
                change_event: true,
                ..Default::default()
            }),
        ),
        // Smoke CO Alarm (DEV 7.9): the IAS zone's alarm, battery, trouble
        // and test bits, as the sensor reports them.
        Kind::SmokeAlarm | Kind::CoAlarm => (
            (0x0076, 2),
            sensor()
                .with_smoke_co_alarm(sca::Config::new(kind == Kind::SmokeAlarm, kind == Kind::CoAlarm))
                .following_reports(),
        ),
        // A radar's sensitivity is a Boolean State Configuration on the
        // same endpoint (DEV 7.3); the sensor reports the level it uses,
        // and a written level goes to it.
        Kind::Occupancy(t) => {
            let radar = features.radar.get(&ep).copied();
            let mut d = sensor().with_occupancy(occupancy(t, radar));
            if let Some(r) = radar {
                d = d
                    .with_boolean_state_configuration(bsc::Config {
                        trigger: bsc::Trigger::Occupied,
                        sensitivity: Some(bsc::Sensitivity {
                            levels: r.sensitivity_levels,
                            default: 0,
                            serve_default: false,
                        }),
                        ..bsc::Config::default()
                    })
                    .following_reports();
            }
            ((0x0107, 4), d)
        }
        // Generic Switch (DEV 6.6): the momentary features the bridge
        // served on rs-matter, MS|MSR|MSL|MSM.
        Kind::Button => (
            (0x000F, 3),
            sensor().with_switch(sw::Config::momentary(
                sw::feature::MSR | sw::feature::MSL | sw::feature::MSM,
            )),
        ),
        Kind::OnOffLight => ((0x0100, 4), switched()),
        Kind::DimmableLight => ((0x0101, 4), switched().with_level(level(lighting))),
        Kind::ColorTemperatureLight(limits) => (
            (0x010C, 5),
            switched()
                .with_level(level(lighting))
                .with_color(color(limits.into())),
        ),
        // The device type whose color features the lamp has: Extended Color
        // needs XY and ColorTemperature, Color Temperature Light needs
        // ColorTemperature; a lamp with neither is a Dimmable Light with
        // its color besides, as the bridge served it on rs-matter.
        Kind::ExtendedColorLight(c) => (
            match (c.xy, c.temperature.is_some()) {
                (true, true) => (0x010D, 5),
                (false, true) => (0x010C, 5),
                (_, false) => (0x0101, 4),
            },
            switched().with_level(level(lighting)).with_color(color(c)),
        ),
        Kind::Outlet => ((0x010A, 5), switched()),
        // Door Lock (DEV 8.1): the node grants remote Lock and Unlock and
        // keeps the operating mode; LockState and DoorState are what the
        // lock reports. Only Normal and NoRemoteLockUnlock, which the node
        // enforces itself, are offered: the lock's own modes are not
        // carried over.
        Kind::DoorLock => {
            let shape = features.door_locks.get(&ep).copied().ok_or_else(|| anyhow!("door lock {ep} without its shape"))?;
            (
                (0x000A, 4),
                Device::new()
                    .with_identify(identify(ep, features))
                    .with_door_lock(dl::Config {
                        supported_operating_modes: 0xFFF6,
                        door: shape.door.then_some(dl::Door { state: None, counters: false }),
                        ..dl::Config::new(shape.lock_type)
                    })
                    .following_reports(),
            )
        }
        // Closure (DEV 8.5): a barrier in discrete positions, whose
        // state is what it reports. Percentages would need a Closure
        // Panel endpoint beneath it.
        Kind::Barrier => (
            (0x0230, 1),
            Device::new()
                .with_identify(identify(ep, features))
                .with_closure_control(clc::Config::new(clc::feature::PS))
                .following_reports(),
        ),
        // Pump (DEV 5.5): On/Off and the pump's settings go to the pump,
        // its limits are what its interview read, its state what it
        // reports.
        Kind::Pump => {
            let p = features.pumps.get(&ep).copied().ok_or_else(|| anyhow!("pump {ep} without its shape"))?;
            let has = |f: u32| p.features & f != 0;
            fn range<T>(on: bool, (min, max): (Option<T>, Option<T>)) -> Option<pu::Range<T>> {
                on.then_some(pu::Range { min, max })
            }
            (
                (0x0303, 4),
                Device::new()
                    .with_identify(identify(ep, features))
                    .with_on_off(oo::Config { features: 0, on: false })
                    .with_pump(pu::Config {
                        max_pressure: p.max_pressure,
                        max_speed: p.max_speed,
                        max_flow: p.max_flow,
                        const_pressure: range(has(pu::feature::PRSCONST), p.const_pressure),
                        comp_pressure: range(has(pu::feature::PRSCOMP), p.comp_pressure),
                        const_speed: range(has(pu::feature::SPD), p.const_speed),
                        const_flow: range(has(pu::feature::FLW), p.const_flow),
                        const_temp: range(has(pu::feature::TEMP), p.const_temp),
                        pump_status: p.status,
                        speed: p.speed,
                        lifetime_running_hours: p.running_hours,
                        power: p.power,
                        lifetime_energy_consumed: p.energy,
                        ..{
                            let c = pu::Config::new(p.features);
                            pu::Config { control_mode: c.control_mode.filter(|_| p.control_mode), ..c }
                        }
                    })
                    .following_reports()
                    .powered_by_application(),
            )
        }
        // Water Valve (DEV 5.6): open and close go to the device's On/Off,
        // its state is what the device reports. A Zigbee valve reports no
        // faults, so ValveFault is left out and none blocks a move.
        Kind::WaterValve => (
            (0x0042, 1),
            Device::new()
                .with_identify(identify(ep, features))
                .with_valve(valve::Config {
                    valve_fault: false,
                    fault_event: false,
                    blocking_faults: 0,
                    ..valve::Config::new()
                })
                .following_reports(),
        ),
        // Window Covering (DEV 8.3): its moves go to the device, and its
        // position is what the device reports. Groups is mandatory on an
        // active (not sleepy) node.
        Kind::PositionAwareCover(t) => (
            (0x0202, 7),
            Device::new()
                .with_identify(identify(ep, features))
                .with_groups(true)
                .with_window_covering(cover(t, features.cover_mode_masks.get(&ep).copied()))
                .following_reports(),
        ),
        // Soil Sensor (DEV 7.14).
        Kind::SoilMoisture(a) => ((0x0045, 1), sensor().with_soil_measurement(soil(a)?)),
        Kind::DimmableOutlet => ((0x010B, 6), switched().with_level(level(lighting))),
        // Thermostat (DEV 9.1): Groups is mandatory on an active node.
        Kind::HeatThermostat(_) | Kind::Thermostat(_) => {
            let d = Device::new()
                .with_identify(identify(ep, features))
                .with_groups(true)
                .with_thermostat(thermostat(
                    ThermostatCapabilities::from_kind(kind).expect("thermostat kind"),
                    features.deadbands.get(&ep).copied(),
                )?)
                .following_reports();
            // Its display settings; the device's own replace these
            // starting values as it reports them.
            let d = match features.thermostat_ui.get(&ep) {
                Some(&visibility) => d.with_ui_configuration(ui::Config {
                    display_mode: 0,
                    keypad_lockout: 0,
                    // KeypadLockout is mandatory in the ZCL cluster too.
                    without_keypad_lockout: false,
                    schedule_visibility: visibility.then_some(0),
                }),
                None => d,
            };
            ((0x0301, 7), d)
        }
        // Electrical Sensor (DEV 2.6): its clusters come from the meters
        // below.
        Kind::AcActivePower(_)
        | Kind::AcVoltage(_)
        | Kind::ElectricalMeasurement(_)
        | Kind::CumulativeImportedEnergy(_)
        | Kind::CumulativeExportedEnergy(_) => (ELECTRICAL_SENSOR, Device::new()),
        // Fan (DEV 9.2): the Zigbee fan's modes; it has no speeds of its own.
        Kind::Fan(sequence) => (
            (0x002B, 5),
            Device::new()
                .with_identify(identify(ep, features))
                .with_groups(true)
                .with_fan_control(fc::Config::new(sequence.wire()))
                .following_reports(),
        ),
        // Air Quality Sensor (DEV 7.10). Zigbee has no overall rating, so
        // AirQuality stays Unknown; each gas the device measures is its own
        // Concentration Measurement.
        Kind::Air(first) => {
            let substances = features.concentrations.get(&ep).cloned().unwrap_or_else(|| vec![first]);
            let mut d = sensor().with_air_quality(aq::Config { features: 0 });
            for s in substances {
                d = d.with_concentration(concentration(s));
            }
            ((0x002C, 1), d)
        }
        // Mode Select (DEV 11.1): the device's modes, numbered by their
        // place in its list; it reports the one it is in.
        Kind::ModeSelect => {
            let d = features.modes.get(&ep).context("a mode select endpoint needs its modes")?;
            let labels: Vec<&str> = d.labels.iter().map(String::as_str).collect();
            (
                (0x0027, 1),
                Device::new()
                    .with_mode_select(mode::Config::new(&d.description, &labels))
                    .following_reports(),
            )
        }
        // The settings and diagnostics of a reviewed device, in a cluster of
        // the bridge's own: no device type has them, so the endpoint is a
        // Bridged Node and no more.
        Kind::DeviceConfiguration(mask) => (
            BRIDGED_NODE,
            Device::new().with_vendor_cluster(&configuration(mask)).following_reports(),
        ),
    };
    // A sensor that measures more than one quantity at one place: each
    // further measurement with its own device type.
    let mut types = vec![device_type];
    // A metered thing is an Electrical Sensor besides (DEV 2.6), with the
    // Power Topology the endpoint adds.
    let (power, energy) = electrical(ep, features)?;
    if power.is_some() || energy.is_some() {
        if device_type != ELECTRICAL_SENSOR {
            types.push(ELECTRICAL_SENSOR);
        }
        if let Some(c) = power {
            device = device.with_electrical_power(c);
        }
        if let Some(c) = energy {
            device = device.with_electrical_energy(c);
        }
    } else if device_type == ELECTRICAL_SENSOR {
        bail!("electrical sensor without a calibrated meter");
    }
    let extra = features.measurements.get(&ep).into_iter().flatten();
    for &cluster in extra.filter(|&&c| c != kind.cluster()) {
        let (measure, device_type) = match cluster {
            0x0400 => (Measure::Illuminance, (0x0106, 4)),
            0x0402 => (Measure::Temperature, (0x0302, 3)),
            0x0403 => (Measure::Pressure, (0x0305, 3)),
            0x0404 => (Measure::Flow, (0x0306, 3)),
            0x0405 => (Measure::RelativeHumidity, (0x0307, 3)),
            c => bail!("measurement cluster {c:#06x} is not served on Weft"),
        };
        device = device.with_measurement(ms::Config::new(measure, None, None));
        types.push(device_type);
    }
    Ok((types, device))
}

/// The power source of a battery-powered device (11.7; DEV 2.5.3).
fn battery_cluster(b: Battery) -> Result<weft_im::engine::model::Cluster> {
    let mut ic = InstanceConfig {
        feature_map: ps::feature::BAT,
        ..Default::default()
    };
    if b.cell != PrimaryCell::Unspecified {
        ic.feature_map |= ps::feature::REPLC;
    }
    if b.percentage {
        ic.attributes.insert(ps::attr::BAT_PERCENT_REMAINING);
    }
    if b.voltage {
        ic.attributes.insert(ps::attr::BAT_VOLTAGE);
    }
    if common_designation(b.cell).is_some() {
        ic.attributes.insert(ps::attr::BAT_COMMON_DESIGNATION);
    }
    ps::cluster(&ic).map_err(|e| anyhow!("power source: {e:?}"))
}

/// BatCommonDesignationEnum (Core 11.7.6.6).
fn common_designation(c: PrimaryCell) -> Option<u64> {
    Some(match c {
        PrimaryCell::Unspecified => return None,
        PrimaryCell::Aaa => 0x01,
        PrimaryCell::Aa => 0x02,
        PrimaryCell::C => 0x03,
        PrimaryCell::D => 0x04,
        PrimaryCell::Cr123a => 0x1D,
        PrimaryCell::Cr2 => 0x1E,
    })
}

/// The speed, as a percent, a fan that has only modes runs at in `mode`:
/// each of its speeds an equal share, highest at 100.
pub fn fan_percent(sequence: matter_api::FanSequence, mode: u8) -> Option<u8> {
    use matter_api::FanSequence::*;
    let speeds: &[u8] = match sequence {
        LowMediumHigh | LowMediumHighAuto => &[1, 2, 3],
        LowHigh | LowHighAuto => &[1, 3],
        OnAuto => &[3],
    };
    match mode {
        0 => Some(0),
        m => speeds
            .iter()
            .position(|s| *s == m)
            .map(|i| (100 * (i + 1) / speeds.len()) as u8),
    }
}

/// The Power Source values that describe the device's supply, for its
/// endpoint `number` on the node. Each bridged endpoint stands for a device
/// of its own, and its supply powers that alone: an empty EndpointList would
/// say it powers the whole node (Core 9.12.2.3, 11.7.7.32).
pub fn power_values(features: &EndpointFeatures, ep: u16, number: u16) -> Vec<(u32, weft_tlv::Value)> {
    use weft_tlv::{Element, Value};
    let mut v = match (features.batteries.get(&ep), features.wired.get(&ep)) {
        (Some(&b), _) => battery_values(b),
        (None, Some(&ac)) => wired_values(ac),
        _ => return Vec::new(),
    };
    let powered = Element::anonymous(Value::Unsigned(number.into()));
    v.push((ps::attr::ENDPOINT_LIST, Value::Array(vec![powered])));
    v
}

/// The Power Source values of a wired device: active, mains or DC.
fn wired_values(ac: bool) -> Vec<(u32, weft_tlv::Value)> {
    use weft_tlv::Value;
    vec![
        (ps::attr::STATUS, Value::Unsigned(1)),
        (ps::attr::DESCRIPTION, Value::Utf8(if ac { "Mains" } else { "DC supply" }.into())),
        (ps::attr::WIRED_CURRENT_TYPE, Value::Unsigned(if ac { 0 } else { 1 })),
    ]
}

/// The Power Source values that describe the battery itself: its role as
/// the device's Basic PowerSource gives it (Unspecified when the device has
/// not said), and a known cell is user-replaceable, of this kind and count.
fn battery_values(b: Battery) -> Vec<(u32, weft_tlv::Value)> {
    use weft_tlv::Value;
    let mut v = vec![
        (ps::attr::STATUS, Value::Unsigned(b.status.value().into())),
        (ps::attr::DESCRIPTION, Value::Utf8(b.cell.description().into())),
    ];
    if let Some(d) = common_designation(b.cell) {
        v.extend([
            (ps::attr::BAT_REPLACEABILITY, Value::Unsigned(2)),
            (ps::attr::BAT_REPLACEMENT_DESCRIPTION, Value::Utf8(b.cell.description().into())),
            (ps::attr::BAT_QUANTITY, Value::Unsigned(b.quantity.into())),
            (ps::attr::BAT_COMMON_DESIGNATION, Value::Unsigned(d)),
        ]);
    }
    v
}

fn types_metered(e: &Endpoint) -> bool {
    e.device_types.contains(&ELECTRICAL_SENSOR)
}

/// Bridged endpoint `ep` of `kind`, below the Aggregator at `parent`.
pub fn endpoint<St: Store>(
    node: &Node<St>,
    parent: u16,
    ep: u16,
    kind: Kind,
    features: &EndpointFeatures,
    instance_id: &str,
) -> Result<Endpoint> {
    let (device_types, device) = device(ep, kind, features)?;
    let (_, clusters) = node
        .device(device)
        .map_err(|e| anyhow!("endpoint {ep}: {e:?}"))?;
    // The device's own type leads the list and Bridged Node follows, as
    // the rs-matter bridge served them: Apple Home showed every bridged
    // device as a generic accessory when Bridged Node came first.
    let mut device_types = device_types;
    if !device_types.contains(&BRIDGED_NODE) {
        device_types.push(BRIDGED_NODE);
    }
    let mut e = Endpoint {
        device_types,
        parent,
        ..Default::default()
    };
    e.clusters.extend(clusters);
    // A Closure says what it closes (DEV 8.5): a ZCL barrier, a Barrier.
    if kind == Kind::Barrier {
        e.tags.push(weft_im::model::common::SemanticTag {
            mfg_code: None,
            namespace: 0x44,
            tag: 0x02,
            label: None,
        });
    }
    // Power Topology (Core 11.8) with TreeTopology: the meters measure
    // the thing on this endpoint.
    if types_metered(&e) {
        e.clusters.insert(
            pt::ID,
            pt::cluster(pt::feature::TREE, Vec::new()).map_err(|e| anyhow!("power topology: {e:?}"))?,
        );
    }
    if let Some(&b) = features.batteries.get(&ep) {
        e.device_types.push(POWER_SOURCE);
        e.clusters.insert(ps::ID, battery_cluster(b)?);
    } else if features.wired.contains_key(&ep) {
        e.device_types.push(POWER_SOURCE);
        let ic = InstanceConfig { feature_map: ps::feature::WIRED, ..Default::default() };
        e.clusters
            .insert(ps::ID, ps::cluster(&ic).map_err(|e| anyhow!("power source: {e:?}"))?);
    }
    let (vendor, product) = features
        .names
        .get(&ep)
        .map(|(v, p)| (Some(fit(v, 32)), Some(fit(p, 32))))
        .unwrap_or_default();
    let minimal = features.minimal_basic.contains(&ep);
    let unique_id = features.unique_ids.get(&ep).cloned().unwrap_or_else(|| {
        let id: String = instance_id.chars().take(28).collect();
        format!("{id}-{ep:x}")
    });
    let versions = features.versions.get(&ep).cloned().unwrap_or_default();
    let info = BridgedInfo {
        vendor_id: versions.vendor_id.filter(|_| !minimal),
        software_version: versions.software.filter(|_| !minimal),
        software_version_string: versions.software_string.filter(|_| !minimal),
        hardware_version: versions.hardware.filter(|_| !minimal),
        manufacturing_date: versions.manufacturing_date.filter(|_| !minimal),
        vendor_name: vendor.filter(|_| !minimal),
        product_name: product.filter(|_| !minimal),
        node_label: features.labels.get(&ep).map(|l| fit(l, 32)).filter(|_| !minimal),
        serial_number: features.serials.get(&ep).map(|s| fit(s, 32)).filter(|_| !minimal),
        unique_id: Some(fit(&unique_id, 32)),
        configuration_version: true,
        // Every bridged endpoint starts reachable: the bridge marks it
        // unreachable only on a membership event or a failed delivery.
        reachable: true,
        ..Default::default()
    };
    e.clusters
        .insert(bd::ID, bd::cluster(info).map_err(|e| anyhow!("{e:?}"))?);
    Ok(e)
}

/// What controllers cache about endpoint `ep`: its device types, and each
/// cluster with its feature map and attributes.
pub fn shape(ep: u16, kind: Kind, features: &EndpointFeatures) -> Result<String> {
    let mut out = String::new();
    let (device_type, _) = device(ep, kind, features)?;
    let device_type = &device_type;
    out.push_str(&format!("{ep}:{device_type:?}:{kind:?}"));
    if kind.supports_scenes() {
        out.push_str(&format!(
            ";lighting:{};identify:{:?}",
            features.lighting.contains(&ep),
            identify(ep, features),
        ));
    }
    if let Some(b) = features.batteries.get(&ep) {
        out.push_str(&format!(";battery:{:?}", (b.cell, b.voltage, b.percentage)));
    }
    Ok(out)
}

/// Checks the restored fabric directory `root`: its Weft node state must
/// decode, and a node restored from it must take every endpoint with the
/// features the bridge serves it with. Writes nothing. Returns the number of
/// commissioned fabrics.
pub fn verify_restored_state(
    root: &Path,
    instance_id: &str,
    kinds: &std::collections::BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
) -> Result<usize> {
    use std::os::unix::fs::PermissionsExt;
    // The state directory above keeps others out, whatever the mode of the
    // directories in it: bridges before this check made `fabrics` with the
    // process's umask.
    let above = root.parent().context("the fabric directory has no state directory")?;
    anyhow::ensure!(
        std::fs::symlink_metadata(root)?.is_dir(),
        "restored fabric directory must be a directory"
    );
    anyhow::ensure!(
        std::fs::metadata(above)?.permissions().mode() & 0o077 == 0,
        "restored state directory must be private"
    );
    let dir = root.join("weft");
    let raw = std::fs::read(dir.join("factory.tlv")).context("weft/factory.tlv")?;
    let factory = FactoryData::decode(&raw).map_err(|e| anyhow!("factory data: {}", e.0))?;
    // A node keeps its state from its first start: without it, this one
    // would come up with no fabrics.
    let state = std::fs::read(dir.join("state.tlv")).context(
        "weft/state.tlv: the backup is incomplete, or is of an instance that never served Matter",
    )?;
    let store = weft_node::runtime::MemoryStore::default();
    *store.0.lock().expect("store lock") = Some(state);
    let mut node = Node::new(
        factory,
        config("lo"),
        store,
        None,
        std::time::Instant::now(),
    )
    .map_err(|e| anyhow!("restored node state: {e}"))?;
    expose_all(&mut node, instance_id, kinds, features)?;
    Ok(node.core().fabrics.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The device's own type leads its DeviceTypeList, then Bridged Node,
    /// then Power Source: Apple Home took a list led by Bridged Node for a
    /// generic accessory.
    #[test]
    fn the_device_type_leads_the_list() {
        let mut features = EndpointFeatures::default();
        features.batteries.insert(3, Battery::reported_percentage());
        let ((node, parent), id) = (test_node(), "0123456789abcdef0123456789abcdef");
        let light = endpoint(&node, parent, 2, Kind::OnOffLight, &features, id).unwrap();
        assert_eq!(light.device_types.last(), Some(&BRIDGED_NODE));
        assert_ne!(light.device_types[0], BRIDGED_NODE);
        let sensor = endpoint(&node, parent, 3, Kind::Temperature, &features, id).unwrap();
        assert_eq!(sensor.device_types[0].0, 0x0302);
        assert_eq!(&sensor.device_types[1..], &[BRIDGED_NODE, POWER_SOURCE]);
        // No device type has a device's settings.
        let settings = endpoint(&node, parent, 4, Kind::DeviceConfiguration(7), &features, id).unwrap();
        assert_eq!(settings.device_types, [BRIDGED_NODE]);
    }

    fn test_node() -> (Node<weft_node::runtime::MemoryStore>, u16) {
        let dir = std::env::temp_dir().join(format!("weft-host-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: std::time::Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let factory = factory(&settings, &dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let mut node = Node::new(
            factory,
            config("lo"),
            weft_node::runtime::MemoryStore::default(),
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        let aggregator = Endpoint { device_types: vec![AGGREGATOR], full_family: true, ..Default::default() };
        let parent = node.expose(AGGREGATOR_KEY, aggregator, std::time::Instant::now()).unwrap();
        (node, parent)
    }

    /// Exposes each kind on a node, as the bridge would, and returns the
    /// ones the node refused.
    fn refused(kinds: &[(u16, Kind)], features: &EndpointFeatures) -> Vec<String> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("weft-host-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: std::time::Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let factory = factory(&settings, &dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let store = weft_node::runtime::MemoryStore::default();
        let mut node = Node::new(
            factory,
            config("lo"),
            store,
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        let aggregator = Endpoint {
            device_types: vec![AGGREGATOR],
            full_family: true,
            ..Default::default()
        };
        let parent = node.expose(AGGREGATOR_KEY, aggregator, std::time::Instant::now()).unwrap();
        let mut out = Vec::new();
        for &(ep, kind) in kinds {
            let r = endpoint(&node, parent, ep, kind, features, settings.instance_id)
                .and_then(|e| {
                    node.expose(&key(ep), e, std::time::Instant::now())
                        .map_err(|e| anyhow!("{e:?}"))
                })
                .and_then(|n| {
                    for (a, v) in power_values(features, ep, n) {
                        node.set_power_source(&key(ep), a, v, std::time::Instant::now())
                            .map_err(|e| anyhow!("power source {a:#06x}: {e:?}"))?;
                    }
                    Ok(())
                });
            if let Err(e) = r {
                out.push(format!("{ep} {kind:?}: {e:#}"));
            }
        }
        out
    }

    // Core 9.12.2.3, 11.7.7.32: a bridged device's supply names the
    // endpoints it powers; an empty list would claim the whole node.
    #[test]
    fn a_supply_powers_its_own_device() {
        use weft_tlv::{Element, Value};
        let mut features = EndpointFeatures::default();
        features.batteries.insert(2, Battery::reported_percentage());
        features.wired.insert(4, true);
        for (ep, number) in [(2, 7), (4, 9)] {
            let values = power_values(&features, ep, number);
            let list = values.iter().find(|(a, _)| *a == ps::attr::ENDPOINT_LIST).map(|(_, v)| v);
            let own = Value::Array(vec![Element::anonymous(Value::Unsigned(number.into()))]);
            assert_eq!(list, Some(&own), "endpoint {ep}");
        }
        assert!(power_values(&features, 3, 8).is_empty());
    }

    #[test]
    fn serves_the_bridge_kinds() {
        let mut features = EndpointFeatures::default();
        for ep in 2..=7 {
            features.lighting.insert(ep);
            features.identification.insert(ep, Presentation::LightOutput);
            features.identification_effects.insert(ep);
        }
        features.identification.insert(9, Presentation::Actuator);
        let limits = matter_api::ColorLimits { min_mireds: 153, max_mireds: 454 };
        let kinds = [
            (2, Kind::OnOffLight),
            (3, Kind::DimmableLight),
            (4, Kind::ColorTemperatureLight(limits)),
            (
                5,
                Kind::ExtendedColorLight(ColorFeatures {
                    hue_saturation: true,
                    enhanced_hue: true,
                    xy: true,
                    temperature: Some(limits),
                    startup_temperature: true,
                }),
            ),
            (6, Kind::Outlet),
            (7, Kind::DimmableOutlet),
            (8, Kind::SoilMoisture(Accuracy { minimum: 0, maximum: 100, fixed_max: 5 })),
            (9, Kind::PositionAwareCover(CoverType::Drapery)),
            (10, Kind::WaterLeak),
            (11, Kind::Button),
            (12, Kind::Air(matter_api::AirSubstance::CarbonDioxide)),
            (13, Kind::Air(matter_api::AirSubstance::Pm25Mass)),
            (14, Kind::ModeSelect),
            (15, Kind::Occupancy(Technology::Radar)),
        ];
        features.radar.insert(
            15,
            matter_api::radar::Settings {
                sensitivity_levels: 3,
                hold_time: Some(matter_api::radar::HoldLimits { minimum: 1, maximum: 1800, default: 30 }),
            },
        );
        features.modes.insert(
            14,
            matter_api::modes::Definition {
                description: "Power-on behaviour".into(),
                labels: vec!["Off".into(), "On".into(), "Previous".into()],
            },
        );
        use matter_api::AirSubstance::*;
        features.concentrations.insert(
            12,
            vec![CarbonMonoxide, CarbonDioxide, NitrogenDioxide, Ozone, Formaldehyde],
        );
        let _: BTreeMap<u16, Kind> = kinds.into_iter().collect();
        assert_eq!(refused(&kinds, &features), Vec::<String>::new());
    }

    #[test]
    fn roller_shades() {
        let features = EndpointFeatures::default();
        let kinds = [
            (2, Kind::PositionAwareCover(CoverType::RollerShade)),
            (3, Kind::PositionAwareCover(CoverType::TiltBlindLiftAndTilt)),
            (4, Kind::PositionAwareCover(CoverType::Shutter)),
        ];
        assert_eq!(refused(&kinds, &features), Vec::<String>::new());
    }

    #[test]
    fn batteries() {
        let mut features = EndpointFeatures::default();
        features.batteries.insert(
            2,
            Battery { cell: PrimaryCell::Cr2, quantity: 1, voltage: true, percentage: true, status: matter_api::SourceStatus::Active },
        );
        features.batteries.insert(3, Battery::reported_percentage());
        // With what the device says of its make and versions.
        features.versions.insert(
            2,
            matter_api::Versions {
                vendor_id: Some(0x117C),
                software: Some(32),
                software_string: Some("2.4.5".into()),
                hardware: Some(1),
                manufacturing_date: Some("20240115".into()),
            },
        );
        features.wired.insert(4, true);
        features.lighting.insert(4);
        let kinds = [(2, Kind::Contact), (3, Kind::Temperature), (4, Kind::OnOffLight)];
        assert_eq!(refused(&kinds, &features), Vec::<String>::new());
        // Smoke and CO alarms, on a node with a power source (DEV 7.9.4).
        features.batteries.insert(5, Battery::reported_percentage());
        let kinds = [
            (4, Kind::OnOffLight),
            (5, Kind::SmokeAlarm),
            (6, Kind::CoAlarm),
            (7, Kind::WaterValve),
            (8, Kind::DoorLock),
            (9, Kind::Pump),
            (10, Kind::Barrier),
        ];
        features.door_locks.insert(8, matter_api::DoorLock { lock_type: 0, door: true });
        features.pumps.insert(
            9,
            matter_api::Pump {
                features: 1 << 3,
                max_speed: Some(3000),
                const_speed: (Some(500), None),
                status: true,
                control_mode: true,
                ..Default::default()
            },
        );
        assert_eq!(refused(&kinds, &features), Vec::<String>::new());
    }

    #[test]
    fn thermostats() {
        let heat = matter_api::HeatLimits { minimum: 500, maximum: 3000 };
        let cool = matter_api::HeatLimits { minimum: 1600, maximum: 3200 };
        let full = ThermostatCapabilities {
            control_sequence: 4,
            heating: Some(heat),
            cooling: Some(cool),
            occupancy: true,
            auto_mode: true,
            calibration: Some(matter_api::CalibrationRange { minimum: -25, maximum: 25 }),
            running_mode: true,
            running_state: true,
            heating_demand: false,
            cooling_demand: false,
        };
        let mut features = EndpointFeatures::default();
        features.deadbands.insert(3, 20);
        features.thermostat_ui.insert(2, false);
        features.thermostat_ui.insert(3, true);
        let kinds = [
            (2, Kind::HeatThermostat(heat)),
            (3, Kind::Thermostat(full)),
            (4, Kind::Fan(matter_api::FanSequence::LowMediumHighAuto)),
            (5, Kind::Fan(matter_api::FanSequence::OnAuto)),
        ];
        assert_eq!(refused(&kinds, &features), Vec::<String>::new());
        // Auto without the device's deadband is refused, not guessed.
        assert_eq!(refused(&[(3, Kind::Thermostat(full))], &EndpointFeatures::default()).len(), 1);
    }

    #[test]
    fn meters() {
        let a = |minimum, maximum, fixed_max| Accuracy { minimum, maximum, fixed_max };
        let mut features = EndpointFeatures::default();
        // The back end gives every outlet the Lighting feature.
        features.lighting.insert(2);
        let plug = features.meters.entry(2).or_default();
        plug.insert((0x90, 8), a(0, 3_680_000, 1_000));
        plug.insert((0x90, 5), a(0, 16_000, 10));
        plug.insert((0x91, 1), a(0, 1 << 40, 1_000));
        features.voltages.insert(2, a(0, 260_000, 1_000));
        features.meters.entry(3).or_default().insert((0x90, 8), a(0, 100_000, 100));
        features.power_modes.insert(3, PowerMode::Dc);
        features.meters.entry(4).or_default().insert((0x91, 2), a(0, 1 << 40, 1_000));
        let kinds = [
            (2, Kind::Outlet),
            (3, Kind::AcActivePower(a(0, 100_000, 100))),
            (4, Kind::CumulativeExportedEnergy(a(0, 1 << 40, 1_000))),
        ];
        assert_eq!(refused(&kinds, &features), Vec::<String>::new());
        // No meter, no Electrical Sensor.
        let bare = [(5, Kind::AcActivePower(a(0, 100, 1)))];
        assert_eq!(refused(&bare, &EndpointFeatures::default()).len(), 1);
    }

    /// A backup of an instance as the bridge leaves it, with the kinds that
    /// need their features, is good whatever the mode of `fabrics`; one
    /// that lost or damaged its node state, or that others can read, is not.
    #[test]
    fn a_restored_instance_is_checked_as_it_is_served() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let state = tempfile::tempdir().unwrap();
        mode(state.path(), 0o700);
        let fabrics = state.path().join("fabrics");
        let dir = fabrics.join("weft");
        std::fs::create_dir_all(&dir).unwrap();
        mode(&fabrics, 0o755);
        let id = "0123456789abcdef0123456789abcdef";
        let settings = Instance {
            instance_id: id,
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: std::time::Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let a = Accuracy { minimum: 0, maximum: 100_000, fixed_max: 100 };
        let mut features = EndpointFeatures::default();
        features.meters.entry(2).or_default().insert((0x90, 8), a);
        features.modes.insert(
            3,
            matter_api::modes::Definition { description: "Mode".into(), labels: vec!["A".into(), "B".into()] },
        );
        features.door_locks.insert(4, matter_api::DoorLock { lock_type: 0, door: false });
        features.pumps.insert(5, matter_api::Pump { features: 1 << 3, ..Default::default() });
        let kinds: BTreeMap<u16, Kind> = [
            (2, Kind::AcActivePower(a)),
            (3, Kind::ModeSelect),
            (4, Kind::DoorLock),
            (5, Kind::Pump),
        ]
        .into();
        let mut node = Node::new(
            factory(&settings, &dir).unwrap(),
            config("lo"),
            weft_node::runtime::FileStore::new(dir.join("state.tlv")),
            None,
            std::time::Instant::now(),
        )
        .unwrap();
        expose_all(&mut node, id, &kinds, &features).unwrap();
        drop(node);
        let check = || verify_restored_state(&fabrics, id, &kinds, &features);
        let saved = std::fs::read(dir.join("state.tlv")).unwrap();
        assert_eq!(check().unwrap(), 0);
        assert_eq!(std::fs::read(dir.join("state.tlv")).unwrap(), saved, "the check wrote to the backup");
        // What the configuration cannot serve is still refused.
        let e = verify_restored_state(&fabrics, id, &kinds, &EndpointFeatures::default()).unwrap_err();
        assert!(e.to_string().contains("endpoint 2"), "{e:#}");
        mode(state.path(), 0o750);
        assert!(check().unwrap_err().to_string().contains("private"));
        mode(state.path(), 0o700);
        for name in ["state.tlv", "factory.tlv"] {
            let path = dir.join(name);
            let good = std::fs::read(&path).unwrap();
            std::fs::write(&path, &good[..good.len() / 2]).unwrap();
            assert!(check().is_err(), "truncated {name}");
            std::fs::write(&path, b"").unwrap();
            assert!(check().is_err(), "empty {name}");
            std::fs::remove_file(&path).unwrap();
            assert!(check().is_err(), "missing {name}");
            std::fs::write(&path, &good).unwrap();
        }
        assert_eq!(check().unwrap(), 0);
    }
}
