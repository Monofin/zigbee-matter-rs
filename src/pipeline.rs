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
//! ([`MAC_RETRIES`]). A failed end-to-end delivery (no route found, or no
//! acknowledgement from the device) has already been retried by the stack,
//! but the failure report is itself the news that the route has gone: an
//! idempotent command is sent once more, so the stack discovers a new route
//! for it ([`REROUTES`]). Anything else, and a second failure, fails the
//! command. Only idempotent commands, because a frame reported undelivered
//! may still have landed. A newer command for the device waits for this one
//! to end, so it always lands after the resend.
//!
//! The bridge runs on one thread, so the queue is thread-local state.
use crate::controls::{Handed, Link, answers};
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
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// A request from a pipelined command to the radio loop.
pub(crate) enum Op {
    Resolve {
        ieee: u64,
        /// `None`: no deadline (see [`Link`]).
        until: Option<Instant>,
        reply: oneshot::Sender<Result<Member>>,
    },
    Send {
        member: Member,
        peer: (u64, u8),
        cluster: u16,
        frame: Vec<u8>,
        response: u8,
        /// `None`: no deadline (see [`Link`]).
        until: Option<Instant>,
        /// Told once the radio has handed the frame to the network.
        sent: Option<oneshot::Sender<()>>,
        /// Told once the stack has delivered the frame.
        delivered: Option<oneshot::Sender<Instant>>,
        reply: oneshot::Sender<Result<Reply<Vec<u8>>>>,
        /// Resends already made after MAC no-acknowledgement.
        resends: u8,
        /// When this attempt was queued, for the wait for a send slot.
        queued_at: Instant,
    },
    /// A ZDO request: `payload` without its sequence byte. Never sent twice.
    Zdo {
        member: Member,
        ieee: u64,
        cluster: u16,
        payload: Vec<u8>,
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    /// The adapter's own IEEE address.
    CoordinatorIeee { reply: oneshot::Sender<Result<u64>> },
}

/// Unicasts on the air at once unless the settings say otherwise. Eight
/// held big scenes back: Apple sends one command per answer, and with
/// deliveries near a second each, answers waited for a slot. 32 matches
/// bellows on EmberZNet radios. 96, most of the adapter's table, lost
/// frames to MAC no-acknowledgements (0x40) on 11 Dec, hence a window at all.
pub(crate) const DEFAULT_WINDOW: usize = 32;

/// How many more times a frame the first hop never acknowledged is sent.
pub(crate) const MAC_RETRIES: u8 = 2;

/// How many more times a frame whose end-to-end delivery failed is sent, as
/// long as nothing has been resent for it yet.
pub(crate) const REROUTES: u8 = 1;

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
    /// `None`: no deadline, so a delivered frame waits for its answer until
    /// the device answers, rejoins or a newer command replaces this one.
    until: Option<Instant>,
    /// When the adapter took this attempt; its verdict is at or after it.
    sent_at: Instant,
    /// Still waiting for the stack's delivery verdict, so holding a slot.
    on_air: bool,
    /// Told once the stack has delivered the frame.
    delivered: Option<oneshot::Sender<Instant>>,
    /// When the stack said the frame was delivered.
    delivered_at: Option<Instant>,
    /// Resends already made after MAC no-acknowledgement.
    resends: u8,
}

/// A ZDO request sent, waiting for its delivery verdict and then its answer.
/// There is no deadline: a failed delivery, the device's answer, its leaving or
/// rejoining, or a newer request of the same kind to it ends the wait.
struct ZdoRoute {
    member: Member,
    ieee: u64,
    cluster: u16,
    tag: u8,
    sent_at: Instant,
    /// Still waiting for the stack's delivery verdict, so holding a slot.
    on_air: bool,
    reply: oneshot::Sender<Result<Vec<u8>>>,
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

/// An address discovery's answer and the command waiting for it.
struct Discovering {
    answer: oneshot::Receiver<Result<Member>>,
    reply: oneshot::Sender<Result<Member>>,
    ieee: u64,
    /// The command has no deadline.
    unbounded: bool,
}

#[derive(Default)]
struct Hub {
    limits: Limits,
    ops: VecDeque<Op>,
    routes: Vec<Route>,
    zdo: Vec<ZdoRoute>,
    /// Address discoveries on the air, each with the command waiting for it.
    discovering: Vec<Discovering>,
    in_flight: Vec<Command>,
    done: VecDeque<Finished>,
    /// State reads started and not yet taken back by the radio loop.
    reads: usize,
    /// Since when every send slot has been taken with sends still waiting.
    full_since: Option<Instant>,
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
    discovering.retain_mut(|Discovering { answer, reply, .. }| {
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
        Op::Send { .. } | Op::Zdo { .. } => occupancy(hub).1 < hub.limits.sends,
        Op::CoordinatorIeee { .. } => true,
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

/// The OnOff the device at `peer` reports in `r`, received at or after `since`.
fn reported_on_off(r: &Report, peer: (u64, u8), since: Instant) -> Option<bool> {
    use zigbee_zcl::{Direction, Frame, foundation::Payload};
    if r.ieee != peer.0
        || r.endpoint != peer.1
        || r.destination != 1
        || r.profile != 0x0104
        || r.cluster != 6
        || r.received < since
    {
        return None;
    }
    let frame = Frame::decode(&r.body).ok()?;
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return None;
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return None;
    };
    attrs
        .iter()
        .find(|a| a.id == 0 && a.value.data_type().id() == 0x10)
        .and_then(|a| match a.value.as_bytes() {
            [v @ 0..=1] => Some(*v == 1),
            _ => None,
        })
}

/// The answer a report from the device stands for, on a route with no
/// deadline: an On or Off command is carried out once the device reports the
/// state it was sent to, and a read of OnOff is answered by the OnOff the
/// device reports after the read was sent. The report is the device's own
/// word, as the answer would be; the answer may have been lost on the way.
fn evidence(route: &Route, r: &Report) -> Option<Vec<u8>> {
    if route.until.is_some() {
        return None;
    }
    report_answers(route.peer, route.cluster, &route.frame, route.response, route.sent_at, r)
}

/// [`evidence`] for a frame sent to `peer` on `cluster` at `sent_at`.
fn report_answers(
    peer: (u64, u8),
    cluster: u16,
    frame: &[u8],
    response: u8,
    sent_at: Instant,
    r: &Report,
) -> Option<Vec<u8>> {
    if cluster != 6 {
        return None;
    }
    let on = reported_on_off(r, peer, sent_at)?;
    let control = *frame.first()?;
    match (response, control & 0x07, command_id(frame)) {
        (0x0b, 0x01, Some(command @ (0x00 | 0x01))) if (command == 0x01) == on => {
            Some(vec![command, 0])
        }
        (0x01, 0x00, Some(0x00)) if frame.get(3..) == Some(&[0, 0][..]) => {
            Some(vec![0, 0, 0, 0x10, u8::from(on)])
        }
        _ => None,
    }
}

/// Hand `r` to the command waiting for it. Returns whether one was. A report
/// that stands for an answer (see [`evidence`]) answers its command and is
/// still returned unhandled, since it is the device's state for the bridge too.
pub(crate) fn deliver(r: &Report) -> bool {
    let route = with(|hub| {
        let i = hub.routes.iter().position(|route| {
            answers(r, route.peer, route.cluster, route.token, route.response).is_some()
        })?;
        Some(hub.routes.swap_remove(i))
    });
    let Some(route) = route else {
        if refuse(r) {
            return true;
        }
        let evidenced: Vec<(Route, Vec<u8>)> = with(|hub| {
            let mut found = Vec::new();
            let mut i = 0;
            while i < hub.routes.len() {
                match evidence(&hub.routes[i], r) {
                    Some(value) => found.push((hub.routes.swap_remove(i), value)),
                    None => i += 1,
                }
            }
            found
        });
        for (route, value) in evidenced {
            log::info!(
                target: "latency",
                "frame to {:016x} ep {:#04x} cluster {:#06x}: answered by the device's report after {} us",
                route.peer.0,
                route.peer.1,
                route.cluster,
                route.sent_at.elapsed().as_micros()
            );
            let _ = route.reply.send(Ok(Reply {
                value,
                received: r.received,
            }));
            wake();
        }
        ask_again(r);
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

/// Fail the request that `r`, a Default Response standing in for its own
/// answer, refuses: a read from a cluster the device does not have, say.
fn refuse(r: &Report) -> bool {
    let refused = with(|hub| {
        let i = hub.routes.iter().position(|route| {
            answers(r, route.peer, route.cluster, route.token, 0x0b).is_some()
        })?;
        Some(hub.routes.swap_remove(i))
    });
    let Some(route) = refused else {
        return false;
    };
    let _ = route.reply.send(Err(anyhow!("device refused the request")));
    wake();
    true
}

/// The device sent `r` after the stack delivered a read to it, and `r` is not
/// the answer: the answer was lost on the way, and the device can be heard now,
/// so ask again. Only a read with no deadline: nothing else ends its wait.
fn ask_again(r: &Report) {
    let again = with(|hub| {
        let (lost, live): (Vec<Route>, Vec<Route>) = std::mem::take(&mut hub.routes)
            .into_iter()
            .partition(|route| {
                answer_lost(route.peer.0, route.cluster, route.until, route.delivered_at, &route.frame, r)
                    && !route.reply.is_closed()
            });
        hub.routes = live;
        let again = !lost.is_empty();
        for route in lost {
            log::info!(
                "frame to {:016x} ep {:#04x} cluster {:#06x}: delivered, unanswered; the device was heard since, asking again",
                route.peer.0,
                route.peer.1,
                route.cluster
            );
            hub.ops.push_front(route.resend(0));
        }
        again
    });
    if again {
        wake();
    }
}

/// Whether `r` shows that the answer to the read `frame`, delivered to `peer`
/// at `delivered_at`, was lost (see [`ask_again`]). A late answer to an earlier
/// sending of the same read does not: asking again on each would never end.
fn answer_lost(
    peer: u64,
    cluster: u16,
    until: Option<Instant>,
    delivered_at: Option<Instant>,
    frame: &[u8],
    r: &Report,
) -> bool {
    peer == r.ieee
        && until.is_none()
        && delivered_at.is_some_and(|at| r.received > at)
        && !(r.cluster == cluster && command_id(&r.body) == Some(0x01) && r.body[0] & 0x03 == 0)
        && frame.first().is_some_and(|control| control & 0x07 == 0)
        && command_id(frame) == Some(0x00)
}

impl Route {
    /// The frame, to be sent again for the same command.
    fn resend(self, resends: u8) -> Op {
        Op::Send {
            member: self.member,
            peer: self.peer,
            cluster: self.cluster,
            frame: self.frame,
            response: self.response,
            until: self.until,
            sent: None,
            delivered: self.delivered,
            reply: self.reply,
            resends,
            queued_at: Instant::now(),
        }
    }
}

/// A newer command for the device `ieee` is waiting. A command with no
/// deadline that is still waiting for this device's answer, after the stack
/// delivered its frame, or for its address, ends now: its frame may have been
/// carried out, so the radio loop reconciles, and the newer command follows.
/// Without this, an answer lost on the way would hold the device's commands
/// back until it left or rejoined.
pub(crate) fn supersede(ieee: u64) {
    let (routes, discoveries) = with(|hub| {
        let (old, live): (Vec<Route>, Vec<Route>) = std::mem::take(&mut hub.routes)
            .into_iter()
            .partition(|route| gives_way(route.peer.0, route.until, route.on_air, ieee));
        hub.routes = live;
        let (gone, kept): (Vec<Discovering>, Vec<Discovering>) =
            std::mem::take(&mut hub.discovering)
                .into_iter()
                .partition(|d| d.ieee == ieee && d.unbounded);
        hub.discovering = kept;
        (old, gone)
    });
    for route in routes {
        log::info!(
            "frame to {:016x} ep {:#04x} cluster {:#06x}: delivered, unanswered; replaced by a newer command",
            route.peer.0,
            route.peer.1,
            route.cluster
        );
        let _ = route
            .reply
            .send(Err(anyhow!("replaced by a newer command before the device answered")));
    }
    for d in discoveries {
        let _ = d
            .reply
            .send(Err(anyhow!("replaced by a newer command during address discovery")));
    }
    wake();
}

/// Whether a frame to `peer` gives way to a newer command for `ieee`: only
/// with no deadline, and only once the stack has delivered it, since a frame
/// still on the air ends on the stack's verdict.
fn gives_way(peer: u64, until: Option<Instant>, on_air: bool, ieee: u64) -> bool {
    peer == ieee && until.is_none() && !on_air
}

/// Drop routes and address discoveries whose command gave up, fail routes
/// whose device rejoined, and settle frames the stack has given its verdict on.
pub(crate) fn sweep(radio: &Ezsp<'_>, directory: &Directory) {
    settle(directory);
    settle_zdo(
        |member| member.current(radio),
        |route| directory.zdo_reply(route.member.short(), route.cluster | 0x8000, route.tag, route.sent_at),
        |route| directory.delivery_status(route.member.short(), route.tag, route.sent_at),
    );
    with(|hub| hub.discovering.retain(|d| !d.reply.is_closed()));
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

/// Hand each answered ZDO request its answer, and fail those whose delivery
/// failed or whose device left or rejoined.
fn settle_zdo(
    current: impl Fn(&Member) -> bool,
    answer: impl Fn(&ZdoRoute) -> Option<Vec<u8>>,
    verdict: impl Fn(&ZdoRoute) -> Option<u8>,
) {
    let mut ended = Vec::new();
    with(|hub| {
        let mut i = 0;
        while i < hub.zdo.len() {
            let route = &mut hub.zdo[i];
            let end = if !current(&route.member) {
                Some(Err(anyhow!("device rejoined during transaction")))
            } else if let Some(body) = answer(route) {
                Some(Ok(body))
            } else {
                match route.on_air.then(|| verdict(route)).flatten() {
                    Some(0) => {
                        route.on_air = false;
                        None
                    }
                    Some(status) => Some(Err(anyhow!("delivery failed with status {status:#04x}"))),
                    None => None,
                }
            };
            match end {
                Some(end) => ended.push((hub.zdo.swap_remove(i), end)),
                None => i += 1,
            }
        }
    });
    if ended.is_empty() {
        return;
    }
    for (route, end) in ended {
        let _ = route.reply.send(end);
    }
    wake();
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
                    if route.resends > 0 {
                        eprintln!(
                            "Delivery to {:016x} ep {:#04x} cluster {:#06x} command {}: resend {} delivered after {} us",
                            route.peer.0,
                            route.peer.1,
                            route.cluster,
                            command_id(&route.frame).map_or_else(|| "?".to_owned(), |c| format!("{c:#04x}")),
                            route.resends,
                            route.sent_at.elapsed().as_micros()
                        );
                    }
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
                    let at = Instant::now();
                    route.delivered_at = Some(at);
                    if let Some(delivered) = route.delivered.take() {
                        let _ = delivered.send(at);
                    }
                    i += 1;
                }
                Some(status) => {
                    let route = hub.routes.swap_remove(i);
                    let again = sends_again(status, route.resends) && repeatable(route.cluster, &route.frame);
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
            let resends = route.resends + 1;
            hub.ops.push_front(route.resend(resends));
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

/// Whether a frame that failed with `status` after `resends` resends is sent
/// again, if its command is idempotent.
fn sends_again(status: u8, resends: u8) -> bool {
    if status == ember_coordinator::ash::MAC_NO_ACK_RECEIVED {
        resends < MAC_RETRIES
    } else {
        resends < REROUTES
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
    } else if sends_again(status, route.resends) {
        "not repeatable, giving up"
    } else {
        "giving up"
    };
    eprintln!(
        "Delivery to {:016x} ep {:#04x} cluster {:#06x} command {}: {reason} (status {status:#04x}) after {} us, attempt {}, {next}",
        route.peer.0,
        route.peer.1,
        route.cluster,
        command_id(&route.frame).map_or_else(|| "?".to_owned(), |c| format!("{c:#04x}")),
        route.sent_at.elapsed().as_micros(),
        route.resends + 1,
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
            None => {
                note_full_window();
                return;
            }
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
                    Ok(None) if !crate::controls::open(until) => {
                        let _ = reply.send(Err(anyhow!("address resolution expired")));
                    }
                    Ok(None) => {
                        let (found, answer) = oneshot::channel();
                        directory.discover(radio, ieee, seq, found).await;
                        with(|hub| {
                            hub.discovering.push(Discovering {
                                answer,
                                reply,
                                ieee,
                                unbounded: until.is_none(),
                            })
                        });
                    }
                }
            }
            Some(Op::CoordinatorIeee { reply }) => {
                let _ = reply.send(ember_coordinator::admin::coordinator_ieee(radio).await);
            }
            Some(Op::Zdo { member, ieee, cluster, payload, reply }) => {
                if !member.current(radio) {
                    let _ = reply.send(Err(anyhow!("device rejoined before the request was sent")));
                    continue;
                }
                let sent_at = Instant::now();
                match member.send_zdo(radio, cluster, &payload, seq).await {
                    Ok(tag) => track_zdo(ZdoRoute { member, ieee, cluster, tag, sent_at, on_air: true, reply }),
                    Err(e) => {
                        let _ = reply.send(Err(e));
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
                delivered,
                reply,
                resends,
                queued_at,
            }) => {
                if reply.is_closed() {
                    continue;
                }
                if !crate::controls::open(until) || !member.current(radio) {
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
                                delivered,
                                delivered_at: None,
                                resends,
                            })
                        });
                        note_slot(peer, cluster, sent_at.saturating_duration_since(queued_at), resends);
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

/// Wait for the answer to a ZDO request just sent. An earlier request of the
/// same kind to the device, delivered and never answered, ends now: its answer
/// was lost, and nothing else would end its wait.
fn track_zdo(route: ZdoRoute) {
    let old: Vec<ZdoRoute> = with(|hub| {
        let (old, live) = std::mem::take(&mut hub.zdo)
            .into_iter()
            .partition(|r| r.ieee == route.ieee && r.cluster == route.cluster && !r.on_air);
        hub.zdo = live;
        hub.zdo.push(route);
        old
    });
    if old.is_empty() {
        return;
    }
    for route in old {
        let _ = route.reply.send(Err(anyhow!("replaced by a newer request before the device answered")));
    }
    wake();
}

/// Sends waiting in the queue, and frames holding a send slot.
fn occupancy(hub: &Hub) -> (usize, usize) {
    let waiting = hub.ops.iter().filter(|op| matches!(op, Op::Send { .. } | Op::Zdo { .. })).count();
    let on_air = hub.routes.iter().filter(|route| route.on_air).count()
        + hub.zdo.iter().filter(|route| route.on_air).count();
    (waiting, on_air)
}

/// A frame took a send slot after waiting `waited` in the queue.
fn note_slot(peer: (u64, u8), cluster: u16, waited: Duration, resends: u8) {
    let (waiting, on_air, limit, full_for) = with(|hub| {
        let (waiting, on_air) = occupancy(hub);
        let full_for = (on_air < hub.limits.sends || waiting == 0)
            .then(|| hub.full_since.take())
            .flatten()
            .map(|since| since.elapsed());
        (waiting, on_air, hub.limits.sends, full_for)
    });
    if let Some(full_for) = full_for {
        log::info!(target: "latency", "send window full for {} us", full_for.as_micros());
    }
    crate::stats::slot_wait(peer.0, peer.1, cluster, waited, on_air, limit, waiting, resends);
    log::info!(
        target: "latency",
        "frame to {:016x} ep {:#04x} cluster {:#06x}: sent after {} us in the queue, {on_air} of {limit} slots on air, {waiting} sends waiting{}",
        peer.0,
        peer.1,
        cluster,
        waited.as_micros(),
        if resends > 0 { " (resend)" } else { "" }
    );
}

/// The queue was served as far as the limits allow: note when sends start
/// waiting because every slot is taken.
fn note_full_window() {
    let started = with(|hub| {
        let (waiting, on_air) = occupancy(hub);
        if waiting == 0 || on_air < hub.limits.sends {
            return None;
        }
        if hub.full_since.is_some() {
            return None;
        }
        hub.full_since = Some(Instant::now());
        Some((waiting, on_air))
    });
    if let Some((waiting, on_air)) = started {
        log::info!(target: "latency", "send window full: {on_air} slots on air, {waiting} sends waiting");
    }
}

/// The [`Link`] of a pipelined command.
pub(crate) struct Pipelined;

impl Pipelined {
    /// Send one ZDO request to `ieee` at `member` and wait for its answer,
    /// whose first byte is the sequence number.
    pub(crate) async fn zdo(&self, member: &Member, ieee: u64, cluster: u16, payload: Vec<u8>) -> Result<Vec<u8>> {
        let (reply, answer) = oneshot::channel();
        push(Op::Zdo { member: member.clone(), ieee, cluster, payload, reply });
        answer.await.unwrap_or_else(|_| Err(anyhow!("radio loop dropped the transaction")))
    }
    /// The adapter's own IEEE address.
    pub(crate) async fn coordinator_ieee(&self) -> Result<u64> {
        let (reply, answer) = oneshot::channel();
        push(Op::CoordinatorIeee { reply });
        answer.await.unwrap_or_else(|_| Err(anyhow!("radio loop dropped the request")))
    }
}

impl Link for Pipelined {
    async fn resolve(&mut self, ieee: u64, until: Option<Instant>) -> Result<Member> {
        let (reply, member) = oneshot::channel();
        push(Op::Resolve { ieee, until, reply });
        match within(until, member).await {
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
        until: Option<Instant>,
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
        until: Option<Instant>,
        sent: &mut dyn FnMut(),
    ) -> Result<Reply<Vec<u8>>> {
        transact(member, peer, cluster, frame, response, until, Some(sent)).await
    }
    async fn hand_over(
        &mut self,
        member: &Member,
        peer: (u64, u8),
        cluster: u16,
        frame: &mut [u8],
        response: u8,
        until: Option<Instant>,
        sent: &mut dyn FnMut(),
    ) -> Result<Handed> {
        let (reply, mut answer) = oneshot::channel();
        let (on_sent, accepted) = oneshot::channel();
        let (delivered, mut verdict) = oneshot::channel();
        push(Op::Send {
            member: member.clone(),
            peer,
            cluster,
            frame: frame.to_vec(),
            response,
            until,
            sent: Some(on_sent),
            delivered: Some(delivered),
            reply,
            resends: 0,
            queued_at: Instant::now(),
        });
        if let Ok(Ok(())) = within(until, accepted).await {
            sent();
        }
        let handed = async {
            tokio::select! {
                biased;
                reply = &mut answer => Err(reply),
                // Closed without a word: the answer says why.
                Ok(at) = &mut verdict => Ok(at),
            }
        };
        match within(until, handed).await {
            Ok(Ok(at)) => Ok(Handed::Delivered { at, answer }),
            Ok(Err(Ok(reply))) => reply.map(Handed::Answered),
            Ok(Err(Err(_))) => bail!("radio loop dropped the transaction"),
            Err(_) => bail!("Zigbee response timed out"),
        }
    }
}

async fn transact(
    member: &Member,
    peer: (u64, u8),
    cluster: u16,
    frame: &mut [u8],
    response: u8,
    until: Option<Instant>,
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
        delivered: None,
        reply,
        resends: 0,
        queued_at: Instant::now(),
    });
    // A frame the loop drops or fails to send closes `accepted`; the answer
    // then carries the reason.
    if let (Some(accepted), Some(on_sent)) = (accepted, on_sent) {
        if let Ok(Ok(())) = within(until, accepted).await {
            on_sent();
        }
    }
    match within(until, answer).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) => bail!("radio loop dropped the transaction"),
        Err(_) => bail!("Zigbee response timed out"),
    }
}

/// `wait`, bounded by `until` when there is one.
async fn within<F: Future>(
    until: Option<Instant>,
    wait: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    match until {
        Some(until) => tokio::time::timeout_at(until.into(), wait).await,
        None => Ok(wait.await),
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

/// Whether `q` runs as a pipelined command with no deadline: On/Off.
pub(crate) fn unbounded(routes: &crate::sources::Routes, q: &matter_frontend::Request) -> bool {
    matches!(job(routes, q), Some(Job::Power { .. }))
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
            // On/Off has no deadline: the stack's delivery verdict, the
            // device's answer or report, its leaving or rejoining, or a newer
            // command for it ends each wait.
            Job::Power { peer, op } => {
                crate::controls::execute_via(&mut Pipelined, peer, op, None, mutation)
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
        delivered: Option<oneshot::Sender<Instant>>,
        reply: oneshot::Sender<Result<Reply<Vec<u8>>>>,
    }

    /// The coordinator's IEEE address in these tests.
    pub(crate) const COORDINATOR: u64 = 0x00124b0000000001;

    /// A ZDO request handed to the radio, waiting for the device.
    pub(crate) struct SentZdo {
        pub(crate) ieee: u64,
        pub(crate) cluster: u16,
        pub(crate) payload: Vec<u8>,
        pub(crate) reply: oneshot::Sender<Result<Vec<u8>>>,
    }

    /// As [`run`], for work that sends only ZDO requests.
    pub(crate) fn run_zdo() -> Vec<SentZdo> {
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
                    Op::CoordinatorIeee { reply } => {
                        let _ = reply.send(Ok(COORDINATOR));
                    }
                    Op::Zdo { ieee, cluster, payload, reply, .. } => sent.push(SentZdo { ieee, cluster, payload, reply }),
                    Op::Send { .. } => panic!("a ZCL frame from ZDO work"),
                }
            }
        }
    }

    impl Sent {
        /// The stack's word that the frame was delivered at `at`.
        pub(crate) fn deliver(&mut self, at: Instant) {
            let _ = self.delivered.take().expect("a command that follows its delivery").send(at);
        }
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
                    Op::Send { peer, cluster, frame, delivered, reply, .. } => sent.push(Sent { peer, cluster, frame, delivered, reply }),
                    Op::Zdo { .. } | Op::CoordinatorIeee { .. } => panic!("ZDO work where only ZCL was expected"),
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
    fn a_zdo_request_ends_on_its_answer_a_failed_delivery_a_rejoin_or_a_newer_one() {
        testing::reset();
        with(|hub| hub.limits = Limits { sends: 1, discoveries: 1 });
        let request = |tag| {
            let (reply, answer) = oneshot::channel();
            track_zdo(ZdoRoute { member: Member::fixture(7, 0x1234), ieee: 7, cluster: 0x33, tag, sent_at: Instant::now(), on_air: true, reply });
            answer
        };
        let slot_free = || with(|hub| occupancy(hub).1 < hub.limits.sends);
        let mut a = request(1);
        assert!(!slot_free(), "on the air it holds a send slot");
        settle_zdo(|_| true, |_| None, |_| None);
        assert!(a.try_recv().is_err(), "nothing heard, still waiting");
        settle_zdo(|_| true, |_| None, |_| Some(0));
        assert!(slot_free() && a.try_recv().is_err(), "delivered: the slot is free, the wait goes on");
        let mut b = request(2);
        assert!(a.try_recv().unwrap().unwrap_err().to_string().contains("newer request"));
        settle_zdo(|_| true, |r| (r.tag == 2).then(|| vec![2, 0]), |_| None);
        assert_eq!(b.try_recv().unwrap().unwrap(), [2, 0]);
        let mut c = request(3);
        settle_zdo(|_| true, |_| None, |_| Some(0x66));
        assert!(c.try_recv().unwrap().unwrap_err().to_string().contains("0x66"));
        let mut d = request(4);
        settle_zdo(|_| false, |_| None, |_| None);
        assert!(d.try_recv().unwrap().unwrap_err().to_string().contains("rejoined"));
        assert!(with(|hub| hub.zdo.is_empty()));
        testing::reset();
    }

    #[test]
    fn a_failed_delivery_is_sent_once_more_and_a_mac_no_ack_twice() {
        let no_ack = ember_coordinator::ash::MAC_NO_ACK_RECEIVED;
        assert!(sends_again(0xff, 0), "no route or no APS ack: once more");
        assert!(!sends_again(0xff, 1), "and only once");
        assert!(!sends_again(0xff, 1) && !sends_again(0xff, MAC_RETRIES), "not after a MAC resend either");
        assert!(sends_again(no_ack, 0) && sends_again(no_ack, 1));
        assert!(!sends_again(no_ack, MAC_RETRIES));
        // A frame reported undelivered may have landed: toggles and steps
        // are never sent again, whatever the failure.
        assert!(!repeatable(0x0006, &[0x01, 7, 0x02]), "Toggle");
        assert!(!repeatable(0x0008, &[0x01, 7, 0x02]), "Step");
        assert!(repeatable(0x0006, &[0x01, 7, 0x00]), "Off");
    }

    #[test]
    fn the_house_adapter_gets_32_sends_and_16_reads() {
        let l = Limits::of(
            Capacity {
                unicasts: 128,
                broadcasts: 64,
            },
            DEFAULT_WINDOW,
        );
        assert_eq!((l.sends, read_limit(l)), (32, 16));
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

    fn on_off_report(ieee: u64, endpoint: u8, received: Instant, body: &[u8]) -> Report {
        Report {
            received,
            ieee,
            profile: 0x0104,
            destination: 1,
            endpoint,
            cluster: 6,
            body: body.to_vec(),
        }
    }

    #[test]
    fn the_devices_on_off_report_answers_a_command_and_read_with_no_deadline() {
        let sent = Instant::now();
        let after = sent + std::time::Duration::from_millis(5);
        // Report Attributes, server to client: OnOff (0x0000) boolean.
        let on = on_off_report(7, 2, after, &[0x18, 40, 0x0a, 0, 0, 0x10, 1]);
        let off = on_off_report(7, 2, after, &[0x18, 41, 0x0a, 0, 0, 0x10, 0]);
        // On (cluster-specific command 0x01) waits for its Default Response.
        let command_on = [0x01, 9, 0x01];
        assert_eq!(report_answers((7, 2), 6, &command_on, 0x0b, sent, &on), Some(vec![0x01, 0]));
        assert_eq!(report_answers((7, 2), 6, &command_on, 0x0b, sent, &off), None);
        assert_eq!(report_answers((7, 2), 6, &[0x01, 9, 0x00], 0x0b, sent, &off), Some(vec![0x00, 0]));
        // Toggle could end either way: only its own answer counts.
        assert_eq!(report_answers((7, 2), 6, &[0x01, 9, 0x02], 0x0b, sent, &on), None);
        // A read of OnOff takes the reported value.
        let read = [0x10, 10, 0x00, 0, 0];
        assert_eq!(report_answers((7, 2), 6, &read, 0x01, sent, &on), Some(vec![0, 0, 0, 0x10, 1]));
        assert_eq!(report_answers((7, 2), 6, &read, 0x01, sent, &off), Some(vec![0, 0, 0, 0x10, 0]));
        // Another attribute, another device or endpoint, or a report from
        // before the frame was sent answers nothing.
        assert_eq!(report_answers((7, 2), 6, &[0x10, 10, 0x00, 0x03, 0x40], 0x01, sent, &on), None);
        assert_eq!(report_answers((8, 2), 6, &read, 0x01, sent, &on), None);
        assert_eq!(report_answers((7, 3), 6, &read, 0x01, sent, &on), None);
        let before = on_off_report(7, 2, sent - std::time::Duration::from_millis(5), &[0x18, 39, 0x0a, 0, 0, 0x10, 1]);
        assert_eq!(report_answers((7, 2), 6, &read, 0x01, sent, &before), None);
        // A client-to-server frame or a manufacturer-specific report is not
        // the device's state.
        assert_eq!(report_answers((7, 2), 6, &read, 0x01, sent, &on_off_report(7, 2, after, &[0x10, 40, 0x0a, 0, 0, 0x10, 1])), None);
        assert_eq!(
            report_answers((7, 2), 6, &read, 0x01, sent, &on_off_report(7, 2, after, &[0x1c, 0x5f, 0x11, 40, 0x0a, 0, 0, 0x10, 1])),
            None
        );
        // Other clusters keep to their own answers.
        assert_eq!(report_answers((7, 2), 8, &read, 0x01, sent, &on), None);
    }

    #[test]
    fn a_refused_read_fails_and_is_not_asked_again() {
        testing::reset();
        let (reply, mut answer) = oneshot::channel();
        let at = Instant::now();
        with(|hub| {
            hub.routes.push(Route {
                member: Member::fixture(7, 0x1234),
                peer: (7, 2),
                cluster: 8,
                token: 40,
                response: 1,
                reply,
                frame: vec![0x10, 0, 0, 0x10, 0, 0x13, 0],
                until: None,
                sent_at: at,
                on_air: false,
                delivered: None,
                delivered_at: Some(at),
                resends: 0,
            })
        });
        // Default Response to Read Attributes: UNSUPPORTED_CLUSTER.
        let mut r = on_off_report(7, 2, at + std::time::Duration::from_millis(5), &[0x18, 40, 0x0b, 0, 0xc3]);
        r.cluster = 8;
        assert!(deliver(&r));
        assert!(answer.try_recv().unwrap().is_err());
        assert!(with(|hub| hub.ops.is_empty() && hub.routes.is_empty()));
    }

    /// Run `op` on device (7, 2); its result lands in the returned cell.
    #[allow(clippy::type_complexity)]
    fn power(op: matter_frontend::PowerCommand) -> Rc<RefCell<Option<(Result<Vec<Observation>>, Option<Instant>)>>> {
        testing::reset();
        let out = Rc::new(RefCell::new(None));
        let result = out.clone();
        start_task(async move {
            let mut mutation = crate::controls::Mutation::new(None);
            let r = Job::Power { peer: (7, 2), op }.run(Instant::now(), &mut mutation).await;
            *result.borrow_mut() = Some((r, mutation.settles_at()));
        });
        out
    }
    fn one() -> testing::Sent {
        let [sent] = <[_; 1]>::try_from(testing::run()).ok().expect("one frame");
        sent
    }
    const OFF: [u8; 5] = [0, 0, 0, 0x10, 0];
    const ON: [u8; 5] = [0, 0, 0, 0x10, 1];

    #[test]
    fn a_delivered_off_whose_answer_is_lost_is_confirmed_by_its_read_back() {
        let out = power(matter_frontend::PowerCommand::Off);
        let mut off = one();
        assert_eq!(off.frame, [1, 0, 0]);
        assert!(testing::run().is_empty(), "no read-back before the device has the command");
        off.deliver(Instant::now());
        let read = one();
        assert_eq!(read.frame, [0x10, 0, 0, 0, 0]);
        read.answer(&OFF, Instant::now());
        testing::run();
        let (result, settles) = out.borrow_mut().take().expect("done with no answer to the Off");
        assert_eq!(result.unwrap()[0].value, Some(0));
        assert!(settles.is_none());
    }

    #[test]
    fn a_fading_lamp_is_served_as_switched_and_read_again_when_its_fade_ends() {
        let out = power(matter_frontend::PowerCommand::Off);
        let taken = Instant::now();
        one().answer(&[0, 0], taken);
        one().answer(&ON, Instant::now());
        let times = one();
        assert_eq!((times.cluster, times.frame.as_slice()), (8, &[0x10, 0, 0, 0x10, 0, 0x13, 0][..]));
        times.answer(&[0x10, 0, 0, 0x21, 5, 0, 0x13, 0, 0x86], Instant::now());
        testing::run();
        let (result, settles) = out.borrow_mut().take().unwrap();
        assert_eq!(result.unwrap()[0].value, Some(0));
        assert_eq!(settles, Some(taken + std::time::Duration::from_millis(600)));
    }

    #[test]
    fn a_device_that_does_not_fade_and_stays_on_fails_the_off() {
        let out = power(matter_frontend::PowerCommand::Off);
        one().answer(&[0, 0], Instant::now());
        one().answer(&ON, Instant::now());
        one().answer(&[0x10, 0, 0x86, 0x13, 0, 0x86], Instant::now());
        assert!(testing::run().is_empty());
        assert!(out.borrow_mut().take().unwrap().0.is_err());
    }

    #[test]
    fn a_read_back_taken_before_the_answer_is_read_once_more() {
        let out = power(matter_frontend::PowerCommand::Off);
        let mut off = one();
        off.deliver(Instant::now());
        one().answer(&ON, Instant::now());
        one().answer(&[0x10, 0, 0x86, 0x13, 0, 0x86], Instant::now());
        one().answer(&OFF, Instant::now());
        testing::run();
        assert_eq!(out.borrow_mut().take().unwrap().0.unwrap()[0].value, Some(0));
    }

    #[test]
    fn a_refusal_after_delivery_still_fails_the_command() {
        let out = power(matter_frontend::PowerCommand::On);
        let mut on = one();
        on.deliver(Instant::now());
        let _read = one();
        on.answer(&[1, 0x86], Instant::now());
        testing::run();
        assert!(out.borrow_mut().take().unwrap().0.is_err());
    }

    #[test]
    fn a_read_is_asked_again_only_once_its_device_was_heard_after_delivery() {
        let at = Instant::now();
        let later = at + std::time::Duration::from_millis(5);
        let read = [0x10, 0, 0, 0, 0];
        // Its answer to the keep-alive read of Basic.
        let mut r = on_off_report(7, 1, later, &[0x18, 40, 0x01, 0, 0, 0, 0x20, 3]);
        assert!(!answer_lost(7, 6, None, Some(at), &read, &r), "a late answer to the same read");
        r.cluster = 0;
        assert!(answer_lost(7, 6, None, Some(at), &read, &r));
        assert!(!answer_lost(8, 6, None, Some(at), &read, &r), "another device");
        assert!(!answer_lost(7, 6, Some(later), Some(at), &read, &r), "a bounded read keeps its deadline");
        assert!(!answer_lost(7, 6, None, None, &read, &r), "not delivered yet");
        assert!(!answer_lost(7, 6, None, Some(later), &read, &r), "heard before delivery");
        assert!(!answer_lost(7, 6, None, Some(at), &[1, 0, 0], &r), "a command is never repeated here");
    }

    #[test]
    fn only_a_delivered_frame_with_no_deadline_gives_way_to_a_newer_command() {
        let now = Instant::now();
        assert!(gives_way(7, None, false, 7));
        assert!(!gives_way(7, None, true, 7), "the stack's verdict ends a frame on the air");
        assert!(!gives_way(7, Some(now), false, 7), "a bounded frame keeps its deadline");
        assert!(!gives_way(8, None, false, 7));
    }

    #[tokio::test]
    async fn a_wait_with_no_deadline_ends_only_on_its_answer() {
        let (tx, rx) = oneshot::channel::<u8>();
        let waiting = tokio::spawn(within(None, rx));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        tx.send(5).unwrap();
        assert_eq!(waiting.await.unwrap().unwrap().unwrap(), 5);
        let (_tx, rx) = oneshot::channel::<u8>();
        let bounded = within(Some(Instant::now() + std::time::Duration::from_millis(20)), rx);
        assert!(bounded.await.is_err());
        assert!(crate::controls::open(None));
        assert!(!crate::controls::open(Some(Instant::now())));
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
            until: Some(Instant::now()),
            reply: oneshot::channel().0,
        };
        assert!(servable(&hub, &lookup));
        let (_found, answer) = oneshot::channel();
        hub.discovering.push(Discovering {
            answer,
            reply: oneshot::channel().0,
            ieee: 1,
            unbounded: false,
        });
        assert!(!servable(&hub, &lookup));
        hub.discovering.clear();
        assert!(servable(&hub, &lookup));
    }
}
