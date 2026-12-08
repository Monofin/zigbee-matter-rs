//! Commands to different devices in flight together.
//!
//! The radio has one owner, the bridge's radio loop. A pipelined command runs
//! as its own future and never touches the radio: each address lookup or ZCL
//! frame it needs becomes an [`Op`] that the loop serves the moment it can,
//! and the loop routes each correlated response back to the command waiting
//! for it. While a command waits for its device, the loop keeps serving other
//! commands, refreshes and reports.
//!
//! The loop serves queued sends and polls the commands in flight both from its
//! own wait and from [`crate::controls::exchange`]'s wait for an inline
//! transaction, so a slow inline read does not hold pipelined commands back.
//! Address lookups and finished commands are handled by the loop only.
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
    },
}

/// A frame on the air, waiting for its response.
struct Route {
    member: Member,
    peer: (u64, u8),
    cluster: u16,
    token: u8,
    response: u8,
    reply: oneshot::Sender<Result<Reply<Vec<u8>>>>,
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
    pub result: Result<Vec<Observation>>,
    pub dequeued: Instant,
    pub ieee: Option<u64>,
}

type Command = Pin<Box<dyn Future<Output = Outcome>>>;

#[derive(Default)]
struct Hub {
    ops: VecDeque<Op>,
    routes: Vec<Route>,
    in_flight: Vec<Command>,
    done: VecDeque<Outcome>,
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

/// Start a command. It runs while the radio loop or an inline transaction waits.
pub(crate) fn start(command: impl Future<Output = Outcome> + 'static) {
    with(|hub| hub.in_flight.push(Box::pin(command)));
    wake();
}

fn push(op: Op) {
    with(|hub| hub.ops.push_back(op));
    wake();
}

/// Poll every command in flight once; a finished one moves to `done`.
fn poll_commands(cx: &mut Context<'_>) {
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
    /// The radio loop: every op and finished commands.
    Loop,
    /// An inline transaction: sends only.
    Sends,
}

/// Wait, while driving the commands in flight, until there is work in `scope`.
pub(crate) async fn ready(scope: Scope) {
    std::future::poll_fn(|cx| {
        with(|hub| hub.waker = Some(cx.waker().clone()));
        poll_commands(cx);
        let ready = with(|hub| match scope {
            Scope::Loop => !hub.ops.is_empty() || !hub.done.is_empty(),
            Scope::Sends => hub.ops.iter().any(|op| matches!(op, Op::Send { .. })),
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
pub(crate) fn finished() -> Option<Outcome> {
    with(|hub| hub.done.pop_front())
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
    let payload =
        answers(r, route.peer, route.cluster, route.token, route.response).expect("matched above");
    let _ = route.reply.send(Ok(Reply {
        value: payload.to_vec(),
        received: r.received,
    }));
    wake();
    true
}

/// Drop routes whose command gave up, and fail those whose device rejoined.
pub(crate) fn sweep(radio: &Ezsp<'_>) {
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

/// Serve the queued ops in `scope`, in order. An address lookup can wait for
/// the network, so only the radio loop serves those.
pub(crate) async fn serve(
    scope: Scope,
    radio: &mut Ezsp<'_>,
    directory: &Directory,
    seq: &mut u8,
    other: &mut impl FnMut(&Report) -> Result<()>,
) {
    loop {
        let op = with(|hub| {
            let i = hub
                .ops
                .iter()
                .position(|op| scope == Scope::Loop || matches!(op, Op::Send { .. }))?;
            hub.ops.remove(i)
        });
        match op {
            None => return,
            Some(Op::Resolve { ieee, until, reply }) => {
                if reply.is_closed() {
                    continue;
                }
                let member = directory.resolve(radio, ieee, seq, until, other).await;
                let _ = reply.send(member);
            }
            Some(Op::Send {
                member,
                peer,
                cluster,
                mut frame,
                response,
                until,
                sent,
                reply,
            }) => {
                if reply.is_closed() {
                    continue;
                }
                if Instant::now() >= until || !member.current(radio) {
                    let _ = reply.send(Err(anyhow!("transaction expired before send")));
                    continue;
                }
                match member.send(radio, peer.1, cluster, &mut frame, seq).await {
                    Ok(token) => {
                        with(|hub| {
                            hub.routes.push(Route {
                                member,
                                peer,
                                cluster,
                                token,
                                response,
                                reply,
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
