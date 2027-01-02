//! The node's loop: Weft's sans-IO node driven from the bridge's tokio task.
use crate::commands;
use crate::endpoints::{self, AGGREGATOR, AGGREGATOR_KEY, key};
use anyhow::{Context as _, Result, anyhow};
use matter_api::{
    Applied, AttributePath, CommandError, CommandPermit, Commands, EndpointFeatures, Gesture,
    Instance, Kind, Operation, Receipt, Request, Samples, Update, Updates,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use weft_im::Status;
use weft_im::engine::model::Endpoint;
use weft_dnssd::linux::InterfaceInfo;
use weft_node::app::fan_control::Fan;
use weft_node::app::switch as sw;
use weft_node::app::{DeviceCommand, Effect};
use weft_node::factory::FactoryData;
use weft_node::lifecycle::{LifecycleEvent, Peer};
use weft_node::io::{
    LinuxPlatform, bind_matter, bind_mdns, interfaces_changed, recv_matter, send_all, sync_multicast,
    watch_interfaces,
};
use weft_node::runtime::{ExposeError, FileStore, MdnsHost, Node, PeerDelivery, Store};
use weft_tlv::Value;

/// The Matter node's state file. A save that fails ends the bridge before the
/// node answers what it could not keep, so the error says what happened.
pub(crate) struct StateFile {
    path: PathBuf,
    file: FileStore,
}

impl StateFile {
    fn new(path: PathBuf) -> Self {
        let file = FileStore::new(&path);
        Self { path, file }
    }
}

impl Store for StateFile {
    fn load(&mut self) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        self.file.load()
    }
    fn save(&mut self, record: &[u8]) -> std::io::Result<()> {
        self.file.save(record).map_err(|e| {
            let path = self.path.display();
            std::io::Error::new(e.kind(), format!("Matter storage write failed: {path}: {e}"))
        })
    }
}

pub(crate) type N = Node<StateFile>;

/// One log line for a session or subscription starting, moving or ending,
/// naming the controller as the delivery statistics do (fab N node X).
fn lifecycle(e: &LifecycleEvent) -> String {
    let who = |p: &Peer| format!("fab {} node {:x} session {}", p.fabric_index, p.node_id, p.session_id);
    match e {
        LifecycleEvent::SessionEstablished { peer, kind } => {
            format!("Matter session established: {} ({kind:?})", who(peer))
        }
        LifecycleEvent::SessionClosed { peer, reason } => {
            format!("Matter session closed: {} ({reason:?})", who(peer))
        }
        LifecycleEvent::SubscriptionCreated { subscription_id, peer, max_interval } => format!(
            "Matter subscription {subscription_id:#010x} created: {}, max interval {max_interval} s",
            who(peer)
        ),
        LifecycleEvent::SubscriptionMoved { subscription_id, peer, from_session_id } => format!(
            "Matter subscription {subscription_id:#010x} moved from session {from_session_id}: {}",
            who(peer)
        ),
        LifecycleEvent::SubscriptionEnded { subscription_id, peer, reason, was_active } => format!(
            "Matter subscription {subscription_id:#010x} ended: {} ({reason:?}{})",
            who(peer),
            if *was_active { "" } else { ", before priming" }
        ),
        other => format!("Matter lifecycle: {other:?}"),
    }
}

fn ex(e: ExposeError) -> anyhow::Error {
    anyhow!("{e:?}")
}

/// The interface Matter uses: the one with the default route, IPv4 first.
/// Matter needs only IPv6 on the link, so a network without a router, or one
/// whose router is away, is no reason not to serve: then it is the only
/// interface that can carry Matter.
fn matter_interface() -> Result<InterfaceInfo> {
    let interfaces = weft_dnssd::linux::interfaces().context("interfaces")?;
    let routes = |path| std::fs::read_to_string(path).unwrap_or_default();
    choose_interface(&routes("/proc/net/route"), &routes("/proc/net/ipv6_route"), interfaces)
}

/// `ipv4` and `ipv6` are the texts of /proc/net/route and
/// /proc/net/ipv6_route; `interfaces` are those with IPv6 addresses.
fn choose_interface(ipv4: &str, ipv6: &str, interfaces: Vec<InterfaceInfo>) -> Result<InterfaceInfo> {
    let default4 = ipv4.lines().skip(1).find_map(|l| {
        let f: Vec<_> = l.split_whitespace().collect();
        (f.len() > 2 && f[1] == "00000000").then(|| f[0])
    });
    // The kernel lists its own reject route for ::/0 on lo.
    let default6 = || {
        ipv6.lines().find_map(|l| {
            let f: Vec<_> = l.split_whitespace().collect();
            (f.len() == 10 && f[0].bytes().all(|b| b == b'0') && f[1] == "00" && f[9] != "lo")
                .then(|| f[9])
        })
    };
    if let Some(name) = default4.or_else(default6) {
        return interfaces
            .into_iter()
            .find(|i| i.name == name)
            .with_context(|| format!("{name} has the default route but no IPv6 address, which Matter needs"));
    }
    let mut able: Vec<_> = interfaces
        .into_iter()
        .filter(|i| i.up && i.multicast && !i.loopback && i.mac.is_some())
        .collect();
    match able.len() {
        1 => Ok(able.remove(0)),
        0 => anyhow::bail!("no network interface with IPv6 and multicast, which Matter needs"),
        _ => {
            let names: Vec<_> = able.iter().map(|i| i.name.as_str()).collect();
            anyhow::bail!("no default route: cannot choose the Matter interface among {}", names.join(", "))
        }
    }
}

/// How long the backend may work on one operation: its radio exchanges,
/// retries and read-back. On/Off is the exception: the bridge gives it no
/// deadline, and the stack's delivery verdict, the device's answer or report,
/// its leaving or rejoining, or a newer command for it ends the work. This
/// limit is the bridge's own, not a Matter or Zigbee requirement; it remains
/// for operations that hold up the radio loop while they wait.
const OPERATION_WORK: Duration = Duration::from_secs(8);

/// The Identify cluster.
const IDENTIFY: u32 = 0x0003;

/// Why a job runs, and so what its end means.
#[derive(Debug)]
enum Purpose {
    /// A client's command, by its ticket; 0 for a group command, which no
    /// one awaits.
    Command(u32),
    /// A setting a client wrote, at this path.
    Write(AttributePath),
    /// The StartUp settings the device holds.
    Startup,
    /// The setpoints and SystemMode the thermostat is to use.
    Thermostat,
    /// The setting the fan is to run at.
    Fan(Fan),
    /// Identify for this IdentifyTime.
    Identify(u16),
    /// Show an Identify effect.
    IdentifyEffect,
    /// The valve closing as its open duration ran out.
    Valve,
}

/// Operations for one endpoint, carried out in order.
struct Job {
    ep: u16,
    purpose: Purpose,
    ops: VecDeque<Operation>,
    /// A scene's: a newer command on the endpoint supersedes the rest.
    permit: Option<CommandPermit>,
    waiting: Option<oneshot::Receiver<Result<Receipt, CommandError>>>,
}

/// The next answer from the backend, by job.
async fn next_reply(jobs: &mut [Job]) -> (usize, Result<Receipt, CommandError>) {
    std::future::poll_fn(|cx| {
        for (i, j) in jobs.iter_mut().enumerate() {
            if let Some(rx) = &mut j.waiting
                && let std::task::Poll::Ready(r) = std::pin::Pin::new(rx).poll(cx)
            {
                // A backend that drops a request did not carry it out.
                return std::task::Poll::Ready((i, r.unwrap_or(Err(CommandError::Failure))));
            }
        }
        std::task::Poll::Pending
    })
    .await
}

/// How endpoint `ep`'s device identifies.
fn identifies(ep: u16, f: &EndpointFeatures) -> commands::Identifies {
    let physically = f.identification.contains_key(&ep) && !f.local_identify.contains(&ep);
    commands::Identifies {
        physically,
        effects: physically && f.identification_effects.contains(&ep),
    }
}

fn status(e: CommandError) -> Status {
    match e {
        CommandError::Busy => Status::BUSY,
        CommandError::Failure => Status::FAILURE,
    }
}

/// What each controller's deliveries were when last told, to tell the
/// observer what changed.
#[derive(Default)]
struct Deliveries(BTreeMap<(u8, u64), PeerDelivery>);

impl Deliveries {
    fn observe(&mut self, node: &N) {
        let Some(observer) = crate::DELIVERY.get() else {
            return;
        };
        for p in node.peer_delivery() {
            let key = (p.fabric_index, p.node_id);
            let before = self.0.get(&key).cloned().unwrap_or_default();
            if before == p {
                continue;
            }
            let acks = p.acknowledged.saturating_sub(before.acknowledged);
            let mut acknowledged = Vec::new();
            if acks > 0 {
                let total = p.total_ack.saturating_sub(before.total_ack);
                let last = p.last_ack.unwrap_or_default().min(total);
                if acks > 1 {
                    let rest = (total - last) / u32::try_from(acks - 1).unwrap_or(u32::MAX);
                    acknowledged.extend(std::iter::repeat_n(rest, (acks - 1) as usize));
                }
                acknowledged.push(last);
            }
            observer(&crate::Delivery {
                fabric: p.fabric_index,
                node: p.node_id,
                acknowledged,
                retransmissions: p.retransmissions.saturating_sub(before.retransmissions),
                failed: p.failed.saturating_sub(before.failed),
                reports_failed: p.reports_failed.saturating_sub(before.reports_failed),
                subscriptions_ended: p.subscriptions_ended.saturating_sub(before.subscriptions_ended),
            });
            self.0.insert(key, p);
        }
    }
}

/// A bridged endpoint as the node serves it.
struct Served {
    key: Vec<u8>,
    /// The node's endpoint number.
    number: u16,
    kind: Kind,
    features: EndpointFeatures,
    reachable: bool,
}

struct Bridge {
    aggregator: u16,
    served: BTreeMap<u16, Served>,
    /// The values last given to the node, by the bridge's path.
    given: BTreeMap<AttributePath, Option<i64>>,
    /// Paths the node refused, logged once each.
    refused: BTreeSet<AttributePath>,
    /// The bridge's endpoint of each node endpoint.
    numbers: BTreeMap<u16, u16>,
    commands: Commands,
    jobs: Vec<Job>,
    /// Lights whose StartUp settings are still to be read: read when the
    /// device is next heard from.
    startup: BTreeSet<u16>,
    instance_id: String,
}

impl Bridge {
    fn expose(&mut self, node: &mut N, ep: u16, kind: Kind, features: &EndpointFeatures) -> Result<u16> {
        let e = endpoints::endpoint(node, self.aggregator, ep, kind, features, &self.instance_id)?;
        let k = key(ep);
        let n = node
            .expose(&k, e, Instant::now())
            .map_err(|e| anyhow!("endpoint {ep}: {e:?}"))?;
        self.numbers.insert(n, ep);
        for (attribute, value) in endpoints::power_values(features, ep, n) {
            node.set_power_source(&k, attribute, value, Instant::now())
                .map_err(|e| anyhow!("endpoint {ep}: power source {attribute:#06x}: {e:?}"))?;
        }
        if features.lighting.contains(&ep) {
            self.startup.insert(ep);
        }
        self.served.insert(
            ep,
            Served {
                key: k,
                number: n,
                kind,
                features: features.only(ep),
                reachable: true,
            },
        );
        self.given.retain(|p, _| p.0 != ep);
        Ok(n)
    }

    fn withdraw(&mut self, node: &mut N, ep: u16) -> Result<()> {
        if let Some(s) = self.served.remove(&ep) {
            node.withdraw(&s.key, Instant::now()).map_err(ex)?;
            self.numbers.remove(&s.number);
        }
        self.startup.remove(&ep);
        self.given.retain(|p, _| p.0 != ep);
        Ok(())
    }

    /// Gives the node every value and reachability that changed.
    fn sync(&mut self, node: &mut N, samples: &Samples, freshness: Duration) {
        let now = Instant::now();
        let mut heard = BTreeSet::new();
        for (&path, sample) in samples.iter() {
            if !self.served.contains_key(&path.0) {
                continue;
            }
            let value = match path {
                (_, 0x0102, 0x000B | 0x000C) => cover_target(samples, path),
                _ => sample.value,
            };
            if self.given.get(&path) == Some(&value) {
                continue;
            }
            self.give(node, path, value, sample.received, now);
            heard.insert(path.0);
            // A setpoint beyond the limits the node had is within these.
            if path.1 == 0x0201 && matches!(path.2, 0x15..=0x18) {
                for a in 0x11..=0x14 {
                    let setpoint = (path.0, 0x0201, a);
                    if let Some(&v @ Some(_)) = self.given.get(&setpoint) {
                        self.refused.remove(&setpoint);
                        self.give(node, setpoint, v, sample.received, now);
                    }
                }
            }
        }
        let due: Vec<u16> = self.startup.intersection(&heard).copied().collect();
        for ep in due {
            self.startup.remove(&ep);
            let mut ops = VecDeque::from([Operation::ReadStartup { level: false }]);
            if self.served[&ep].kind.dimmable() {
                ops.push_back(Operation::ReadStartup { level: true });
            }
            let job = Job { ep, purpose: Purpose::Startup, ops, permit: None, waiting: None };
            self.advance(node, job);
        }
        for (&ep, s) in &mut self.served {
            let reachable = samples.reachable(ep, now, freshness);
            if reachable != s.reachable {
                if let Err(e) = node.set_reachable(&s.key, reachable, now) {
                    eprintln!("Matter: endpoint {ep}: reachable {reachable}: {e:?}");
                }
                s.reachable = reachable;
            }
        }
    }

    /// Gives the node the value the device has at `path`, logging a
    /// refusal once.
    fn give(&mut self, node: &mut N, path: AttributePath, v: Option<i64>, received: Instant, now: Instant) {
        let Some(s) = self.served.get(&path.0) else {
            return;
        };
        // A valve's On/Off is its CurrentState: Open or Closed.
        let path = match (s.kind, path) {
            (Kind::WaterValve, (ep, 6, 0)) => (ep, 0x0081, 4),
            _ => path,
        };
        self.given.insert(path, v);
        let Some(value) = value(path, v, received, now) else {
            return;
        };
        let r = match path.1 {
            // Power Source.
            0x002F => node.set_power_source(&s.key, path.2, value, now),
            // A fan with modes only runs at its mode's share of full speed.
            0x0202 if path.2 == 0 => node.report_attribute(&s.key, path.1, path.2, value, now).and_then(|()| {
                match (s.kind, v.and_then(|m| u8::try_from(m).ok())) {
                    (Kind::Fan(seq), Some(m)) => match endpoints::fan_percent(seq, m) {
                        Some(p) => node.report_attribute(&s.key, 0x0202, 3, Value::Unsigned(p.into()), now),
                        None => Ok(()),
                    },
                    _ => Ok(()),
                }
            }),
            _ => node.report_attribute(&s.key, path.1, path.2, value, now),
        };
        if let Err(e) = r
            && self.refused.insert(path)
        {
            eprintln!(
                "Matter: endpoint {} {:#06x}/{:#06x}: value {v:?} refused: {e:?}",
                path.0, path.1, path.2
            );
        }
    }

    /// A press the device classified: the node moves the switch and
    /// generates its events.
    fn gesture(&mut self, node: &mut N, ep: u16, g: Gesture) {
        let Some(s) = self.served.get(&ep) else {
            return;
        };
        let now = Instant::now();
        let mut give = |g| node.switch_gesture(&s.key, g, now);
        let r = match g {
            Gesture::Single => give(sw::Gesture::Presses { position: 1, count: 1 }),
            Gesture::Double => give(sw::Gesture::Presses { position: 1, count: 2 }),
            // The device reports no release.
            Gesture::Hold => give(sw::Gesture::LongPress { position: 1 })
                .and_then(|()| give(sw::Gesture::LongRelease)),
        };
        if let Err(e) = r {
            eprintln!("Matter: button {ep}: {g:?}: {e:?}");
        }
    }

    /// Sends a job's next operation to the backend, or ends the job when
    /// none is left.
    fn advance(&mut self, node: &mut N, mut job: Job) {
        let Some(operation) = job.ops.pop_front() else {
            return self.finish(node, job, Ok(()));
        };
        let now = Instant::now();
        let (reply, rx) = oneshot::channel();
        let request = Request {
            permit: None,
            endpoint: job.ep,
            operation,
            submitted: job.permit.as_ref().map_or(now, |p| p.started),
            deadline: now + OPERATION_WORK,
            reply,
        };
        match self.commands.enqueue(request, job.permit.as_ref()) {
            Ok(()) => {
                job.waiting = Some(rx);
                self.jobs.push(job);
            }
            Err(e) => self.finish(node, job, Err(e)),
        }
    }

    /// The backend answered job `i`'s operation.
    fn replied(&mut self, node: &mut N, i: usize, r: Result<Receipt, CommandError>) {
        let mut job = self.jobs.swap_remove(i);
        job.waiting = None;
        match r {
            Ok(receipt) => {
                let now = Instant::now();
                for (path, v) in receipt.confirmed {
                    self.give(node, path, v, now, now);
                }
                self.advance(node, job);
            }
            Err(e) => self.finish(node, job, Err(e)),
        }
    }

    fn finish(&mut self, node: &mut N, job: Job, outcome: Result<(), CommandError>) {
        let now = Instant::now();
        if let Err(e) = &outcome {
            eprintln!("Matter: endpoint {}: {:?}: {e}", job.ep, job.purpose);
            // A valve that did not move ends its movement where it is
            // (App 4.6.7.6: TargetState null when no movement is underway).
            if self.served.get(&job.ep).is_some_and(|s| s.kind == Kind::WaterValve) {
                self.give(node, (job.ep, 0x0081, 5), None, now, now);
                if let Some(v) = self.given.remove(&(job.ep, 0x0081, 4)) {
                    self.give(node, (job.ep, 0x0081, 4), v, now, now);
                }
            }
        }
        match job.purpose {
            Purpose::Command(0) => {}
            Purpose::Command(ticket) => {
                if let Err(e) = node.complete_command(ticket, outcome.map_err(status), now) {
                    eprintln!("Matter: command {ticket}: {e}");
                }
            }
            // The node took the write; the device holds what it held.
            Purpose::Write(path) if outcome.is_err() => {
                if let Some(v) = self.given.remove(&path) {
                    self.give(node, path, v, now, now);
                }
            }
            Purpose::Fan(setting) => {
                if outcome.is_ok() {
                    self.fan_set(node, job.ep, setting);
                // The fan runs in the mode it ran in.
                } else if let Some(v) = self.given.remove(&(job.ep, 0x0202, 0)) {
                    self.give(node, (job.ep, 0x0202, 0), v, now, now);
                }
            }
            // The device holds the setpoints and mode it held.
            Purpose::Thermostat if outcome.is_err() => {
                for a in [0x11, 0x12, 0x13, 0x14, 0x1C] {
                    if let Some(v) = self.given.remove(&(job.ep, 0x0201, a)) {
                        self.give(node, (job.ep, 0x0201, a), v, now, now);
                    }
                }
            }
            // The countdown the client wrote starts, or ends, with the
            // device's; the node told us of its own end of it, too, which
            // changes nothing here.
            Purpose::Identify(time) if outcome.is_ok() => self.identify_set(node, job.ep, time),
            Purpose::Startup if outcome.is_err() && self.served.contains_key(&job.ep) => {
                self.startup.insert(job.ep);
            }
            _ => {}
        }
    }

    /// The fan is set as a client asked.
    fn fan_set(&mut self, node: &mut N, ep: u16, setting: Fan) {
        let Some(s) = self.served.get(&ep) else {
            return;
        };
        let mode = self.given.get(&(ep, 0x0202, 0)).copied().flatten();
        let now = Instant::now();
        for (attribute, v) in fan_percents(s.kind, mode, setting) {
            if let Err(e) = node.report_attribute(&s.key, 0x0202, attribute, Value::Unsigned(v.into()), now) {
                eprintln!("Matter: endpoint {ep}: fan {attribute:#06x}: {e:?}");
            }
        }
    }

    /// IdentifyTime is set as a client wrote it. The node counts it down.
    fn identify_set(&mut self, node: &mut N, ep: u16, time: u16) {
        let Some(s) = self.served.get(&ep) else {
            return;
        };
        if let Err(e) = node.report_attribute(&s.key, IDENTIFY, 0, Value::Unsigned(time.into()), Instant::now()) {
            eprintln!("Matter: endpoint {ep}: IdentifyTime: {e:?}");
        }
    }

    /// A command for a device that follows its reports.
    fn command(&mut self, node: &mut N, number: u16, c: DeviceCommand) {
        let ticket = c.ticket;
        let fail = |node: &mut N, s: Status| {
            if ticket != 0
                && let Err(e) = node.complete_command(ticket, Err(s), Instant::now())
            {
                eprintln!("Matter: command {ticket}: {e}");
            }
        };
        let Some((ep, s)) = self
            .numbers
            .get(&number)
            .and_then(|ep| self.served.get(ep).map(|s| (*ep, s)))
        else {
            return fail(node, Status::FAILURE);
        };
        let ops = if commands::by_fields(c.cluster) {
            commands::command(s.kind, c.cluster, c.command, &c.fields).map(|op| vec![op])
        } else {
            let given = &self.given;
            commands::effects(s.kind, &c.effects, identifies(ep, &s.features), &|cl, a| {
                given.get(&(ep, cl, a)).copied().flatten()
            })
        };
        let ops = match ops {
            Ok(ops) => VecDeque::from(ops),
            Err(s) => {
                eprintln!(
                    "Matter: endpoint {ep}: command {:#06x}/{:#04x} refused: {s:?}",
                    c.cluster, c.command
                );
                return fail(node, s);
            }
        };
        let permit = if ops.len() > 1 {
            match self.commands.reserve_scene(ep) {
                Ok(p) => Some(p),
                Err(e) => return fail(node, status(e)),
            }
        } else {
            None
        };
        self.advance(
            node,
            Job { ep, purpose: Purpose::Command(ticket), ops, permit, waiting: None },
        );
    }

    /// What the node asks of a device beyond its commands: identify, and
    /// settings written.
    fn effect(&mut self, node: &mut N, number: u16, e: Effect) {
        let Some(&ep) = self.numbers.get(&number) else {
            return;
        };
        let Some(s) = self.served.get(&ep) else {
            return;
        };
        let i = identifies(ep, &s.features);
        let (purpose, op) = match e {
            Effect::Identify { time } if i.physically => {
                (Purpose::Identify(time), Operation::Identify(time))
            }
            Effect::TriggerEffect { effect, .. } if i.physically && i.effects => {
                (Purpose::IdentifyEffect, Operation::IdentifyEffect(effect))
            }
            Effect::Fan(ref f) => {
                let given = &self.given;
                let ops = commands::effects(s.kind, &[Effect::Fan(*f)], i, &|cl, a| {
                    given.get(&(ep, cl, a)).copied().flatten()
                })
                .unwrap_or_default();
                if ops.is_empty() {
                    return self.fan_set(node, ep, *f);
                }
                return self.advance(
                    node,
                    Job { ep, purpose: Purpose::Fan(*f), ops: VecDeque::from(ops), permit: None, waiting: None },
                );
            }
            Effect::Thermostat(ref t) => {
                let given = &self.given;
                let ops = commands::thermostat(t, &|a| given.get(&(ep, 0x0201, a)).copied().flatten());
                if ops.is_empty() {
                    return;
                }
                return self.advance(
                    node,
                    Job { ep, purpose: Purpose::Thermostat, ops: VecDeque::from(ops), permit: None, waiting: None },
                );
            }
            Effect::Valve(m) => (
                Purpose::Valve,
                Operation::Power(if m.open { matter_api::PowerCommand::On } else { matter_api::PowerCommand::Off }),
            ),
            // With nothing to ask of the device, IdentifyTime is set.
            Effect::Written { cluster: IDENTIFY, attribute: 0, value: Value::Unsigned(time) } => {
                if !i.physically {
                    self.identify_set(node, ep, time as u16);
                }
                return;
            }
            Effect::Written { cluster, attribute, ref value } => {
                match commands::written(cluster, attribute, value) {
                    Some(op) => (Purpose::Write((ep, cluster, attribute)), op),
                    None => return,
                }
            }
            _ => return,
        };
        self.advance(
            node,
            Job { ep, purpose, ops: VecDeque::from([op]), permit: None, waiting: None },
        );
    }

    fn apply(&mut self, node: &mut N, update: &Update) -> Result<Applied> {
        // No endpoints at all hides every device (crate visibility in the
        // bridge); any other composition is checked as at startup.
        if !update.kinds.is_empty() {
            matter_api::check_endpoints(&update.kinds, &update.features)?;
        }
        let mut applied = Applied::default();
        let current: BTreeSet<u16> = self.served.keys().copied().collect();
        for (&ep, &kind) in &update.kinds {
            if let Some(s) = self.served.get(&ep) {
                let same = crate::same_shape(ep, (s.kind, &s.features), (kind, &update.features))?;
                if !same && !update.same_id_reshape {
                    anyhow::bail!("endpoint {ep} would change shape under the same ID");
                }
            }
        }
        for &ep in current.difference(&update.kinds.keys().copied().collect()) {
            self.withdraw(node, ep)?;
            applied.retired.push(ep);
        }
        for (&ep, &kind) in &update.kinds {
            let only = update.features.only(ep);
            match self.served.get(&ep) {
                None => {
                    self.expose(node, ep, kind, &update.features)?;
                    applied.added.push(ep);
                }
                Some(s) if unchanged((s.kind, &s.features), (kind, &only)) => {}
                Some(s) => {
                    let reshaped = !crate::same_shape(ep, (s.kind, &s.features), (kind, &update.features))?;
                    self.withdraw(node, ep)?;
                    self.expose(node, ep, kind, &update.features)?;
                    if reshaped {
                        applied.reshaped.push(ep);
                    } else {
                        applied.updated.push(ep);
                    }
                }
            }
        }
        Ok(applied)
    }
}

/// Whether an endpoint served as `old` needs nothing re-exposed to be
/// `new`: the same kind, labels, names, serials and versions (a device's
/// firmware update changes its Bridged Basic versions, which are fixed until
/// the endpoint is exposed again).
fn unchanged(old: (Kind, &EndpointFeatures), new: (Kind, &EndpointFeatures)) -> bool {
    let ((ok, o), (nk, n)) = (old, new);
    ok == nk
        && format!("{:?}", o.labels) == format!("{:?}", n.labels)
        && o.names == n.names
        && o.serials == n.serials
        && o.versions == n.versions
}

/// The value the node takes for a sample at `path`; `None` for one the
/// device holds no valid value for.
/// The target to serve for a covering's axis (`path` is its TargetPosition).
///
/// The node works OperationalStatus out of target and current position, and
/// leaves both to the device's reports, so the target has to say no more than
/// the device did: it is the one the motor acknowledged or reported, until
/// the device says it stands still. From then on it is where the device
/// stands, which need not be exactly where it was sent, or where it was sent
/// at all when it was moved by hand or by its own remote.
fn cover_target(samples: &Samples, path: AttributePath) -> Option<i64> {
    let (ep, cluster, attribute) = path;
    let get = |a| samples.get(&(ep, cluster, a));
    let (position, shift) = if attribute == 0x000B { (0x000E, 2) } else { (0x000F, 4) };
    let target = get(attribute)?;
    let current = get(position).and_then(|s| s.value);
    if let Some(status) = get(0x000A).filter(|s| s.received >= target.received)
        && let Some(motion) = status.value
    {
        if motion == 0 {
            return current;
        }
        // Moving away from the last target: it goes somewhere else.
        let away = match motion >> shift & 3 {
            1 => target.value > current,
            2 => target.value < current,
            _ => false,
        };
        return target.value.filter(|_| !away);
    }
    // Sent there, and no word since. That holds across a restart of the bridge
    // too: where the device stood before the move is the one place it is known
    // to have been sent away from, so it must not be served as standing there.
    target.value
}

fn value(path: AttributePath, v: Option<i64>, received: Instant, now: Instant) -> Option<Value> {
    // A covering's motion is worked out by the node, and has no unknown.
    if v.is_none() && matches!(path, (_, 0x0102, 0x000A)) {
        return None;
    }
    let Some(v) = v else {
        return Some(Value::Null);
    };
    Some(match (path.1, path.2) {
        // Thermostat temperatures, setpoints, limits and deadband are signed;
        // ControlSequenceOfOperation and the absolute limits are the node's.
        // Thermostat: the node keeps the setpoint limits it was given; PI
        // demand is deprecated (ThermostatRunningState carries it).
        (0x0201, 0x0003..=0x0008 | 0x001B) => return None,
        (0x0201, 0x0000 | 0x0001 | 0x0010 | 0x0011..=0x0019) => Value::Signed(v),
        // Concentration MeasuredValue: the f32 the back end gives, its
        // unknown as null.
        (0x040C | 0x040D | 0x0413 | 0x0415 | 0x042A | 0x042B, 0) => {
            let f = f32::from_bits(v as u32);
            if f.is_nan() { Value::Null } else { Value::F32(f) }
        }
        // A barrier's OverallCurrentState and OverallTargetState: its
        // position, the rest unknown.
        (0x0104, 3) => Value::Structure(vec![
            weft_tlv::Element::new(weft_tlv::Tag::Context(0), Value::Unsigned(v.max(0) as u64)),
            weft_tlv::Element::new(weft_tlv::Tag::Context(3), Value::Null),
        ]),
        (0x0104, 4) => Value::Structure(vec![weft_tlv::Element::new(
            weft_tlv::Tag::Context(0),
            Value::Unsigned(v.max(0) as u64),
        )]),
        // The configuration fields are all int64.
        (matter_api::configuration::CLUSTER_ID, _) => Value::Signed(v),
        // Pump Capacity is signed.
        (0x0200, 0x13) => Value::Signed(v),
        // Door Lock ActuatorEnabled.
        (0x0101, 2) => Value::Bool(v != 0),
        // Power Source BatReplacementNeeded.
        (0x002F, 0x0F) => Value::Bool(v != 0),
        // Smoke CO Alarm TestInProgress and HardwareFaultAlert.
        (0x005C, 5 | 6) => Value::Bool(v != 0),
        // Electrical Power Measurement readings are signed.
        (0x0090, _) => Value::Signed(v),
        // Cumulative energy, as read at the moment the device answered.
        (0x0091, 1 | 2) => {
            let at = std::time::SystemTime::now().checked_sub(now.saturating_duration_since(received))?;
            let s = at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs().checked_sub(crate::endpoints::MATTER_EPOCH)?;
            weft_node::app::electrical_energy::Energy {
                energy: v,
                end_timestamp: u32::try_from(s).ok(),
                ..Default::default()
            }
            .value()
        }
        // IdentifyTime counts down on the node, and the Switch moves with
        // the gestures the node is given.
        (0x0003 | 0x003B, _) => return None,
        // Temperature and Pressure MeasuredValue are int16.
        (0x0402 | 0x0403, 0..=3) => Value::Signed(v),
        // Boolean State StateValue; OnOff and GlobalSceneControl.
        (0x0045, 0) | (0x0006, 0 | 0x4000) => Value::Bool(v != 0),
        // StartUpOnOff, StartUpCurrentLevel: 0xFF is null.
        (0x0006, 0x4003) | (0x0008, 0x4000) if v == 0xFF => Value::Null,
        // CurrentLevel: ZCL 0xFF invalidates; MinLevel is 1.
        (0x0008, 0) if !(1..=254).contains(&v) => Value::Null,
        // OnLevel: 0xFF (and 0, which ZCL devices use alike) is null.
        (0x0008, 0x0011) if v == 0 || v == 0xFF => Value::Null,
        // StartUpColorTemperatureMireds: 0xFFFF is null.
        (0x0300, 0x4010) if v == 0xFFFF => Value::Null,
        // A color value the device gave out of its range.
        (0x0300, _) if v < 0 => return None,
        _ => Value::Unsigned(v.max(0) as u64),
    })
}

/// The percents of a fan set as a client asked. It knows only the mode; the
/// percent the client chose within that mode's range is its PercentSetting
/// (App 4.4.6.3), the mode's share of full speed its PercentCurrent. None
/// when the fan is in another `mode`, changed since.
fn fan_percents(kind: Kind, mode: Option<i64>, setting: Fan) -> Vec<(u32, u8)> {
    let (Kind::Fan(sequence), Some(percent)) = (kind, setting.percent) else {
        return Vec::new();
    };
    if mode != Some(setting.mode.into()) {
        return Vec::new();
    }
    let share = endpoints::fan_percent(sequence, setting.mode);
    std::iter::once((2, percent)).chain(share.map(|p| (3, p))).collect()
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    settings: Instance<'_>,
    dir: &Path,
    factory: FactoryData,
    kinds: &BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
    mut rx: watch::Receiver<Samples>,
    mut gestures: mpsc::Receiver<(u16, Gesture)>,
    requests: mpsc::Sender<Request>,
    mut updates: Option<Updates>,
    stop: &Notify,
) -> Result<()> {
    let iface = matter_interface()?;
    let ifname = iface.name.clone();
    let mac = iface.mac.clone().with_context(|| format!("{ifname} has no MAC address"))?;
    let host = MdnsHost {
        host: weft_dnssd::matter::host_name(&mac).map_err(|e| anyhow!("host name: {e:?}"))?,
        addresses: iface.usable_addresses(),
    };
    let mut cfg = endpoints::config(&ifname);
    cfg.port = settings.matter_port;
    let matter = bind_matter(cfg.port).with_context(|| format!("UDP port {}", cfg.port))?;
    let mdns = bind_mdns(iface.index).with_context(|| format!("mDNS on {ifname}"))?;
    mdns.set_nonblocking(true)?;
    let mut node = Node::new(factory, cfg, StateFile::new(dir.join("state.tlv")), Some(host), Instant::now())
        .map_err(|e| anyhow!("Matter node: {e}"))?;
    node.set_platform(Box::new(LinuxPlatform::new(&ifname)), Instant::now())?;
    node.set_wall_clock(Some((std::time::SystemTime::now(), 0)), Instant::now())?;
    node.set_lifecycle_observer(Some(Box::new(|e| eprintln!("{}", lifecycle(e)))));

    let aggregator_endpoint = {
        let e = Endpoint {
            device_types: vec![AGGREGATOR],
            full_family: true,
            ..Default::default()
        };
        node.expose(AGGREGATOR_KEY, e, Instant::now()).map_err(ex)?
    };
    let mut bridge = Bridge {
        aggregator: aggregator_endpoint,
        served: BTreeMap::new(),
        given: BTreeMap::new(),
        refused: BTreeSet::new(),
        numbers: BTreeMap::new(),
        commands: Commands::new(requests),
        jobs: Vec::new(),
        startup: BTreeSet::new(),
        instance_id: settings.instance_id.to_string(),
    };
    let mut numbers = Vec::new();
    for (&ep, &kind) in kinds {
        numbers.push((ep, bridge.expose(&mut node, ep, kind, features)?));
    }
    node.exposure_restored(Instant::now())?;
    let (fabrics, open) = {
        let c = node.core();
        (c.fabrics.len(), c.window().is_some())
    };
    eprintln!(
        "Matter (Weft) on {ifname} port {}: {fabrics} fabric(s), commissioning window {}; aggregator on endpoint {aggregator_endpoint}, {} bridged endpoints",
        settings.matter_port,
        if open { "open" } else { "closed" },
        numbers.len()
    );
    eprintln!(
        "Matter endpoints (bridge -> node): {}",
        numbers.iter().map(|(a, b)| format!("{a}->{b}")).collect::<Vec<_>>().join(" ")
    );

    let _serving = crate::views::Serving::start();
    crate::views::apply(&mut node);
    let mut fabric_table = crate::views::table(&node);

    let freshness = settings.freshness;
    bridge.sync(&mut node, &rx.borrow_and_update(), freshness);

    let index = iface.index;
    // SAFETY (each register): the AsyncFd owns the socket, so its
    // descriptor stays open and the same for the AsyncFd's whole life.
    let matter = unsafe { AsyncFd::register(matter) }.map_err(|e| anyhow!("{e:?}"))?;
    let mdns = unsafe { AsyncFd::register(mdns) }.map_err(|e| anyhow!("{e:?}"))?;
    let links = match watch_interfaces() {
        Ok(fd) => Some(unsafe { AsyncFd::register(fd) }.map_err(|e| anyhow!("{e:?}"))?),
        Err(e) => {
            eprintln!("Matter: not watching interface changes: {e}");
            None
        }
    };
    let mut joined = BTreeSet::new();
    let mut deliveries = Deliveries::default();
    let mut buf = vec![0u8; 9000];
    loop {
        send_all(&mut node, matter.get_ref(), Some((mdns.get_ref(), index)));
        let want: BTreeSet<Ipv6Addr> = node.multicast_addresses().into_iter().collect();
        if want != joined {
            sync_multicast(matter.get_ref(), index, &mut joined, &want);
        }
        let next = [
            node.poll_timeout(),
            rx.borrow().activity_deadline(Instant::now(), freshness),
        ]
        .into_iter()
        .flatten()
        .min();
        let sleep = async {
            match next {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        };
        let links_ready = async {
            match &links {
                Some(l) => {
                    let mut g = l.readable().await?;
                    let changed = interfaces_changed(l.get_ref());
                    g.clear_ready();
                    Ok::<_, std::io::Error>(changed)
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = matter.readable() => {
                let mut g = r?;
                loop {
                    match recv_matter(g.get_inner(), &mut buf) {
                        Ok((n, from, to)) => node.receive_at(&buf[..n], from, to, Instant::now())?,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { g.clear_ready(); break; }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        // ICMP errors of earlier sends surface here on Linux.
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            r = mdns.readable() => {
                let mut g = r?;
                loop {
                    match g.get_inner().recv_from(&mut buf) {
                        Ok((n, from)) => node.receive_mdns(&buf[..n], from, Instant::now())?,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { g.clear_ready(); break; }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            r = links_ready => {
                if r? {
                    node.network_interfaces_changed(Instant::now())?;
                }
            }
            () = sleep => {}
            r = rx.changed() => {
                if r.is_err() {
                    return Ok(());
                }
                let samples = rx.borrow_and_update().clone();
                bridge.sync(&mut node, &samples, freshness);
            }
            Some((ep, g)) = gestures.recv() => bridge.gesture(&mut node, ep, g),
            (i, r) = next_reply(&mut bridge.jobs) => bridge.replied(&mut node, i, r),
            Some((update, reply)) = async {
                match &mut updates {
                    Some(u) => u.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let r = bridge.apply(&mut node, &update);
                if r.is_ok() {
                    // An endpoint new to the node may be one a fabric is not
                    // to see.
                    crate::views::apply(&mut node);
                    bridge.sync(&mut node, &rx.borrow(), freshness);
                }
                let _ = reply.send(r);
            }
            () = crate::views::CHANGED.notified() => crate::views::apply(&mut node),
            () = stop.notified() => {
                node.shut_down(Instant::now())?;
                send_all(&mut node, matter.get_ref(), Some((mdns.get_ref(), index)));
                return Ok(());
            }
        }
        node.handle_timeout(Instant::now())?;
        // A fabric added or removed gets its view (see views.rs).
        let table = crate::views::table(&node);
        if table != fabric_table {
            fabric_table = table;
            crate::views::apply(&mut node);
        }
        for (n, c) in node.take_commands() {
            bridge.command(&mut node, n, c);
        }
        for (n, e) in node.take_effects() {
            bridge.effect(&mut node, n, e);
        }
        deliveries.observe(&node);
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The default route says which interface is the network's; without one,
    /// the only interface that can carry Matter is.
    #[test]
    fn matter_needs_no_default_route() {
        let interface = |index: u32, name: &str| InterfaceInfo {
            index,
            name: name.into(),
            mac: Some(vec![2, 0, 0, 0, 0, index as u8]),
            up: true,
            multicast: true,
            loopback: false,
            addresses: Vec::new(),
        };
        let lo = InterfaceInfo { mac: None, loopback: true, multicast: false, ..interface(1, "lo") };
        let down = InterfaceInfo { up: false, ..interface(4, "eth9") };
        let one = vec![lo.clone(), interface(2, "eth0"), down.clone()];
        let two = vec![lo.clone(), interface(2, "eth0"), interface(3, "docker0")];
        let header = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";
        let on_link = format!("{header}eth0\t0000A8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n");
        let routed = format!("{on_link}eth0\t00000000\t0100A8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0\n");
        let zero = "0".repeat(32);
        let reject = format!("{zero} 00 {zero} 00 {zero} ffffffff 00000001 00000000 00200200       lo\n");
        let routed6 = format!("{zero} 00 {zero} 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003     eth0\n{reject}");
        let chosen = |v4: &str, v6: &str, i: &[InterfaceInfo]| choose_interface(v4, v6, i.to_vec()).map(|i| i.name);

        assert_eq!(chosen(&routed, &reject, &two).unwrap(), "eth0");
        assert_eq!(chosen(&on_link, &routed6, &two).unwrap(), "eth0");
        // An isolated network, or no IPv4 at all.
        assert_eq!(chosen(&on_link, &reject, &one).unwrap(), "eth0");
        assert_eq!(chosen("", "", &one).unwrap(), "eth0");
        // Nothing tells two networks apart, so neither is guessed.
        let refused = chosen(&on_link, &reject, &two).unwrap_err().to_string();
        assert!(refused.contains("eth0, docker0"), "{refused}");
        assert!(chosen("", "", &[lo, down]).is_err());
        assert!(chosen(&routed, "", &[interface(3, "docker0")]).unwrap_err().to_string().contains("eth0"));
    }

    #[test]
    fn lifecycle_lines_name_the_controller_and_session() {
        use weft_node::lifecycle::{SessionCloseReason, SessionKind, SubscriptionEndReason};
        let peer = Peer { fabric_index: 8, node_id: 0x9, session_id: 22273 };
        assert_eq!(
            lifecycle(&LifecycleEvent::SessionEstablished { peer, kind: SessionKind::CaseResumed }),
            "Matter session established: fab 8 node 9 session 22273 (CaseResumed)"
        );
        assert_eq!(
            lifecycle(&LifecycleEvent::SessionClosed { peer, reason: SessionCloseReason::Evicted }),
            "Matter session closed: fab 8 node 9 session 22273 (Evicted)"
        );
        assert_eq!(
            lifecycle(&LifecycleEvent::SubscriptionCreated { subscription_id: 0x1234, peer, max_interval: 60 }),
            "Matter subscription 0x00001234 created: fab 8 node 9 session 22273, max interval 60 s"
        );
        assert_eq!(
            lifecycle(&LifecycleEvent::SubscriptionMoved { subscription_id: 0x1234, peer, from_session_id: 22272 }),
            "Matter subscription 0x00001234 moved from session 22272: fab 8 node 9 session 22273"
        );
        assert_eq!(
            lifecycle(&LifecycleEvent::SubscriptionEnded {
                subscription_id: 0x1234,
                peer,
                reason: SubscriptionEndReason::Replaced,
                was_active: false,
            }),
            "Matter subscription 0x00001234 ended: fab 8 node 9 session 22273 (Replaced, before priming)"
        );
    }

    #[test]
    fn values_the_node_takes() {
        let now = Instant::now();
        let v = |path, n| value(path, Some(n), now, now);
        let bits = |f: f32| i64::from(f.to_bits() as i32);
        assert!(matches!(v((1, 0x040D, 0), bits(415.5)), Some(Value::F32(f)) if f == 415.5));
        assert!(matches!(v((1, 0x042A, 0), bits(f32::NAN)), Some(Value::Null)));
        assert!(matches!(v((1, 0x0201, 0x0010), -5), Some(Value::Signed(-5))));
        assert!(v((1, 0x0201, 0x0007), 40).is_none());
        assert!(matches!(v((1, 0x0204, 1), 3), Some(Value::Unsigned(3))));
        assert!(matches!(v((1, 0x002F, 0x0F), 1), Some(Value::Bool(true))));
    }

    #[test]
    fn a_fan_keeps_the_percent_a_client_chose() {
        let fan = Kind::Fan(matter_api::FanSequence::LowMediumHigh);
        let set = |mode, percent| Fan { mode, percent, ..Default::default() };
        assert_eq!(fan_percents(fan, Some(2), set(2, Some(64))), [(2, 64), (3, 66)]);
        // Auto has no percent, and the fan may have been turned since.
        assert!(fan_percents(fan, Some(5), set(5, None)).is_empty());
        assert!(fan_percents(fan, Some(3), set(2, Some(64))).is_empty());
    }

    fn samples(values: &[(u32, Option<i64>, Instant)]) -> Samples {
        let mut samples = Samples::default();
        for &(attribute, value, received) in values {
            samples.insert((1, 0x0102, attribute), matter_api::Sample { value, received });
        }
        samples
    }

    #[test]
    fn a_covering_heads_for_its_target_until_the_device_says_it_stands() {
        let t = |s| Instant::now() + Duration::from_secs(s);
        let (moved, sent, later) = (t(10), t(20), t(40));
        let lift = |v: &[_]| cover_target(&samples(v), (1, 0x0102, 11));
        // Open and still; then the motor acknowledges a close.
        assert_eq!(lift(&[(14, Some(0), moved), (11, Some(0), moved), (10, Some(0), moved)]), Some(0));
        assert_eq!(lift(&[(14, Some(0), moved), (11, Some(10000), sent), (10, None, sent)]), Some(10000));
        // The status from before the command says nothing about it.
        assert_eq!(lift(&[(14, Some(0), moved), (11, Some(10000), sent), (10, Some(0), moved)]), Some(10000));
        // Closing, then arrived.
        assert_eq!(lift(&[(14, Some(5000), later), (11, Some(10000), sent), (10, Some(10), later)]), Some(10000));
        assert_eq!(lift(&[(14, Some(10000), later), (11, Some(10000), later), (10, Some(0), later)]), Some(10000));
        // It stands a little short of its target, or was moved by hand.
        assert_eq!(lift(&[(14, Some(2900), later), (11, Some(3000), sent), (10, Some(0), later)]), Some(2900));
        // Closed earlier, now opening by its own remote: not known where to.
        assert_eq!(lift(&[(14, Some(9000), later), (11, Some(10000), sent), (10, Some(5), later)]), None);
        // Stopped, it does not say where.
        assert_eq!(lift(&[(14, None, later), (11, None, later), (10, Some(0), later)]), None);
        // Stopped, or a command that may have been lost.
        assert_eq!(lift(&[(14, Some(5000), sent), (11, None, sent), (10, None, sent)]), None);
        // At rest: the target is where it stands.
        assert_eq!(lift(&[(14, Some(10000), sent), (11, Some(10000), sent), (10, Some(0), sent)]), Some(10000));
        // A blind that also tilts: each axis has its own position.
        let both = [(14, Some(100), moved), (15, Some(700), moved), (12, Some(900), sent), (10, Some(0), later)];
        assert_eq!(cover_target(&samples(&both), (1, 0x0102, 12)), Some(700));
    }

    /// The node takes the target of every kind of covering, and is given no
    /// unknown motion, which it refuses.
    #[test]
    fn the_node_takes_a_covering_s_target() {
        let dir = std::env::temp_dir().join(format!("weft-host-cover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let factory = endpoints::factory(&settings, &dir).unwrap();
        let mut node = Node::new(factory, endpoints::config("lo"), StateFile::new(dir.join("state.tlv")), None, Instant::now()).unwrap();
        let aggregator = Endpoint { device_types: vec![AGGREGATOR], full_family: true, ..Default::default() };
        let aggregator = node.expose(AGGREGATOR_KEY, aggregator, Instant::now()).unwrap();
        let (requests, _) = mpsc::channel(1);
        let mut bridge = Bridge {
            aggregator,
            served: BTreeMap::new(),
            given: BTreeMap::new(),
            refused: BTreeSet::new(),
            numbers: BTreeMap::new(),
            commands: Commands::new(requests),
            jobs: Vec::new(),
            startup: BTreeSet::new(),
            instance_id: settings.instance_id.to_string(),
        };
        let kinds = [
            (2, Kind::PositionAwareCover(matter_api::CoverType::Drapery)),
            (3, Kind::PositionAwareCover(matter_api::CoverType::TiltBlindLiftAndTilt)),
        ];
        let update = matter_api::Update { kinds: kinds.into(), features: EndpointFeatures::default(), same_id_reshape: false };
        bridge.apply(&mut node, &update).unwrap();
        let mut samples = Samples::default();
        let put = |samples: &mut Samples, attribute, value| {
            let received = Instant::now();
            samples.insert((2, 0x0102, attribute), matter_api::Sample { value, received });
            if attribute != 8 {
                samples.insert((3, 0x0102, attribute), matter_api::Sample { value, received });
                if matches!(attribute, 11 | 14) {
                    samples.insert((3, 0x0102, attribute + 1), matter_api::Sample { value, received });
                }
            }
        };
        for steps in [
            [(8, Some(0)), (14, Some(0)), (11, Some(0)), (10, Some(0))].as_slice(),
            &[(11, Some(10000)), (10, None)],
            &[(8, Some(100)), (14, Some(10000)), (11, Some(10000)), (10, Some(0))],
            &[(11, None), (10, None)],
            &[(8, None), (14, None), (11, None), (10, Some(0))],
        ] {
            for &(attribute, value) in steps {
                put(&mut samples, attribute, value);
            }
            bridge.sync(&mut node, &samples, settings.freshness);
            assert!(bridge.refused.is_empty(), "{steps:?}: {:?}", bridge.refused);
            let target = steps.iter().find(|(a, _)| *a == 11).unwrap().1;
            for path in [(2, 0x0102, 11), (3, 0x0102, 11), (3, 0x0102, 12)] {
                assert_eq!(bridge.given.get(&path), Some(&target), "{path:?}");
            }
        }
        // The last step left the position unknown.
        for path in [(2, 0x0102, 8), (2, 0x0102, 14), (3, 0x0102, 14), (3, 0x0102, 15)] {
            assert_eq!(bridge.given.get(&path), Some(&None), "{path:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The configuration of every reviewed device is served, with exactly the
    /// attributes its fields have: null, negative and large values included.
    #[test]
    fn every_reviewed_configuration_is_served() {
        use matter_api::configuration::{CLUSTER_ID, FIELDS, enabled};
        let dir = std::env::temp_dir().join(format!("weft-host-configuration-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        // Soil sensor, radar, metered switch, double socket and cover.
        let masks: BTreeMap<u16, u32> = (2..).zip([7, 504, 15_872, 24_064, 491_520]).collect();
        let kinds: BTreeMap<u16, Kind> =
            masks.iter().map(|(&ep, &mask)| (ep, Kind::DeviceConfiguration(mask))).collect();
        endpoints::check_served(&settings, &kinds, &EndpointFeatures::default()).unwrap();

        let factory = endpoints::factory(&settings, &dir).unwrap();
        let mut node = Node::new(factory, endpoints::config("lo"), StateFile::new(dir.join("state.tlv")), None, Instant::now()).unwrap();
        let aggregator = Endpoint { device_types: vec![AGGREGATOR], full_family: true, ..Default::default() };
        let aggregator = node.expose(AGGREGATOR_KEY, aggregator, Instant::now()).unwrap();
        let (requests, _) = mpsc::channel(1);
        let mut bridge = Bridge {
            aggregator,
            served: BTreeMap::new(),
            given: BTreeMap::new(),
            refused: BTreeSet::new(),
            numbers: BTreeMap::new(),
            commands: Commands::new(requests),
            jobs: Vec::new(),
            startup: BTreeSet::new(),
            instance_id: settings.instance_id.to_string(),
        };
        let update = matter_api::Update { kinds, features: EndpointFeatures::default(), same_id_reshape: false };
        bridge.apply(&mut node, &update).unwrap();
        for value in [Some(-123), Some(1 << 40), None] {
            let mut samples = Samples::default();
            let mut absent = BTreeSet::new();
            for (&ep, &mask) in &masks {
                for (id, field) in (0..).zip(FIELDS) {
                    let path = (ep, CLUSTER_ID, id);
                    samples.insert(path, matter_api::Sample { value, received: Instant::now() });
                    if !enabled(mask, id) || field.action {
                        absent.insert(path);
                    }
                }
            }
            bridge.refused.clear();
            bridge.sync(&mut node, &samples, settings.freshness);
            assert_eq!(bridge.refused, absent, "{value:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A state file that cannot be written says so, and where.
    #[test]
    fn a_failed_save_names_the_file() {
        let path = std::env::temp_dir().join(format!("weft-host-absent-{}/state.tlv", std::process::id()));
        let mut file = StateFile::new(path.clone());
        assert!(file.load().unwrap().is_none());
        let e = file.save(b"state").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        assert!(e.to_string().starts_with(&format!("Matter storage write failed: {}: ", path.display())), "{e}");
    }

    /// A thermostat whose limits and setpoint both changed reports them
    /// apart: a setpoint refused by the old limits is given again under the
    /// new ones.
    #[test]
    fn a_setpoint_follows_its_limits() {
        let dir = std::env::temp_dir().join(format!("weft-host-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let factory = endpoints::factory(&settings, &dir).unwrap();
        let mut node = Node::new(factory, endpoints::config("lo"), StateFile::new(dir.join("state.tlv")), None, Instant::now()).unwrap();
        let aggregator = Endpoint { device_types: vec![AGGREGATOR], full_family: true, ..Default::default() };
        let aggregator = node.expose(AGGREGATOR_KEY, aggregator, Instant::now()).unwrap();
        let (requests, _) = mpsc::channel(1);
        let mut bridge = Bridge {
            aggregator,
            served: BTreeMap::new(),
            given: BTreeMap::new(),
            refused: BTreeSet::new(),
            numbers: BTreeMap::new(),
            commands: Commands::new(requests),
            jobs: Vec::new(),
            startup: BTreeSet::new(),
            instance_id: settings.instance_id.to_string(),
        };
        let heat = matter_api::HeatLimits { minimum: 500, maximum: 3000 };
        let update = matter_api::Update {
            kinds: [(2, Kind::HeatThermostat(heat))].into(),
            features: EndpointFeatures::default(),
            same_id_reshape: false,
        };
        bridge.apply(&mut node, &update).unwrap();
        let (setpoint, maximum) = ((2, 0x0201, 0x12), (2, 0x0201, 0x16));
        let mut samples = Samples::default();
        let mut say = |bridge: &mut Bridge, path, v| {
            samples.insert(path, matter_api::Sample { value: Some(v), received: Instant::now() });
            bridge.sync(&mut node, &samples, settings.freshness);
        };
        say(&mut bridge, maximum, 1800);
        say(&mut bridge, setpoint, 2500);
        assert_eq!(bridge.refused, [setpoint].into());
        say(&mut bridge, maximum, 2800);
        assert!(bridge.refused.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An IdentifyTime a client writes counts down on the node, as the
    /// Identify command's does: at once for a device that does not identify
    /// itself, else from when the device has taken it.
    #[test]
    fn a_written_identify_time_counts_down() {
        let dir = std::env::temp_dir().join(format!("weft-host-identify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let factory = endpoints::factory(&settings, &dir).unwrap();
        let mut node = Node::new(factory, endpoints::config("lo"), StateFile::new(dir.join("state.tlv")), None, Instant::now()).unwrap();
        let aggregator = Endpoint { device_types: vec![AGGREGATOR], full_family: true, ..Default::default() };
        let aggregator = node.expose(AGGREGATOR_KEY, aggregator, Instant::now()).unwrap();
        let (requests, mut backend) = mpsc::channel(4);
        let mut bridge = Bridge {
            aggregator,
            served: BTreeMap::new(),
            given: BTreeMap::new(),
            refused: BTreeSet::new(),
            numbers: BTreeMap::new(),
            commands: Commands::new(requests),
            jobs: Vec::new(),
            startup: BTreeSet::new(),
            instance_id: settings.instance_id.to_string(),
        };
        let mut features = EndpointFeatures { lighting: [2, 3].into(), ..Default::default() };
        features.identification.insert(2, matter_api::Presentation::LightOutput);
        features.identification_effects.insert(2);
        let kinds = [(2, Kind::OnOffLight), (3, Kind::OnOffLight)].into();
        bridge.apply(&mut node, &matter_api::Update { kinds, features, same_id_reshape: false }).unwrap();
        // What a client's write of 5 asks for, and whether the node then
        // ends the countdown by itself.
        let mut write = |ep: u16, outcome: Result<Receipt, CommandError>| {
            let number = *bridge.numbers.iter().find(|n| *n.1 == ep).unwrap().0;
            bridge.effect(&mut node, number, Effect::Identify { time: 5 });
            bridge.effect(&mut node, number, Effect::Written { cluster: IDENTIFY, attribute: 0, value: Value::Unsigned(5) });
            let mut asked = 0;
            while let Ok(request) = backend.try_recv() {
                assert!(matches!(request.operation, Operation::Identify(5)));
                asked += 1;
            }
            if asked > 0 {
                bridge.replied(&mut node, 0, outcome);
            }
            node.take_effects();
            node.handle_timeout(Instant::now() + Duration::from_secs(6)).unwrap();
            let ended = node.take_effects().contains(&(number, Effect::Identify { time: 0 }));
            (asked, ended)
        };
        assert_eq!(write(3, Err(CommandError::Failure)), (0, true));
        assert_eq!(write(2, Err(CommandError::Failure)), (1, false));
        let taken = Receipt { revision: 1, confirmed: Vec::new(), settled: None };
        assert_eq!(write(2, Ok(taken)), (1, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A device hidden and shown again, live or across a restart, comes
    /// back under the endpoint address it had; hiding every device is
    /// allowed.
    #[test]
    fn a_hidden_endpoint_returns_under_its_address() {
        let dir = std::env::temp_dir().join(format!("weft-host-hide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Instance {
            instance_id: "0123456789abcdef0123456789abcdef",
            passcode: 20202021,
            discriminator: 3840,
            matter_port: 5540,
            freshness: Duration::from_secs(3600),
            bridge_name: "Test bridge",
        };
        let factory = endpoints::factory(&settings, &dir).unwrap();
        let full: BTreeMap<u16, Kind> = [(2, Kind::Outlet), (3, Kind::Outlet), (4, Kind::Outlet)].into();
        let mut features = EndpointFeatures::default();
        features.lighting.extend([2, 3, 4]);
        let update = |kinds: &BTreeMap<u16, Kind>| matter_api::Update {
            kinds: kinds.clone(),
            features: features.retained(|ep| kinds.contains_key(&ep)),
            same_id_reshape: false,
        };
        let start = |kinds: &BTreeMap<u16, Kind>| {
            let mut node = Node::new(factory.clone(), endpoints::config("lo"), StateFile::new(dir.join("state.tlv")), None, Instant::now()).unwrap();
            let aggregator = Endpoint { device_types: vec![AGGREGATOR], full_family: true, ..Default::default() };
            let aggregator = node.expose(AGGREGATOR_KEY, aggregator, Instant::now()).unwrap();
            let (requests, _) = mpsc::channel(1);
            let mut bridge = Bridge {
                aggregator,
                served: BTreeMap::new(),
                given: BTreeMap::new(),
                refused: BTreeSet::new(),
                numbers: BTreeMap::new(),
                commands: Commands::new(requests),
                jobs: Vec::new(),
                startup: BTreeSet::new(),
                instance_id: settings.instance_id.to_string(),
            };
            bridge.apply(&mut node, &update(kinds)).unwrap();
            (node, bridge)
        };
        let numbers = |b: &Bridge| b.served.iter().map(|(&ep, s)| (ep, s.number)).collect::<BTreeMap<_, _>>();
        let (mut node, mut bridge) = start(&full);
        let before = numbers(&bridge);
        let partial: BTreeMap<u16, Kind> = full.iter().filter(|(ep, _)| **ep != 3).map(|(&e, &k)| (e, k)).collect();
        assert_eq!(bridge.apply(&mut node, &update(&partial)).unwrap().retired, vec![3]);
        assert_eq!(bridge.apply(&mut node, &update(&BTreeMap::new())).unwrap().retired, vec![2, 4]);
        assert_eq!(bridge.apply(&mut node, &update(&full)).unwrap().added, vec![2, 3, 4]);
        assert_eq!(numbers(&bridge), before);
        // Hidden across a restart: the node's store keeps the address.
        bridge.apply(&mut node, &update(&partial)).unwrap();
        node.shut_down(Instant::now()).unwrap();
        drop(node);
        let (mut node, mut bridge) = start(&partial);
        bridge.apply(&mut node, &update(&full)).unwrap();
        assert_eq!(numbers(&bridge), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_firmware_update_re_exposes_the_endpoint() {
        let mut old = EndpointFeatures::default();
        old.versions.insert(3, matter_api::Versions { software: Some(1), ..Default::default() });
        let mut new = old.clone();
        assert!(unchanged((Kind::OnOffLight, &old), (Kind::OnOffLight, &new)));
        new.versions.get_mut(&3).unwrap().software = Some(2);
        assert!(!unchanged((Kind::OnOffLight, &old), (Kind::OnOffLight, &new)));
    }
}
