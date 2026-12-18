//! The node's identity and the bridged endpoints, built from the bridge's
//! description of them.
use anyhow::{Context as _, Result, anyhow, bail};
use matter_api::{
    Battery, ColorFeatures, EndpointFeatures, Instance, Kind, Presentation, PrimaryCell, Technology,
};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use weft_im::engine::model::Endpoint;
use weft_im::model::cluster::InstanceConfig;
use weft_node::app::boolean_state as bs;
use weft_node::app::color as cc;
use weft_node::app::level as lvl;
use weft_node::app::on_off as oo;
use weft_node::app::scenes;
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
const MATTER_EPOCH: u64 = 946_684_800;

pub const AGGREGATOR: (u32, u16) = (bd::AGGREGATOR, 2);
const BRIDGED_NODE: (u32, u16) = (bd::BRIDGED_NODE, 3);
const POWER_SOURCE: (u32, u16) = (ps::DEVICE_TYPE, 1);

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
    write_private(&path, &data.encode())?;
    Ok(data)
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
    idf::Config {
        identify_type,
        trigger_effect: features.identification_effects.contains(&ep),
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

/// What endpoint `ep` of `kind` is on Matter: its application device type
/// and the device behind it.
fn device(ep: u16, kind: Kind, features: &EndpointFeatures) -> Result<((u32, u16), Device)> {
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
            .with_scenes(scenes::Config::default())
            .following_reports()
            .powered_by_application()
    };
    Ok(match kind {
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
        Kind::Occupancy(t) => (
            (0x0107, 4),
            sensor().with_occupancy(oc::Config::new(match t {
                Technology::Radar => oc::feature::RAD,
                Technology::Pir => oc::feature::PIR,
                Technology::Ultrasonic => oc::feature::US,
                Technology::PirAndUltrasonic => oc::feature::PIR | oc::feature::US,
                Technology::PhysicalContact => oc::feature::PHY,
            })),
        ),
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
        Kind::ExtendedColorLight(c) => (
            (0x010D, 5),
            switched().with_level(level(lighting)).with_color(color(c)),
        ),
        Kind::Outlet => ((0x010A, 5), switched()),
        Kind::DimmableOutlet => ((0x010B, 6), switched().with_level(level(lighting))),
        k => bail!("{k:?} is not served on Weft yet"),
    })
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
    ps::cluster(&ic).map_err(|e| anyhow!("power source: {e:?}"))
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
    let (device_type, device) = device(ep, kind, features)?;
    let (_, clusters) = node
        .device(device)
        .map_err(|e| anyhow!("endpoint {ep}: {e:?}"))?;
    let mut e = Endpoint {
        device_types: vec![BRIDGED_NODE, device_type],
        parent,
        ..Default::default()
    };
    e.clusters.extend(clusters);
    if let Some(&b) = features.batteries.get(&ep) {
        e.device_types.push(POWER_SOURCE);
        e.clusters.insert(ps::ID, battery_cluster(b)?);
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
    let info = BridgedInfo {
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

/// Checks a restored state directory: its Weft node state must decode, and
/// every endpoint it describes must be one this host can serve. Returns the
/// number of commissioned fabrics.
pub fn verify_restored_state(root: &Path, kinds: &std::collections::BTreeMap<u16, Kind>) -> Result<usize> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = std::fs::symlink_metadata(root)?;
    anyhow::ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        "restored fabric directory must be private"
    );
    for (&ep, &kind) in kinds {
        device(ep, kind, &EndpointFeatures::default())?;
    }
    let dir = root.join("weft");
    let raw = std::fs::read(dir.join("factory.tlv")).context("weft/factory.tlv")?;
    let factory = FactoryData::decode(&raw).map_err(|e| anyhow!("factory data: {}", e.0))?;
    let state = match std::fs::read(dir.join("state.tlv")) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("weft/state.tlv"),
    };
    let store = weft_node::runtime::MemoryStore(std::sync::Arc::new(std::sync::Mutex::new(state)));
    let node = Node::new(
        factory,
        weft_node::runtime::Config::new("lo"),
        store,
        None,
        std::time::Instant::now(),
    )
    .map_err(|e| anyhow!("restored node state: {e}"))?;
    let n = node.core().fabrics.len();
    Ok(n)
}
