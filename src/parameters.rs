//! Device parameters: read and set every per-device setting the generated
//! parameter table describes, through `zigbee-matter --config`.
//!
//! The table (`zigbee_devices::parameters`) comes from Zigbee2MQTT, ZHA and
//! deCONZ. A device has parameters when the manifest lists it with a completed
//! interview, as for `--zigbee-admin`, and the table knows its manufacturer and
//! model. Values shown are only what the device itself last said: a report, a
//! read answer, or its acceptance of a write. Nothing is assumed.
//!
//! A write goes out once, never repeated. A device that sleeps gets it the
//! next time it talks to the bridge. A ZCL write is confirmed by the device's
//! Write Attributes Response; a Tuya datapoint write by the device's next
//! report of that datapoint. There is no time limit of the bridge's own: the
//! operator may stop waiting, and the write stays listed as pending or
//! unconfirmed until the device answers, a new value replaces it, or the
//! device leaves or rejoins.
use crate::controls::Link;
use crate::pipeline::Pipelined;
use anyhow::{Context, Result, bail, ensure};
use ember_coordinator::device_reports::Report;
use serde::Deserialize;
use serde_json::{Value as Json, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;
use zigbee_devices::parameters::{Address, Device, Parameter, TUYA_CLUSTER, Table};

/// One device the bridge can configure.
pub struct Peer {
    pub label: Option<&'static str>,
    pub manufacturer: String,
    pub model: String,
    /// Zigbee endpoints and the server clusters each one has.
    pub endpoints: BTreeMap<u8, BTreeSet<u16>>,
    pub matter_endpoints: BTreeSet<u16>,
    /// Whether the radio stays on between transmissions, as the interview
    /// recorded it; a sleepy device takes a frame only just after it has sent
    /// one. What the running bridge has since learnt comes first.
    pub listening: Option<bool>,
    /// The endpoint whose OTA client takes firmware, if the device has one.
    pub updates: Option<u8>,
    /// The parameter table's entry, when it knows the device. Every
    /// interviewed device is listed, so its reporting can be configured.
    device: Option<Device>,
}

/// The configurable devices, by IEEE address.
#[derive(Default)]
pub struct Peers(BTreeMap<u64, Peer>);

impl Peers {
    /// Record one manifest source's interviewed device. Called for each
    /// source; a device with several sources is recorded once.
    pub fn add(
        &mut self,
        ieee: u64,
        matter_endpoint: u16,
        manufacturer: &str,
        model: &str,
        endpoints: impl IntoIterator<Item = (u8, BTreeSet<u16>)>,
        listening: Option<bool>,
    ) -> Result<()> {
        if let Some(peer) = self.0.get_mut(&ieee) {
            peer.matter_endpoints.insert(matter_endpoint);
            return Ok(());
        }
        let device = Table::builtin()?.device(manufacturer, model);
        self.0.insert(
            ieee,
            Peer {
                label: device.as_ref().and_then(Device::label),
                manufacturer: manufacturer.to_owned(),
                model: model.to_owned(),
                endpoints: endpoints.into_iter().collect(),
                matter_endpoints: BTreeSet::from([matter_endpoint]),
                listening,
                updates: None,
                device,
            },
        );
        Ok(())
    }
    /// Endpoint `endpoint` of a recorded device takes firmware.
    pub fn takes_firmware(&mut self, ieee: u64, endpoint: u8) {
        if let Some(peer) = self.0.get_mut(&ieee) {
            peer.updates = Some(endpoint);
        }
    }
    pub fn get(&self, ieee: u64) -> Option<&Peer> {
        self.0.get(&ieee)
    }
    /// (Zigbee endpoint, cluster) pairs whose reports carry parameters.
    pub fn interest(&self) -> BTreeSet<(u8, u16)> {
        let mut out = BTreeSet::new();
        for peer in self.0.values() {
            for p in peer.parameters() {
                match p.write.as_ref().map(|w| &w.address) {
                    Some(Address::TuyaDp { .. }) => {
                        out.extend(peer.endpoints.iter().filter(|(_, s)| s.contains(&TUYA_CLUSTER)).map(|(&ep, _)| (ep, TUYA_CLUSTER)));
                    }
                    Some(Address::ZclAttribute { cluster, .. }) => {
                        out.extend(peer.endpoints.iter().filter(|(_, s)| s.contains(cluster)).map(|(&ep, _)| (ep, *cluster)));
                    }
                    _ => {}
                }
            }
        }
        out
    }
    /// A device named by Matter endpoint or IEEE address.
    pub fn find(&self, name: &str) -> Result<(u64, &Peer)> {
        if let Ok(ep) = name.parse::<u16>() {
            return self
                .0
                .iter()
                .find(|(_, p)| p.matter_endpoints.contains(&ep))
                .map(|(&i, p)| (i, p))
                .with_context(|| format!("no configurable device behind Matter endpoint {ep}"));
        }
        let ieee = u64::from_str_radix(name.trim_start_matches("0x"), 16)
            .with_context(|| format!("{name} is neither a Matter endpoint nor an IEEE address"))?;
        self.0.get(&ieee).map(|p| (ieee, p)).with_context(|| format!("no configurable device {ieee:016x}"))
    }
}

impl Peer {
    fn parameters(&self) -> impl Iterator<Item = &'static Parameter> + '_ {
        self.device.iter().flat_map(Device::parameters)
    }
    fn parameter(&self, name: &str) -> Option<&'static Parameter> {
        self.device.as_ref()?.parameter(name)
    }
    /// The first endpoint with the server cluster `cluster`.
    fn server(&self, cluster: u16) -> Result<u8> {
        self.endpoints
            .iter()
            .find(|(_, s)| s.contains(&cluster))
            .map(|(&e, _)| e)
            .with_context(|| format!("the device has no {cluster:#06x} server"))
    }
    /// The endpoint a parameter lives on: its own, if the device has it, else
    /// the first with the cluster.
    fn endpoint_for(&self, p: &Parameter) -> Option<u8> {
        let (own, cluster) = match &p.write.as_ref()?.address {
            Address::ZclAttribute { ep, cluster, .. } | Address::ZclCommand { ep, cluster, .. } => (*ep, *cluster),
            Address::TuyaDp { .. } => (None, TUYA_CLUSTER),
        };
        own.filter(|e| self.endpoints.get(e).is_some_and(|s| s.contains(&cluster)))
            .or_else(|| self.endpoints.iter().find(|(_, s)| s.contains(&cluster)).map(|(&e, _)| e))
    }
}

/// What the device last said about one parameter.
#[derive(Clone)]
struct Heard {
    value: Json,
    at: Instant,
    how: &'static str,
}

/// A write not yet confirmed by the device.
struct Write {
    /// This write and no other: the task sending it, the device's answer and
    /// a report that confirms it all find it by this, never by its parameter,
    /// as an earlier write of the same parameter may still be unanswered.
    id: u64,
    ieee: u64,
    name: String,
    value: Json,
    wire: f64,
    stage: Stage,
    /// The operator waiting for the outcome, while they wait.
    asker: Option<UnboundedSender<String>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// Waiting for a sleepy device to be heard.
    Held,
    /// On its way since no later than this.
    Sent(Instant),
    /// A Tuya datapoint write the device's Default Response accepted, received
    /// at this moment; waiting for the device's report of the datapoint.
    Accepted(Instant),
}

impl Stage {
    /// When the write left, if it has.
    fn sent(self) -> Option<Instant> {
        match self {
            Stage::Held => None,
            Stage::Sent(at) | Stage::Accepted(at) => Some(at),
        }
    }
}

/// Parameter values and writes in progress. Shared by the radio loop's report
/// handler and the pipelined writes it starts.
#[derive(Default)]
pub struct Live {
    heard: BTreeMap<(u64, String), Heard>,
    writes: Vec<Write>,
    next_write: u64,
    /// Reads asked for sleepy devices, run when the device is next heard.
    held_reads: BTreeMap<u64, Vec<(Option<String>, Option<UnboundedSender<String>>)>>,
    /// Reporting and binding reads and changes asked for sleepy devices.
    held_reporting: BTreeMap<u64, Vec<(Errand, Option<UnboundedSender<String>>)>>,
}

pub type Shared = Rc<RefCell<Live>>;

fn say(asker: &Option<UnboundedSender<String>>, line: impl Into<String>) {
    if let Some(a) = asker {
        let _ = a.send(line.into());
    }
}

/// A request from `zigbee-matter --config`.
#[derive(Deserialize, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Ask {
    List,
    Get { device: String, name: Option<String> },
    Read { device: String, name: Option<String> },
    Set { device: String, name: String, value: Json },
    /// Read one attribute's reporting configuration, or, with `minimum` and
    /// `maximum`, change it and read it back.
    Reporting {
        device: String,
        cluster: u16,
        attribute: u16,
        #[serde(default)]
        minimum: Option<u16>,
        #[serde(default)]
        maximum: Option<u16>,
        /// In the attribute's own units, as on the wire: 20 is 0.2 °C for
        /// Temperature Measurement. Only for analog (numeric) attributes.
        #[serde(default)]
        change: Option<f64>,
    },
    /// Read where the device sends its reports: its whole binding table.
    Bindings { device: String },
    /// Have the device send its reports of a server cluster to the bridge.
    Bind { device: String, cluster: u16 },
}

/// Work on how a device reports, sent when the device listens.
#[derive(Clone, Debug, PartialEq)]
enum Errand {
    Reporting(Reporting),
    /// Read the binding table, first binding `(endpoint, cluster)` to the
    /// coordinator when asked to and the table lacks it.
    Bindings(Option<(u8, u16)>),
}

impl Errand {
    fn bind(peer: &Peer, cluster: u16) -> Result<Self> {
        ensure!(
            ember_coordinator::admin::report_endpoint(cluster).is_some(),
            "the bridge takes no reports of cluster {cluster:#06x}"
        );
        Ok(Self::Bindings(Some((peer.server(cluster)?, cluster))))
    }
}

/// One reporting request, checked and encoded before anything is sent.
#[derive(Clone, Debug, PartialEq)]
struct Reporting {
    endpoint: u8,
    cluster: u16,
    attribute: u16,
    /// The Configure Reporting record, when the request changes it.
    configure: Option<(u8, u16, u16, Option<Vec<u8>>)>,
}

/// The wire bytes of a reportable change of type `ty`.
fn change_bytes(ty: u8, change: Option<f64>) -> Result<Option<Vec<u8>>> {
    let analog = matches!(ty, 0x20..=0x2f | 0x38..=0x3a | 0xe0..=0xe2);
    let Some(change) = change else {
        ensure!(!analog, "a numeric attribute needs a reportable change");
        return Ok(None);
    };
    ensure!(analog, "type {ty:#04x} is not numeric, so it takes no reportable change");
    ensure!(change.is_finite() && change >= 0.0, "the reportable change must be zero or more");
    Ok(Some(match ty {
        0x39 => (change as f32).to_le_bytes().to_vec(),
        0x3a => change.to_le_bytes().to_vec(),
        0x38 => bail!("semi-precision changes are not supported"),
        _ => {
            ensure!(change.fract() == 0.0, "an integer attribute's reportable change is a whole number");
            let width = if ty >= 0xe0 { 4 } else { usize::from(ty & 7) + 1 };
            let bits = 8 * width as u32 - u32::from((0x28..=0x2f).contains(&ty));
            ensure!(change < 2f64.powi(bits as i32), "{change} does not fit the attribute's type {ty:#04x}");
            (change as u64).to_le_bytes()[..width].to_vec()
        }
    }))
}

impl Reporting {
    fn new(peer: &Peer, cluster: u16, attribute: u16, minimum: Option<u16>, maximum: Option<u16>, change: Option<f64>) -> Result<Self> {
        let endpoint = peer.server(cluster)?;
        let configure = match (minimum, maximum) {
            (None, None) => {
                ensure!(change.is_none(), "a reportable change needs a minimum and maximum interval");
                None
            }
            (Some(min), Some(max)) => {
                let ty = zigbee_zcl::standard_attributes::wire_type(cluster, attribute)
                    .with_context(|| format!("attribute {attribute:#06x} of cluster {cluster:#06x} is not a standard attribute with a known type"))?;
                // 0xffff maximum turns reporting off; otherwise the minimum may not exceed it (0 = no periodic report).
                ensure!(max == 0xffff || max == 0 || min <= max, "the minimum interval is above the maximum");
                Some((ty, min, max, change_bytes(ty, change)?))
            }
            _ => bail!("give both the minimum and the maximum interval"),
        };
        Ok(Self { endpoint, cluster, attribute, configure })
    }
}

/// A Reporting Configuration record as one JSON line.
fn reporting_line(cluster: u16, row: &zigbee_zcl::reporting::ReportingResult<'_>) -> Json {
    use zigbee_zcl::reporting::{Configuration, ReportingResult};
    match row {
        ReportingResult::Success(r) => match &r.configuration {
            Configuration::Reported { data_type, minimum, maximum, change } => json!({
                "cluster": cluster, "attribute": r.id, "data_type": data_type.id(),
                "minimum": minimum, "maximum": maximum,
                "change": change.as_ref().and_then(|v| number(v.data_type().id(), v.as_bytes())),
            }),
            Configuration::Received { timeout } => json!({"cluster": cluster, "attribute": r.id, "timeout": timeout}),
        },
        // 0x8b NOT_FOUND: nothing configured, the device's own default applies.
        ReportingResult::Error(e) => json!({"cluster": cluster, "attribute": e.key.id, "status": format!("{:#04x}", e.status.get())}),
    }
}

/// A numeric wire value.
fn number(ty: u8, bytes: &[u8]) -> Option<f64> {
    match (ty, bytes.len()) {
        (0x39, 4) => Some(f64::from(f32::from_le_bytes(bytes.try_into().ok()?))),
        (0x3a, 8) => Some(f64::from_le_bytes(bytes.try_into().ok()?)),
        (0x38, _) | (_, 0) | (_, 9..) => None,
        (_, width) => {
            let mut buf = [0u8; 8];
            buf[..width].copy_from_slice(bytes);
            let raw = i64::from_le_bytes(buf);
            let shift = 64 - 8 * width as u32;
            Some(if (0x28..=0x2f).contains(&ty) { ((raw << shift) >> shift) as f64 } else { raw as f64 })
        }
    }
}

fn general_frame(payload: zigbee_zcl::foundation::Payload<'_>) -> Result<Vec<u8>> {
    use zigbee_zcl::{Direction, Frame, FrameType, Header};
    let bytes = payload.encode().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut frame = Vec::new();
    Frame {
        header: Header {
            frame_type: FrameType::General,
            manufacturer: None,
            direction: Direction::ClientToServer,
            disable_default_response: false,
            sequence: 0,
            command_id: payload.command() as u8,
        },
        payload: &bytes,
    }
    .encode_into(&mut frame);
    Ok(frame)
}

/// A general response frame rebuilt around the payload the pipeline returns.
fn response_frame(command: u8, payload: &[u8]) -> Vec<u8> {
    let mut full = vec![0x18, 0, command];
    full.extend_from_slice(payload);
    full
}

/// Answer a `--config` request from the bridge's socket.
/// `receiver_on` is what the bridge knows of a device's radio: its Node
/// Descriptor, or its parent's child table.
pub fn answer(peers: &Rc<Peers>, live: &Shared, request: crate::pairing::Request, receiver_on: &dyn Fn(u64) -> Option<bool>) {
    let replier = request.replier();
    match serde_json::from_slice::<Ask>(&request.2) {
        Ok(q) => ask(peers, live, q, replier, receiver_on),
        Err(e) => {
            let _ = replier.send(format!("FAILED malformed request: {e}"));
        }
    }
}

/// Answer `ask`. Lines go to `asker`; dropping every sender ends the answer.
pub fn ask(peers: &Rc<Peers>, live: &Shared, ask: Ask, asker: UnboundedSender<String>, receiver_on: &dyn Fn(u64) -> Option<bool>) {
    // A device whose radio nobody has described yet is sent to at once: a
    // parent holds frames for a polling child for a while, and holding a
    // write for a device that rarely talks could hold it for ever.
    let listening = |ieee: u64, p: &Peer| receiver_on(ieee).or(p.listening).unwrap_or(true);
    let failed = |e: anyhow::Error| {
        let _ = asker.send(format!("FAILED {e:#}"));
    };
    // Send an errand now, or once a sleeping device is next heard.
    let run = |device: &str, errand: &dyn Fn(&Peer) -> Result<Errand>| {
        let asked = peers.find(device).and_then(|(ieee, peer)| Ok((ieee, errand(peer)?, listening(ieee, peer))));
        match asked {
            Ok((ieee, job, true)) => start_errand(ieee, job, Some(asker.clone())),
            Ok((ieee, job, false)) => {
                let _ = asker.send("HELD the device sleeps; the reporting request goes out when the device is next heard".to_owned());
                live.borrow_mut().held_reporting.entry(ieee).or_default().push((job, Some(asker.clone())));
            }
            Err(e) => failed(e),
        }
    };
    match ask {
        Ask::List => {
            for (ieee, p) in &peers.0 {
                let _ = asker.send(
                    json!({"ieee": format!("{ieee:016x}"), "label": p.label, "manufacturer": p.manufacturer, "model": p.model,
                        "matter_endpoints": p.matter_endpoints, "listening": listening(*ieee, p),
                        "parameters": p.parameters().count()})
                    .to_string(),
                );
            }
        }
        Ask::Get { device, name } => match peers.find(&device).and_then(|(ieee, p)| describe(live, ieee, p, name.as_deref())) {
            Ok(lines) => lines.into_iter().for_each(|l| {
                let _ = asker.send(l);
            }),
            Err(e) => failed(e),
        },
        Ask::Read { device, name } => {
            if let Err(e) = read(peers, live, &device, name, asker.clone(), &listening) {
                failed(e);
            }
        }
        Ask::Set { device, name, value } => {
            if let Err(e) = set(peers, live, &device, &name, value, asker.clone(), &listening) {
                failed(e);
            }
        }
        Ask::Reporting { device, cluster, attribute, minimum, maximum, change } => {
            run(&device, &|peer| Reporting::new(peer, cluster, attribute, minimum, maximum, change).map(Errand::Reporting));
        }
        Ask::Bindings { device } => run(&device, &|_| Ok(Errand::Bindings(None))),
        Ask::Bind { device, cluster } => run(&device, &|peer| Errand::bind(peer, cluster)),
    }
}

fn start_errand(ieee: u64, job: Errand, asker: Option<UnboundedSender<String>>) {
    crate::pipeline::start_task(async move {
        let done = match &job {
            Errand::Reporting(job) => reporting_once(ieee, job, &asker).await,
            Errand::Bindings(bind) => bindings_once(ieee, *bind, &asker).await,
        };
        if let Err(e) = done {
            say(&asker, format!("FAILED {e:#}. A change was sent at most once; read the configuration before trying again"));
        }
    });
}

/// Read the binding table. With `bind`, add the missing row that sends the
/// cluster's reports to the coordinator, once, and read the table again.
async fn bindings_once(ieee: u64, bind: Option<(u8, u16)>, asker: &Option<UnboundedSender<String>>) -> Result<()> {
    use ember_coordinator::admin::{self, Binding, Destination, Endpoint, Ieee};
    let member = Pipelined.resolve(ieee, Some(unbounded())).await?;
    let coordinator = Pipelined.coordinator_ieee().await?;
    let rows = binding_table(&member, ieee).await?;
    let print = |rows: &[Binding]| {
        for row in rows {
            say(asker, binding_line(row, coordinator).to_string());
        }
        say(asker, format!("TABLE {} binding(s)", rows.len()));
    };
    print(&rows);
    let Some((endpoint, cluster)) = bind else { return Ok(()) };
    let wanted = Binding {
        source: Endpoint { ieee: Ieee(ieee), endpoint },
        cluster,
        destination: Destination::Device {
            peer: Endpoint {
                ieee: Ieee(coordinator),
                endpoint: admin::report_endpoint(cluster).context("the bridge takes no reports of the cluster")?,
            },
        },
    };
    if rows.contains(&wanted) {
        say(asker, format!("CONFIRMED the device already sends its {cluster:#06x} reports to the bridge; nothing was changed"));
        return Ok(());
    }
    let status = admin::bind_status(&Pipelined.zdo(&member, ieee, admin::BIND_REQ, admin::bind_request(&wanted)).await?)?;
    ensure!(status == 0, "the device refused the binding with ZDO status {status:#04x}");
    say(asker, "ACCEPTED the device accepted the binding; reading its table back");
    let rows = binding_table(&member, ieee).await?;
    print(&rows);
    ensure!(rows.contains(&wanted), "the device accepted the binding but its table does not show it");
    say(asker, format!("CONFIRMED the device's table sends its {cluster:#06x} reports to the bridge"));
    Ok(())
}

/// A device's whole binding table, page by page.
async fn binding_table(
    member: &ember_coordinator::device_reports::Member,
    ieee: u64,
) -> Result<Vec<ember_coordinator::admin::Binding>> {
    use ember_coordinator::admin;
    let mut rows = Vec::new();
    let mut size = None;
    loop {
        let start = u8::try_from(rows.len())?;
        let body = Pipelined.zdo(member, ieee, admin::MGMT_BIND_REQ, vec![start]).await?;
        let (total, page) = match admin::bindings_page(&body, start)? {
            Ok(page) => page,
            Err(status) => bail!("the device does not give its binding table (ZDO status {status:#04x})"),
        };
        ensure!(size.is_none_or(|s| s == total), "the binding table changed while it was read");
        size = Some(total);
        let last = page.is_empty();
        rows.extend(page);
        if rows.len() == usize::from(total) {
            return Ok(rows);
        }
        ensure!(!last, "the device stopped after {} of {total} bindings", rows.len());
    }
}

/// A binding as one JSON line.
fn binding_line(row: &ember_coordinator::admin::Binding, coordinator: u64) -> Json {
    use ember_coordinator::admin::Destination;
    let mut line = json!({"endpoint": row.source.endpoint, "cluster": row.cluster});
    match row.destination {
        Destination::Group { group } => line["group"] = json!(group),
        Destination::Device { peer } => {
            line["to"] = json!(format!("{:016x}", peer.ieee.0));
            line["to_endpoint"] = json!(peer.endpoint);
            line["bridge"] = json!(peer.ieee.0 == coordinator);
        }
    }
    line
}

/// Configure Reporting once, if asked, then Read Reporting Configuration.
async fn reporting_once(ieee: u64, job: &Reporting, asker: &Option<UnboundedSender<String>>) -> Result<()> {
    use zigbee_zcl::{
        Frame,
        attributes::WriteStatus,
        foundation::Payload,
        reporting::{Configuration, ReportingDirection, ReportingKey, ReportingRecord, ReportingResult},
        value::{DataType, Value},
    };
    let until = unbounded();
    let member = Pipelined.resolve(ieee, Some(until)).await?;
    let peer = (ieee, job.endpoint);
    if let Some((ty, minimum, maximum, change)) = &job.configure {
        let data_type = DataType::try_from(*ty).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let change = change.as_deref().map(|b| Value::from_bytes(data_type, b)).transpose().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let record = ReportingRecord {
            id: job.attribute,
            configuration: Configuration::Reported { data_type, minimum: *minimum, maximum: *maximum, change },
        };
        let mut frame = general_frame(Payload::ConfigureReporting(vec![record]))?;
        let reply = Pipelined.exchange(&member, peer, job.cluster, &mut frame, 0x07, Some(until)).await?;
        let full = response_frame(0x07, &reply.value);
        let frame = Frame::decode(&full).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        match Payload::decode(frame).map_err(|e| anyhow::anyhow!("{e:?}"))? {
            Payload::ConfigureReportingResponse(WriteStatus::Success) => {
                say(asker, "ACCEPTED the device accepted the reporting change; reading it back")
            }
            Payload::ConfigureReportingResponse(WriteStatus::Failures(f)) => {
                bail!("the device refused the reporting change with status {:#04x}", f.first().map_or(0, |e| e.status.get()))
            }
            _ => bail!("malformed Configure Reporting Response"),
        }
    }
    let key = ReportingKey { direction: ReportingDirection::Reported, id: job.attribute };
    let mut frame = general_frame(Payload::ReadReportingConfiguration(vec![key]))?;
    let reply = Pipelined.exchange(&member, peer, job.cluster, &mut frame, 0x09, Some(until)).await?;
    let full = response_frame(0x09, &reply.value);
    let frame = Frame::decode(&full).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let Payload::ReadReportingConfigurationResponse(rows) = Payload::decode(frame).map_err(|e| anyhow::anyhow!("{e:?}"))? else {
        bail!("malformed Read Reporting Configuration Response");
    };
    let [row] = rows.as_slice() else {
        bail!("the device answered with {} records for one attribute", rows.len());
    };
    say(asker, reporting_line(job.cluster, row).to_string());
    if let Some((ty, minimum, maximum, change)) = &job.configure {
        let same = matches!(row, ReportingResult::Success(r) if r.id == job.attribute
            && matches!(&r.configuration, Configuration::Reported { data_type, minimum: m, maximum: x, change: c }
                if data_type.id() == *ty && m == minimum && x == maximum && c.as_ref().map(Value::as_bytes) == change.as_deref()));
        ensure!(same, "the device reads back another configuration than the one it accepted");
        say(asker, "CONFIRMED the device reads back the new reporting configuration");
    }
    Ok(())
}

fn describe(live: &Shared, ieee: u64, peer: &Peer, name: Option<&str>) -> Result<Vec<String>> {
    let live = live.borrow();
    let params: Vec<&Parameter> = match name {
        Some(n) => vec![peer.parameter(n).with_context(|| format!("{n} is not a parameter of this device"))?],
        None => peer.parameters().collect(),
    };
    Ok(params
        .into_iter()
        .map(|p| {
            let heard = live.heard.get(&(ieee, p.name.clone()));
            let write = live.writes.iter().rfind(|w| w.ieee == ieee && w.name == p.name);
            let mut line = json!({
                "name": p.name, "label": p.label, "unit": p.unit, "kind": p.kind, "category": p.category,
                "min": p.min, "max": p.max, "step": p.step, "values": p.values,
                "writable": p.writable && !matches!(p.write.as_ref().map(|w| &w.address), Some(Address::ZclCommand { .. })),
                "sources": p.sources, "corroborated": p.corroborated, "conflict": p.conflict,
                "aliases": p.aliases, "description": p.description,
            });
            if let Some(h) = heard {
                line["value"] = h.value.clone();
                line["heard_seconds_ago"] = json!(h.at.elapsed().as_secs());
                line["heard_from"] = json!(h.how);
            }
            if let Some(w) = write {
                line["pending"] = json!({"value": w.value, "stage": match w.stage {
                    Stage::Held => "held until the device is next heard".to_owned(),
                    Stage::Sent(at) => format!("sent {} s ago, not yet confirmed", at.elapsed().as_secs()),
                    Stage::Accepted(at) => format!("accepted {} s ago, waiting for the device's report", at.elapsed().as_secs()),
                }});
            }
            // Leave out what a source did not say.
            if let Some(o) = line.as_object_mut() {
                o.retain(|_, v| !v.is_null() && v != &json!([]));
            }
            line.to_string()
        })
        .collect())
}

/// A deadline beyond any operator's patience: the bridge sets no time limit
/// of its own, and a write ends with the device's answer or the operator.
fn unbounded() -> Instant {
    Instant::now() + Duration::from_secs(100 * 365 * 24 * 3600)
}

fn set(
    peers: &Rc<Peers>,
    live: &Shared,
    device: &str,
    name: &str,
    value: Json,
    asker: UnboundedSender<String>,
    listening: &dyn Fn(u64, &Peer) -> bool,
) -> Result<()> {
    let (ieee, peer) = peers.find(device)?;
    let p = peer.parameter(name).with_context(|| format!("{name} is not a parameter of this device"))?;
    // Validate and encode before anything is queued or sent.
    let wire = p.encode(&value)?;
    let ep = peer.endpoint_for(p).context("the device has no endpoint with this parameter's cluster")?;
    p.set(ep, &value, 0)?;
    let mut l = live.borrow_mut();
    // A new value replaces an earlier write not yet sent; one already sent
    // stays, as the device may still answer it.
    if let Some(i) = l.writes.iter().position(|w| w.ieee == ieee && w.name == p.name && w.stage == Stage::Held) {
        let old = l.writes.remove(i);
        say(&old.asker, format!("REPLACED by a new value {value}"));
    }
    let held = !listening(ieee, peer);
    let id = l.next_write;
    l.next_write += 1;
    l.writes.push(Write { id, ieee, name: p.name.clone(), value: value.clone(), wire, stage: Stage::Held, asker: Some(asker.clone()) });
    drop(l);
    if held {
        let _ = asker.send(format!("HELD {} = {value}: the device sleeps; it goes out when the device is next heard", p.name));
    } else {
        start_write(peers.clone(), live.clone(), ieee, id);
    }
    Ok(())
}

fn read(
    peers: &Rc<Peers>,
    live: &Shared,
    device: &str,
    name: Option<String>,
    asker: UnboundedSender<String>,
    listening: &dyn Fn(u64, &Peer) -> bool,
) -> Result<()> {
    let (ieee, peer) = peers.find(device)?;
    if let Some(n) = &name {
        peer.parameter(n).with_context(|| format!("{n} is not a parameter of this device"))?;
    }
    if !listening(ieee, peer) {
        let _ = asker.send("HELD the device sleeps; the read goes out when the device is next heard".to_owned());
        live.borrow_mut().held_reads.entry(ieee).or_default().push((name, Some(asker)));
        return Ok(());
    }
    start_read(peers.clone(), live.clone(), ieee, name, Some(asker));
    Ok(())
}

/// Send write `id` to `ieee`, if it is still held. Each write has its own
/// task; whatever settles a write first (this task, a report, a newer value or
/// the device leaving) removes it and tells the operator, and the others then
/// leave it alone.
fn start_write(peers: Rc<Peers>, live: Shared, ieee: u64, id: u64) {
    crate::pipeline::start_task(async move {
        let (name, asker) = {
            let mut l = live.borrow_mut();
            let Some(w) = l.writes.iter_mut().find(|w| w.id == id && w.stage == Stage::Held) else {
                return;
            };
            w.stage = Stage::Sent(Instant::now());
            (w.name.clone(), w.asker.clone())
        };
        let outcome = write_once(&peers, &live, ieee, id, &name).await;
        let mut l = live.borrow_mut();
        let Some(i) = l.writes.iter().position(|w| w.id == id) else {
            // Settled while on its way, and the operator told so already.
            return;
        };
        match outcome {
            // A Tuya write: the device's report of the datapoint confirms it.
            Ok(Answer::Accepted(at)) => {
                l.writes[i].stage = Stage::Accepted(at);
                say(&asker, format!("SENT {name}; the device accepted the frame, waiting for its report of the new value"));
            }
            Ok(Answer::Confirmed(at)) => {
                let w = l.writes.remove(i);
                // Answers are handled in the order their tasks run, not the
                // order they were received: keep the newest.
                if l.heard.get(&(ieee, name.clone())).is_none_or(|h| h.at <= at) {
                    l.heard.insert((ieee, name.clone()), Heard { value: w.value.clone(), at, how: "write accepted" });
                }
                say(&asker, format!("CONFIRMED {name} = {}: the device accepted the write", w.value));
            }
            Err(e) => {
                l.writes.remove(i);
                say(&asker, format!("FAILED {e:#}. The write was sent at most once; read the value before trying again"));
            }
        }
    });
}

/// What the device said to a write, and when its answer was received.
#[derive(Debug, PartialEq)]
enum Answer {
    /// A ZCL Write Attributes Response with success.
    Confirmed(Instant),
    /// A Default Response accepting a Tuya datapoint frame.
    Accepted(Instant),
}

/// Send write `id` once.
async fn write_once(peers: &Peers, live: &Shared, ieee: u64, id: u64, name: &str) -> Result<Answer> {
    let peer = peers.get(ieee).context("device gone")?;
    let p = peer.parameter(name).context("parameter gone")?;
    let until = unbounded();
    let member = Pipelined.resolve(ieee, Some(until)).await?;
    // Taken only now: the device may have left while its address was looked up.
    let value = live.borrow().writes.iter().find(|w| w.id == id).map(|w| w.value.clone()).context("write withdrawn")?;
    let ep = peer.endpoint_for(p).context("no endpoint")?;
    let request = p.set(ep, &value, 0)?;
    let mut frame = request.frame;
    match &p.write.as_ref().context("no write")?.address {
        Address::ZclAttribute { .. } => {
            let reply = Pipelined.exchange(&member, (ieee, request.endpoint), request.cluster, &mut frame, 0x04, Some(until)).await?;
            // Write Attributes Response: one success status, or a status per failed attribute.
            match reply.value.as_slice() {
                [0] => Ok(Answer::Confirmed(reply.received)),
                [status, ..] => bail!("the device refused the write with status {status:#04x}"),
                [] => bail!("empty Write Attributes Response"),
            }
        }
        Address::TuyaDp { .. } => {
            // Ask for the Default Response, so a delivered and accepted frame is known.
            frame[0] &= !0x10;
            let reply = Pipelined.exchange(&member, (ieee, request.endpoint), request.cluster, &mut frame, 0x0b, Some(until)).await?;
            match reply.value.as_slice() {
                [_, 0] => Ok(Answer::Accepted(reply.received)),
                [_, status] => bail!("the device refused the datapoint with status {status:#04x}"),
                _ => bail!("malformed Default Response"),
            }
        }
        Address::ZclCommand { .. } => bail!("{name} is a command; set it through its standard control"),
    }
}

fn start_read(peers: Rc<Peers>, live: Shared, ieee: u64, name: Option<String>, asker: Option<UnboundedSender<String>>) {
    crate::pipeline::start_task(async move {
        if let Err(e) = read_once(&peers, &live, ieee, name.as_deref(), &asker).await {
            say(&asker, format!("FAILED {e:#}"));
        }
    });
}

async fn read_once(peers: &Peers, live: &Shared, ieee: u64, name: Option<&str>, asker: &Option<UnboundedSender<String>>) -> Result<()> {
    let peer = peers.get(ieee).context("device gone")?;
    let params: Vec<&Parameter> = match name {
        Some(n) => vec![peer.parameter(n).context("parameter gone")?],
        None => peer.parameters().collect(),
    };
    let until = unbounded();
    let member = Pipelined.resolve(ieee, Some(until)).await?;
    let mut tuya_asked = false;
    for p in params {
        match p.write.as_ref().map(|w| &w.address) {
            Some(Address::ZclAttribute { attribute, .. }) => {
                let Some(ep) = peer.endpoint_for(p) else { continue };
                let request = p.read_request(ep, 0)?;
                let mut frame = request.frame;
                let reply = Pipelined.exchange(&member, (ieee, ep), request.cluster, &mut frame, 0x01, Some(until)).await?;
                let payload = reply.value.as_slice();
                ensure!(payload.len() >= 3 && u16::from_le_bytes([payload[0], payload[1]]) == *attribute, "unexpected Read Attributes Response");
                if payload[2] != 0 {
                    say(asker, json!({"name": p.name, "unsupported": format!("status {:#04x}", payload[2])}).to_string());
                    continue;
                }
                let (value, _) = zigbee_zcl::value::Value::split_typed(&payload[3..]).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                match p.observe_zcl(&value) {
                    Some(v) => {
                        live.borrow_mut().heard.insert((ieee, p.name.clone()), Heard { value: v.clone(), at: Instant::now(), how: "read" });
                        say(asker, json!({"name": p.name, "value": v, "unit": p.unit}).to_string());
                    }
                    None => say(asker, json!({"name": p.name, "undecodable": true}).to_string()),
                }
            }
            Some(Address::TuyaDp { .. }) if !tuya_asked => {
                tuya_asked = true;
                let ep = peer.endpoint_for(p).unwrap_or(1);
                let mut frame = zigbee_devices::parameters::tuya_query(ep, 0).frame;
                frame[0] &= !0x10;
                Pipelined.exchange(&member, (ieee, ep), TUYA_CLUSTER, &mut frame, 0x0b, Some(until)).await?;
                say(asker, "ASKED the device to report all its datapoints; `--config get` shows them as they arrive");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Look at a report from a configurable device: record parameter values,
/// confirm Tuya writes, and send what was held for a sleepy device.
pub fn heard(peers: &Rc<Peers>, live: &Shared, r: &Report) {
    let Some(peer) = peers.get(r.ieee) else { return };
    // A sleepy device listens just after it talks.
    let due: Vec<u64> = live.borrow().writes.iter().filter(|w| w.ieee == r.ieee && w.stage == Stage::Held).map(|w| w.id).collect();
    for id in due {
        start_write(peers.clone(), live.clone(), r.ieee, id);
    }
    if let Some(reads) = live.borrow_mut().held_reads.remove(&r.ieee) {
        for (name, asker) in reads {
            start_read(peers.clone(), live.clone(), r.ieee, name, asker);
        }
    }
    if let Some(jobs) = live.borrow_mut().held_reporting.remove(&r.ieee) {
        for (job, asker) in jobs {
            start_errand(r.ieee, job, asker);
        }
    }
    if r.profile != 0x0104 || !r.local_destination() {
        return;
    }
    for (p, value) in observed(peer, r) {
        let mut l = live.borrow_mut();
        l.heard.insert((r.ieee, p.name.clone()), Heard { value: value.clone(), at: r.received, how: "report" });
        if matches!(p.write.as_ref().map(|x| &x.address), Some(Address::TuyaDp { .. })) {
            settle_tuya(&mut l, r, p, &value);
        }
    }
}

/// Settle the Tuya writes of `p` that a report of `value` answers. A Tuya
/// report carries no reference to the write it follows, so it is matched by
/// value and time: it can answer only writes sent before it was received,
/// oldest first, as the device takes them in that order.
///
/// The newest of those asking for `value` is confirmed, and the earlier ones
/// were overtaken by it. A report of a value no write asked for fails only
/// the writes the device had already accepted when the report was received:
/// a report received sooner may have left the device before the write
/// arrived, so those writes wait for the next report.
fn settle_tuya(l: &mut Live, r: &Report, p: &Parameter, value: &Json) {
    let wire = p.encode(value).ok();
    let answerable: Vec<usize> = (0..l.writes.len())
        .filter(|&i| {
            let w = &l.writes[i];
            w.ieee == r.ieee && w.name == p.name && w.stage.sent().is_some_and(|at| r.received >= at)
        })
        .collect();
    let settled: Vec<(usize, String)> = match answerable.iter().rposition(|&i| Some(l.writes[i].wire) == wire) {
        Some(k) => answerable[..=k]
            .iter()
            .enumerate()
            .map(|(j, &i)| {
                let line = if j == k {
                    format!("CONFIRMED {} = {value}: the device reports the new value", p.name)
                } else {
                    format!("SUPERSEDED {} = {}: the device reports {value}, from a later write", p.name, l.writes[i].value)
                };
                (i, line)
            })
            .collect(),
        None => answerable
            .into_iter()
            .filter(|&i| matches!(l.writes[i].stage, Stage::Accepted(at) if r.received > at))
            .map(|i| (i, format!("FAILED {} reports {value}, not the {} asked for", p.name, l.writes[i].value)))
            .collect(),
    };
    for (i, line) in settled.into_iter().rev() {
        let w = l.writes.remove(i);
        say(&w.asker, line);
    }
}

/// Forget a device's writes and values when it leaves or rejoins.
pub fn retire(live: &Shared, ieee: u64) {
    let mut l = live.borrow_mut();
    l.heard.retain(|(i, _), _| *i != ieee);
    l.writes.retain(|w| {
        if w.ieee == ieee {
            say(&w.asker, match w.stage {
                Stage::Held => format!("FAILED {} withdrawn before it was sent: the device left or rejoined", w.name),
                _ => format!("FAILED {} withdrawn: the device left or rejoined after the write was sent, and may or may not have taken it; read the value before trying again", w.name),
            });
            false
        } else {
            true
        }
    });
    l.held_reads.remove(&ieee);
    for (_, asker) in l.held_reporting.remove(&ieee).unwrap_or_default() {
        say(&asker, "FAILED reporting request withdrawn: the device left or rejoined");
    }
}

/// The parameter values a report carries.
fn observed(peer: &Peer, r: &Report) -> Vec<(&'static Parameter, Json)> {
    let mut out = Vec::new();
    let body = r.body.as_slice();
    let Some(&control) = body.first() else { return out };
    let manufacturer = (control & 0x04 != 0).then(|| body.get(1..3).map(|b| u16::from_le_bytes([b[0], b[1]]))).flatten();
    let header = if control & 0x04 != 0 { 5 } else { 3 };
    if body.len() < header {
        return out;
    }
    let command = body[header - 1];
    let payload = &body[header..];
    let cluster_specific = control & 0x03 == 0x01;
    if r.cluster == TUYA_CLUSTER && cluster_specific {
        // dataResponse, dataReport and the active status reports carry records after a 2-byte transaction.
        if matches!(command, 0x01 | 0x02 | 0x05 | 0x06) && payload.len() >= 2
            && let Ok(records) = zigbee_devices::tuya::decode(&payload[2..])
        {
            for dp in records {
                if let Some(p) = peer.device.as_ref().and_then(|d| d.tuya_parameter(dp.id))
                    && let Some(v) = p.observe_tuya(dp.kind, dp.bytes)
                {
                    out.push((p, v));
                }
            }
        }
        return out;
    }
    if control & 0x03 != 0x00 {
        return out;
    }
    // Report Attributes (0x0a): id, type, value. Read Attributes Response (0x01): id, status, [type, value].
    let mut rest = payload;
    while rest.len() >= 3 {
        let id = u16::from_le_bytes([rest[0], rest[1]]);
        let typed = match command {
            0x0a => &rest[2..],
            0x01 if rest[2] == 0 => &rest[3..],
            0x01 => {
                rest = &rest[3..];
                continue;
            }
            _ => return out,
        };
        let Ok((value, tail)) = zigbee_zcl::value::Value::split_typed(typed) else { return out };
        for p in peer.parameters().filter(|p| matches!(p.write.as_ref().map(|w| &w.address),
            Some(Address::ZclAttribute { cluster, attribute, .. }) if *cluster == r.cluster && *attribute == id)) {
            let code = match p.write.as_ref().map(|w| &w.address) {
                Some(Address::ZclAttribute { manufacturer_code, .. }) => *manufacturer_code,
                _ => None,
            };
            if code.is_some() && code != manufacturer {
                continue;
            }
            if let Some(v) = p.observe_zcl(&value) {
                out.push((p, v));
            }
        }
        rest = tail;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_operator_names_a_request_in_one_json_line() {
        let a: Ask = serde_json::from_str(r#"{"op":"set","device":"96","name":"maximum_range","value":4.5}"#).unwrap();
        assert_eq!(a, Ask::Set { device: "96".into(), name: "maximum_range".into(), value: json!(4.5) });
        assert!(serde_json::from_str::<Ask>(r#"{"op":"set","device":"96","name":"x","value":1,"extra":1}"#).is_err());
    }

    fn radar() -> Peers {
        let mut peers = Peers::default();
        peers
            .add(0xa4c138232aa1eb3c, 96, "_TZE204_qasjif9e", "TS0601", [(1, BTreeSet::from([0, 4, 5, 0xef00]))], Some(true))
            .unwrap();
        peers
    }

    fn report(body: Vec<u8>) -> Report {
        Report {
            ieee: 0xa4c138232aa1eb3c,
            endpoint: 1,
            profile: 0x0104,
            destination: 1,
            cluster: TUYA_CLUSTER,
            body,
            received: Instant::now(),
        }
    }

    #[test]
    fn a_tuya_report_gives_the_radar_its_range_in_metres() {
        let peers = radar();
        let peer = peers.get(0xa4c138232aa1eb3c).unwrap();
        // dataReport, transaction 0x0102, datapoint 4 (value) = 450.
        let r = report(vec![0x09, 5, 0x02, 0x01, 0x02, 4, 2, 0, 4, 0, 0, 1, 0xc2]);
        let seen = observed(peer, &r);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.name, "maximum_range");
        assert_eq!(seen[0].1, json!(4.5));
    }

    #[test]
    fn a_device_is_found_by_matter_endpoint_or_ieee() {
        let peers = radar();
        assert_eq!(peers.find("96").unwrap().0, 0xa4c138232aa1eb3c);
        assert_eq!(peers.find("a4c138232aa1eb3c").unwrap().0, 0xa4c138232aa1eb3c);
        assert!(peers.find("97").is_err());
    }

    fn thermometer() -> Peers {
        let mut peers = Peers::default();
        // A device the parameter table does not know is still listed.
        peers
            .add(0x9035eafffe0d85a2, 2, "Example", "Thermometer", [(1, BTreeSet::from([0, 1, 0x0402, 0x0405]))], Some(false))
            .unwrap();
        peers
    }

    #[test]
    fn a_reporting_change_is_encoded_in_the_attributes_own_type() {
        assert_eq!(change_bytes(0x29, Some(20.0)).unwrap(), Some(vec![20, 0]));
        assert_eq!(change_bytes(0x21, Some(300.0)).unwrap(), Some(vec![0x2c, 0x01]));
        assert_eq!(change_bytes(0x20, Some(255.0)).unwrap(), Some(vec![255]));
        assert_eq!(change_bytes(0xe2, Some(5.0)).unwrap(), Some(vec![5, 0, 0, 0]));
        assert_eq!(change_bytes(0x39, Some(0.5)).unwrap(), Some(0.5f32.to_le_bytes().to_vec()));
        assert_eq!(change_bytes(0x10, None).unwrap(), None);
        assert!(change_bytes(0x29, Some(32768.0)).is_err(), "int16 change above its range");
        assert!(change_bytes(0x20, Some(256.0)).is_err());
        assert!(change_bytes(0x29, Some(0.5)).is_err(), "integer attributes take whole changes");
        assert!(change_bytes(0x29, Some(-1.0)).is_err());
        assert!(change_bytes(0x29, None).is_err(), "numeric attributes need a change");
        assert!(change_bytes(0x10, Some(1.0)).is_err(), "a boolean takes no change");
    }

    #[test]
    fn a_reporting_request_is_checked_against_the_device_before_it_is_sent() {
        let peers = thermometer();
        let (_, peer) = peers.find("2").unwrap();
        let read = Reporting::new(peer, 0x0402, 0, None, None, None).unwrap();
        assert_eq!((read.endpoint, read.configure), (1, None));
        let set = Reporting::new(peer, 0x0402, 0, Some(10), Some(3600), Some(20.0)).unwrap();
        assert_eq!(set.configure, Some((0x29, 10, 3600, Some(vec![20, 0]))));
        assert!(Reporting::new(peer, 0x0006, 0, None, None, None).is_err(), "no On/Off server");
        assert!(Reporting::new(peer, 0x0402, 0, Some(10), None, None).is_err());
        assert!(Reporting::new(peer, 0x0402, 0, None, None, Some(20.0)).is_err());
        assert!(Reporting::new(peer, 0x0402, 0, Some(3600), Some(10), Some(20.0)).is_err());
        assert!(Reporting::new(peer, 0x0402, 0x7777, Some(10), Some(3600), Some(20.0)).is_err(), "unknown attribute type");
        let a: Ask = serde_json::from_str(r#"{"op":"reporting","device":"2","cluster":1026,"attribute":0,"minimum":10,"maximum":3600,"change":20}"#).unwrap();
        assert_eq!(a, Ask::Reporting { device: "2".into(), cluster: 1026, attribute: 0, minimum: Some(10), maximum: Some(3600), change: Some(20.0) });
    }

    /// A Mgmt_Bind_rsp page: `rows` are (cluster, destination IEEE, endpoint).
    fn table(total: u8, start: u8, rows: &[(u16, u64, u8)]) -> Vec<u8> {
        let mut body = vec![9, 0, total, start, rows.len() as u8];
        for (cluster, to, ep) in rows {
            body.extend(0x9035eafffe0d85a2_u64.to_le_bytes());
            body.push(1);
            body.extend(cluster.to_le_bytes());
            body.push(3);
            body.extend(to.to_le_bytes());
            body.push(*ep);
        }
        body
    }
    fn lines(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }
    /// Ask about the thermometer while it listens, and take the first request.
    fn asked(ask_it: Ask) -> (tokio::sync::mpsc::UnboundedReceiver<String>, crate::pipeline::testing::SentZdo) {
        crate::pipeline::testing::reset();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        ask(&Rc::new(thermometer()), &Shared::default(), ask_it, tx, &|_| Some(true));
        let sent = zdo().expect("a table read");
        assert_eq!((sent.ieee, sent.cluster, sent.payload.as_slice()), (0x9035eafffe0d85a2, 0x33, &[0][..]));
        (rx, sent)
    }
    fn zdo() -> Option<crate::pipeline::testing::SentZdo> {
        let mut sent = crate::pipeline::testing::run_zdo();
        assert!(sent.len() <= 1, "one request at a time");
        sent.pop()
    }

    #[tokio::test]
    async fn a_binding_table_is_read_page_by_page_and_changes_nothing() {
        use crate::pipeline::testing::COORDINATOR;
        let (mut rx, first) = asked(Ask::Bindings { device: "2".into() });
        first.reply.send(Ok(table(2, 0, &[(0x0402, COORDINATOR, 1)]))).unwrap();
        let next = zdo().unwrap();
        assert_eq!((next.cluster, next.payload.as_slice()), (0x33, &[1][..]));
        next.reply.send(Ok(table(2, 1, &[(0x0405, 0x1122, 1)]))).unwrap();
        assert!(zdo().is_none());
        let said = lines(&mut rx);
        assert_eq!(said.len(), 3, "{said:?}");
        assert_eq!(serde_json::from_str::<Json>(&said[0]).unwrap()["bridge"], json!(true));
        let other: Json = serde_json::from_str(&said[1]).unwrap();
        assert_eq!((&other["bridge"], &other["to"]), (&json!(false), &json!("0000000000001122")));
        assert_eq!(said[2], "TABLE 2 binding(s)");
    }

    #[tokio::test]
    async fn a_missing_binding_is_added_once_and_read_back() {
        use crate::pipeline::testing::COORDINATOR;
        let (mut rx, first) = asked(Ask::Bind { device: "2".into(), cluster: 0x0402 });
        first.reply.send(Ok(table(0, 0, &[]))).unwrap();
        let bind = zdo().unwrap();
        let mut body = 0x9035eafffe0d85a2_u64.to_le_bytes().to_vec();
        body.extend([1, 0x02, 0x04, 3]);
        body.extend(COORDINATOR.to_le_bytes());
        body.push(ember_coordinator::admin::report_endpoint(0x0402).unwrap());
        assert_eq!((bind.cluster, bind.payload), (0x21, body));
        bind.reply.send(Ok(vec![9, 0])).unwrap();
        let ep = ember_coordinator::admin::report_endpoint(0x0402).unwrap();
        zdo().unwrap().reply.send(Ok(table(1, 0, &[(0x0402, COORDINATOR, ep)]))).unwrap();
        assert!(zdo().is_none());
        assert!(lines(&mut rx).last().unwrap().starts_with("CONFIRMED"));
    }

    #[tokio::test]
    async fn a_binding_already_there_is_left_alone_and_a_refusal_fails() {
        use crate::pipeline::testing::COORDINATOR;
        let ep = ember_coordinator::admin::report_endpoint(0x0402).unwrap();
        let (mut rx, first) = asked(Ask::Bind { device: "2".into(), cluster: 0x0402 });
        first.reply.send(Ok(table(1, 0, &[(0x0402, COORDINATOR, ep)]))).unwrap();
        assert!(zdo().is_none(), "nothing to change");
        assert!(lines(&mut rx).last().unwrap().contains("nothing was changed"));
        let (mut rx, first) = asked(Ask::Bind { device: "2".into(), cluster: 0x0402 });
        first.reply.send(Ok(table(0, 0, &[]))).unwrap();
        zdo().unwrap().reply.send(Ok(vec![9, 0x8c])).unwrap();
        assert!(zdo().is_none(), "never sent again");
        assert!(lines(&mut rx).last().unwrap().starts_with("FAILED the device refused the binding with ZDO status 0x8c"));
        let (mut rx, first) = asked(Ask::Bindings { device: "2".into() });
        first.reply.send(Ok(vec![9, 0x84])).unwrap();
        assert!(zdo().is_none());
        assert!(lines(&mut rx).last().unwrap().contains("ZDO status 0x84"));
    }

    #[test]
    fn a_binding_needs_a_server_cluster_the_bridge_listens_to() {
        let peers = thermometer();
        let (_, peer) = peers.find("2").unwrap();
        assert_eq!(Errand::bind(peer, 0x0402).unwrap(), Errand::Bindings(Some((1, 0x0402))));
        assert!(Errand::bind(peer, 0x0b04).is_err(), "no such server on the device");
        assert!(Errand::bind(peer, 0xfeed).is_err());
        for metering in [0x0702, 0x0b04] {
            assert!(ember_coordinator::admin::report_endpoint(metering).is_some());
        }
        let a: Ask = serde_json::from_str(r#"{"op":"bind","device":"86","cluster":2820}"#).unwrap();
        assert_eq!(a, Ask::Bind { device: "86".into(), cluster: 0x0b04 });
    }

    #[test]
    fn a_reporting_readback_reads_as_one_json_line() {
        use zigbee_zcl::{Frame, foundation::Payload};
        // status 0, direction 0, attribute 0, int16, min 10, max 3600, change 100.
        let full = response_frame(0x09, &[0, 0, 0, 0, 0x29, 10, 0, 0x10, 0x0e, 100, 0]);
        let Payload::ReadReportingConfigurationResponse(rows) = Payload::decode(Frame::decode(&full).unwrap()).unwrap() else {
            panic!("not a reporting configuration response");
        };
        assert_eq!(
            reporting_line(0x0402, &rows[0]),
            json!({"cluster": 0x0402, "attribute": 0, "data_type": 0x29, "minimum": 10, "maximum": 3600, "change": 100.0})
        );
        let full = response_frame(0x09, &[0x8b, 0, 0, 0]);
        let Payload::ReadReportingConfigurationResponse(rows) = Payload::decode(Frame::decode(&full).unwrap()).unwrap() else {
            panic!("not a reporting configuration response");
        };
        assert_eq!(reporting_line(0x0402, &rows[0]), json!({"cluster": 0x0402, "attribute": 0, "status": "0x8b"}));
        assert_eq!(number(0x29, &[0x9c, 0xff]), Some(-100.0));
    }

    #[tokio::test]
    async fn a_sleepy_devices_reporting_change_waits_until_it_is_heard() {
        let peers = Rc::new(thermometer());
        let live = Shared::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ask_it = Ask::Reporting { device: "9035eafffe0d85a2".into(), cluster: 0x0402, attribute: 0, minimum: Some(10), maximum: Some(3600), change: Some(20.0) };
        ask(&peers, &live, ask_it, tx, &|_| None);
        assert!(rx.recv().await.unwrap().starts_with("HELD"));
        assert_eq!(live.borrow().held_reporting[&0x9035eafffe0d85a2].len(), 1);
        retire(&live, 0x9035eafffe0d85a2);
        assert!(rx.recv().await.unwrap().starts_with("FAILED reporting request withdrawn"));
        assert!(live.borrow().held_reporting.is_empty());
    }

    #[tokio::test]
    async fn a_sleepy_devices_write_waits_until_it_is_heard() {
        let mut peers = radar();
        peers.0.get_mut(&0xa4c138232aa1eb3c).unwrap().listening = Some(false);
        let peers = Rc::new(peers);
        let live = Shared::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ask(&peers, &live, Ask::Set { device: "96".into(), name: "maximum_range".into(), value: json!(4.5) }, tx, &|_| None);
        assert!(rx.recv().await.unwrap().starts_with("HELD maximum_range = 4.5"));
        assert_eq!(live.borrow().writes[0].stage, Stage::Held);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ask(&peers, &live, Ask::Set { device: "96".into(), name: "maximum_range".into(), value: json!(20) }, tx, &|_| None);
        assert!(rx.recv().await.unwrap().starts_with("FAILED 20 is above the maximum"));
        assert_eq!(live.borrow().writes.len(), 1, "a refused value leaves the held write alone");
    }

    // Writes against the real pipeline queue, its device answered by hand.

    use crate::pipeline::testing;
    use tokio::sync::mpsc::UnboundedReceiver;

    const RADAR: u64 = 0xa4c138232aa1eb3c;
    const SENSOR: u64 = 0x0017_8801_0000_0001;

    /// The radar (Tuya datapoints) and a Philips motion sensor (a ZCL attribute).
    fn devices(listening: bool) -> (Rc<Peers>, Shared) {
        testing::reset();
        let mut peers = radar();
        peers.0.get_mut(&RADAR).unwrap().listening = Some(listening);
        peers.add(SENSOR, 50, "Philips", "SML001", [(2, BTreeSet::from([0x0406]))], Some(listening)).unwrap();
        assert!(peers.get(SENSOR).is_some(), "the table knows the SML001");
        (Rc::new(peers), Shared::default())
    }

    fn set_to(peers: &Rc<Peers>, live: &Shared, device: &str, name: &str, value: Json) -> UnboundedReceiver<String> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        ask(peers, live, Ask::Set { device: device.into(), name: name.into(), value }, tx, &|_| None);
        rx
    }

    /// What the operator has been told so far.
    fn told(rx: &mut UnboundedReceiver<String>) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn at(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    /// The radar's dataReport of its maximum range, in centimetres.
    fn range_report(cm: u32, received: Instant) -> Report {
        let mut body = vec![0x09, 5, 0x02, 0x01, 0x02, 4, 2, 0, 4];
        body.extend(cm.to_be_bytes());
        Report { received, ..report(body) }
    }

    /// The datapoint a Tuya dataRequest sets, in centimetres.
    fn range_sent(frame: &[u8]) -> u32 {
        assert_eq!(frame[2], 0x00, "dataRequest");
        u32::from_be_bytes(frame[frame.len() - 4..].try_into().unwrap())
    }

    /// The occupancy timeout a Write Attributes frame carries.
    fn timeout_sent(frame: &[u8]) -> u16 {
        assert_eq!(frame[2], 0x02, "Write Attributes");
        u16::from_le_bytes(frame[frame.len() - 2..].try_into().unwrap())
    }

    const ACCEPTED: [u8; 2] = [0x00, 0x00];

    #[tokio::test]
    async fn a_second_write_sends_its_own_value_while_the_first_is_unanswered() {
        let (peers, live) = devices(true);
        let mut first = set_to(&peers, &live, "50", "occupancy_timeout", json!(30));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        let mut second = set_to(&peers, &live, "50", "occupancy_timeout", json!(60));
        let [b] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        assert_eq!((a.peer, a.cluster, timeout_sent(&a.frame)), ((SENSOR, 2), 0x0406, 30));
        assert_eq!(timeout_sent(&b.frame), 60, "the second write's frame carries the second value");
        // The device answers the second first, and the first was received last.
        b.answer(&[0], at(10));
        assert!(testing::run().is_empty());
        assert_eq!(told(&mut second), ["CONFIRMED occupancy_timeout = 60: the device accepted the write"]);
        assert!(told(&mut first).is_empty(), "the first write is still its own and unanswered");
        a.answer(&[0], at(20));
        assert!(testing::run().is_empty());
        assert_eq!(told(&mut first), ["CONFIRMED occupancy_timeout = 30: the device accepted the write"]);
        assert!(live.borrow().writes.is_empty());
        assert_eq!(live.borrow().heard[&(SENSOR, "occupancy_timeout".to_owned())].value, json!(30));
    }

    #[tokio::test]
    async fn the_device_value_is_the_newest_answer_whichever_task_runs_last() {
        let (peers, live) = devices(true);
        let _first = set_to(&peers, &live, "50", "occupancy_timeout", json!(30));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        let _second = set_to(&peers, &live, "50", "occupancy_timeout", json!(60));
        let [b] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        // Both answered before either task runs; the first write's answer came later.
        a.answer(&[0], at(20));
        b.answer(&[0], at(10));
        testing::run();
        assert_eq!(live.borrow().heard[&(SENSOR, "occupancy_timeout".to_owned())].value, json!(30));
    }

    #[tokio::test]
    async fn a_tuya_write_awaiting_its_report_is_not_sent_again_by_the_next() {
        let (peers, live) = devices(true);
        let mut first = set_to(&peers, &live, "96", "maximum_range", json!(4.5));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        a.answer(&ACCEPTED, at(10));
        assert!(testing::run().is_empty());
        assert!(told(&mut first)[0].starts_with("SENT maximum_range"));
        let mut second = set_to(&peers, &live, "96", "maximum_range", json!(6));
        let [b] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        assert_eq!(range_sent(&b.frame), 600, "the second write sends 6 m, not the first write's 4.5 m again");
        b.answer(&ACCEPTED, at(20));
        testing::run();
        heard(&peers, &live, &range_report(600, at(30)));
        assert_eq!(told(&mut first), ["SUPERSEDED maximum_range = 4.5: the device reports 6, from a later write"]);
        assert_eq!(&told(&mut second)[1..], ["CONFIRMED maximum_range = 6: the device reports the new value"]);
        assert!(live.borrow().writes.is_empty());
    }

    #[tokio::test]
    async fn a_report_already_on_its_way_does_not_answer_a_write() {
        let (peers, live) = devices(true);
        let mut rx = set_to(&peers, &live, "96", "maximum_range", json!(4.5));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        // The device's report of its old range, received after the write left
        // but before the device accepted it.
        heard(&peers, &live, &range_report(600, at(5)));
        assert!(told(&mut rx).is_empty(), "the old value does not fail the write");
        a.answer(&ACCEPTED, at(10));
        testing::run();
        assert!(told(&mut rx)[0].starts_with("SENT"));
        heard(&peers, &live, &range_report(450, at(20)));
        assert_eq!(told(&mut rx), ["CONFIRMED maximum_range = 4.5: the device reports the new value"]);
    }

    #[tokio::test]
    async fn a_report_after_the_device_accepted_a_write_settles_it() {
        let (peers, live) = devices(true);
        let mut rx = set_to(&peers, &live, "96", "maximum_range", json!(4.5));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        a.answer(&ACCEPTED, at(10));
        testing::run();
        told(&mut rx);
        heard(&peers, &live, &range_report(600, at(20)));
        assert_eq!(told(&mut rx), ["FAILED maximum_range reports 6, not the 4.5 asked for"]);
        assert!(live.borrow().writes.is_empty());
    }

    #[tokio::test]
    async fn a_report_before_the_default_response_ends_the_write() {
        let (peers, live) = devices(true);
        let mut rx = set_to(&peers, &live, "96", "maximum_range", json!(4.5));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        heard(&peers, &live, &range_report(450, at(5)));
        assert_eq!(told(&mut rx), ["CONFIRMED maximum_range = 4.5: the device reports the new value"]);
        a.answer(&ACCEPTED, at(10));
        testing::run();
        assert!(told(&mut rx).is_empty(), "nothing after CONFIRMED");
        assert!(live.borrow().writes.is_empty());
    }

    #[tokio::test]
    async fn an_answer_after_a_rejoin_settles_neither_the_withdrawn_write_nor_the_next() {
        let (peers, live) = devices(true);
        let mut first = set_to(&peers, &live, "50", "occupancy_timeout", json!(30));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        retire(&live, SENSOR);
        let line = told(&mut first).join("\n");
        assert!(line.starts_with("FAILED occupancy_timeout withdrawn") && line.contains("may or may not have taken it"), "{line}");
        let mut second = set_to(&peers, &live, "50", "occupancy_timeout", json!(60));
        let [b] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        a.answer(&[0], at(10));
        testing::run();
        assert!(told(&mut first).is_empty(), "no CONFIRMED after withdrawn");
        assert!(told(&mut second).is_empty(), "the old answer does not confirm the new write");
        assert_eq!(live.borrow().writes.len(), 1);
        b.answer(&[0], at(20));
        testing::run();
        assert_eq!(told(&mut second), ["CONFIRMED occupancy_timeout = 60: the device accepted the write"]);
    }

    #[tokio::test]
    async fn a_write_withdrawn_while_its_address_is_looked_up_is_never_sent() {
        let (peers, live) = devices(true);
        let mut rx = set_to(&peers, &live, "50", "occupancy_timeout", json!(30));
        testing::poll();
        retire(&live, SENSOR);
        assert!(testing::run().is_empty(), "no frame goes out");
        assert!(told(&mut rx)[0].starts_with("FAILED occupancy_timeout withdrawn"));
        assert!(told(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn a_sleepy_device_gets_its_held_write_once_and_its_waking_report_does_not_answer_it() {
        let (peers, live) = devices(false);
        let mut rx = set_to(&peers, &live, "96", "maximum_range", json!(4.5));
        assert!(told(&mut rx)[0].starts_with("HELD"));
        // Two frames as it wakes, heard before the write's task runs; the
        // first already carries the value asked for.
        heard(&peers, &live, &range_report(450, at(1)));
        heard(&peers, &live, &range_report(450, at(2)));
        let [a] = <[_; 1]>::try_from(testing::run()).ok().unwrap();
        assert_eq!(range_sent(&a.frame), 450);
        assert!(told(&mut rx).is_empty(), "reports from before the write left answer nothing");
        a.answer(&ACCEPTED, at(10));
        testing::run();
        heard(&peers, &live, &range_report(450, at(20)));
        assert_eq!(&told(&mut rx)[1..], ["CONFIRMED maximum_range = 4.5: the device reports the new value"]);
    }
}
