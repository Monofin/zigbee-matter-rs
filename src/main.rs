// Native Ethernet bridge. Only devices explicitly described in the bench manifest are exposed.
#![recursion_limit = "256"]
mod air;
mod alive;
mod battery;
mod cache;
mod catalogue;
mod color;
mod controls;
mod covers;
mod detectors;
mod dimming;
mod emulation;
mod fan;
mod firmware;
mod first_state;
mod identification;
mod identity;
mod inputs;
mod inventory;
mod lighting;
mod logging;
mod meter;
mod motion;
mod multistate;
mod door_lock;
mod binary_output;
mod pump;
mod barrier;
mod observed;
mod operator;
mod ota_admin;
mod pairing;
mod parameters;
mod pipeline;
mod refresh;
mod sources;
mod stats;
mod supersede;
mod thermostat;
mod thermostat_ui;
mod tuya;
mod tuya_cover;
mod tuya_radar;
mod tuya_sensors;
mod tuya_startup;
mod visibility;
use anyhow::{Result, ensure};
use ember_coordinator::interview;
use ember_coordinator::mesh;
use ember_coordinator::{
    ash::Ezsp,
    coordinator::{self, Network, StartupMode},
    device_reports,
    serial::Serial,
    session::Startup,
    store::Store,
};
use matter_frontend::{Instance, Kind};
use observed::Observation;
use serde::Deserialize;
use sources::{Routes, Source};
use std::{
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    services: ember_coordinator::services::Config,
    #[serde(default)]
    ota_catalogue: Option<String>,
    /// Where `--firmware` looks images up; the bridge itself never does.
    #[serde(default)]
    firmware_sources: Option<Vec<firmware::Source>>,
    #[serde(default)]
    service_interviews: Vec<String>,
    #[serde(default)]
    endpoint_labels: std::collections::BTreeMap<u16, String>,
    #[serde(default)]
    bridge_name: Option<String>,
    /// RAM-backed directory (for example under `/run`) for the frequent state
    /// cache copy. Without it the cache reaches storage only at each flush.
    #[serde(default)]
    volatile_dir: Option<PathBuf>,
    /// Unicasts pipelined commands keep on the air at once, each counted until
    /// the stack reports its delivery. A scene's commands queue behind it.
    #[serde(default = "default_unicast_window")]
    unicast_window: usize,
    /// Minutes between synced writes of the state cache to the state directory.
    #[serde(default = "default_flush_minutes")]
    state_flush_minutes: u32,
    port: String,
    baud: u32,
    hardware_flow: bool,
    max_children: Option<u8>,
    tx_power_dbm: Option<i8>,
    channel: u8,
    pan: u16,
    extended_pan: [u8; 8],
    sensor_ieee: Option<String>,
    endpoint: Option<u8>,
    #[serde(default)]
    sources: Vec<Source>,
    instance_id: String,
    matter_port: u16,
    passcode: u32,
    discriminator: u16,
    freshness_seconds: u32,
}

fn default_unicast_window() -> usize {
    pipeline::DEFAULT_WINDOW
}

fn default_flush_minutes() -> u32 {
    cache::DEFAULT_FLUSH_MINUTES
}

struct Validated {
    config: Settings,
    firmware: ember_coordinator::ota::Server,
    sources: Vec<Source>,
    routes: Routes,
    service_profiles: Vec<ember_coordinator::services::Profile>,
}

fn validate(dir: &std::path::Path, bytes: &[u8], interview_only: bool) -> Result<Validated> {
    let mut config: Settings = serde_json::from_slice(bytes)?;
    let mut sources = std::mem::take(&mut config.sources);
    match (config.sensor_ieee.take(), config.endpoint) {
        (Some(ieee), Some(endpoint)) => sources.push(Source {
            motion_hold_seconds: None,
            button: None,
            emulate_lighting: false,
            phase: crate::meter::Phase::A,
            tuya: None,
            ieee,
            endpoint,
            matter_endpoint: 2,
            kind: Kind::Temperature,
            interview: None,
            identify: None,
            battery: None,
        }),
        (None, None) => (),
        _ => anyhow::bail!("incomplete legacy sensor configuration"),
    }
    let mut routes = Routes::new(&sources, dir)?;
    ensure!(
        interview_only || !routes.kinds.is_empty(),
        "at least one bridged endpoint is required"
    );
    if let Some(name) = &config.bridge_name {
        ensure!(
            !name.is_empty() && name.len() <= 32,
            "bridge_name requires 1 to 32 UTF-8 bytes"
        );
    }
    for (ep, label) in &config.endpoint_labels {
        ensure!(
            routes.kinds.contains_key(ep) && label.len() <= 32,
            "endpoint label requires a configured endpoint and at most 32 UTF-8 bytes"
        );
    }
    routes.features.labels = std::mem::take(&mut config.endpoint_labels);
    let _ = ember_coordinator::services::validate(&config.services)?;
    let mut service_profiles = Vec::new();
    let mut names: std::collections::BTreeSet<_> = config.service_interviews.iter().collect();
    names.extend(
        sources
            .iter()
            .filter_map(|source| source.interview.as_ref()),
    );
    for name in names {
        ensure!(
            std::path::Path::new(name).file_name() == Some(name.as_ref()),
            "invalid service interview filename"
        );
        let report = ember_coordinator::interview_log::InterviewReport::open(&dir.join(name))?;
        service_profiles.extend(ember_coordinator::services::Profile::from_interview(
            &report,
        )?);
    }

    ember_coordinator::services::validate_profiles(&service_profiles)?;

    ensure!(
        (1..=86400).contains(&config.freshness_seconds),
        "invalid freshness interval"
    );
    ensure!(
        (1..=1440).contains(&config.state_flush_minutes),
        "state_flush_minutes requires 1 to 1440"
    );
    ensure!(
        (1..=255).contains(&config.unicast_window),
        "unicast_window requires 1 to 255"
    );
    if let Some(volatile) = &config.volatile_dir {
        ensure!(
            volatile.is_absolute() && volatile.is_dir(),
            "volatile_dir requires an existing absolute directory"
        );
    }
    ensure!(
        (1..=99999998).contains(&config.passcode)
            && config.discriminator < 4096
            && ![
                11111111, 22222222, 33333333, 44444444, 55555555, 66666666, 77777777, 88888888,
                12345678, 87654321
            ]
            .contains(&config.passcode),
        "invalid commissioning parameters"
    );
    ensure!(
        config.instance_id.len() == 32
            && config.instance_id.bytes().all(|b| b.is_ascii_hexdigit())
            && config.matter_port > 0,
        "invalid instance identity or UDP port"
    );
    ensure!(
        (11..=26).contains(&config.channel)
            && config.pan != u16::MAX
            && config.extended_pan != [0; 8]
            && config.extended_pan != [255; 8]
            && config.baud != 0
            && PathBuf::from(&config.port).is_absolute(),
        "invalid radio configuration"
    );
    if !interview_only {
        // Serving checks need the physical evidence that only a native radio
        // interview records. An adoption or interview run is what supplies it.
        matter_frontend::check_endpoints(&routes.kinds, &routes.features)?;
    }
    if let Some(sources) = &config.firmware_sources {
        firmware::check(sources)?;
    }
    let firmware = ota_admin::load(dir, config.ota_catalogue.as_deref())?.unwrap_or_default();
    Ok(Validated {
        config,
        firmware,
        sources,
        routes,
        service_profiles,
    })
}

pub(crate) fn validate_manifest(
    dir: &std::path::Path,
    bytes: &[u8],
) -> Result<(String, Vec<Source>)> {
    // An instance that has only adopted devices so far has no sources yet;
    // the inventory adds its first ones. `inventory::run` refuses to leave a
    // manifest without any.
    let valid = validate(dir, bytes, true)?;
    identity::reconcile(dir, &valid.config.instance_id, &valid.sources, false, false)?;
    Ok((valid.config.instance_id, valid.sources))
}

fn read_manifest(dir: &std::path::Path) -> Result<Vec<u8>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("bench.json"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "bench manifest must be a private regular file"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A live inventory change the receive loop committed and the Matter server
/// took: what the next pass of the serving loop serves.
struct Next {
    validated: Validated,
    /// Endpoints whose sources were replaced or retired.
    replaced: std::collections::BTreeSet<u16>,
    /// Endpoints with new sources, whose startup reads run.
    fresh: std::collections::BTreeSet<u16>,
    /// Startup reads not made yet, for endpoints that stay.
    startup: Vec<refresh::Key>,
}

/// What a pass after a live inventory change reads at its start.
struct Reloaded {
    fresh: std::collections::BTreeSet<u16>,
    startup: Vec<refresh::Key>,
}

/// Apply an inventory plan while serving: commit the manifest, have the
/// Matter server take the new composition, then report to the operator. If
/// anything refuses it, the old manifest goes back and nothing changes.
async fn apply_live(
    dir: &std::path::Path,
    asker: &pairing::Request,
    updates: &tokio::sync::mpsc::Sender<(matter_frontend::Update, matter_frontend::Reply)>,
) -> Result<(Validated, inventory::Plan)> {
    let plan = inventory::Plan::parse(&asker.2)?;
    let original = inventory::manifest(dir)?;
    let summary = inventory::run(dir, Some(&plan), true, &validate_manifest)?;
    let refused = |e: anyhow::Error| match inventory::restore(dir, &original) {
        Ok(()) => e.context("bench.json is unchanged"),
        Err(restore) => e.context(format!(
            "bench.json could not be put back ({restore:#}): restore it from a backup before restarting"
        )),
    };
    let next = read_manifest(dir)
        .and_then(|bytes| validate(dir, &bytes, false))
        .map_err(refused)?;
    let full = matter_frontend::Update {
        kinds: next.routes.kinds.clone(),
        features: next.routes.features.clone(),
        // A new device type gets a new endpoint ID: see docs/INVENTORY.md.
        same_id_reshape: false,
    };
    // Hidden endpoints stay hidden (see visibility.rs), and no operator
    // hide or show runs while the change is applied.
    let (applied, stored) = visibility::change_inventory(full, async |update| {
        let (reply, answer) = tokio::sync::oneshot::channel();
        updates
            .send((update, reply))
            .await
            .map_err(|_| anyhow::anyhow!("the Matter server has stopped"))?;
        answer.await.map_err(|_| anyhow::anyhow!("the Matter server has stopped"))?
    })
    .await
    .map_err(refused)?;
    if let Err(e) = stored {
        asker.say(format!("hidden.json could not be updated: {e:#}"));
    }
    for line in serde_json::to_string_pretty(&summary)?.lines() {
        asker.say(line);
    }
    let mut done = format!(
        "APPLIED live: added {:?}, retired {:?}, renamed or updated {:?}, new device type {:?}",
        applied.added, applied.retired, applied.updated, applied.reshaped
    );
    if let Some(version) = applied.configuration_version {
        done.push_str(&format!("; bridge ConfigurationVersion is now {version}"));
    }
    eprintln!("Inventory: {done}");
    asker.say(done);
    Ok((next, plan))
}

/// A router table question (ZDO Mgmt_Lqi_req or Mgmt_Rtg_req) sent and not yet answered.
struct MeshAsk {
    router: u64,
    short: u16,
    tag: u8,
    at: Instant,
    cluster: u16,
    /// Still waiting for the network's delivery verdict.
    on_air: bool,
}
/// Delivered table questions still awaiting an answer; older ones are given up
/// when more arrive. A count, not a time limit.
const MESH_WAITING: usize = 8;

const USAGE: &str = "\
Usage: zigbee-matter STATE_DIR
       zigbee-matter --interview STATE_DIR
       zigbee-matter --pair STATE_DIR
       zigbee-matter --mesh [--crawl] STATE_DIR
       zigbee-matter --matter-stats [--history [HOURS]] STATE_DIR
       zigbee-matter --log MODULE=LEVEL|MODULE=default STATE_DIR
       zigbee-matter --devices list|hide EPS|show EPS STATE_DIR   (EPS: 41,106 or 2-164)
       zigbee-matter --devices hide-from|show-to FABRIC EPS STATE_DIR   (FABRIC: compressed fabric ID or index)
       zigbee-matter --config list STATE_DIR
       zigbee-matter --config get|read DEVICE [NAME] STATE_DIR   (DEVICE: Matter endpoint or IEEE)
       zigbee-matter --config set DEVICE NAME VALUE STATE_DIR
       zigbee-matter --config reporting DEVICE CLUSTER ATTRIBUTE [MIN MAX CHANGE] STATE_DIR
       zigbee-matter --config bindings DEVICE STATE_DIR
       zigbee-matter --config bind DEVICE CLUSTER STATE_DIR
       zigbee-matter --firmware check DEVICE STATE_DIR
       zigbee-matter --firmware fetch DEVICE [SOURCE] STATE_DIR
       zigbee-matter --firmware update DEVICE IMAGE STATE_DIR
       zigbee-matter --firmware cancel DEVICE STATE_DIR
       zigbee-matter --firmware status STATE_DIR
       zigbee-matter --adopt CANDIDATES STATE_DIR
       zigbee-matter --check-config STATE_DIR
       zigbee-matter --check-restore BACKUP_DIR
       zigbee-matter --adopt-identity STATE_DIR
       zigbee-matter --import-ias SOURCE_REDB STATE_DIR
       zigbee-matter --ota-schedule IEEE IMAGE_ID SECONDS STATE_DIR
       zigbee-matter --ota-cancel IEEE STATE_DIR
       zigbee-matter --inventory STATE_DIR
       zigbee-matter --inventory-preview PLAN_JSON STATE_DIR
       zigbee-matter --inventory-apply PLAN_JSON STATE_DIR
       zigbee-matter --zigbee-admin PLAN_JSON STATE_DIR
       zigbee-matter --describe DATABASE LIGHT_INDEX INTERVIEW
       zigbee-matter --version | --help";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // See `logging::DEFAULT`; RUST_LOG still overrides.
    logging::init();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if pairing::stats_cli(&args)? || pairing::config_cli(&args)? || firmware::cli(&args)? {
        return Ok(());
    }
    if let [flag, dir] = args.as_slice()
        && flag == "--pair"
    {
        // The running bridge owns the radio and the instance lock.
        return pairing::cli(std::path::Path::new(dir));
    }
    if let [flag, dir] = args.as_slice()
        && flag == "--mesh"
    {
        return pairing::mesh_cli(std::path::Path::new(dir), false);
    }
    if let [flag, crawl, dir] = args.as_slice()
        && flag == "--mesh"
        && crawl == "--crawl"
    {
        return pairing::mesh_cli(std::path::Path::new(dir), true);
    }
    if ota_admin::cli(&args)? || inventory::cli(&args, validate_manifest)? {
        return Ok(());
    }
    let admin = match args.as_slice() {
        [flag, plan, _] if flag == "--zigbee-admin" => Some(operator::load(plan.as_ref())?),
        _ => None,
    };
    let import_ias = match args.as_slice() {
        [flag, source, _] if flag == "--import-ias" => Some(std::path::Path::new(source)),
        _ => None,
    };
    let adopt = match args.as_slice() {
        [flag, source, _] if flag == "--adopt" => Some((
            std::path::Path::new(source),
            ember_coordinator::adopt::load_candidates(std::path::Path::new(source))?,
        )),
        _ => None,
    };
    let (path, check_only, admit, adopt_identity) = match args.as_slice() {
        [_, _, path] if admin.is_some() || adopt.is_some() => (path, false, false, false),
        [_, _, path] if import_ias.is_some() => (path, false, false, false),
        [flag, db, lights, report] if flag == "--describe" => {
            let facts = catalogue::describe(db.as_ref(), lights.as_ref(), report.as_ref())?;
            println!("{}", serde_json::to_string_pretty(&facts)?);
            return Ok(());
        }
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            return Ok(());
        }
        [flag] if flag == "--version" => {
            println!("zigbee-matter {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        [path] => (path, false, false, false),
        [flag, path] if flag == "--interview" => (path, false, true, false),
        [flag, path] if flag == "--check-config" || flag == "--check-restore" => {
            (path, true, false, false)
        }
        [flag, path] if flag == "--adopt-identity" => (path, false, false, true),
        _ => anyhow::bail!("{USAGE}"),
    };
    let dir = PathBuf::from(path).canonicalize()?;
    ensure!(
        dir.metadata()?.permissions().mode() & 0o077 == 0,
        "state directory must be private"
    );
    if args.first().is_some_and(|flag| flag == "--check-restore") {
        return Store::inspect(&dir, || {
            let Validated {
                config,
                sources,
                routes,
                ..
            } = validate(&dir, &read_manifest(&dir)?, false)?;
            identity::verify_backup(&dir, &config.instance_id, &sources)?;
            ember_coordinator::ias::verify_backup(&dir, config.extended_pan)?;
            let count = matter_frontend::verify_restored_state(
                &dir.join("fabrics"),
                &config.instance_id,
                &routes.kinds,
                &routes.features,
            )?;
            println!("Restored instance valid: {count} commissioned fabrics");
            Ok(())
        });
    }
    // Read the manifest under the same lock used for offline inventory edits.
    let mut owned = (!check_only).then(|| Store::open(&dir)).transpose()?;
    let Validated {
        config,
        mut firmware,
        sources,
        routes,
        service_profiles,
    } = validate(
        &dir,
        &read_manifest(&dir)?,
        admit || admin.is_some() || adopt.is_some(),
    )?;
    if check_only {
        identity::reconcile(&dir, &config.instance_id, &sources, false, false)?;
        // Every endpoint must also be one the Matter node takes.
        matter_frontend::check_served(
            &Instance {
                instance_id: &config.instance_id,
                passcode: config.passcode,
                discriminator: config.discriminator,
                matter_port: config.matter_port,
                freshness: Duration::from_secs(config.freshness_seconds.into()),
                bridge_name: config.bridge_name.as_deref().unwrap_or("Zigbee Matter Bridge"),
            },
            &routes.kinds,
            &routes.features,
        )?;
        println!("Instance configuration valid");
        return Ok(());
    }
    let mut store = owned
        .take()
        .expect("writable operations hold the instance lock");
    if let Some(source) = import_ias {
        let count = store
            .ias()?
            .import_reservations(source, config.extended_pan)?;
        println!("Imported {count} IAS zone reservations");
        return Ok(());
    }
    let admin_inventory = admin
        .as_ref()
        .map(|plan| operator::inventory(&dir, &sources, &config.service_interviews, plan))
        .transpose()?;
    if !admit && admin.is_none() && adopt.is_none() {
        identity::reconcile(&dir, &config.instance_id, &sources, true, adopt_identity)?;
    }
    if adopt_identity {
        println!("Endpoint identities adopted from the verified manifest");
        return Ok(());
    }
    firmware.persist_in(&dir)?;
    let mut interview_log = admit.then(|| store.begin_interview()).transpose()?;
    let adoption = match adopt {
        Some((source, candidates)) => {
            let interviews = store.interviews();
            let imported = ember_coordinator::adopt::import_records(source, &interviews)?;
            for ieee in &imported.copied {
                println!("ADOPTED {ieee:016x}: copied its finished record without using the radio");
            }
            for ieee in &imported.present {
                println!("ADOPT {ieee:016x}: already has a complete interview");
            }
            for (file, why) in &imported.unusable {
                println!("ADOPT: {} needs a radio interview: {why}", file.display());
            }
            let done = ember_coordinator::adopt::interviewed(&dir)?;
            let left: Vec<_> = candidates
                .into_iter()
                .filter(|c| !done.contains(&c.ieee))
                .collect();
            if left.is_empty() {
                println!(
                    "Adoption complete without the radio: {} records copied",
                    imported.copied.len()
                );
                return Ok(());
            }
            Some((left, interviews))
        }
        None => None,
    };
    let enrollment = store.ias()?;
    let pairing_records = store.interviews();
    let mut startup = Startup::new(store);
    let flow = if config.hardware_flow {
        tokio_serial::FlowControl::Hardware
    } else {
        tokio_serial::FlowControl::None
    };
    let mut serial = Serial::attach(
        &mut startup,
        tokio_serial::new(&config.port, config.baud).flow_control(flow),
    )?;
    let controller = startup.start();
    let outcome = async {
        let mut radio = Ezsp::connect(&mut serial, Duration::from_secs(10)).await?;
        let network = Network {
            channel: config.channel,
            pan: config.pan,
            extended_pan: config.extended_pan,
        };
        interview::register_listener(&mut radio).await?;
        coordinator::start_configured(&mut radio, network, StartupMode::Resume, config.max_children, config.tx_power_dbm).await?;
        let capacity = coordinator::capacity(&mut radio).await?;
        let limits = pipeline::Limits::of(capacity, config.unicast_window);
        println!("Adapter holds {} unicasts awaiting acknowledgement and {} broadcasts; pipelined commands use up to {} and {}", capacity.unicasts, capacity.broadcasts, limits.sends, limits.discoveries);
        pipeline::configure(limits);
        radio.enable_ias(enrollment, network).await?;
        radio.configure_services(&config.services, service_profiles)?;
        radio.install_ota_catalogue(firmware);
        eprintln!(
            "Verified EZSP {} coordinator, channel {}; Zigbee joining closed",
            radio.version.protocol, config.channel
        );
        if let Some(log) = interview_log.as_mut() {
            interview::interview_for_admission(&mut radio, |obs| log.record(obs)).await?;
            eprintln!("Interview completed and pairing closed");
            return Ok(());
        }
        if let Some((candidates, interviews)) = adoption {
            println!("ADOPT: {} candidate devices; Zigbee joining stays closed", candidates.len());
            let left = ember_coordinator::adopt::run(
                &mut radio,
                &interviews,
                candidates,
                Duration::from_secs(600),
            )
            .await?;
            if left.is_empty() {
                eprintln!("Adoption complete");
            } else {
                eprintln!(
                    "Adoption incomplete; run again to finish: {}",
                    left.iter().map(|i| format!("{i:016x}")).collect::<Vec<_>>().join(", ")
                );
            }
            return Ok(());
        }
        if let (Some(plan), Some(inventory)) = (&admin, &admin_inventory) {
            operator::run(&mut radio, inventory, plan).await?;
            return Ok(());
        }
        stats::start(&dir);
        let mut pair_requests = pairing::listen(&dir)?;
        eprintln!("Live pairing: run `zigbee-matter --pair {}` to pair a device", dir.display());
        let (tx, rx) = watch::channel(Default::default());
        let (gesture_tx, gesture_rx) = tokio::sync::mpsc::channel(128);
        let (request_tx, mut requests) = tokio::sync::mpsc::channel(32);
        // Live inventory changes, applied by the Matter server while it serves.
        let (update_tx, update_rx) = tokio::sync::mpsc::channel(1);
        let latest = std::cell::RefCell::new(observed::Latest::default());
        let cache_places = cache::Places {
            durable: dir.join(cache::FILE),
            volatile: config.volatile_dir.as_ref().map(|d| d.join(format!("state-cache-{}.json", config.instance_id))),
        };
        if let Some(volatile) = &config.volatile_dir {
            match cache::ram_backed(volatile) {
                Ok(true) => (),
                Ok(false) => eprintln!("volatile_dir {} is not RAM-backed; state cache copies will reach storage every {} s", volatile.display(), cache::CHECKPOINT.as_secs()),
                Err(e) => eprintln!("Cannot check volatile_dir: {e:#}"),
            }
        }
        let flush_every = Duration::from_secs(u64::from(config.state_flush_minutes) * 60);
        let mut directory = device_reports::Directory::for_peers(std::iter::empty());
        let announcements = directory.announcements();
        let rejoins = directory.rejoins();
        let mut delivery_progress = directory.progress();
        let alive = std::cell::RefCell::new(alive::Alive::default());
        let mut lifecycle_wake = directory.subscribe_invalidations();
        let lifecycle = std::cell::RefCell::new(directory.subscribe_invalidations());
        let retired = std::cell::RefCell::new(std::collections::BTreeMap::<u64, Instant>::new());
        // Peers retired since they were last heard. Their next verified frame or
        // acknowledged ping moves them to `reacquired`, whose startup reads run
        // again: a retirement discards values the device will not resend unasked.
        let reacquire = std::cell::RefCell::new(std::collections::BTreeSet::<u64>::new());
        let reacquired = std::cell::RefCell::new(std::collections::BTreeSet::<u64>::new());
        let fabric_dir = dir.join("fabrics");
        // Hidden endpoints stay out of the node until shown (see visibility.rs).
        let hidden = visibility::load(&dir)?;
        if !hidden.all.is_empty() {
            eprintln!("Matter: hidden from controllers: {:?}", hidden.all);
        }
        for (fabric, eps) in &hidden.from {
            eprintln!("Matter: hidden from fabric {fabric:016X}: {eps:?}");
        }
        let views = hidden.from.clone();
        let full = matter_frontend::Update { kinds: routes.kinds.clone(), features: routes.features.clone(), same_id_reshape: false };
        let first = visibility::shown(&full, &hidden.all);
        let initial = (first.kinds, first.features);
        visibility::serve(
            &dir,
            update_tx.clone(),
            full,
            hidden,
        );
        let server = matter_frontend::serve_with_updates(
            Instance {
                instance_id: &config.instance_id,
                passcode: config.passcode,
                discriminator: config.discriminator,
                matter_port: config.matter_port,
                freshness: Duration::from_secs(config.freshness_seconds.into()),
                bridge_name: config.bridge_name.as_deref().unwrap_or("Zigbee Matter Bridge"),
            },
            &fabric_dir,
            &initial.0,
            &initial.1,
            rx,
            gesture_rx,
            request_tx,
            Some(update_rx),
            views,
        );
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::pin!(server);
        let mut served = false;
        let mut polled = false;
        // Radio work that outlives one pass of the loop below: a live
        // inventory change starts a new pass, and only its changed endpoints
        // lose what was scheduled for them.
        let mut sequence = 0u8;
        let mut transitions = std::collections::BTreeMap::new();
        let mut pending_reads = std::collections::BTreeSet::new();
        let mut meter_due = std::collections::BTreeMap::new();
        let mut pair_listening = true;
        let mut current = (sources, routes);
        // After a live inventory change: its endpoints, and startup reads the
        // previous pass had not made yet.
        let mut reloaded: Option<Reloaded> = None;
        // Devices with a pipelined command in flight, and requests waiting for them:
        // a device sees its commands in the order they arrived.
        let mut busy = std::collections::BTreeSet::<u64>::new();
        // A request answered when it was queued carries the sender that reports its read-back.
        let mut deferred = std::collections::VecDeque::<(matter_frontend::Request, Option<tokio::sync::oneshot::Sender<u64>>)>::new();
        // Pipelined state reads due for a busy device: (key, reconciliation). Each
        // is queued again once its device's work in flight has finished.
        let mut held_reads = Vec::<(refresh::Key, bool)>::new();
        // One live pairing session at a time, and who asked for it.
        let mut pairing: Option<(interview::live::LivePairing, pairing::Request)> = None;
        let mut pair_asked: Option<pairing::Request> = None;
        let mut mesh_asked: Option<pairing::Request> = None;
        // Router table questions: one on air at a time, then waiting for its answer.
        let mut mesh_on_air: Option<MeshAsk> = None;
        let mut mesh_waiting: std::collections::VecDeque<MeshAsk> = std::collections::VecDeque::new();
        // Further pages and routing tables of a router already being answered come first.
        let mut crawl_told_waiting = false;
        let mut mesh_follow: std::collections::VecDeque<(u64, u16, u8)> = std::collections::VecDeque::new();
        let mut crawl: Option<(pairing::Request, std::collections::BTreeSet<u64>)> = None;
        // Refreshes to drop for devices that left, and meter values to read.
        let retired_refresh = std::cell::RefCell::new(std::collections::BTreeSet::<u16>::new());
        let pending_meters = std::cell::RefCell::new(std::collections::BTreeSet::new());
        // Device settings heard and writes in progress, across live inventory changes.
        let parameter_values = parameters::Shared::default();
        // Sensors asked for a state they have not reported.
        let first_state = std::rc::Rc::new(first_state::FirstState::default());
        let result = loop {
        let pass: Result<Option<Next>> = async {
        let (sources, routes) = (&current.0, &current.1);
        let mut peer_endpoints = std::collections::BTreeMap::<u64, std::collections::BTreeSet<u16>>::new();
        for source in sources {
            peer_endpoints.entry(u64::from_str_radix(&source.ieee, 16)?).or_default().insert(source.matter_endpoint);
        }
        let endpoint_peers: std::collections::BTreeMap<_,_> = peer_endpoints.iter().flat_map(|(&ieee, eps)| eps.iter().map(move |&ep| (ep,ieee))).collect();
        if reloaded.is_none() {
            let clock = cache::Clock::current()?;
            let mut cached = cache::Restored::default();
            let candidates: Vec<_> = std::iter::once(cache_places.durable.clone()).chain(cache_places.volatile.clone()).collect();
            tx.send_modify(|s| cached = cache::restore_newest(&candidates, s, &endpoint_peers, clock));
            if let cache::Restored { values: n @ 1.., from: Some(from), .. } = &cached {
                eprintln!("Restored {n} last-known values from {}", from.display());
            }
            let down: std::collections::BTreeMap<u64, Instant> =
                tx.borrow().unreachable().filter_map(|(ep, at)| Some((*endpoint_peers.get(&ep)?, at))).collect();
            for ieee in down.keys() {
                eprintln!("Peer {ieee:016x} was unreachable before the restart, and stays so until it is heard again");
            }
            alive.borrow_mut().restore(cached.listening, down);
        }
        // Zigbee devices report on change, and a configured report is a request,
        // not a promise: silence is not an outage. Every bridged endpoint stays
        // reachable until a membership event (leave or retirement) or a frame
        // to its device that was not delivered.
        // That holds from the start: an endpoint nothing was restored for has
        // not been heard to leave either. One that was unreachable when the
        // bridge stopped has not been heard to come back.
        tx.send_modify(|s| {
            s.set_quiet(routes.kinds.keys().copied());
            let now = Instant::now();
            let lost: std::collections::BTreeSet<u16> = s.unreachable().map(|(ep, _)| ep).collect();
            for &ep in routes.kinds.keys() {
                if !lost.contains(&ep) && !s.reachable(ep, now, Duration::ZERO) {
                    s.mark_active(ep, now);
                }
            }
        });
        // A Tuya cover sends no arrival when commanded to where it already is,
        // so its in-memory origin must resume from the restored stationary tuple.
        for (&endpoint, projections) in &routes.tuya.0 {
            for cover in projections.iter().filter_map(|p| p.cover.as_ref()) {
                if let Some((origin, at)) = tuya_cover::published_stationary(&tx.borrow(), endpoint) {
                    cover.borrow_mut().resume(origin, at);
                }
            }
        }
        let state_writer = cache::Writer::spawn(cache_places.clone(), endpoint_peers.clone())?;
        directory.set_peers(peer_endpoints.keys().copied());
        // A device's Home name is the label of its first bridged endpoint.
        directory.set_mesh_names(
            peer_endpoints
                .iter()
                .filter_map(|(&ieee, eps)| eps.iter().find_map(|ep| routes.features.labels.get(ep)).map(|l| (ieee, l.clone())))
                .collect(),
        );
        stats::set_names(
            peer_endpoints
                .iter()
                .filter_map(|(&ieee, eps)| eps.iter().find_map(|ep| routes.features.labels.get(ep)).map(|l| (ieee, l.clone())))
                .collect(),
            endpoint_peers.clone(),
        );
        // One Zigbee endpoint per peer to ask "are you there?".
        let mut ping_endpoints = std::collections::BTreeMap::new();
        for source in sources {
            ping_endpoints.entry(u64::from_str_radix(&source.ieee, 16)?).or_insert(source.endpoint);
        }
        alive.borrow_mut().set_endpoints(ping_endpoints);
        let emulation = std::cell::RefCell::new(emulation::Emulation::load(
            &dir,
            routes.emulated.iter().map(|(&ep, &parts)| {
                (ep, routes.emulation_key(ep), parts, routes.kinds[&ep].dimmable())
            }),
        )?);
        if !routes.emulated.is_empty() {
            eprintln!("Bridge-emulated Lighting: {:?}", routes.emulated);
            if !routes.emulated_effects.is_empty() {
                eprintln!("Bridge-emulated Identify effects: {:?}", routes.emulated_effects);
            }
        }
        // Power-on settings wait for a lamp to settle after it announces itself.
        let power_ups = std::cell::RefCell::new(
            std::collections::BTreeMap::<u16, (emulation::PowerUp, Instant)>::new(),
        );
        let owed = std::cell::RefCell::new(
            std::collections::BTreeMap::<u16, Vec<emulation::Action>>::new(),
        );
        let republished =
            std::cell::RefCell::new(std::collections::BTreeMap::<u16, Instant>::new());
        // Bring emulation up to date with what the projection holds. Called
        // before a report is applied, so an announcement sees the state from
        // before the lamp's power cycle, and after every change.
        let emulated_sync = || {
            if routes.emulated.is_empty() {
                return;
            }
            let now = Instant::now();
            let announced: Vec<_> = std::mem::take(&mut *announcements.lock().unwrap());
            let mut em = emulation.borrow_mut();
            for (ieee, at) in announced {
                for ep in peer_endpoints.get(&ieee).into_iter().flatten() {
                    if let Some(light) = em.lights.get_mut(ep) {
                        let up = light.power_up(now);
                        eprintln!("Emulated Lighting: endpoint {ep} announced; power-on target {up:?}");
                        power_ups.borrow_mut().insert(*ep, (up, at + emulation::POWER_UP_SETTLE));
                        republished.borrow_mut().remove(ep);
                    }
                }
            }
            let mut stale = Vec::new();
            {
                let samples = tx.borrow();
                for (&ep, light) in em.lights.iter_mut() {
                    if let Some(level) = samples.get(&(ep, 8, 0)).and_then(|s| s.value)
                        && let Ok(level) = u8::try_from(level)
                    {
                        light.observe_level(level);
                    }
                    if samples.get(&(ep, 0x300, 8)).and_then(|s| s.value).is_none_or(|mode| mode == 2)
                        && let Some(mireds) = samples.get(&(ep, 0x300, 7)).and_then(|s| s.value)
                        && let Ok(mireds) = u16::try_from(mireds)
                    {
                        light.observe_mireds(mireds);
                    }
                    if let Some(sample) = samples.get(&(ep, 6, 0))
                        && let Some(value @ (0 | 1)) = sample.value
                        && light.seen().is_none_or(|at| at < sample.received)
                    {
                        if let Some(action) = light.observe_on_off(value == 1, sample.received) {
                            eprintln!("Emulated Lighting: endpoint {ep} OnTime ran out while the bridge was stopped; sending Off");
                            owed.borrow_mut().entry(ep).or_default().push(action);
                        }
                        stale.push(ep);
                    } else if !republished.borrow().contains_key(&ep)
                        || light.parts.timers && samples.get(&(ep, 6, 0x4000)).is_none()
                        || light.parts.startup_temperature
                            && samples.get(&(ep, 0x300, 0x4010)).is_none()
                    {
                        // Due again, or a membership change dropped the values.
                        stale.push(ep);
                    }
                }
            }
            if !stale.is_empty() {
                tx.send_modify(|s| {
                    let mut latest = latest.borrow_mut();
                    for ep in &stale {
                        for observation in em.lights[ep].observations(now) {
                            latest.merge(s, *ep, observation);
                        }
                    }
                });
                let mut republished = republished.borrow_mut();
                for ep in stale {
                    republished.insert(ep, now);
                }
            }
            if let Err(e) = em.save_if_dirty() {
                eprintln!("Cannot save emulated Lighting state: {e:#}");
            }
        };
        let emulation_due = |ep: u16, now: Instant| -> Instant {
            let em = emulation.borrow();
            let light = &em.lights[&ep];
            let mut at = republished
                .borrow()
                .get(&ep)
                .map_or(now, |&at| at + emulation::REPUBLISH);
            if let Some(due) = light.due() {
                at = at.min(due);
            }
            if let Some(&(_, due)) = power_ups.borrow().get(&ep) {
                at = at.min(due);
            }
            if owed.borrow().contains_key(&ep) {
                at = now;
            }
            at
        };
        let retire = || {
            let changes = {
                let mut receiver = lifecycle.borrow_mut();
                if !receiver.has_changed().unwrap_or(false) { return; }
                receiver.borrow_and_update().clone()
            };
            let mut retired = retired.borrow_mut();
            for (ieee, at) in changes {
                let Some(endpoints) = peer_endpoints.get(&ieee) else { continue; };
                if retired.get(&ieee).is_some_and(|&old| old >= at) { continue; }
                retired.insert(ieee, at);
                retired_refresh.borrow_mut().extend(endpoints);
                reacquire.borrow_mut().insert(ieee);
                alive.borrow_mut().retired(ieee);
                pending_meters.borrow_mut().retain(|(ep, _, _)| !endpoints.contains(ep));
                // A secured rejoin (an end device changing parent) proves the
                // device kept the network key: the same device, in the same state.
                // Only the radio's questions to it start afresh; the values,
                // reachability and motion timers stand, and its startup state is
                // read again on its next frame.
                if rejoins.lock().unwrap().remove(&ieee).is_some_and(|rejoined| rejoined >= at) {
                    let name = endpoints.iter().find_map(|ep| routes.features.labels.get(ep)).map_or(String::new(), |l| format!("{l} "));
                    eprintln!("{name}({ieee:016x}) rejoined the network; its values stand");
                    continue;
                }
                parameters::retire(&parameter_values, ieee);
                for &ep in endpoints { first_state.forget(ep); }
                routes.tuya.reset(ieee);
                routes.motion.reset(ieee, at);
                tx.send_modify(|s| latest.borrow_mut().invalidate(s, endpoints.iter().copied(), at));
            }
        };
        // A sensor whose state nobody has told: it listens now if it ever does.
        let ask_first_state = |ep: u16| {
            if let Some(question) = routes.first_state(ep)
                && !tx.borrow().contains_key(&sources::state_path(ep, question.kind))
            {
                first_state.ask(ep, question);
            }
        };
        let handle_report = |report: &device_reports::Report| -> Result<()> {
            retire();
            emulated_sync();
            if retired.borrow().get(&report.ieee).is_some_and(|&at| report.received < at) { return Ok(()); }
            // Any verified frame is newer evidence than a failed delivery or a
            // retirement: the peer is there, whether or not the frame carries a value.
            alive.borrow_mut().heard(report.ieee, report.received);
            if let Some(endpoints) = peer_endpoints.get(&report.ieee) {
                tx.send_modify(|s| { for &ep in endpoints { s.mark_active(ep, report.received); } });
            }
            if reacquire.borrow_mut().remove(&report.ieee) {
                reacquired.borrow_mut().insert(report.ieee);
            }
            // A battery level from a bridged device whose battery is not
            // served yet: the device has shown it has one. Kept, so its
            // Power Source is there from the next start.
            if report.cluster == battery::CLUSTER
                && report.profile == 0x0104
                && report.local_destination()
                && routes.bridges(report.ieee)
                && !routes.serves_battery(report.ieee, report.endpoint)
            {
                let attributes = battery::levels_in(&report.body);
                if !attributes.is_empty() {
                    let levels = battery::Levels { endpoint: report.endpoint, attributes };
                    match battery::record_seen(&dir, report.ieee, &levels) {
                        Ok(true) => {
                            let name = peer_endpoints.get(&report.ieee).and_then(|eps| eps.iter().find_map(|ep| routes.features.labels.get(ep))).map_or(String::new(), |l| format!("{l} "));
                            eprintln!("Battery: {name}({:016x}) reports battery attributes {:?} on endpoint {}; its Power Source is served from the next start", report.ieee, levels.attributes, report.endpoint);
                        }
                        Ok(false) => {}
                        Err(e) => eprintln!("Battery: cannot record the levels of {:016x}: {e:#}", report.ieee),
                    }
                }
            }
            let unused_cover = || {
                if let Some((ep, what)) = routes.tuya.unused_cover(report) {
                    let name = routes.features.labels.get(&ep).map_or(String::new(), |l| format!("{l} "));
                    eprintln!("Cover: {name}({:016x}) sent a message that gives no position: {what}", report.ieee);
                }
            };
            if !routes.accepts(report) {
                unused_cover();
                return Ok(());
            }
            for key in routes.meter_report(report) {
                pending_meters.borrow_mut().insert(key);
            }
            if let Some((id, gesture)) = routes.gesture(&report) {
                match gesture_tx.try_send((id, gesture)) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => eprintln!(
                        "Matter switch event queue full; gesture dropped for endpoint {id}"
                    ),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        anyhow::bail!("Matter frontend stopped receiving gestures")
                    }
                }
                tx.send_modify(|s: &mut matter_frontend::Samples| {
                    latest.borrow_mut().merge(
                        s,
                        id,
                        Observation::known(Kind::Button.cluster(), 0, 0, report.received),
                    );
                });
            }
            let active = routes.tuya.activity(report);
            if !active.is_empty() {
                tx.send_modify(|s| { for ep in active { s.mark_active(ep, report.received); } });
            }
            let datapoints = routes.tuya.observe(report);
            if datapoints.is_empty() {
                unused_cover();
            } else {
                if let Some(&(ep, _)) = datapoints.iter().find(|(_, o)| (o.cluster, o.attr, o.value) == (0x0102, 14, None)) {
                    let name = routes.features.labels.get(&ep).map_or(String::new(), |l| format!("{l} "));
                    eprintln!("Cover: {name}({:016x}) says it stopped, and no arrival was heard: its position is unknown until its next one", report.ieee);
                }
                tx.send_modify(|s| {
                    let mut latest = latest.borrow_mut();
                    for (ep, observation) in datapoints {
                        latest.merge(s, ep, observation);
                    }
                });
            }
            if let Some((ep, occupied)) = routes.motion.report(report) {
                tx.send_modify(|s| {
                    latest.borrow_mut().merge(s, ep, Observation::known(0x0406, 0, occupied, report.received));
                    s.mark_active(ep, report.received);
                });
            }
            if let Some((ep, value)) = routes.motion.lux(report) {
                tx.send_modify(|s| {
                    latest.borrow_mut().merge(s, ep, Observation::known(0x0400, 0, value, report.received));
                    s.mark_active(ep, report.received);
                });
            }
            let observed =
                routes.observe(report.ieee, report.endpoint, report.cluster, &report.body);
            if !observed.is_empty() {
                tx.send_modify(|s| {
                    let mut latest = latest.borrow_mut();
                    for ((ep, cl, attr), value) in observed {
                        latest.merge(
                            s,
                            ep,
                            Observation {
                                cluster: cl,
                                attr,
                                value: value.map(i64::from),
                                received: report.received,
                            },
                        );
                    }
                });
            }
            for &ep in peer_endpoints.get(&report.ieee).into_iter().flatten() {
                ask_first_state(ep);
            }
            emulated_sync();
            Ok(())
        };
        // Responses to pipelined commands go back to their command.
        let mut handle = |report: &device_reports::Report| -> Result<()> {
            // Settings ride along on every frame: values, Tuya write
            // confirmations, and what was held for a sleeping device. A
            // device that left or rejoined has its writes withdrawn first, so
            // its first frame since neither sends nor confirms one of them;
            // a frame received before it left says nothing of the device now.
            retire();
            if !retired.borrow().get(&report.ieee).is_some_and(|&at| report.received < at) {
                parameters::heard(&routes.parameters, &parameter_values, report);
            }
            if pipeline::deliver(report) {
                return Ok(());
            }
            handle_report(report)
        };
        // A sensor just paired has usually been heard moments ago.
        if let Some(reloaded) = &reloaded {
            for &ep in &reloaded.fresh {
                if endpoint_peers.get(&ep).is_some_and(|&ieee| directory.mesh().heard(ieee).is_some()) {
                    ask_first_state(ep);
                }
            }
        }
        let receive = async {
            // After a live inventory change only endpoints with new sources are read.
            let mut startup = match &reloaded {
                None => refresh::startup(routes),
                Some(r) => r
                    .startup
                    .iter()
                    .copied()
                    .chain(refresh::startup(routes).into_iter().filter(|k| r.fresh.contains(&k.0)))
                    .collect(),
            }
            .into_iter()
            .peekable();
            {
                // Spread the first questions out instead of asking every peer at once.
                let now = Instant::now();
                for (i, ieee) in alive.borrow().peers().enumerate() {
                    if let Some(&ep) = peer_endpoints.get(&ieee).and_then(|eps| eps.first()) {
                        transitions.entry((ep, refresh::Function::Alive)).or_insert(now + Duration::from_millis(250 * (i as u64 + 1)));
                    }
                }
            }
            // An inventory request; one applying a plan waits for the devices it takes
            // endpoints from, and for nothing else.
            let mut inventory_asked: Option<pairing::Request> = None;
            let mut inventory_told = false;
            let mut firmware_asked: Option<pairing::Request> = None;
            loop {
                pipeline::sweep(&radio, &directory);
                retire();
                if let Some(asker) = firmware_asked.take() {
                    firmware::answer(radio.firmware(), &routes.parameters, asker, &|ieee| alive.borrow().receiver_on(ieee));
                }
                if let Some(asker) = mesh_asked.take_if(|a| a.1 == pairing::Kind::Crawl) {
                    if crawl.is_some() {
                        asker.say("FAILED a crawl is already running");
                    } else {
                        match coordinator::neighbours(&mut radio).await {
                            Ok(neighbours) => {
                                let mut mesh = directory.mesh_mut();
                                mesh.learn_neighbours(&neighbours);
                                let routers = mesh.routers(&neighbours);
                                for &router in &routers {
                                    mesh.want(router);
                                }
                                asker.say(format!("Asking {} known routers for their tables, one at a time, behind any controller commands", routers.len()));
                                crawl = Some((asker, routers.into_iter().collect()));
                            }
                            Err(e) => asker.say(format!("FAILED reading the coordinator's neighbour table: {e:#}")),
                        }
                    }
                }
                if let Some(asker) = mesh_asked.take() {
                    // Serial reads of the coordinator's own tables; nothing goes on air.
                    let neighbours = coordinator::neighbours(&mut radio).await;
                    let table = coordinator::source_route_table(&mut radio).await;
                    match (neighbours, table) {
                        (Ok(neighbours), Ok(table)) => {
                            for line in directory.mesh_report(&neighbours, &table, Instant::now()) {
                                asker.say(line);
                            }
                        }
                        (Err(e), _) | (_, Err(e)) => asker.say(format!("FAILED reading the coordinator's tables: {e:#}")),
                    }
                }
                if let Some(asker) = pair_asked.take() {
                    if pairing.is_some() {
                        asker.say("FAILED another pairing session is running");
                    } else {
                        let (session, events) = interview::live::LivePairing::open(&mut radio).await?;
                        for event in events {
                            if let interview::live::Event::Note(line) = event { asker.say(line); }
                        }
                        pairing = Some((session, asker));
                    }
                }
                if let Some((session, asker)) = pairing.as_mut() {
                    let mut finished = false;
                    for event in session.advance(&mut radio, &pairing_records).await? {
                        match event {
                            interview::live::Event::Note(line) => asker.say(line),
                            interview::live::Event::Finished(Err(why)) => {
                                asker.say(format!("FAILED {why}; joining is closed"));
                                finished = true;
                            }
                            interview::live::Event::Finished(Ok(paired)) => {
                                let file = paired.interview.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                                let mine: Vec<_> = sources.iter().filter(|s| u64::from_str_radix(&s.ieee, 16).is_ok_and(|i| i == paired.ieee)).collect();
                                let mut summary = format!("{:016x} at {:#06x}; interview record {file}", paired.ieee, paired.short);
                                if mine.is_empty() {
                                    summary.push_str(". It is not in bench.json yet: add it with --inventory-preview, then --inventory-apply bridges it without a restart");
                                } else {
                                    let endpoints: std::collections::BTreeSet<_> = mine.iter().map(|s| s.matter_endpoint).collect();
                                    let older: std::collections::BTreeSet<_> = mine.iter().filter_map(|s| s.interview.as_deref()).filter(|old| *old != file).collect();
                                    summary.push_str(&format!(". Already bridged as Matter endpoints {endpoints:?}; it keeps working now"));
                                    if !older.is_empty() {
                                        summary.push_str(&format!(". bench.json still names {older:?} for it: point those \"interview\" fields at {file} when convenient"));
                                    }
                                }
                                asker.paired(summary);
                                finished = true;
                            }
                        }
                    }
                    if finished {
                        pairing = None;
                    }
                }
                if let Some(asker) = inventory_asked.take() {
                    let pairing::Kind::Inventory(kind) = asker.1 else { unreachable!("only inventory requests wait here") };
                    if kind != pairing::Inventory::Apply {
                        let answer = (|| -> Result<String> {
                            let plan = (kind == pairing::Inventory::Preview).then(|| inventory::Plan::parse(&asker.2)).transpose()?;
                            Ok(serde_json::to_string_pretty(&inventory::run(&dir, plan.as_ref(), false, &validate_manifest)?)?)
                        })();
                        match answer {
                            Ok(text) => text.lines().for_each(|line| asker.say(line)),
                            Err(e) => asker.say(format!("FAILED {e:#}")),
                        }
                    } else {
                        // Commands in flight, router questions and a pairing session all
                        // carry on into the next pass. Only a device about to lose an
                        // endpoint finishes its commands first: their outcome belongs to
                        // the endpoint as it is now.
                        let replaced = inventory::Plan::parse(&asker.2).map(|plan| plan.replaced()).unwrap_or_default();
                        let unfinished = inventory::unfinished(&replaced, &endpoint_peers, &busy, deferred.iter().map(|(q, _)| q.endpoint));
                        if unfinished.is_empty() {
                            inventory_told = false;
                            match apply_live(&dir, &asker, &update_tx).await {
                                Ok((validated, plan)) => {
                                    let replaced = plan.replaced();
                                    return Ok(Some(Next {
                                        startup: startup.filter(|k| !replaced.contains(&k.0)).collect(),
                                        fresh: plan.changed().into_iter().chain(validated.routes.kinds.keys().copied().filter(|ep| !routes.kinds.contains_key(ep))).collect(),
                                        replaced,
                                        validated,
                                    }));
                                }
                                Err(e) => asker.say(format!("FAILED {e:#}")),
                            }
                        } else {
                            // A command with no deadline gives way, as it does to a newer
                            // command: a device that is gone would hold its own removal up.
                            for &ieee in &unfinished {
                                pipeline::supersede(ieee);
                            }
                            if !inventory_told {
                                let names: Vec<_> = unfinished.iter().map(|&ieee| directory.mesh().device(ieee)).collect();
                                asker.say(format!("Waiting for commands in progress to finish on {}", names.join(", ")));
                                inventory_told = true;
                            }
                            inventory_asked = Some(asker);
                        }
                    }
                }
                let pair_deadline = pairing.as_ref().and_then(|(session, _)| session.deadline());
                let expired = std::mem::take(&mut *retired_refresh.borrow_mut());
                if !expired.is_empty() {
                    transitions.retain(|(ep, _), _| !expired.contains(ep));
                    pending_reads.retain(|(ep, _)| !expired.contains(ep));
                    meter_due.retain(|(ep, _, _), _| !expired.contains(ep));
                    // A read queued for a previous occupant must not follow a reassignment.
                    startup = startup.filter(|(ep, _)| !expired.contains(ep)).collect::<Vec<_>>().into_iter().peekable();
                    // Keep asking a retired receiver-on peer whether it is there; its
                    // check was dropped with the rest of the endpoint's work.
                    let now = Instant::now();
                    for ieee in expired.iter().filter_map(|ep| endpoint_peers.get(ep)).collect::<std::collections::BTreeSet<_>>() {
                        if let Some(&ep) = peer_endpoints.get(ieee).and_then(|eps| eps.first())
                            && alive.borrow().endpoint(*ieee).is_some()
                        {
                            transitions.insert((ep, refresh::Function::Alive), now);
                        }
                    }
                }
                for (ep, ieee, states) in first_state.answers() {
                    // A report may have come meanwhile, or another device have the endpoint.
                    if endpoint_peers.get(&ep) == Some(&ieee) {
                        tx.send_modify(|s| {
                            let mut latest = latest.borrow_mut();
                            for o in states { latest.merge(s, ep, o); }
                        });
                    }
                }
                let ready = std::mem::take(&mut *reacquired.borrow_mut());
                if !ready.is_empty() {
                    let now = Instant::now();
                    // A Tuya query is left out: settings stay unknown until the device
                    // reports them itself (see qualification/membership_fixtures.py).
                    for key in refresh::startup(&routes) {
                        if key.1 != refresh::Function::TuyaQuery
                            && endpoint_peers.get(&key.0).is_some_and(|ieee| ready.contains(ieee))
                        {
                            transitions.insert(key, now);
                        }
                    }
                }
                emulated_sync();
                let now = Instant::now();
                for &ep in routes.emulated.keys() {
                    if !retired_refresh.borrow().contains(&ep) {
                        transitions.insert((ep, refresh::Function::Emulation), emulation_due(ep, now));
                    }
                }
                for (ep, cl, attr) in std::mem::take(&mut *pending_meters.borrow_mut()) {
                    transitions
                        .entry((ep, refresh::Function::Meter(cl,attr)))
                        .or_insert(*meter_due.get(&(ep, cl,attr)).unwrap_or(&Instant::now()));
                }
                {
                    // Router answers and delivery verdicts since the last pass.
                    let mut lines = Vec::new();
                    let asks: Vec<MeshAsk> = mesh_on_air.take().into_iter().chain(mesh_waiting.drain(..)).collect();
                    let mut on_air_again = None;
                    for ask in asks {
                        let response = ask.cluster | 0x8000;
                        if let Some(body) = directory.zdo_reply(ask.short, response, ask.tag, ask.at) {
                            let mut mesh = directory.mesh_mut();
                            let (line, next) = if ask.cluster == mesh::MGMT_LQI_REQ {
                                let page = mesh::lqi_page(&body);
                                let next = page.as_ref().and_then(|p| p.next());
                                let line = page.as_ref().and_then(|p| mesh.neighbours_page(ask.router, p, Instant::now()));
                                if let Some(mesh::Page::Entries { entries, .. }) = &page {
                                    // A parent records each child's receiver-on-when-idle capability.
                                    let parent = mesh.device(ask.router);
                                    for child in entries.iter().filter(|h| h.relationship == 1) {
                                        if let Some(on) = child.receiver_on {
                                            alive.borrow_mut().from_parent(child.ieee, on, &parent);
                                        }
                                    }
                                }
                                let refused = matches!(page, Some(mesh::Page::Refused(_)) | None);
                                (line, match next {
                                    Some(start) => Some((ask.cluster, start)),
                                    None if !refused => Some((mesh::MGMT_RTG_REQ, 0)),
                                    None => None,
                                })
                            } else {
                                let page = mesh::rtg_page(&body);
                                let next = page.as_ref().and_then(|p| p.next());
                                (page.as_ref().and_then(|p| mesh.routes_page(ask.router, p)), next.map(|s| (ask.cluster, s)))
                            };
                            if let Some((cluster, start)) = next {
                                mesh_follow.push_front((ask.router, cluster, start));
                            }
                            if let Some((_, visited)) = crawl.as_mut()
                                && ask.cluster == mesh::MGMT_LQI_REQ
                                && next.is_some_and(|(c, _)| c == mesh::MGMT_RTG_REQ)
                            {
                                for router in mesh.routers_heard_by(ask.router) {
                                    if visited.insert(router) {
                                        mesh.want(router);
                                    }
                                }
                            }
                            lines.extend(line);
                        } else if directory.delivery(ask.short, ask.tag, ask.at) == Some(false) {
                            lines.push(format!("{}: table request not delivered", directory.mesh().device(ask.router)));
                        } else if ask.on_air && directory.delivery(ask.short, ask.tag, ask.at).is_none() {
                            on_air_again = Some(ask);
                        } else {
                            let mut ask = ask;
                            ask.on_air = false;
                            mesh_waiting.push_back(ask);
                        }
                    }
                    mesh_on_air = on_air_again;
                    // Answers that never come: keep the latest few; older ones are given up.
                    while mesh_waiting.len() > MESH_WAITING {
                        if let Some(old) = mesh_waiting.pop_front() {
                            lines.push(format!("{}: no answer to its table request", directory.mesh().device(old.router)));
                        }
                    }
                    for line in lines {
                        eprintln!("{line}");
                        if let Some((asker, _)) = crawl.as_ref() {
                            asker.say(line);
                        }
                    }
                    // A crawl ends once every table question is answered or given up; a
                    // router that never answers keeps it open (interrupt to stop waiting).
                    if crawl.is_some() && mesh_on_air.is_none() && mesh_follow.is_empty() && !directory.mesh().has_wanted() {
                        if mesh_waiting.is_empty() {
                            let (asker, visited) = crawl.take().expect("crawl");
                            asker.say(format!("Crawl finished: {} routers asked", visited.len()));
                        } else if !crawl_told_waiting {
                            crawl_told_waiting = true;
                            let unanswered: Vec<_> = mesh_waiting.iter().map(|a| directory.mesh().device(a.router)).collect();
                            if let Some((asker, _)) = crawl.as_ref() {
                                asker.say(format!("All asked; waiting for {}", unanswered.join(", ")));
                            }
                        }
                    } else {
                        crawl_told_waiting = false;
                    }
                }
                let outcomes = alive.borrow_mut().settle(&directory);
                if !outcomes.is_empty() {
                    tx.send_modify(|s| {
                        for outcome in &outcomes {
                            let (alive::Outcome::Alive(ieee, at) | alive::Outcome::Lost(ieee, at)) = *outcome;
                            if matches!(outcome, alive::Outcome::Alive(..)) && reacquire.borrow_mut().remove(&ieee) {
                                reacquired.borrow_mut().insert(ieee);
                            }
                            for &ep in peer_endpoints.get(&ieee).into_iter().flatten() {
                                match outcome {
                                    alive::Outcome::Alive(..) => s.mark_active(ep, at),
                                    alive::Outcome::Lost(..) => s.mark_unreachable(ep, at),
                                }
                            }
                        }
                    });
                }
                // After the settle pass above, so a page it queued goes out now.
                let mesh_ready = mesh_on_air.is_none() && (!mesh_follow.is_empty() || directory.mesh().has_wanted());
                let work = refresh::next_work(
                    &mut requests,
                    &mut transitions,
                    &mut pending_reads,
                    &mut startup,
                    pipeline::read_room(),
                );
                let unblocked = deferred.iter().position(|(q, _)| {
                    endpoint_peers.get(&q.endpoint).is_none_or(|ieee| !busy.contains(ieee))
                });
                let mut answered_early: Option<tokio::sync::oneshot::Sender<u64>> = None;
                let activity = match unblocked.and_then(|i| deferred.remove(i)) {
                    Some((q, early)) => {
                        answered_early = early;
                        drop(work);
                        device_reports::Activity::Wake(Some(refresh::Work::Request(Some(q))))
                    }
                    None => device_reports::next_or(
                        &mut radio,
                        &directory,
                        |ep, cl| routes.interested(ep, cl),
                        async {
                            tokio::select! {
                                biased;
                                _ = pipeline::ready(pipeline::Scope::Loop) => Some(refresh::Work::Pipeline),
                                result=work=>Some(result),
                                _=lifecycle_wake.changed()=>None,
                                _=delivery_progress.changed()=>None,
                                _ = async {
                                    match pair_deadline {
                                        Some(at) => tokio::time::sleep_until(at).await,
                                        None => std::future::pending().await,
                                    }
                                } => None,
                                _ = std::future::ready(()), if mesh_ready => Some(refresh::Work::Mesh),
                                asked = pair_requests.recv(), if pair_listening && inventory_asked.is_none() => {
                                    match asked {
                                        Some(asker) if asker.1 == pairing::Kind::Config => parameters::answer(&routes.parameters, &parameter_values, asker, &|ieee| alive.borrow().receiver_on(ieee)),
                                        Some(asker) if asker.1 == pairing::Kind::Firmware => firmware_asked = Some(asker),
                                        Some(asker) if matches!(asker.1, pairing::Kind::Inventory(_)) => inventory_asked = Some(asker),
                                        Some(asker) if asker.1 != pairing::Kind::Pair => mesh_asked = Some(asker),
                                        Some(asker) => pair_asked = Some(asker),
                                        None => pair_listening = false,
                                    }
                                    None
                                },
                            }
                        },
                    )
                    .await?,
                };
                // Answer a Matter request once its device work has finished, inline or pipelined.
                macro_rules! complete {
                    ($q:expr, $reply:expr, $mutation:expr, $result:expr, $dequeued:expr) => {{
                        let q: matter_frontend::Request = $q;
                        let reply: std::rc::Rc<std::cell::RefCell<Option<_>>> = $reply;
                        let mutation: controls::Mutation = $mutation;
                        let result: Result<Vec<Observation>> = $result;
                        let dequeued: Instant = $dequeued;
                        use matter_frontend::Operation;
                                retire();
                                if !mutation.current() {
                                    // All state for the previous membership, including uncertain writes, has been retired.
                                    if let Some(reply) = reply.borrow_mut().take() {
                                        let _ = reply.send(Err(matter_frontend::CommandError::Busy));
                                    }
                                    continue;
                                }
                                // Tuya confirmation already uses its read-all query. Do not follow
                                // failure with a standard-cluster read or another mutation.
                                if !routes.tuya.0.contains_key(&q.endpoint) {
                                    refresh::reconcile(
                                        &mut pending_reads,
                                        q.endpoint,
                                        q.operation,
                                        mutation.state(),
                                        result.as_deref().ok(),
                                    );
                                }
                                if mutation.state() == controls::MutationState::MayHaveApplied
                                    && mutation.settles_at().is_none()
                                    && routes.lighting.contains_key(&q.endpoint)
                                    && matches!(q.operation, Operation::Power(_) | Operation::Lighting(_))
                                {
                                    pending_reads.insert((q.endpoint, refresh::Function::Lighting));
                                    if matches!(
                                        q.operation,
                                        Operation::Lighting(
                                            matter_frontend::LightingCommand::RecallGlobalScene
                                                | matter_frontend::LightingCommand::OffWithEffect { .. }
                                        )
                                    ) {
                                        if routes.kinds[&q.endpoint].dimmable() {
                                            pending_reads.insert((q.endpoint, refresh::Function::Level));
                                        }
                                        if routes.kinds[&q.endpoint].color().is_some() {
                                            pending_reads.insert((q.endpoint, refresh::Function::Color));
                                        }
                                    }
                                }
                                if mutation.state() == controls::MutationState::MayHaveApplied
                                    && let Some(since) = mutation.uncertain_since()
                                {
                                    let affected = refresh::affected(&routes,q.endpoint,q.operation);
                                    tx.send_modify(|s| {
                                        latest.borrow_mut().invalidate_older(s, affected, since, since);
                                    });
                                }
                                if let Some(since) = mutation.admitted_at() {
                                    for (endpoint, projection, command) in tuya_cover::targets(&routes.tuya, q.endpoint, q.operation) {
                                        let updates = if result.is_err() && mutation.state() == controls::MutationState::MayHaveApplied {
                                            projection.cover.as_ref().unwrap().borrow_mut().uncertain(since, Instant::now())
                                        } else if result.is_ok() && matches!(q.operation, Operation::Configure { .. }) {
                                            projection.cover.as_ref().unwrap().borrow_mut().accepted(command, tuya_cover::Acceptance { sent: since, received: Instant::now() })
                                        } else { Vec::new() };
                                        tx.send_modify(|s| { let mut latest = latest.borrow_mut(); for observation in updates {latest.merge(s, endpoint, observation);} });
                                    }
                                }
                                // The lamp is still fading: read it when it has finished.
                                if let Some(at) = mutation.settles_at() {
                                    transitions.insert(refresh::on_off(&routes, q.endpoint), at);
                                }
                                if let Ok(ref updates) = result {
                                    let received = Instant::now();
                                    if let Some((function, delay)) =
                                        refresh::transition(q.operation, updates)
                                    {
                                        let key = (q.endpoint, function);
                                        transitions.remove(&key);
                                        if let Some(delay) = delay {
                                            transitions.insert(key, received + delay);
                                        }
                                    }
                                    // Configuration getters return their correlated reply directly.
                                    // Publishing that read as a report would refresh its own
                                    // subscription and create a read/notify feedback loop.
                                    if !matches!(q.operation, Operation::ReadStartup { .. }) {
                                        tx.send_modify(|s| {
                                            let mut latest = latest.borrow_mut();
                                            for &observation in updates {
                                                latest.merge(s, q.endpoint, observation);
                                            }
                                        });
                                    }
                                }
                                let receipt = result
                                    .map(|updates| matter_frontend::Receipt {
                                        settled: None,
                                        revision: tx.borrow().revision(),
                                        confirmed: updates
                                            .into_iter()
                                            .map(|o| ((q.endpoint, o.cluster, o.attr), o.value))
                                            .collect(),
                                    })
                                    .map_err(|error| {
                                        error
                                            .downcast_ref::<matter_frontend::CommandError>()
                                            .copied()
                                            .unwrap_or(matter_frontend::CommandError::Failure)
                                    });
                                stats::command(
                                    q.endpoint,
                                    &q.operation,
                                    dequeued.saturating_duration_since(q.submitted),
                                    dequeued.elapsed(),
                                    receipt.is_ok(),
                                );
                                log::info!(
                                    target: "latency",
                                    "command {} {:?}: queued {} us, sent after {} us, done after {} us{}",
                                    q.endpoint,
                                    q.operation,
                                    dequeued.saturating_duration_since(q.submitted).as_micros(),
                                    mutation
                                        .admitted_at()
                                        .map_or(0, |at| at.saturating_duration_since(dequeued).as_micros()),
                                    dequeued.elapsed().as_micros(),
                                    if receipt.is_err() { " (failed)" } else { "" }
                                );
                                if let Some(reply) = reply.borrow_mut().take() {
                                    let _ = reply.send(receipt);
                                }
                    }};
                }
                match activity {
                    device_reports::Activity::Report(report) => handle(&report)?,
                    device_reports::Activity::Wake(None) => retire(),
                    device_reports::Activity::Wake(Some(refresh::Work::Mesh)) => {
                        let next = mesh_follow.pop_front().or_else(|| directory.mesh_mut().next_wanted().map(|r| (r, mesh::MGMT_LQI_REQ, 0)));
                        if let Some((router, cluster, start)) = next {
                            // Only an address the bridge already holds: a table question never
                            // starts an address discovery.
                            match directory.lookup(&mut radio, router).await {
                                Ok(Some(member)) => {
                                    let at = Instant::now();
                                    match member.send_zdo(&mut radio, cluster, &[start], &mut sequence).await {
                                        Ok(tag) => mesh_on_air = Some(MeshAsk { router, short: member.short(), tag, at, cluster, on_air: true }),
                                        Err(e) => eprintln!("{}: table request not sent: {e:#}", directory.mesh().device(router)),
                                    }
                                }
                                Ok(None) => eprintln!("{}: address not known; table not asked", directory.mesh().device(router)),
                                Err(e) => eprintln!("{}: table not asked: {e:#}", directory.mesh().device(router)),
                            }
                        }
                    }
                    device_reports::Activity::Wake(Some(refresh::Work::Request(Some(request)))) => {
                        let q: matter_frontend::Request = request;
                        let dequeued = Instant::now();
                        if let Some(&ieee) = endpoint_peers.get(&q.endpoint)
                            && busy.contains(&ieee)
                        {
                            // A command with no deadline that is still waiting for this
                            // device's answer gives way to this one.
                            pipeline::supersede(ieee);
                            // A controller's absolute light command waiting behind the light's
                            // previous one is answered now, as it would be on send: the controller
                            // sends its next slider position only after this answer. A newer one of
                            // the same kind replaces it before it is sent (see supersede.rs).
                            let mut q = q;
                            let mut early = None;
                            if q.permit.is_none()
                                && answered_early.is_none()
                                && supersede::absolute(q.operation)
                                && pipeline::job(&routes, &q).is_some()
                            {
                                // Only a command already answered when it was queued may be dropped.
                                if let Some((old, _)) = supersede::superseded(
                                    deferred.iter().map(|(w, early)| (w.endpoint, w.operation, early.is_some())),
                                    q.endpoint,
                                    q.operation,
                                )
                                .and_then(|i| deferred.remove(i))
                                {
                                    log::info!(target: "latency", "command {} {:?}: replaced by {:?} before sending", old.endpoint, old.operation, q.operation);
                                }
                                let (settle, on_settled) = tokio::sync::oneshot::channel();
                                let reply = std::mem::replace(&mut q.reply, tokio::sync::oneshot::channel().0);
                                let _ = reply.send(Ok(matter_frontend::Receipt {
                                    revision: tx.borrow().revision(),
                                    confirmed: Vec::new(),
                                    settled: Some(on_settled),
                                }));
                                log::info!(target: "latency", "command {} {:?}: answered when queued", q.endpoint, q.operation);
                                early = Some(settle);
                            }
                            deferred.push_back((q, early.or(answered_early.take())));
                            continue;
                        }
                        if (q.reply.is_closed() && answered_early.is_none())
                            || (q.deadline <= Instant::now() && !pipeline::unbounded(&routes, &q))
                            || q.permit.as_ref().is_some_and(|p| !p.current())
                        {
                            continue;
                        }
                        use matter_frontend::Operation;
                        let mut mutation = controls::Mutation::new(q.permit.clone());
                        if let Some(&ieee) = endpoint_peers.get(&q.endpoint) {
                            mutation.bind(controls::MembershipWindow {ieee, submitted:q.submitted, changes:directory.subscribe_invalidations()});
                        }
                        if !mutation.current() {
                            let _ = q.reply.send(Err(matter_frontend::CommandError::Busy));
                            continue;
                        }
                        if let Operation::Color(command) = q.operation
                            && !command.is_configuration()
                        {
                            let projection = tx.clone();
                            let endpoint = q.endpoint;
                            mutation.on_admission(move |at| projection.send_modify(|s| s.mark_transition(endpoint,0x300,at)));
                        }
                        if let Some(job) = pipeline::job(&routes, &q) {
                            let ieee = endpoint_peers.get(&q.endpoint).copied();
                            if let Some(ieee) = ieee {
                                busy.insert(ieee);
                            }
                            let mut q = q;
                            let reply = std::rc::Rc::new(std::cell::RefCell::new(Some(std::mem::replace(
                                &mut q.reply,
                                tokio::sync::oneshot::channel().0,
                            ))));
                            // A controller's own command is answered once the radio has sent it.
                            // Controllers switch a room one light at a time, each after the last
                            // answer, so waiting for the device here adds up across the room. The
                            // device's answer and read-back still follow, and what the device
                            // reads back is reported as state. A scene keeps its receipt of
                            // confirmed values.
                            let mut settled = answered_early.take();
                            if q.permit.is_none() && settled.is_none() {
                                let (settle, on_settled) = tokio::sync::oneshot::channel();
                                settled = Some(settle);
                                let mut on_settled = Some(on_settled);
                                let early = reply.clone();
                                let revision = tx.borrow().revision();
                                let (endpoint, operation) = (q.endpoint, q.operation);
                                mutation.on_sent(move || {
                                    log::info!(
                                        target: "latency",
                                        "command {endpoint} {operation:?}: answered on send after {} us",
                                        dequeued.elapsed().as_micros()
                                    );
                                    if let Some(reply) = early.borrow_mut().take() {
                                        let _ = reply.send(Ok(matter_frontend::Receipt {
                                            revision,
                                            confirmed: Vec::new(),
                                            settled: on_settled.take(),
                                        }));
                                    }
                                });
                            }
                            let deadline = q.deadline;
                            pipeline::start(async move {
                                let result = job.run(deadline, &mut mutation).await;
                                pipeline::Outcome { request: q, reply, mutation, settled, result, dequeued, ieee }
                            });
                            continue;
                        }
                        let result = match q.operation {
                            Operation::SelectMode(value) if routes.multistate.contains_key(&q.endpoint) => {
                                let (peer, m) = &routes.multistate[&q.endpoint];
                                multistate::execute(&mut radio, &mut directory, *peer, m, value,
                                    &mut sequence, q.deadline, &mut handle, &mut mutation).await
                            }
                            Operation::SelectMode(value) => {
                                match routes.tuya.setting(q.endpoint).filter(|p| p.kind == Kind::ModeSelect) {
                                    Some(p) => p.configure(&mut radio, &mut directory,
                                        p.setting_field().ok_or_else(|| anyhow::anyhow!("unbound mode"))?,
                                        i64::from(value), &mut sequence, q.deadline, &mut handle, &mut mutation).await,
                                    None => Err(anyhow::anyhow!("unbound mode")),
                                }
                            }
                            op @ (Operation::Sensitivity(_) | Operation::HoldTime(_)) => {
                                let (field, value) = match op {
                                    Operation::Sensitivity(v) => (4, i64::from(v)),
                                    Operation::HoldTime(v) => (7, i64::from(v) * 1000),
                                    _ => unreachable!(),
                                };
                                match routes.tuya.setting(q.endpoint).filter(|p| p.radar.is_some()) {
                                    Some(p) => p.configure(&mut radio, &mut directory, field, value, &mut sequence, q.deadline, &mut handle, &mut mutation).await,
                                    None => Err(anyhow::anyhow!("unbound radar setting")),
                                }
                            },
                            Operation::Configure { field, value } => {
                                match routes.tuya.configuration(q.endpoint) {
                                    Some(p) => {
                                        p.configure(
                                            &mut radio,
                                            &mut directory,
                                            field,
                                            value,
                                            &mut sequence,
                                            q.deadline,
                                            &mut handle,
                                            &mut mutation,
                                        )
                                        .await
                                    }
                                    None => Err(anyhow::anyhow!("unbound configuration")),
                                }
                            }
                            Operation::ReadStartup { level } if routes.emulated.get(&q.endpoint).is_some_and(|p| if level { p.startup_level } else { p.startup }) => {
                                let em = emulation.borrow();
                                let light = &em.lights[&q.endpoint];
                                let value = if level { light.startup_level() } else { light.startup_on_off() };
                                Ok(vec![Observation::known(if level { 8 } else { 6 }, if level { 0x4000 } else { 0x4003 }, value.expect("emulated part"), Instant::now())])
                            }
                            Operation::Lighting(command) if routes.emulated.get(&q.endpoint).is_some_and(|p| match command {
                                matter_frontend::LightingCommand::Startup(_) => p.startup,
                                _ => p.timers,
                            }) => {
                                let now = Instant::now();
                                let plan = {
                                    let samples = tx.borrow();
                                    let ep = q.endpoint;
                                    emulation.borrow_mut().lights.get_mut(&ep).expect("emulated").begin(command, now, |cl, attr| samples.get(&(ep, cl, attr)).and_then(|s| s.value))
                                };
                                match plan {
                                    Err(e) => Err(e),
                                    Ok(plan) => {
                                        let mut confirmed = Vec::new();
                                        let mut failure = None;
                                        for action in plan.actions {
                                            match emulation::execute(action, q.endpoint, &routes, &mut radio, &mut directory, &mut sequence, q.deadline, &mut handle, &mut mutation).await {
                                                Ok(updates) => {
                                                    tx.send_modify(|s| { let mut latest = latest.borrow_mut(); for &o in &updates { latest.merge(s, q.endpoint, o); } });
                                                    confirmed.extend(updates);
                                                }
                                                Err(e) => { failure = Some(e); break; }
                                            }
                                        }
                                        emulated_sync();
                                        emulation.borrow_mut().lights.get_mut(&q.endpoint).expect("emulated").finish(Instant::now(), failure.is_none());
                                        // Publish the settled timers, then save.
                                        republished.borrow_mut().remove(&q.endpoint);
                                        let now = Instant::now();
                                        let em = emulation.borrow();
                                        let light = &em.lights[&q.endpoint];
                                        confirmed.extend(light.observations(now));
                                        if let matter_frontend::LightingCommand::Startup(_) = command {
                                            confirmed.push(Observation::known(6, 0x4003, light.startup_on_off().expect("emulated part"), now));
                                        }
                                        drop(em);
                                        if let Err(e) = emulation.borrow_mut().save_if_dirty() {
                                            eprintln!("Cannot save emulated Lighting state: {e:#}");
                                        }
                                        match failure { Some(e) => Err(e), None => Ok(confirmed) }
                                    }
                                }
                            }
                            Operation::Level(matter_frontend::LevelCommand::Startup(value)) if routes.emulated.get(&q.endpoint).is_some_and(|p| p.startup_level) => {
                                let mut em = emulation.borrow_mut();
                                let light = em.lights.get_mut(&q.endpoint).expect("emulated");
                                light.set_startup_level(value).map(|()| vec![Observation::known(8, 0x4000, light.startup_level().expect("emulated part"), Instant::now())])
                                    .and_then(|v| em.save_if_dirty().map(|()| v))
                            }
                            Operation::Color(matter_frontend::ColorCommand::Startup(value)) if routes.emulated.get(&q.endpoint).is_some_and(|p| p.startup_temperature) => {
                                match routes.kinds[&q.endpoint].color().and_then(|c| c.temperature) {
                                    None => Err(anyhow::anyhow!("colour temperature is not supported")),
                                    Some(limits) => {
                                        let mut em = emulation.borrow_mut();
                                        let light = em.lights.get_mut(&q.endpoint).expect("emulated");
                                        light.set_startup_mireds(value, (limits.min_mireds, limits.max_mireds))
                                            .map(|()| vec![Observation::known(0x300, 0x4010, value.unwrap_or(u16::MAX), Instant::now())])
                                            .and_then(|v| em.save_if_dirty().map(|()| v))
                                    }
                                }
                            }
                            Operation::IdentifyEffect(effect) if routes.emulated_effects.contains(&q.endpoint) => {
                                match (emulation::identify_seconds(effect), routes.identify_peers.get(&q.endpoint)) {
                                    (_, None) => Err(anyhow::anyhow!("unbound Identify")),
                                    (None, Some(_)) if matches!(effect, 0xfe) => Ok(Vec::new()),
                                    (None, Some(_)) => Err(anyhow::anyhow!("reserved Identify effect")),
                                    (Some(seconds), Some(&peer)) => identification::execute(&mut radio, &mut directory, peer, seconds, &mut sequence, q.deadline, &mut handle, &mut mutation).await,
                                }
                            }
                            // The outlet reports its power-on setting with its other
                            // datapoints, and the read-all at startup asks for them.
                            Operation::ReadStartup { level: false } if routes.tuya.power(q.endpoint).is_some() => {
                                let path = (q.endpoint, 6, 0x4003);
                                Ok(tx.borrow().get(&path).map(|s| Observation { cluster: 6, attr: 0x4003, value: s.value, received: s.received }).into_iter().collect())
                            }
                            Operation::Lighting(matter_frontend::LightingCommand::Startup(value)) if routes.tuya.power(q.endpoint).is_some() => {
                                routes.tuya.power(q.endpoint).expect("checked").set_startup(&mut radio, &mut directory, value, &mut sequence, q.deadline, &mut handle, &mut mutation).await
                            }
                            Operation::ReadStartup { level } => match routes
                                .lighting
                                .get(&q.endpoint)
                            {
                                Some(&peer) if level && routes.kinds[&q.endpoint].dimmable() => {
                                    dimming::read_startup(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                    )
                                    .await
                                }
                                Some(&peer) if !level => {
                                    lighting::read_startup(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                    )
                                    .await
                                }
                                _ => Err(anyhow::anyhow!("unbound Lighting startup configuration")),
                            },
                            Operation::Lighting(command) => {
                                match routes.lighting.get(&q.endpoint) {
                                    Some(&peer) => {
                                        lighting::execute(
                                            &mut radio,
                                            &mut directory,
                                            peer,
                                            command,
                                            &mut sequence,
                                            q.deadline,
                                            &mut handle,
                                            &mut mutation,
                                        )
                                        .await
                                    }
                                    None => {
                                        Err(anyhow::anyhow!("unbound physical Lighting server"))
                                    }
                                }
                            }
                            Operation::Heat(command) => match routes.thermostats.get(&q.endpoint) {
                                Some(&(peer, limits)) => {
                                    thermostat::execute(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        limits,
                                        command,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                None => Err(anyhow::anyhow!("unbound thermostat")),
                            },
                            Operation::Barrier(percent) => match routes.barriers.get(&q.endpoint) {
                                Some(&peer) => {
                                    barrier::execute(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        percent,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                None => Err(anyhow::anyhow!("unbound barrier")),
                            },
                            Operation::PumpMode { attribute, value } => match routes.pumps.get(&q.endpoint) {
                                Some(&(peer, p)) => {
                                    pump::execute(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        p,
                                        (attribute, value),
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                None => Err(anyhow::anyhow!("unbound pump")),
                            },
                            Operation::Lock(lock) => match routes.door_locks.get(&q.endpoint) {
                                Some(&(peer, _)) => {
                                    door_lock::execute(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        lock,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                None => Err(anyhow::anyhow!("unbound door lock")),
                            },
                            Operation::ThermostatUi { attribute, value } => {
                                match routes.thermostat_ui.get(&q.endpoint) {
                                    Some(&(peer, visibility)) => {
                                        thermostat_ui::execute(
                                            &mut radio,
                                            &mut directory,
                                            peer,
                                            visibility,
                                            (attribute, value),
                                            &mut sequence,
                                            q.deadline,
                                            &mut handle,
                                            &mut mutation,
                                        )
                                        .await
                                    }
                                    None => Err(anyhow::anyhow!("unbound thermostat display")),
                                }
                            }
                            Operation::Fan(mode) => match routes.fans.get(&q.endpoint) {
                                Some(&(peer, fan_sequence)) => {
                                    fan::execute(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        fan_sequence,
                                        mode,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                None => Err(anyhow::anyhow!("unbound fan")),
                            },
                            Operation::Power(op) if routes.tuya.power(q.endpoint).is_some() => {
                                routes
                                    .tuya
                                    .power(q.endpoint)
                                    .expect("checked")
                                    .power(
                                        &mut radio,
                                        &mut directory,
                                        op,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                            }
                            Operation::Power(op) if routes.binary_outputs.contains_key(&q.endpoint) => {
                                binary_output::execute(
                                    &mut radio,
                                    &mut directory,
                                    routes.binary_outputs[&q.endpoint],
                                    op,
                                    &mut sequence,
                                    q.deadline,
                                    &mut handle,
                                    &mut mutation,
                                )
                                .await
                            }
                            Operation::Power(op) => match routes.power.get(&q.endpoint) {
                                Some(&peer) => controls::execute(
                                    &mut radio,
                                    &mut directory,
                                    peer,
                                    op,
                                    &mut sequence,
                                    q.deadline,
                                    &mut handle,
                                    &mut mutation,
                                )
                                .await
                                .map(|v| {
                                    vec![Observation::known(6, 0, i32::from(v.value), v.received)]
                                }),
                                None => Err(anyhow::anyhow!("unbound OnOff")),
                            },
                            Operation::Level(op)
                                if routes
                                    .kinds
                                    .get(&q.endpoint)
                                    .is_some_and(|kind| kind.dimmable()) =>
                            {
                                dimming::execute(
                                    &mut radio,
                                    &mut directory,
                                    routes.power[&q.endpoint],
                                    routes.level_quirks.get(&q.endpoint).copied(),
                                    op,
                                    &mut sequence,
                                    q.deadline,
                                    &mut handle,
                                    &mut mutation,
                                )
                                .await
                            }
                            Operation::Color(op) => match routes.kinds.get(&q.endpoint).and_then(|kind|kind.color()) {
                                Some(limits) => {
                                    color::execute(
                                        &mut radio,
                                        &mut directory,
                                        routes.power[&q.endpoint],
                                        limits,
                                        op,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                _ => Err(anyhow::anyhow!("unbound colour control")),
                            },
                            Operation::Cover(op) if routes.tuya.cover(q.endpoint).is_some() => {
                                let p = routes.tuya.cover(q.endpoint).unwrap();
                                tuya_cover::execute(&mut radio, &mut directory, p.peer, p.device, op, &mut sequence, q.deadline, &mut handle, &mut mutation)
                                    .await.map(|at| p.cover.as_ref().unwrap().borrow_mut().accepted(op, at))
                            }
                            Operation::Cover(op) => match routes.covers.get(&q.endpoint) {
                                Some(&peer) => {
                                    covers::execute(
                                        &mut radio,
                                        &mut directory,
                                        peer,
                                        op,
                                        &mut sequence,
                                        q.deadline,
                                        &mut handle,
                                        &mut mutation,
                                    )
                                    .await
                                }
                                None => Err(anyhow::anyhow!("unbound cover")),
                            },
                            Operation::IdentifyEffect(effect) => {
                                match routes.identify_peers.get(&q.endpoint).filter(|_| routes.features.identification_effects.contains(&q.endpoint)) {
                                    Some(&peer) => identification::effect(&mut radio, &mut directory, peer, effect,
                                        &mut sequence, q.deadline, &mut handle, &mut mutation).await,
                                    None => Err(anyhow::anyhow!("unbound Identify effect")),
                                }
                            }
                            Operation::Identify(seconds) => {
                                match routes.identify_peers.get(&q.endpoint) {
                                    Some(&peer) => {
                                        identification::execute(
                                            &mut radio,
                                            &mut directory,
                                            peer,
                                            seconds,
                                            &mut sequence,
                                            q.deadline,
                                            &mut handle,
                                            &mut mutation,
                                        )
                                        .await
                                    }
                                    None => Err(anyhow::anyhow!("unbound Identify")),
                                }
                            }
                            _ => Err(anyhow::anyhow!("unbound Matter control")),
                        };
                        let mut q = q;
                        let reply = std::rc::Rc::new(std::cell::RefCell::new(Some(std::mem::replace(
                            &mut q.reply,
                            tokio::sync::oneshot::channel().0,
                        ))));
                        complete!(q, reply, mutation, result, dequeued);
                    }
                    device_reports::Activity::Wake(Some(refresh::Work::Pipeline)) => {
                        pipeline::serve(&mut radio, &directory, &mut sequence).await;
                        pipeline::sweep(&radio, &directory);
                        while let Some(finished) = pipeline::finished() {
                            let freed = match &finished {
                                pipeline::Finished::Command(o) => o.ieee,
                                pipeline::Finished::Read(r) => Some(r.ieee),
                                pipeline::Finished::Task => None,
                            };
                            if let Some(ieee) = freed {
                                busy.remove(&ieee);
                                // Reads held for this device are due again now.
                                held_reads.retain(|&(key, reconcile)| {
                                    if endpoint_peers.get(&key.0) != Some(&ieee) {
                                        return true;
                                    }
                                    if reconcile {
                                        pending_reads.insert(key);
                                    } else {
                                        transitions.insert(key, Instant::now());
                                    }
                                    false
                                });
                            }
                            match finished {
                                pipeline::Finished::Command(o) => {
                                    let settled = o.settled;
                                    complete!(o.request, o.reply, o.mutation, o.result, o.dequeued);
                                    // The read-back is in the samples: a scene stored once the model
                                    // has projected this revision captures it.
                                    if let Some(settled) = settled {
                                        let _ = settled.send(tx.borrow().revision());
                                    }
                                }
                                pipeline::Finished::Read(r) => {
                                    retire();
                                    if retired_refresh.borrow().contains(&r.key.0) { continue; }
                                    let Ok(updates) = r.result else { continue; };
                                    if retired.borrow().get(&r.ieee).is_some_and(|&at| at >= r.started) {
                                        continue;
                                    }
                                    let received = Instant::now();
                                    if (r.reconcile || r.key.1 == refresh::Function::Lighting)
                                        && let Some(delay) = refresh::remaining(r.key.1, &updates)
                                    {
                                        transitions.insert(r.key, received + delay);
                                    }
                                    tx.send_modify(|state| {
                                        let mut latest = latest.borrow_mut();
                                        for observation in updates {
                                            latest.merge(state, r.key.0, observation);
                                        }
                                    });
                                }
                                pipeline::Finished::Task => {}
                            }
                        }
                    }
                    device_reports::Activity::Wake(Some(refresh::Work::Request(None))) => return Ok(None),
                    device_reports::Activity::Wake(Some(
                        refresh::Work::Refresh(key) | refresh::Work::Reconcile(key),
                    )) if key.1 == refresh::Function::Alive => {
                        retire();
                        if retired_refresh.borrow().contains(&key.0) { continue; }
                        let Some(&ieee) = endpoint_peers.get(&key.0) else { continue; };
                        let now = Instant::now();
                        let until = now + Duration::from_secs(2);
                        alive.borrow_mut().give_up_describe(ieee, &directory);
                        let step = alive.borrow().next(ieee, now);
                        match step {
                            alive::Step::Never => {}
                            alive::Step::Later(at) => { transitions.insert(key, at); }
                            alive::Step::Describe => {
                                match alive::describe(ieee, &mut radio, &mut directory, &mut sequence, until, &mut handle).await {
                                    Ok(sent) => alive.borrow_mut().describing(ieee, sent),
                                    Err(e) if e.is::<device_reports::Unlocated>() => alive.borrow_mut().unlocated(ieee, now, directory.heard(ieee)),
                                    Err(_) => {}
                                }
                                transitions.insert(key, now + alive::CHECK_AFTER);
                            }
                            alive::Step::Ping => {
                                let endpoint = alive.borrow().endpoint(ieee);
                                if let Some(endpoint) = endpoint {
                                    match alive::ping(ieee, endpoint, &mut radio, &mut directory, &mut sequence, until, &mut handle).await {
                                        Ok(sent) => alive.borrow_mut().pinging(ieee, sent),
                                        Err(e) if e.is::<device_reports::Unlocated>() => alive.borrow_mut().unlocated(ieee, now, directory.heard(ieee)),
                                        Err(_) => {}
                                    }
                                }
                                transitions.insert(key, now + alive::CHECK_AFTER);
                            }
                        }
                    }
                    device_reports::Activity::Wake(Some(
                        refresh::Work::Refresh(key) | refresh::Work::Reconcile(key),
                    )) if key.1 == refresh::Function::Emulation => {
                        retire();
                        let ep = key.0;
                        if retired_refresh.borrow().contains(&ep) || !emulation.borrow().contains(ep) { continue; }
                        let now = Instant::now();
                        let until = now + Duration::from_secs(4);
                        let ieee = endpoint_peers[&ep];
                        let mut actions = owed.borrow_mut().remove(&ep).unwrap_or_default();
                        if let Some(action) = emulation.borrow_mut().lights.get_mut(&ep).and_then(|l| l.tick(now)) {
                            eprintln!("Emulated Lighting: endpoint {ep} OnTime ran out; sending Off");
                            actions.push(action);
                        }
                        let up = {
                            let mut ups = power_ups.borrow_mut();
                            if ups.get(&ep).is_some_and(|&(_, due)| due <= now) { ups.remove(&ep).map(|(up, _)| up) } else { None }
                        };
                        if let Some(up) = up.filter(|up| up.on.is_some() || up.level.is_some() || up.mireds.is_some()) {
                            // Read what the lamp chose by itself before correcting it.
                            let mut seen = Vec::new();
                            if let Ok(on) = refresh::read((ep, refresh::Function::Power), &routes, &mut radio, &mut directory, &mut sequence, until, &mut handle).await {
                                seen.extend(on);
                            }
                            if up.level.is_some() && let Some(&peer) = routes.power.get(&ep) && let Ok(values) = dimming::refresh(&mut radio, &mut directory, peer, false, &mut sequence, until, &mut handle).await {
                                seen.extend(values);
                            }
                            if up.mireds.is_some() && let Some(&peer) = routes.power.get(&ep) && let Some(mut features) = routes.kinds[&ep].color() {
                                features.startup_temperature = false;
                                if let Ok(values) = color::refresh(&mut radio, &mut directory, peer, features, &mut sequence, until, &mut handle).await {
                                    seen.extend(values);
                                }
                            }
                            let now_on = seen.iter().find(|o| (o.cluster, o.attr) == (6, 0)).and_then(|o| o.value).map(|v| v == 1);
                            let now_level = seen.iter().find(|o| (o.cluster, o.attr) == (8, 0)).and_then(|o| o.value).and_then(|v| u8::try_from(v).ok());
                            let now_mireds = seen.iter().find(|o| (o.cluster, o.attr) == (0x300, 7)).and_then(|o| o.value).and_then(|v| u16::try_from(v).ok());
                            tx.send_modify(|s| { let mut latest = latest.borrow_mut(); for &o in &seen { latest.merge(s, ep, o); } });
                            if now_on.is_none() {
                                eprintln!("Emulated Lighting: endpoint {ep} did not answer after power-up; power-on settings not applied");
                            } else {
                                let more = up.actions(now_on, now_level, now_mireds);
                                eprintln!("Emulated Lighting: endpoint {ep} powered up {now_on:?}/{now_level:?}/{now_mireds:?}; applying {more:?}");
                                actions.extend(more);
                            }
                        }
                        for action in actions {
                            let mut mutation = controls::Mutation::new(None);
                            mutation.bind(controls::MembershipWindow { ieee, submitted: Instant::now(), changes: directory.subscribe_invalidations() });
                            match emulation::execute(action, ep, &routes, &mut radio, &mut directory, &mut sequence, Instant::now() + Duration::from_secs(4), &mut handle, &mut mutation).await {
                                Ok(updates) => {
                                    if let Some(at) = mutation.settles_at() {
                                        transitions.insert(refresh::on_off(&routes, ep), at);
                                    }
                                    tx.send_modify(|s| { let mut latest = latest.borrow_mut(); for o in updates { latest.merge(s, ep, o); } })
                                }
                                Err(e) => {
                                    eprintln!("Emulated Lighting: endpoint {ep} {action:?} failed: {e:#}");
                                    if mutation.state() == controls::MutationState::MayHaveApplied {
                                        pending_reads.insert((ep, refresh::Function::Power));
                                    }
                                }
                            }
                        }
                        retire();
                        republished.borrow_mut().remove(&ep);
                        emulated_sync();
                    }
                    device_reports::Activity::Wake(
                        Some(work @ (refresh::Work::Refresh(key) | refresh::Work::Reconcile(key))),
                    ) => {
                        retire();
                        if retired_refresh.borrow().contains(&key.0) { continue; }
                        let started = Instant::now();
                        let until = started + Duration::from_secs(2);
                        // A lamp's or outlet's state is read in the pipeline, so a
                        // controller's command does not wait for the device's answer.
                        // A device's reads and commands still go one at a time.
                        if let Some(read) = pipeline::read(&routes, key)
                            && let Some(&ieee) = endpoint_peers.get(&key.0)
                        {
                            let reconcile = matches!(work, refresh::Work::Reconcile(_));
                            if busy.contains(&ieee) {
                                if !held_reads.contains(&(key, reconcile)) {
                                    held_reads.push((key, reconcile));
                                }
                            } else {
                                busy.insert(ieee);
                                pipeline::start_read(async move {
                                    let result = read.run(until).await;
                                    pipeline::ReadOutcome { key, reconcile, started, ieee, result }
                                });
                            }
                            continue;
                        }
                        // A meter report queues every quantity of its device. Read the
                        // ones already due together so they share transactions.
                        let keys = if matches!(key.1, refresh::Function::Meter(..)) {
                            let expired = retired_refresh.borrow();
                            let companions: Vec<_> = refresh::meter_companions(
                                key,
                                &routes,
                                &transitions,
                                started + Duration::from_millis(500),
                            )
                            .into_iter()
                            .filter(|k| !expired.contains(&k.0))
                            .collect();
                            for k in &companions {
                                transitions.remove(k);
                            }
                            std::iter::once(key).chain(companions).collect()
                        } else {
                            vec![key]
                        };
                        let results = if keys.len() > 1 {
                            refresh::read_meters(
                                &keys,
                                &routes,
                                &mut radio,
                                &mut directory,
                                &mut sequence,
                                until,
                                &mut handle,
                            )
                            .await
                        } else {
                            vec![
                                refresh::read(
                                    key,
                                    &routes,
                                    &mut radio,
                                    &mut directory,
                                    &mut sequence,
                                    until,
                                    &mut handle,
                                )
                                .await,
                            ]
                        };
                        retire();
                        for (key, result) in keys.into_iter().zip(results) {
                            let Ok(updates) = result else {
                                continue;
                            };
                            if endpoint_peers.get(&key.0).and_then(|id| retired.borrow().get(id).copied()).is_some_and(|at| at >= started) {
                                continue;
                            }
                            let received = Instant::now();
                            if (matches!(work, refresh::Work::Reconcile(_))
                                || key.1 == refresh::Function::Lighting)
                                && let Some(delay) = refresh::remaining(key.1, &updates)
                            {
                                transitions.insert(key, received + delay);
                            }
                            if let refresh::Function::Meter(cl,attr) = key.1 {
                                meter_due.insert((key.0, cl,attr), received + Duration::from_secs(1));
                            }
                            tx.send_modify(|state| {
                                let mut latest = latest.borrow_mut();
                                for observation in updates {
                                    latest.merge(state, key.0, observation);
                                }
                            });
                        }
                    }
                }
            }
        };
        let motion_expiry = async {
            loop {
                routes.motion.wait_due().await;
                retire();
                tx.send_if_modified(|s| routes.motion.expire(s, Instant::now()));
            }
        };
        // Only a copy of the values is taken here; the writer thread does the I/O.
        let checkpoint = async {
            let start = tx.borrow().revision();
            let (mut copied, mut flushed, mut last_flush) = (start, start, Instant::now());
            loop {
                tokio::time::sleep(cache::CHECKPOINT).await;
                let revision = tx.borrow().revision();
                let flush = revision != flushed && last_flush.elapsed() >= flush_every;
                if !flush && (revision == copied || !state_writer.has_volatile()) {
                    continue;
                }
                state_writer.offer(tx.borrow().clone(), alive.borrow().listening(), flush);
                copied = revision;
                if flush {
                    (flushed, last_flush) = (revision, Instant::now());
                }
            }
        };
        polled = true;
        let pass = tokio::select! {
            ()=motion_expiry=>unreachable!(),
            ()=checkpoint=>unreachable!(),
            result=receive=>result,
            result=&mut server=>{ served = true; result.map(|()| None) },
            result=controller.finished()=>result.map(|()| None),
            _=term.recv()=>Ok(None),
            result=tokio::signal::ctrl_c()=>result.map(|()| None).map_err(Into::into),
        };
        state_writer.finish(tx.borrow().clone(), alive.borrow().listening());
        pass
        }.await;
        match pass {
            Ok(Some(next)) => {
                // Endpoints whose sources were replaced or retired start
                // afresh; the rest keep their values, timers and schedules.
                let now = Instant::now();
                tx.send_modify(|s| latest.borrow_mut().forget(s, next.replaced.iter().copied(), now));
                for &ep in &next.replaced { first_state.forget(ep); }
                transitions.retain(|(ep, _), _| !next.replaced.contains(ep));
                pending_reads.retain(|(ep, _)| !next.replaced.contains(ep));
                meter_due.retain(|(ep, _, _), _| !next.replaced.contains(ep));
                pending_meters.borrow_mut().retain(|(ep, _, _)| !next.replaced.contains(ep));
                held_reads.retain(|((ep, _), _)| !next.replaced.contains(ep));
                retired_refresh.borrow_mut().retain(|ep| !next.replaced.contains(ep));
                let Validated { sources, mut routes, .. } = next.validated;
                // A new or changed endpoint starts with what is known of its
                // device: not answering, or else reachable, as every bridged
                // endpoint is until a membership event. A quiet device, such
                // as a button, has nothing to prove it is there until it next
                // sends something, and its silence is not an outage.
                let peers: std::collections::BTreeMap<u16, u64> = sources
                    .iter()
                    .filter_map(|s| Some((s.matter_endpoint, u64::from_str_radix(&s.ieee, 16).ok()?)))
                    .collect();
                tx.send_modify(|s| {
                    s.set_quiet(next.fresh.iter().copied());
                    for ep in &next.fresh {
                        let Some(&ieee) = peers.get(ep) else { continue };
                        if alive.borrow().is_down(ieee) {
                            s.mark_unreachable(*ep, now);
                        } else {
                            let heard = directory.mesh().heard(ieee).filter(|_| !next.replaced.contains(ep));
                            s.mark_active(*ep, heard.unwrap_or(now));
                        }
                    }
                });
                routes.motion.carry(std::mem::take(&mut current.1.motion), |ep| !next.replaced.contains(&ep));
                current = (sources, routes);
                reloaded = Some(Reloaded { fresh: next.fresh, startup: next.startup });
            }
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        }
        };
        // Close the controllers' sessions before going, so each opens a new
        // one with its next command instead of retrying one this process held.
        if !served && polled {
            matter_frontend::stop();
            if let Err(e) = server.await {
                eprintln!("Matter server stopped with an error: {e:#}");
            }
        }
        result
    }
    .await;
    let stopped = controller.shutdown().await;
    outcome.and(stopped)
}

#[cfg(test)]
mod tests {
    //! Commissioning settings the shared Matter crate move must not loosen.
    use super::*;
    use serde_json::json;

    fn check(change: impl FnOnce(&mut serde_json::Value)) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut config = json!({
            "port":"/dev/does-not-exist", "baud":115200, "hardware_flow":false,
            "channel":20, "pan":1234, "extended_pan":[1,2,3,4,5,6,7,8],
            "instance_id":"0123456789abcdef0123456789abcdef", "matter_port":5540,
            "passcode":20202021, "discriminator":1234, "freshness_seconds":30,
            "sources":[]
        });
        change(&mut config);
        validate(dir.path(), &serde_json::to_vec(&config)?, true).map(drop)
    }

    #[test]
    fn commissioning_parameters_are_validated() {
        check(|_| ()).unwrap();
        for passcode in [0, 99999999, 11111111, 88888888, 12345678, 87654321] {
            let e = check(|c| c["passcode"] = json!(passcode)).unwrap_err();
            assert!(
                e.to_string().contains("commissioning parameters"),
                "{passcode}: {e}"
            );
        }
        let e = check(|c| c["discriminator"] = json!(4096)).unwrap_err();
        assert!(e.to_string().contains("commissioning parameters"));
        for (key, value) in [
            ("instance_id", json!("0123456789abcdef0123456789abcde")),
            ("instance_id", json!("0123456789abcdef0123456789abcdeg")),
            ("matter_port", json!(0)),
        ] {
            let e = check(|c| c[key] = value).unwrap_err();
            assert!(
                e.to_string().contains("instance identity or UDP port"),
                "{key}: {e}"
            );
        }
        for name in ["", "a bridge name longer than 32 bytes"] {
            let e = check(|c| c["bridge_name"] = json!(name)).unwrap_err();
            assert!(e.to_string().contains("bridge_name"), "{name:?}: {e}");
        }
        check(|c| c["bridge_name"] = json!("Zigbee Bridge (Garrus)")).unwrap();
    }
}
