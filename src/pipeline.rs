//! Commands to different devices in flight together.
//!
//! The radio has one owner, the bridge's radio loop. A pipelined command runs
//! as its own future and never touches the radio: each address lookup or ZCL
//! frame it needs becomes an [`Op`] that the loop serves the moment it can,
//! and the loop routes each correlated response back to the command waiting
//! for it. While a command waits for its device, the loop keeps serving other
//! commands, refreshes and reports.
//!
//! The loop serves queued ops and polls the commands in flight both from its
//! own wait and from an inline transaction's wait ([`crate::controls::exchange`]
//! and [`crate::controls::resolve`]), so a slow inline read or an address
//! discovery does not hold pipelined commands back. Finished commands are
//! handled by the loop only.
//!
//! The adapter holds a limited number of unicasts awaiting acknowledgement and
//! of broadcasts, and the mesh carries far fewer at once than the adapter
//! holds: a scene that switches a dozen lights in one burst overruns the
//! routers in front of them, which then drop frames without a MAC
//! acknowledgement. Pipelined commands therefore keep within a small window of
//! unicasts on the air ([`Limits`]): a frame counts from the moment it is
//! handed to the adapter until the stack reports its delivery, success or
//! failure. Waiting for the device's answer does not hold a slot. An op over
//! the limit stays queued until a frame on the air is settled or its command
//! gives up.
//!
//! A frame the first hop never acknowledged did not reach the network, so an
//! idempotent command sends it again, a counted number of times
//! ([`MAC_RETRIES`]). A failed end-to-end delivery has already been retried by
//! the stack and fails the command.
//!
//! The bridge runs on one thread, so the queue is thread-local state.
use crate::controls::{Link, answers};
use crate::observed::{Observation, Reply};
use anyhow::{Result, anyhow, bail};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Member, Report},
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll, Waker},
    time::Instant,
};
use tokio::sync::oneshot;

/// A request from a pipelined command to the radio loop.
pub(crate) enum Op {
    Resolve {
        ieee: u64,
        until: Instant,
        reply: oneshot::Sender<Result<Member>>,
    },
    Send {
        member: Member,
        peer: (u64, u8),
        cluster: u16,
        frame: Vec<u8>,
        response: u8,
        until: Instant,
        /// Told once the radio has handed the frame to the network.
        sent: Option<oneshot::Sender<()>>,
        reply: oneshot::Sender<Result<Reply<Vec<u8>>>>,
        /// Resends already made after MAC no-acknowledgement.
        resends: u8,
    },
}

/// Unicasts on the air at once unless the settings say otherwise.
pub(crate) const DEFAULT_WINDOW: usize = 8;

/// How many more times a frame the first hop never acknowledged is sent.
pub(crate) const MAC_RETRIES: u8 = 2;

/// A frame sent, waiting for its delivery verdict and then its response.
struct Route {
    member: Member,
    peer: (u64, u8),
    cluster: u16,
    token: u8,
    response: u8,
    reply: oneshot::Sender<Result<Reply<Vec<u8>>>>,
    /// The frame as the command built it, for a resend.
    frame: Vec<u8>,
    until: Instant,
    /// When the adapter took this attempt; its verdict is at or after it.
    sent_at: Instant,
    /// Still waiting for the stack's delivery verdict, so holding a slot.
    on_air: bool,
    /// Resends already made after MAC no-acknowledgement.
    resends: u8,
}

/// How many frames pipelined commands may have waiting on the adapter at once.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Frames handed to the adapter and waiting for their delivery verdict.
    pub sends: usize,
    /// Network-address requests waiting for their answer.
    pub discoveries: usize,
}

impl Limits {
    /// At most `window` unicasts on the air, and never more than three
    /// quarters of the adapter's, leaving room for inline transactions and
    /// protocol services; a quarter of its broadcast table, which also carries
    /// route discovery and device announcements.
    pub(crate) fn of(capacity: ember_coordinator::coordinator::Capacity, window: usize) -> Self {
        let unicasts = usize::from(capacity.unicasts);
        let broadcasts = usize::from(capacity.broadcasts);
        Self {
            sends: (unicasts - unicasts / 4).min(window).max(1),
            discoveries: (broadcasts / 4).max(1),
        }
    }
}

impl Default for Limits {
    /// Until the adapter has been asked: one of each.
    fn default() -> Self {
        Self {
            sends: 1,
            discoveries: 1,
        }
    }
}

/// A finished pipelined command, for the radio loop to complete.
pub(crate) struct Outcome {
    pub request: matter_frontend::Request,
    /// The controller's reply, unless the command already answered it when
    /// the radio sent it.
    pub reply: Rc<
        RefCell<
            Option<
                oneshot::Sender<Result<matter_frontend::Receipt, matter_frontend::CommandError>>,
            >,
        >,
    >,
    pub mutation: crate::controls::Mutation,
    /// Told the samples revision with the outcome, for a command answered early.
    pub settled: Option<oneshot::Sender<u64>>,
    pub result: Result<Vec<Observation>>,
    pub dequeued: Instant,
    pub ieee: Option<u64>,
}

/// A state read run in the pipeline: the radio loop takes commands while
/// the device answers.
pub(crate) struct ReadOutcome {
    pub key: crate::refresh::Key,
    /// A reconciliation after a command, rather than a scheduled refresh.
    pub reconcile: bool,
    pub started: Instant,
    pub ieee: u64,
    pub result: Result<Vec<Observation>>,
}

/// What finished in the pipeline.
pub(crate) enum Finished {
    Command(Outcome),
    Read(ReadOutcome),
    /// Work that reports its own outcome, such as an operator's parameter write.
    Task,
}

type Command = Pin<Box<dyn Future<Output = Finished>>>;

type Discovering = (
    oneshot::Receiver<Result<Member>>,
    oneshot::Sender<Result<Member>>,
);

#[derive(Default)]
struct Hub {
    limits: Limits,
    ops: VecDeque<Op>,
    routes: Vec<Route>,
    /// Address discoveries on the air, each with the command waiting for it.
    discovering: Vec<Discovering>,
    in_flight: Vec<Command>,
    done: VecDeque<Finished>,
    /// State reads started and not yet taken back by the radio loop.
    reads: usize,
    waker: Option<Waker>,
}

thread_local! {
    static HUB: RefCell<Hub> = RefCell::default();
}

fn with<T>(f: impl FnOnce(&mut Hub) -> T) -> T {
    HUB.with(|hub| f(&mut hub.borrow_mut()))
}

fn wake() {
    if let Some(waker) = with(|hub| hub.waker.clone()) {
        waker.wake();
    }
}

/// Set the adapter limits pipelined commands keep within.
pub(crate) fn configure(limits: Limits) {
    with(|hub| hub.limits = limits);
}

/// Start a command. It runs while the radio loop or an inline transaction waits.
pub(crate) fn start(command: impl Future<Output = Outcome> + 'static) {
    with(|hub| hub.in_flight.push(Box::pin(async move { Finished::Command(command.await) })));
    wake();
}

/// Start a state read. It runs as a command does, so a controller's command
/// is not held up while the device answers.
pub(crate) fn start_read(read: impl Future<Output = ReadOutcome> + 'static) {
    with(|hub| {
        hub.reads += 1;
        hub.in_flight.push(Box::pin(async move { Finished::Read(read.await) }));
    });
    wake();
}

/// Start work that reports its own outcome and needs nothing from the radio
/// loop when it finishes.
pub(crate) fn start_task(task: impl Future<Output = ()> + 'static) {
    with(|hub| hub.in_flight.push(Box::pin(async move {
        task.await;
        Finished::Task
    })));
    wake();
}

/// Whether another state read may start. Reads take at most half the sends
/// the adapter allows pipelined work, so a command's frame waits behind few.
pub(crate) fn read_room() -> bool {
    with(|hub| hub.reads < read_limit(hub.limits))
}

fn read_limit(limits: Limits) -> usize {
    (limits.sends / 2).max(1)
}

fn push(op: Op) {
    with(|hub| hub.ops.push_back(op));
    wake();
}

/// Hand each answered address discovery to its command.
fn poll_discoveries(cx: &mut Context<'_>) {
    let mut discovering = with(|hub| std::mem::take(&mut hub.discovering));
    discovering.retain_mut(|(answer, reply)| {
        if reply.is_closed() {
            return false;
        }
        match Pin::new(answer).poll(cx) {
            Poll::Pending => true,
            Poll::Ready(member) => {
                let member = member.unwrap_or_else(|_| Err(anyhow!("address discovery abandoned")));
                let reply = std::mem::replace(reply, oneshot::channel().0);
                let _ = reply.send(member);
                false
            }
        }
    });
    with(|hub| hub.discovering = discovering);
}

/// Whether `op` can be served now, within the adapter limits.
fn servable(hub: &Hub, op: &Op) -> bool {
    match op {
        Op::Resolve { .. } => hub.discovering.len() < hub.limits.discoveries,
        Op::Send { .. } => {
            hub.routes.iter().filter(|route| route.on_air).count() < hub.limits.sends
        }
    }
}

/// Poll every command in flight once; a finished one moves to `done`.
fn poll_commands(cx: &mut Context<'_>) {
    poll_discoveries(cx);
    let mut commands = with(|hub| std::mem::take(&mut hub.in_flight));
    let mut i = 0;
    while i < commands.len() {
        if let Poll::Ready(outcome) = commands[i].as_mut().poll(cx) {
            drop(commands.swap_remove(i));
            with(|hub| hub.done.push_back(outcome));
        } else {
            i += 1;
        }
    }
    // Commands started while these were polled join the set.
    with(|hub| {
        commands.append(&mut hub.in_flight);
        hub.in_flight = commands;
    });
}

/// What a wait can serve.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The radio loop: ops and finished commands.
    Loop,
    /// An inline transaction: ops only.
    Sends,
}

/// Wait, while driving the commands in flight, until there is work in `scope`.
pub(crate) async fn ready(scope: Scope) {
    std::future::poll_fn(|cx| {
        with(|hub| hub.waker = Some(cx.waker().clone()));
        poll_commands(cx);
        let ready = with(|hub| {
            hub.ops.iter().any(|op| servable(hub, op))
                || (scope == Scope::Loop && !hub.done.is_empty())
        });
        if ready {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await
}

/// Take the next finished command.
pub(crate) fn finished() -> Option<Finished> {
    with(|hub| {
        let f = hub.done.pop_front()?;
        if matches!(f, Finished::Read(_)) {
            hub.reads -= 1;
        }
        Some(f)
    })
}

/// Hand `r` to the command waiting for it. Returns whether one was.
pub(crate) fn deliver(r: &Report) -> bool {
    let route = with(|hub| {
        let i = hub.routes.iter().position(|route| {
            answers(r, route.peer, route.cluster, route.token, route.response).is_some()
        })?;
        Some(hub.routes.swap_remove(i))
    });
    let Some(route) = route else {
        return false;
    };
    if route.on_air {
        // The answer came before the stack's delivery verdict: the frame was
        // delivered by the time it was answered.
        crate::stats::zigbee_answered(route.peer.0, route.peer.1, route.cluster, route.sent_at.elapsed());
    }
    let payload =
        answers(r, route.peer, route.cluster, route.token, route.response).expect("matched above");
    let _ = route.reply.send(Ok(Reply {
        value: payload.to_vec(),
        received: r.received,
    }));
    wake();
    true
}

/// Drop routes and address discoveries whose command gave up, fail routes
/// whose device rejoined, and settle frames the stack has given its verdict on.
pub(crate) fn sweep(radio: &Ezsp<'_>, directory: &Directory) {
    settle(directory);
    with(|hub| hub.discovering.retain(|(_, reply)| !reply.is_closed()));
    directory.sweep_discoveries(radio);
    let stale: Vec<Route> = with(|hub| {
        let (stale, live) = std::mem::take(&mut hub.routes)
            .into_iter()
            .partition(|route| route.reply.is_closed() || !route.member.current(radio));
        hub.routes = live;
        stale
    });
    for route in stale {
        let _ = route
            .reply
            .send(Err(anyhow!("device rejoined during transaction")));
    }
}

/// Apply the stack's delivery verdicts to the frames on the air: a delivered
/// frame frees its slot and keeps waiting for its answer; a frame the first
/// hop never acknowledged goes back to the front of the queue while an
/// idempotent command has resends left; any other failure fails the command.
fn settle(directory: &Directory) {
    let mut failed = Vec::new();
    let mut resend = Vec::new();
    with(|hub| {
        let mut i = 0;
        while i < hub.routes.len() {
            let route = &mut hub.routes[i];
            let status = if route.on_air {
                directory.delivery_status(route.member.short(), route.token, route.sent_at)
            } else {
                None
            };
            match status {
                None => i += 1,
                Some(0) => {
                    crate::stats::zigbee_delivery(route.peer.0, route.peer.1, route.cluster, route.sent_at.elapsed(), 0);
                    log::info!(
                        target: "latency",
                        "frame to {:016x} ep {:#04x} cluster {:#06x}: delivered after {} us",
                        route.peer.0,
                        route.peer.1,
                        route.cluster,
                        route.sent_at.elapsed().as_micros()
                    );
                    route.on_air = false;
                    i += 1;
                }
                Some(status) => {
                    let route = hub.routes.swap_remove(i);
                    let again = status == ember_coordinator::ash::MAC_NO_ACK_RECEIVED
                        && route.resends < MAC_RETRIES
                        && repeatable(route.cluster, &route.frame);
                    if !again {
                        crate::stats::zigbee_delivery(route.peer.0, route.peer.1, route.cluster, route.sent_at.elapsed(), status);
                    }
                    log_failure(&route, status, again);
                    if again {
                        resend.push(route);
                    } else {
                        failed.push((route, status));
                    }
                }
            }
        }
        // Oldest first at the front, ahead of commands not yet sent.
        for route in resend.into_iter().rev() {
            hub.ops.push_front(Op::Send {
                member: route.member,
                peer: route.peer,
                cluster: route.cluster,
                frame: route.frame,
                response: route.response,
                until: route.until,
                sent: None,
                reply: route.reply,
                resends: route.resends + 1,
            });
        }
    });
    wake();
    for (route, status) in failed {
        let _ = route
            .reply
            .send(Err(anyhow!("delivery failed with status {status:#04x}")));
    }
}

/// The ZCL command id of `frame`, after any manufacturer code.
fn command_id(frame: &[u8]) -> Option<u8> {
    let control = *frame.first()?;
    frame.get(if control & 0x04 != 0 { 4 } else { 2 }).copied()
}

/// Whether sending `frame` twice leaves the device as sending it once does.
/// Toggles and steps move relative to the current state, so they are never
/// sent again; neither is anything manufacturer-specific.
fn repeatable(cluster: u16, frame: &[u8]) -> bool {
    let Some(&control) = frame.first() else {
        return false;
    };
    let Some(command) = command_id(frame) else {
        return false;
    };
    if control & 0x04 != 0 {
        return false;
    }
    if control & 0x03 == 0 {
        // Read, write, configure reporting, read reporting configuration.
        return matches!(command, 0x00 | 0x02 | 0x06 | 0x08);
    }
    match cluster {
        // Off, On, Off with effect, On with recall global scene, On with timed off.
        0x0006 => matches!(command, 0x00 | 0x01 | 0x40 | 0x41 | 0x42),
        // Move to level, Move, Stop (with and without On/Off).
        0x0008 => matches!(command, 0x00 | 0x01 | 0x03 | 0x04 | 0x05 | 0x07),
        // Recall scene.
        0x0005 => command == 0x05,
        // Up, Down, Stop, Go to lift value, Go to lift percentage,
        // Go to tilt value, Go to tilt percentage.
        0x0102 => matches!(command, 0x00 | 0x01 | 0x02 | 0x04 | 0x05 | 0x07 | 0x08),
        // Move to hue, Move hue, Move to saturation, Move saturation, Move to
        // hue and saturation, Move to colour, Move colour, Move to colour
        // temperature, Enhanced move to hue, Enhanced move hue, Enhanced move
        // to hue and saturation, Stop, Move colour temperature.
        0x0300 => matches!(
            command,
            0x00 | 0x01 | 0x03 | 0x04 | 0x06 | 0x07 | 0x08 | 0x0a | 0x40 | 0x41 | 0x43 | 0x47 | 0x4b
        ),
        _ => false,
    }
}

fn log_failure(route: &Route, status: u8, again: bool) {
    let reason = if status == ember_coordinator::ash::MAC_NO_ACK_RECEIVED {
        "MAC no-ack"
    } else {
        "not delivered"
    };
    let next = if again {
        "sending again"
    } else if status == ember_coordinator::ash::MAC_NO_ACK_RECEIVED
        && route.resends < MAC_RETRIES
    {
        "not repeatable, giving up"
    } else {
        "giving up"
    };
    eprintln!(
        "Delivery to {:016x} ep {:#04x} cluster {:#06x} command {}: {reason} (status {status:#04x}), attempt {} of {}, {next}",
        route.peer.0,
        route.peer.1,
        route.cluster,
        command_id(&route.frame).map_or_else(|| "?".to_owned(), |c| format!("{c:#04x}")),
        route.resends + 1,
        MAC_RETRIES + 1,
    );
}

/// Serve the queued ops that fit within the adapter limits, oldest first.
/// Neither kind waits for the network: an address the directory and adapter
/// do not know is asked of the network, and the answer is handed over as it
/// arrives.
pub(crate) async fn serve(radio: &mut Ezsp<'_>, directory: &Directory, seq: &mut u8) {
    loop {
        let op = with(|hub| {
            let i = hub.ops.iter().position(|op| servable(hub, op))?;
            hub.ops.remove(i)
        });
        match op {
            None => return,
            Some(Op::Resolve { ieee, until, reply }) => {
                if reply.is_closed() {
                    continue;
                }
                match directory.lookup(radio, ieee).await {
                    Ok(Some(member)) => {
                        let _ = reply.send(Ok(member));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                    Ok(None) if Instant::now() >= until => {
                        let _ = reply.send(Err(anyhow!("address resolution expired")));
                    }
                    Ok(None) => {
                        let (found, answer) = oneshot::channel();
                        directory.discover(radio, ieee, seq, found).await;
                        with(|hub| hub.discovering.push((answer, reply)));
                    }
                }
            }
            Some(Op::Send {
                member,
                peer,
                cluster,
                frame,
                response,
                until,
                sent,
                reply,
                resends,
            }) => {
                if reply.is_closed() {
                    continue;
                }
                if Instant::now() >= until || !member.current(radio) {
                    let _ = reply.send(Err(anyhow!("transaction expired before send")));
                    continue;
                }
                let mut wire = frame.clone();
                let sent_at = Instant::now();
                match member.send(radio, peer.1, cluster, &mut wire, seq).await {
                    Ok(token) => {
                        with(|hub| {
                            hub.routes.push(Route {
                                member,
                                peer,
                                cluster,
                                token,
                                response,
                                reply,
                                frame,
                                until,
                                sent_at,
                                on_air: true,
                                resends,
                            })
                        });
                        if let Some(sent) = sent {
                            let _ = sent.send(());
                        }
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
        }
    }
}

/// The [`Link`] of a pipelined command.
pub(crate) struct Pipelined;

impl Link for Pipelined {
    async fn resolve(&mut self, ieee: u64, until: Instant) -> Result<Member> {
        let (reply, member) = oneshot::channel();
        push(Op::Resolve { ieee, until, reply });
        match tokio::time::timeout_at(until.into(), member).await {
            Ok(Ok(member)) => member,
            Ok(Err(_)) => bail!("radio loop dropped the address lookup"),
            Err(_) => bail!("address resolution expired"),
        }
    }
    async fn exchange(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Instant,
    ) -> Result<Reply<Vec<u8>>> {
        transact(member, peer, cluster, frame, response, until, None).await
    }
    async fn exchange_reporting_send(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Instant,
        sent: &mut dyn FnMut(),
    ) -> Result<Reply<Vec<u8>>> {
        transact(member, peer, cluster, frame, response, until, Some(sent)).await
    }
}

async fn transact(
    member: &Member,
    peer: (u64, u8),
    cluster: u16,
    frame: &mut [u8],
    response: u8,
    until: Instant,
    on_sent: Option<&mut dyn FnMut()>,
) -> Result<Reply<Vec<u8>>> {
    let (reply, answer) = oneshot::channel();
    let (sent, accepted) = match on_sent {
        Some(_) => {
            let (sent, accepted) = oneshot::channel();
            (Some(sent), Some(accepted))
        }
        None => (None, None),
    };
    push(Op::Send {
        member: member.clone(),
        peer,
        cluster,
        frame: frame.to_vec(),
        response,
        until,
        sent,
        reply,
        resends: 0,
    });
    // A frame the loop drops or fails to send closes `accepted`; the answer
    // then carries the reason.
    if let (Some(accepted), Some(on_sent)) = (accepted, on_sent) {
        if let Ok(Ok(())) = tokio::time::timeout_at(until.into(), accepted).await {
            on_sent();
        }
    }
    match tokio::time::timeout_at(until.into(), answer).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) => bail!("radio loop dropped the transaction"),
        Err(_) => bail!("Zigbee response timed out"),
    }
}

/// The device work of a pipelined command.
pub(crate) enum Job {
    Power {
        peer: (u64, u8),
        op: matter_frontend::PowerCommand,
    },
    Level {
        peer: (u64, u8),
        quirk: Option<zigbee_devices::lighting::LightingQuirk>,
        op: matter_frontend::LevelCommand,
    },
    Color {
        peer: (u64, u8),
        features: matter_frontend::ColorFeatures,
        op: matter_frontend::ColorCommand,
    },
}

/// The pipelined form of `q`, if it has one. Every other request runs inline.
///
/// These are the lamp and outlet controls automations use. The arms match the
/// radio loop's own dispatch, and leave emulated settings and Tuya devices to it.
pub(crate) fn job(routes: &crate::sources::Routes, q: &matter_frontend::Request) -> Option<Job> {
    use matter_frontend::{ColorCommand, LevelCommand, Operation};
    let ep = q.endpoint;
    let emulated = routes.emulated.get(&ep);
    match q.operation {
        Operation::Power(op) if routes.tuya.power(ep).is_none() => {
            routes.power.get(&ep).map(|&peer| Job::Power { peer, op })
        }
        Operation::Level(LevelCommand::Startup(_)) if emulated.is_some_and(|p| p.startup_level) => {
            None
        }
        Operation::Level(op) if routes.kinds.get(&ep).is_some_and(|kind| kind.dimmable()) => {
            Some(Job::Level {
                peer: *routes.power.get(&ep)?,
                quirk: routes.level_quirks.get(&ep).copied(),
                op,
            })
        }
        Operation::Color(ColorCommand::Startup(_))
            if emulated.is_some_and(|p| p.startup_temperature) =>
        {
            None
        }
        Operation::Color(op) => Some(Job::Color {
            peer: *routes.power.get(&ep)?,
            features: routes.kinds.get(&ep)?.color()?,
            op,
        }),
        _ => None,
    }
}

/// A state read the pipeline can run: a lamp's or outlet's own state.
pub(crate) enum Read {
    Power { peer: (u64, u8) },
    Lighting { peer: (u64, u8), emulated: crate::emulation::Parts },
    Level { peer: (u64, u8), startup: bool },
    Color { peer: (u64, u8), features: matter_frontend::ColorFeatures },
}

/// The pipelined form of the read `key`, if it has one. Every other read runs
/// inline. The arms match [`crate::refresh::read`].
pub(crate) fn read(routes: &crate::sources::Routes, (ep, function): crate::refresh::Key) -> Option<Read> {
    use crate::refresh::Function;
    let emulated = routes.emulated.get(&ep).copied().unwrap_or_default();
    match function {
        Function::Power if routes.binary_outputs.contains_key(&ep) => None,
        Function::Power => routes.power.get(&ep).map(|&peer| Read::Power { peer }),
        Function::Lighting => routes.lighting.get(&ep).map(|&peer| Read::Lighting { peer, emulated }),
        Function::Level => routes.power.get(&ep).map(|&peer| Read::Level {
            peer,
            startup: routes.lighting.contains_key(&ep) && !emulated.startup_level,
        }),
        Function::Color => {
            let mut features = routes.kinds.get(&ep)?.color()?;
            // A bridge-owned startup setting is not read from the lamp.
            if emulated.startup_temperature {
                features.startup_temperature = false;
            }
            Some(Read::Color { peer: *routes.power.get(&ep)?, features })
        }
        _ => None,
    }
}

impl Read {
    pub(crate) async fn run(self, until: Instant) -> Result<Vec<Observation>> {
        match self {
            Read::Power { peer } => crate::controls::read_via(&mut Pipelined, peer, until)
                .await
                .map(|on| vec![Observation::known(6, 0, i32::from(on.value), on.received)]),
            Read::Lighting { peer, emulated } => {
                crate::lighting::refresh_via(&mut Pipelined, peer, emulated, until).await
            }
            Read::Level { peer, startup } => {
                crate::dimming::refresh_via(&mut Pipelined, peer, startup, until).await
            }
            Read::Color { peer, features } => {
                crate::color::refresh_via(&mut Pipelined, peer, features, until).await
            }
        }
    }
}

impl Job {
    pub(crate) async fn run(
        self,
        until: Instant,
        mutation: &mut crate::controls::Mutation,
    ) -> Result<Vec<Observation>> {
        match self {
            Job::Power { peer, op } => {
                crate::controls::execute_via(&mut Pipelined, peer, op, until, mutation)
                    .await
                    .map(|v| vec![Observation::known(6, 0, i32::from(v.value), v.received)])
            }
            Job::Level { peer, quirk, op } => {
                crate::dimming::execute_via(&mut Pipelined, peer, quirk, op, until, mutation).await
            }
            Job::Color { peer, features, op } => {
                crate::color::execute_via(&mut Pipelined, peer, features, op, until, mutation).await
            }
        }
    }
}

/// A radio loop for tests, served by hand: each frame a command sends waits
/// for the test to answer it, in whatever order the test chooses.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A frame a command handed to the radio, waiting for the device.
    pub(crate) struct Sent {
        pub(crate) peer: (u64, u8),
        pub(crate) cluster: u16,
        pub(crate) frame: Vec<u8>,
        reply: oneshot::Sender<Result<Reply<Vec<u8>>>>,
    }

    impl Sent {
        /// The device's response, received at `received`.
        pub(crate) fn answer(self, payload: &[u8], received: Instant) {
            let _ = self.reply.send(Ok(Reply { value: payload.to_vec(), received }));
        }
    }

    /// Nothing queued or in flight on this thread.
    pub(crate) fn reset() {
        with(|hub| *hub = Hub::default());
    }

    /// Poll the commands in flight once, serving nothing.
    pub(crate) fn poll() {
        poll_commands(&mut Context::from_waker(Waker::noop()));
    }

    /// Run the commands in flight until each waits for a device: address
    /// lookups are answered at once, and the frames sent are handed back in
    /// the order they were sent.
    pub(crate) fn run() -> Vec<Sent> {
        let mut sent = Vec::new();
        loop {
            poll();
            let ops: Vec<Op> = with(|hub| {
                hub.done.clear();
                hub.ops.drain(..).collect()
            });
            if ops.is_empty() {
                return sent;
            }
            for op in ops {
                match op {
                    Op::Resolve { ieee, reply, .. } => {
                        let _ = reply.send(Ok(Member::fixture(ieee, 0x1234)));
                    }
                    Op::Send { peer, cluster, frame, reply, .. } => sent.push(Sent { peer, cluster, frame, reply }),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::coordinator::Capacity;

    #[test]
    fn state_reads_take_at_most_half_the_pipelined_sends() {
        assert_eq!(read_limit(Limits { sends: 8, discoveries: 3 }), 4);
        assert_eq!(read_limit(Limits { sends: 1, discoveries: 1 }), 1);
        with(|hub| hub.limits = Limits { sends: 2, discoveries: 1 });
        assert!(read_room());
        start_read(std::future::pending());
        assert!(!read_room());
        with(|hub| {
            hub.in_flight.clear();
            hub.reads = 0;
        });
    }

    #[test]
    fn limits_leave_room_for_inline_work() {
        let l = Limits::of(
            Capacity {
                unicasts: 10,
                broadcasts: 15,
            },
            usize::MAX,
        );
        assert_eq!((l.sends, l.discoveries), (8, 3));
        let l = Limits::of(
            Capacity {
                unicasts: 128,
                broadcasts: 30,
            },
            4,
        );
        assert_eq!((l.sends, l.discoveries), (4, 7));
        let l = Limits::of(
            Capacity {
                unicasts: 1,
                broadcasts: 1,
            },
            4,
        );
        assert_eq!((l.sends, l.discoveries), (1, 1));
    }

    #[test]
    fn only_commands_that_land_the_same_twice_are_sent_again() {
        // Cluster-specific, client to server: control 0x01.
        let cmd = |id: u8| [0x01, 7, id];
        assert!(repeatable(0x0006, &cmd(0x00)));
        assert!(repeatable(0x0006, &cmd(0x01)));
        assert!(!repeatable(0x0006, &cmd(0x02)), "Toggle");
        assert!(repeatable(0x0008, &cmd(0x04)));
        assert!(!repeatable(0x0008, &cmd(0x02)), "Step");
        assert!(!repeatable(0x0008, &cmd(0x06)), "Step with On/Off");
        assert!(repeatable(0x0300, &cmd(0x0a)));
        assert!(!repeatable(0x0300, &cmd(0x4c)), "Step colour temperature");
        assert!(repeatable(0x0005, &cmd(0x05)));
        assert!(!repeatable(0x0005, &cmd(0x04)), "Store scene");
        assert!(!repeatable(0xef00, &cmd(0x00)), "unknown cluster");
        // Global: read and write attributes yes, anything else no.
        assert!(repeatable(0x0006, &[0x00, 7, 0x00, 0, 0]));
        assert!(repeatable(0x0006, &[0x00, 7, 0x02, 0, 0]));
        assert!(!repeatable(0x0006, &[0x00, 7, 0x0c]));
        // Manufacturer-specific frames are never repeated.
        assert!(!repeatable(0x0006, &[0x05, 0x0b, 0x10, 7, 0x00]));
        assert_eq!(command_id(&[0x05, 0x0b, 0x10, 7, 0x42]), Some(0x42));
        assert!(!repeatable(0x0006, &[]));
    }

    #[test]
    fn an_address_lookup_waits_for_a_free_discovery_slot() {
        let mut hub = Hub {
            limits: Limits {
                sends: 1,
                discoveries: 1,
            },
            ..Hub::default()
        };
        let lookup = Op::Resolve {
            ieee: 1,
            until: Instant::now(),
            reply: oneshot::channel().0,
        };
        assert!(servable(&hub, &lookup));
        let (_found, answer) = oneshot::channel();
        hub.discovering.push((answer, oneshot::channel().0));
        assert!(!servable(&hub, &lookup));
        hub.discovering.clear();
        assert!(servable(&hub, &lookup));
    }
}
