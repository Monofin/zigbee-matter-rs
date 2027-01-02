//! Startup reads and post-transition readbacks use the same per-cluster work items.
use crate::{controls, covers, dimming, observed::Observation, sources::Routes};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Function {
    Lighting,
    Heat,
    Fan,
    ThermostatUi,
    Multistate,
    DoorLock,
    Pump,
    Barrier,
    Power,
    Level,
    Cover,
    Identify,
    Color,
    Meter(u32, u32),
    TuyaQuery,
    /// Bridge-owned Lighting work: timers, power-on settings, republishing.
    Emulation,
    /// Ask a receiver-on peer whether it is still there (see `alive`).
    Alive,
}

pub fn startup(routes: &Routes) -> Vec<(u16, Function)> {
    let mut work = Vec::new();
    work.extend(routes.thermostats.keys().map(|ep| (*ep, Function::Heat)));
    work.extend(routes.fans.keys().map(|ep| (*ep, Function::Fan)));
    work.extend(routes.thermostat_ui.keys().map(|ep| (*ep, Function::ThermostatUi)));
    work.extend(routes.multistate.keys().map(|ep| (*ep, Function::Multistate)));
    work.extend(routes.door_locks.keys().map(|ep| (*ep, Function::DoorLock)));
    work.extend(routes.pumps.keys().map(|ep| (*ep, Function::Pump)));
    work.extend(routes.barriers.keys().map(|ep| (*ep, Function::Barrier)));
    work.extend(routes.binary_outputs.keys().map(|ep| (*ep, Function::Power)));
    for &ep in routes.power.keys() {
        work.push((
            ep,
            if routes.lighting.contains_key(&ep) {
                Function::Lighting
            } else {
                Function::Power
            },
        ));
        if routes.kinds[&ep].dimmable() {
            work.push((ep, Function::Level));
        }
        if routes.kinds[&ep].color().is_some() {
            work.push((ep, Function::Color));
        }
    }
    work.extend(
        routes
            .meters
            .keys()
            .map(|&(ep, cl, attr)| (ep, Function::Meter(cl, attr))),
    );
    work.extend(routes.covers.keys().map(|ep| (*ep, Function::Cover)));
    work.extend(
        crate::tuya_startup::endpoints(&routes.tuya)
            .into_iter()
            .map(|ep| (ep, Function::TuyaQuery)),
    );
    work
}

/// The state read `key` stands for on a device without On/Off. A Binary Output
/// has only its OnOff to read, whatever Lighting the bridge adds to it. A Tuya
/// datapoint has none: its own report or read-all confirms every command.
fn physical(routes: &Routes, (ep, function): Key) -> Option<Key> {
    match function {
        Function::Lighting | Function::Power if routes.tuya.power(ep).is_some() => None,
        Function::Lighting if routes.binary_outputs.contains_key(&ep) => {
            Some((ep, Function::Power))
        }
        _ => Some((ep, function)),
    }
}

pub async fn read(
    key: Key,
    routes: &Routes,
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> anyhow::Result<()>,
) -> anyhow::Result<Vec<Observation>> {
    let Some((ep, function)) = physical(routes, key) else {
        return Ok(Vec::new());
    };
    match function {
        // The receive loop runs emulation work itself.
        Function::Emulation | Function::Alive => Ok(Vec::new()),
        Function::TuyaQuery => {
            crate::tuya_startup::query(ep, &routes.tuya, radio, directory, seq, until, other)
                .await?;
            Ok(Vec::new())
        }
        Function::Lighting => {
            crate::lighting::refresh(
                radio,
                directory,
                routes.lighting[&ep],
                routes.emulated.get(&ep).copied().unwrap_or_default(),
                seq,
                until,
                other,
            )
            .await
        }
        Function::Heat => {
            let (peer, limits) = routes.thermostats[&ep];
            crate::thermostat::read(radio, directory, peer, limits, seq, until, other).await
        }
        Function::Multistate => {
            let (peer, m) = &routes.multistate[&ep];
            crate::multistate::read(radio, directory, *peer, m, seq, until, other).await
        }
        Function::Barrier => {
            crate::barrier::read(radio, directory, routes.barriers[&ep], seq, until, other).await
        }
        Function::Pump => {
            let (peer, p) = routes.pumps[&ep];
            crate::pump::read(radio, directory, peer, p, seq, until, other).await
        }
        Function::DoorLock => {
            let (peer, lock) = routes.door_locks[&ep];
            crate::door_lock::read(radio, directory, peer, lock, seq, until, other).await
        }
        Function::ThermostatUi => {
            let (peer, visibility) = routes.thermostat_ui[&ep];
            crate::thermostat_ui::read(radio, directory, peer, visibility, seq, until, other).await
        }
        Function::Fan => {
            let (peer, sequence) = routes.fans[&ep];
            crate::fan::read(radio, directory, peer, sequence, seq, until, other).await
        }
        Function::Power if routes.binary_outputs.contains_key(&ep) => {
            crate::binary_output::read(radio, directory, routes.binary_outputs[&ep], seq, until, other)
                .await
        }
        Function::Power => {
            let on = controls::read(radio, directory, routes.power[&ep], seq, until, other).await?;
            Ok(vec![Observation::known(
                6,
                0,
                i32::from(on.value),
                on.received,
            )])
        }
        Function::Identify => {
            let peer = routes.identify_peers[&ep];
            let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
            let raw = controls::read_attr(
                radio,
                directory,
                &member,
                peer,
                (3, 0, 0x21),
                seq,
                until,
                other,
            )
            .await?;
            let seconds = u16::from_le_bytes(raw.value.as_slice().try_into()?);
            Ok(vec![Observation::known(3, 0, seconds, raw.received)])
        }
        Function::Level => {
            dimming::refresh(
                radio,
                directory,
                routes.power[&ep],
                routes.lighting.contains_key(&ep)
                    && !routes.emulated.get(&ep).is_some_and(|p| p.startup_level),
                seq,
                until,
                other,
            )
            .await
        }
        Function::Color => {
            let Some(mut limits) = routes.kinds[&ep].color() else {
                anyhow::bail!("endpoint has no color temperature control")
            };
            // A bridge-owned startup setting is not read from the lamp.
            if routes
                .emulated
                .get(&ep)
                .is_some_and(|p| p.startup_temperature)
            {
                limits.startup_temperature = false;
            }
            crate::color::refresh(
                radio,
                directory,
                routes.power[&ep],
                limits,
                seq,
                until,
                other,
            )
            .await
        }
        Function::Meter(cl, attr) => {
            let probe = routes.meters[&(ep, cl, attr)];
            let value = probe.read(radio, directory, seq, until, other).await?;
            let (cluster, attr) = probe.output;
            Ok(vec![Observation {
                cluster,
                attr,
                value: value.value,
                received: value.received,
            }])
        }
        Function::Cover => {
            let mut updates = Vec::new();
            covers::refresh(
                radio,
                directory,
                routes.covers[&ep],
                seq,
                until,
                other,
                |observation| updates.push(observation),
            )
            .await?;
            Ok(updates)
        }
    }
}

/// Meter quantities of the same peer and cluster that are due by `by`.
pub fn meter_companions(
    key: Key,
    routes: &Routes,
    due: &std::collections::BTreeMap<Key, Instant>,
    by: Instant,
) -> Vec<Key> {
    let Function::Meter(cl, attr) = key.1 else {
        return Vec::new();
    };
    let lead = routes.meters[&(key.0, cl, attr)];
    due.iter()
        .filter(|&(&other, &at)| other != key && at <= by)
        .filter_map(|(&other, _)| match other.1 {
            Function::Meter(cl, attr) => routes
                .meters
                .get(&(other.0, cl, attr))
                .filter(|p| p.peer == lead.peer && p.cluster == lead.cluster)
                .map(|_| other),
            _ => None,
        })
        .collect()
}

/// Read several meter quantities of one peer and cluster in shared transactions.
pub async fn read_meters(
    keys: &[Key],
    routes: &Routes,
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> anyhow::Result<()>,
) -> Vec<anyhow::Result<Vec<Observation>>> {
    let probes: Vec<_> = keys
        .iter()
        .map(|&(ep, function)| match function {
            Function::Meter(cl, attr) => routes.meters[&(ep, cl, attr)],
            _ => unreachable!("only meter quantities share reads"),
        })
        .collect();
    crate::meter::read_shared(&probes, radio, directory, seq, until, other)
        .await
        .into_iter()
        .zip(&probes)
        .map(|(result, probe)| {
            result.map(|value| {
                let (cluster, attr) = probe.output;
                vec![Observation {
                    cluster,
                    attr,
                    value: value.value,
                    received: value.received,
                }]
            })
        })
        .collect()
}

pub enum Work {
    Request(Option<matter_frontend::Request>),
    Refresh((u16, Function)),
    Reconcile((u16, Function)),
    /// A pipelined command needs the radio, or has finished.
    Pipeline,
    /// Nothing else is waiting: ask the next router for its tables.
    Mesh,
}

pub type Key = (u16, Function);

/// The read that covers `endpoint`'s OnOff.
pub fn on_off(routes: &Routes, endpoint: u16) -> Key {
    if routes.lighting.contains_key(&endpoint) {
        (endpoint, Function::Lighting)
    } else {
        (endpoint, Function::Power)
    }
}

/// Queue at most one read per affected cluster. A definitive refusal and a command
/// that never reached its send path require no reconciliation.
pub fn reconcile(
    pending: &mut std::collections::BTreeSet<Key>,
    endpoint: u16,
    op: matter_frontend::Operation,
    mutation: crate::controls::MutationState,
    updates: Option<&[crate::observed::Observation]>,
) {
    use matter_frontend::{LevelCommand, Operation};
    if mutation != crate::controls::MutationState::MayHaveApplied {
        return;
    }
    let missing = |cluster, attr| {
        !updates.is_some_and(|u| {
            u.iter()
                .any(|v| v.cluster == cluster && v.attr == attr && v.value.is_some())
        })
    };
    match op {
        Operation::Level(LevelCommand::Action { with_on_off, .. }) => {
            if missing(8, 0) || missing(8, 1) {
                pending.insert((endpoint, Function::Level));
            }
            if with_on_off && missing(6, 0) {
                pending.insert((endpoint, Function::Power));
            }
        }
        Operation::Color(command) if !command.is_configuration() => {
            if updates.is_none() || missing(0x300, 2) {
                pending.insert((endpoint, Function::Color));
            }
        }
        _ if updates.is_none() => {
            let function = match op {
                Operation::ReadStartup { .. }
                | Operation::Configure { .. }
                | Operation::SelectMode(_)
                | Operation::Sensitivity(_)
                | Operation::HoldTime(_)
                | Operation::IdentifyEffect(_) => return,
                Operation::Lighting(_) => Function::Lighting,
                Operation::Heat(_) => Function::Heat,
                Operation::Fan(_) => Function::Fan,
                Operation::ThermostatUi { .. } => Function::ThermostatUi,
                Operation::Lock(_) => Function::DoorLock,
                Operation::PumpMode { .. } => Function::Pump,
                Operation::Barrier(_) => Function::Barrier,
                Operation::Power(_) => Function::Power,
                Operation::Level(_) => Function::Level,
                Operation::Color(_) => Function::Color,
                Operation::Cover(_) => Function::Cover,
                Operation::Identify(_) => Function::Identify,
            };
            pending.insert((endpoint, function));
        }
        _ => (),
    }
}

/// A lost reply can concern a fade that is still running. Its physical timer
/// permits one final observation. Ordinary refreshes do not re-arm themselves.
pub fn remaining(
    function: Function,
    updates: &[crate::observed::Observation],
) -> Option<std::time::Duration> {
    if function == Function::Lighting {
        return crate::lighting::remaining(updates);
    }
    let (cl, attr) = match function {
        Function::Level => (8, 1),
        Function::Color => (0x300, 2),
        _ => return None,
    };
    let timer = updates.iter().find(|v| v.cluster == cl && v.attr == attr)?;
    let ticks = u16::try_from(timer.value?)
        .ok()
        .filter(|v| *v > 0 && *v != u16::MAX)?;
    Some(
        std::time::Duration::from_millis(u64::from(ticks) * 100)
            .saturating_sub(timer.received.elapsed()),
    )
}

/// Consume an item only when the wake future wins against an incoming radio callback.
pub async fn next_work(
    requests: &mut tokio::sync::mpsc::Receiver<matter_frontend::Request>,
    deadlines: &mut std::collections::BTreeMap<Key, Instant>,
    pending: &mut std::collections::BTreeSet<Key>,
    startup: &mut std::iter::Peekable<impl Iterator<Item = Key>>,
    // Whether a read may start now. A controller's request is taken either way.
    room: bool,
) -> Work {
    let next = deadlines
        .iter()
        .min_by_key(|(_, at)| **at)
        .map(|(&key, &at)| (key, at));
    let due = async {
        if let Some((key, at)) = next {
            tokio::time::sleep_until(at.into()).await;
            key
        } else {
            std::future::pending().await
        }
    };
    tokio::select! {
        biased;
        _=std::future::ready(()), if room && !pending.is_empty()=>Work::Reconcile(pending.pop_first().expect("pending reconciliation")),
        request=requests.recv()=>Work::Request(request),
        key=due, if room=>{deadlines.remove(&key);Work::Refresh(key)},
        _=std::future::ready(()), if room && startup.peek().is_some()=>Work::Refresh(startup.next().expect("peeked startup item")),
    }
}

pub fn transition(
    operation: matter_frontend::Operation,
    updates: &[Observation],
) -> Option<(Function, Option<std::time::Duration>)> {
    use matter_frontend::{LevelAction, LevelCommand, Operation};
    if matches!(operation, matter_frontend::Operation::Lighting(_)) {
        return Some((Function::Lighting, crate::lighting::remaining(updates)));
    }
    let (function, cluster, attr, fallback) = match operation {
        Operation::Level(LevelCommand::Action { action, .. }) => (
            Function::Level,
            8,
            1,
            match action {
                LevelAction::To { transition, .. } | LevelAction::Step { transition, .. } => {
                    transition
                }
                _ => None,
            },
        ),
        Operation::Color(command) if command.is_configuration() => return None,
        Operation::Color(command) => (Function::Color, 0x300, 2, command.transition_time()),
        _ => return None,
    };
    let ticks = updates
        .iter()
        .find(|v| v.cluster == cluster && v.attr == attr)
        .and_then(|v| u16::try_from(v.value?).ok())
        .filter(|v| *v != u16::MAX)
        .or(fallback);
    Some((
        function,
        ticks
            .filter(|v| *v > 0 && *v < u16::MAX)
            .map(|v| std::time::Duration::from_millis(u64::from(v) * 100)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use matter_frontend::{ColorCommand, Operation};

    #[tokio::test]
    async fn reads_wait_for_room_but_requests_do_not() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut startup = [(3, Function::Power)].into_iter().peekable();
        let mut deadlines = std::collections::BTreeMap::from([((5, Function::Level), Instant::now())]);
        let mut pending = std::collections::BTreeSet::from([(6, Function::Color)]);
        let full = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            next_work(&mut rx, &mut deadlines, &mut pending, &mut startup, false),
        )
        .await;
        assert!(full.is_err(), "no read starts without room");
        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            tx.try_send(matter_frontend::Request {
                permit: None,
                endpoint: 4,
                submitted: Instant::now(),
                deadline: Instant::now(),
                operation: Operation::Power(matter_frontend::PowerCommand::On),
                reply
            })
            .is_ok()
        );
        assert!(matches!(
            next_work(&mut rx, &mut deadlines, &mut pending, &mut startup, false).await,
            Work::Request(Some(q)) if q.endpoint == 4
        ));
        assert!(matches!(
            next_work(&mut rx, &mut deadlines, &mut pending, &mut startup, true).await,
            Work::Reconcile((6, Function::Color))
        ));
    }

    #[tokio::test]
    async fn queued_controller_work_precedes_startup_reads() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (reply, _) = tokio::sync::oneshot::channel();
        assert!(
            tx.try_send(matter_frontend::Request {
                permit: None,
                endpoint: 4,
                submitted: Instant::now(),
                deadline: Instant::now(),
                operation: Operation::Power(matter_frontend::PowerCommand::On),
                reply
            })
            .is_ok()
        );
        let mut startup = [(2, Function::TuyaQuery), (3, Function::Power)]
            .into_iter()
            .peekable();
        let mut deadlines = std::collections::BTreeMap::new();
        let mut pending = Default::default();
        assert!(
            matches!(next_work(&mut rx,&mut deadlines,&mut pending,&mut startup, true).await,Work::Request(Some(q)) if q.endpoint==4)
        );
        assert!(matches!(
            next_work(&mut rx, &mut deadlines, &mut pending, &mut startup, true).await,
            Work::Refresh((2, Function::TuyaQuery))
        ));
        drop(tx);
        assert!(matches!(
            next_work(&mut rx, &mut deadlines, &mut pending, &mut startup, true).await,
            Work::Request(None)
        ));
    }

    #[test]
    fn uncertain_with_on_off_reads_only_missing_state_and_never_duplicates_a_request() {
        use crate::controls::MutationState as Mutation;
        use matter_frontend::{LevelAction, LevelCommand};
        let op = Operation::Level(LevelCommand::Action {
            action: LevelAction::Stop,
            with_on_off: true,
            mask: 0,
            overrides: 0,
        });
        let mut pending = std::collections::BTreeSet::new();
        for state in [Mutation::NotSent, Mutation::Refused] {
            reconcile(&mut pending, 4, op, state, None);
            assert!(pending.is_empty());
        }
        let now = Instant::now();
        let observed = [
            Observation::known(8, 0, 50, now),
            Observation::known(8, 1, 0, now),
        ];
        reconcile(
            &mut pending,
            4,
            op,
            Mutation::MayHaveApplied,
            Some(&observed),
        );
        assert_eq!(pending.len(), 1);
        assert!(pending.contains(&(4, Function::Power)));
        reconcile(&mut pending, 4, op, Mutation::MayHaveApplied, None);
        reconcile(&mut pending, 4, op, Mutation::MayHaveApplied, None);
        assert_eq!(pending.len(), 2);
        assert!(pending.contains(&(4, Function::Level)));
    }

    #[test]
    fn colour_configuration_does_not_cancel_a_lamp_transition() {
        assert!(transition(Operation::Color(ColorCommand::Options(0)), &[]).is_none());
    }

    #[test]
    fn device_duration_overrides_request_and_unknown_uses_request() {
        let operation = Operation::Color(ColorCommand::To {
            mireds: 225,
            time: 50,
            mask: 0,
            overrides: 0,
        });
        let seconds = |values: &[(u32, u32, i32)]| {
            transition(
                operation,
                &values
                    .iter()
                    .map(|&(c, a, v)| Observation::known(c, a, v, Instant::now()))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
            .1
            .map(|v| v.as_secs())
        };
        assert_eq!(seconds(&[(0x300, 2, 20)]), Some(2));
        assert_eq!(seconds(&[(0x300, 2, 65535)]), Some(5));
        assert_eq!(seconds(&[(0x300, 2, 0)]), None);
    }
}

/// An admitted mutation without confirmation retires its old projection. A
/// later physical observation still wins via Latest::invalidate_older.
pub fn affected(
    routes: &Routes,
    endpoint: u16,
    operation: matter_frontend::Operation,
) -> Vec<matter_frontend::AttributePath> {
    use matter_frontend::{ColorCommand, LevelCommand, LightingCommand, Operation};
    let mut paths = routes.tuya.affected_setting(endpoint, operation);
    let mut add =
        |cluster, attrs: &[u32]| paths.extend(attrs.iter().map(|&attr| (endpoint, cluster, attr)));
    match operation {
        Operation::Cover(op) => {
            if let Some(peer) = routes.covers.get(&endpoint) {
                add(0x102, &covers::affected(peer.kind, op));
            }
        }
        Operation::Heat(op) => {
            if let Some((_, cap)) = routes.thermostats.get(&endpoint) {
                add(0x201, &crate::thermostat::affected(*cap, op));
            }
        }
        Operation::Fan(_) => add(0x202, &[0]),
        Operation::SelectMode(_) if routes.multistate.contains_key(&endpoint) => add(0x50, &[3]),
        Operation::ThermostatUi { attribute, .. } => {
            add(u32::from(crate::thermostat_ui::CLUSTER), &[u32::from(attribute)])
        }
        Operation::Power(_) => add(6, &[0]),
        Operation::Lock(_) => add(0x0101, &[0]),
        Operation::PumpMode { attribute, .. } => add(0x0200, &[u32::from(attribute)]),
        Operation::Barrier(_) => add(0x0104, &[1, 3, 4]),
        Operation::Level(LevelCommand::Action { with_on_off, .. }) => {
            add(8, &[0, 1]);
            if with_on_off {
                add(6, &[0]);
            }
        }
        Operation::Level(LevelCommand::Options(_)) => add(8, &[15]),
        Operation::Level(LevelCommand::OnLevel(_)) => add(8, &[17]),
        Operation::Level(LevelCommand::Startup(_)) => add(8, &[0x4000]),
        Operation::Color(ColorCommand::Options(_)) => add(0x300, &[15]),
        Operation::Color(ColorCommand::Startup(_)) => add(0x300, &[0x4010]),
        Operation::Color(_) => {
            if let Some(c) = routes.kinds[&endpoint].color() {
                add(0x300, &[2, 8, 0x4001]);
                if c.hue_saturation {
                    add(0x300, &[0, 1]);
                }
                if c.enhanced_hue {
                    add(0x300, &[0x4000]);
                }
                if c.xy {
                    add(0x300, &[3, 4]);
                }
                if c.temperature.is_some() {
                    add(0x300, &[7]);
                }
            }
        }
        Operation::Lighting(LightingCommand::Startup(_)) => add(6, &[0x4003]),
        Operation::Lighting(LightingCommand::OnTime(_)) => add(6, &[0x4001]),
        Operation::Lighting(LightingCommand::OffWaitTime(_)) => add(6, &[0x4002]),
        // The bridge sends only On or Off for these on an emulated lamp.
        Operation::Lighting(
            LightingCommand::TimedOff { .. } | LightingCommand::OffWithEffect { .. },
        ) if routes.emulated.get(&endpoint).is_some_and(|p| p.timers) => add(6, &[0]),
        Operation::Lighting(_) => {
            add(6, &[0, 0x4000, 0x4001, 0x4002]);
            if routes.kinds[&endpoint].dimmable() {
                add(8, &[0, 1]);
            }
            if let Some(c) = routes.kinds[&endpoint].color() {
                add(0x300, &[2, 8, 0x4001]);
                if c.hue_saturation {
                    add(0x300, &[0, 1]);
                }
                if c.xy {
                    add(0x300, &[3, 4]);
                }
                if c.temperature.is_some() {
                    add(0x300, &[7]);
                }
                if c.enhanced_hue {
                    add(0x300, &[0x4000]);
                }
            }
        }
        Operation::Identify(_) => add(3, &[0]),
        _ => (),
    }
    paths.sort_unstable();
    paths.dedup();
    paths
}
