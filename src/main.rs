// Native Ethernet bridge. Only devices explicitly described in the bench manifest are exposed.
#![recursion_limit = "256"]
mod air;
mod battery;
mod catalogue;
mod color;
mod controls;
mod covers;
mod detectors;
mod dimming;
mod fan;
mod identification;
mod identity;
mod lighting;
mod meter;
mod observed;
mod refresh;
mod sources;
mod thermostat;
mod tuya;
mod tuya_cover;
mod tuya_radar;
mod tuya_sensors;
mod tuya_startup;
use anyhow::{Result, ensure};
use ember_coordinator::interview;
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
    service_interviews: Vec<String>,
    port: String,
    baud: u32,
    hardware_flow: bool,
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    env_logger::init();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let (path, check_only, admit, adopt_identity) = match args.as_slice() {
        [flag, db, lights, report] if flag == "--describe" => {
            let facts = catalogue::describe(db.as_ref(), lights.as_ref(), report.as_ref())?;
            println!("{}", serde_json::to_string_pretty(&facts)?);
            return Ok(());
        }
        [flag] if flag == "--version" => {
            println!("zigbee-matter {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        [path] => (path, false, false, false),
        [flag, path] if flag == "--interview" => (path, false, true, false),
        [flag, path] if flag == "--check-config" => (path, true, false, false),
        [flag, path] if flag == "--adopt-identity" => (path, false, false, true),
        _ => anyhow::bail!(
            "usage: zigbee-matter [--check-config|--interview|--adopt-identity] PRIVATE_STATE_DIR | --version"
        ),
    };
    let dir = PathBuf::from(path).canonicalize()?;
    ensure!(
        dir.metadata()?.permissions().mode() & 0o077 == 0,
        "state directory must be private"
    );
    ensure!(
        dir.join("bench.json").metadata()?.permissions().mode() & 0o077 == 0,
        "bench manifest must be private"
    );
    let config: Settings = serde_json::from_reader(std::fs::File::open(dir.join("bench.json"))?)?;
    let mut sources = config.sources;
    match (config.sensor_ieee, config.endpoint) {
        (Some(ieee), Some(endpoint)) => sources.push(Source {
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
    let routes = Routes::new(&sources, &dir)?;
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
    if check_only {
        identity::reconcile(&dir, &config.instance_id, &sources, false, false)?;
        println!("Instance configuration valid");
        return Ok(());
    }
    let mut store = Store::open(&dir)?;
    if !admit {
        identity::reconcile(&dir, &config.instance_id, &sources, true, adopt_identity)?;
    }
    if adopt_identity {
        println!("Endpoint identities adopted from the verified manifest");
        return Ok(());
    }
    let mut interview_log = admit.then(|| store.begin_interview()).transpose()?;
    let enrollment = store.ias()?;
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
        coordinator::start(&mut radio, network, StartupMode::Resume).await?;
        radio.enable_ias(enrollment, network).await?;
        radio.configure_services(&config.services, service_profiles)?;
        eprintln!(
            "Verified EZSP {} coordinator, channel {}; Zigbee joining closed",
            radio.version.protocol, config.channel
        );
        if let Some(log) = interview_log.as_mut() {
            interview::interview_for_admission(&mut radio, |obs| log.record(obs)).await?;
            eprintln!("Interview completed and pairing closed");
            return Ok(());
        }
        let (tx, rx) = watch::channel(Default::default());
        let (gesture_tx, gesture_rx) = tokio::sync::mpsc::channel(128);
        let (request_tx, mut requests) = tokio::sync::mpsc::channel(32);
        let pending_meters = std::cell::RefCell::new(std::collections::BTreeSet::new());
        let latest = std::cell::RefCell::new(observed::Latest::default());
        let mut peer_endpoints = std::collections::BTreeMap::<u64, std::collections::BTreeSet<u16>>::new();
        for source in &sources {
            peer_endpoints.entry(u64::from_str_radix(&source.ieee, 16)?).or_default().insert(source.matter_endpoint);
        }
        let mut directory = device_reports::Directory::for_peers(peer_endpoints.keys().copied());
        let mut lifecycle_wake = directory.subscribe_invalidations();
        let lifecycle = std::cell::RefCell::new(directory.subscribe_invalidations());
        let retired = std::cell::RefCell::new(std::collections::BTreeMap::<u64, Instant>::new());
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
                routes.tuya.reset(ieee);
                tx.send_modify(|s| latest.borrow_mut().invalidate(s, endpoints.iter().copied(), at));
            }
        };
        let mut handle = |report: &device_reports::Report| -> Result<()> {
            retire();
            if retired.borrow().get(&report.ieee).is_some_and(|&at| report.received < at) { return Ok(()); }
            if report.destination != 1 {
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
            if !datapoints.is_empty() {
                tx.send_modify(|s| {
                    let mut latest = latest.borrow_mut();
                    for (ep, observation) in datapoints {
                        latest.merge(s, ep, observation);
                    }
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
            Ok(())
        };
        let receive = async {
            let mut sequence = 0u8;
            let mut startup = refresh::startup(&routes).into_iter().peekable();
            let mut transitions = std::collections::BTreeMap::new();
            let mut pending_reads = std::collections::BTreeSet::new();
            let mut meter_due = std::collections::BTreeMap::new();
            loop {
                for (ep, cl, attr) in std::mem::take(&mut *pending_meters.borrow_mut()) {
                    transitions
                        .entry((ep, refresh::Function::Meter(cl,attr)))
                        .or_insert(*meter_due.get(&(ep, cl,attr)).unwrap_or(&Instant::now()));
                }
                let work = refresh::next_work(
                    &mut requests,
                    &mut transitions,
                    &mut pending_reads,
                    &mut startup,
                );
                match device_reports::next_or(
                    &mut radio,
                    &directory,
                    |ep, cl| routes.interested(ep, cl),
                    async {
                        tokio::select! { result=work=>Some(result), _=lifecycle_wake.changed()=>None }
                    },
                )
                .await?
                {
                    device_reports::Activity::Report(report) => handle(&report)?,
                    device_reports::Activity::Wake(None) => retire(),
                    device_reports::Activity::Wake(Some(refresh::Work::Request(Some(request)))) => {
                        let q: matter_frontend::Request = request;
                        if q.reply.is_closed()
                            || q.deadline <= Instant::now()
                            || q.permit.as_ref().is_some_and(|p| !p.current())
                        {
                            continue;
                        }
                        use matter_frontend::Operation;
                        let mut mutation = controls::Mutation::new(q.permit.clone());
                        if let Operation::Color(command) = q.operation
                            && !command.is_configuration()
                        {
                            let projection = tx.clone();
                            let endpoint = q.endpoint;
                            mutation.on_admission(move |at| projection.send_modify(|s| s.mark_transition(endpoint,0x300,at)));
                        }
                        let result = match q.operation {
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
                        retire();
                        if mutation.state() == controls::MutationState::MayHaveApplied
                            && let Some(since) = mutation.admitted_at()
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
                        let _ = q.reply.send(receipt);
                    }
                    device_reports::Activity::Wake(Some(refresh::Work::Request(None))) => return Ok(()),
                    device_reports::Activity::Wake(
                        Some(work @ (refresh::Work::Refresh(key) | refresh::Work::Reconcile(key))),
                    ) => {
                        let until = Instant::now() + Duration::from_secs(2);
                        if let Ok(updates) = refresh::read(
                            key,
                            &routes,
                            &mut radio,
                            &mut directory,
                            &mut sequence,
                            until,
                            &mut handle,
                        )
                        .await
                        {
                            retire();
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
        let fabric_dir = dir.join("fabrics");
        let server = matter_frontend::serve_with_features(
            Instance {
                instance_id: &config.instance_id,
                passcode: config.passcode,
                discriminator: config.discriminator,
                matter_port: config.matter_port,
                freshness: Duration::from_secs(config.freshness_seconds.into()),
            },
            &fabric_dir,
            &routes.kinds,
            &routes.features,
            rx,
            gesture_rx,
            request_tx,
        );
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result=receive=>result,
            result=server=>result,
            result=controller.finished()=>result,
            _=term.recv()=>Ok(()),
            result=tokio::signal::ctrl_c()=>Ok(result?),
        }
    }
    .await;
    let stopped = controller.shutdown().await;
    outcome.and(stopped)
}
