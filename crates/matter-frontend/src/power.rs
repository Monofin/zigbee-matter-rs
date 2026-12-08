//! An invoke waits for the Zigbee backend's correlated response. A full queue
//! refuses the request before the backend can change a device.
use crate::model::View;
use rs_matter::{
    dm::{Cluster, InvokeContext, ReadContext, WriteContext, clusters::decl::on_off as power},
    error::{Error, ErrorCode},
    tlv::Nullable,
    with,
};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug)]
pub enum PowerCommand {
    Off,
    On,
    Toggle,
}
/// Lighting semantics are owned by the physical OnOff server. No host task
/// sends a delayed Off or reconstructs a global scene from cached values.
#[derive(Clone, Copy, Debug)]
pub enum LightingCommand {
    OffWithEffect {
        effect: u8,
        variant: u8,
    },
    RecallGlobalScene,
    TimedOff {
        control: u8,
        on_time: u16,
        off_wait_time: u16,
    },
    OnTime(u16),
    OffWaitTime(u16),
    Startup(Option<u8>),
}
#[derive(Clone, Copy, Debug)]
pub enum Operation {
    SelectMode(u8),
    Sensitivity(u8),
    HoldTime(u16),
    Configure { field: u32, value: i64 },
    Heat(crate::HeatCommand),
    Fan(u8),
    Power(PowerCommand),
    Lighting(LightingCommand),
    ReadStartup { level: bool },
    Level(crate::LevelCommand),
    Color(crate::ColorCommand),
    Identify(u16),
    IdentifyEffect(u8),
    Cover(crate::CoverCommand),
}
#[derive(Clone, Copy, Debug)]
pub enum CommandError {
    Busy,
    Failure,
}
impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Busy => "device busy",
                Self::Failure => "command failed",
            }
        )
    }
}
impl std::error::Error for CommandError {}
/// Readbacks obtained by this command, separate from unrelated cached state.
#[derive(Debug)]
pub struct Receipt {
    pub revision: u64,
    pub confirmed: Vec<(crate::AttributePath, Option<i64>)>,
    /// For a command answered before its read-back: the revision of the
    /// samples that include it, once known. Closes unanswered if the command
    /// gives up.
    pub settled: Option<oneshot::Receiver<u64>>,
}
pub struct Request {
    pub permit: Option<crate::CommandPermit>,
    pub endpoint: u16,
    pub operation: Operation,
    pub submitted: Instant,
    pub deadline: Instant,
    pub reply: oneshot::Sender<Result<Receipt, CommandError>>,
}
pub(crate) struct Power<const LIGHTING: bool = false> {
    pub input: tokio::sync::watch::Receiver<crate::Samples>,
    pub freshness: Duration,
    pub view: Rc<View>,
    pub requests: crate::Commands,
}
async fn submit(
    requests: &crate::Commands,
    endpoint: u16,
    operation: Operation,
    scope: Option<&crate::CommandPermit>,
) -> Result<(Receipt, Instant), Error> {
    let (reply, receipt) = oneshot::channel();
    let submitted = Instant::now();
    let deadline = submitted + Duration::from_secs(8);
    requests
        .enqueue(
            Request {
                permit: None,
                endpoint,
                operation,
                submitted: scope.map_or(submitted, |s| s.started),
                deadline,
                reply,
            },
            scope,
        )
        .map_err(|_| ErrorCode::Busy)?;
    match tokio::time::timeout_at(deadline.into(), receipt).await {
        Ok(Ok(Ok(mut receipt))) => {
            if let Some(settled) = receipt.settled.take() {
                requests.settling(endpoint, settled);
            }
            Ok((receipt, deadline))
        }
        Ok(Ok(Err(CommandError::Busy))) => Err(ErrorCode::Busy.into()),
        _ => Err(ErrorCode::Failure.into()),
    }
}
pub(crate) async fn dispatch(
    requests: &crate::Commands,
    endpoint: u16,
    operation: Operation,
) -> Result<(), Error> {
    submit(requests, endpoint, operation, None)
        .await
        .map(|_| ())
}

/// Nonvolatile settings are read from the device: measurement expiry is not a
/// configuration change, and a reset must not leave a session cache authoritative.
pub(crate) async fn read_startup(
    requests: &crate::Commands,
    path: crate::AttributePath,
    level: bool,
) -> Result<i64, Error> {
    let (receipt, _) = submit(requests, path.0, Operation::ReadStartup { level }, None).await?;
    receipt
        .confirmed
        .into_iter()
        .find_map(|(got, value)| (got == path).then_some(value).flatten())
        .ok_or(ErrorCode::InvalidState.into())
}

/// Scene recall may mark state valid only after the corresponding physical
/// observations have been projected and previous scene validity invalidated.
pub(crate) async fn dispatch_revision_scoped(
    requests: &crate::Commands,
    endpoint: u16,
    operation: Operation,
    projected: &tokio::sync::watch::Sender<u64>,
    permit: &crate::CommandPermit,
) -> Result<Receipt, Error> {
    let mut acknowledgement = projected.subscribe();
    let (receipt, deadline) = submit(requests, endpoint, operation, Some(permit)).await?;
    tokio::time::timeout_at(
        deadline.into(),
        acknowledgement.wait_for(|seen| *seen >= receipt.revision),
    )
    .await
    .map_err(|_| ErrorCode::Failure)?
    .map_err(|_| ErrorCode::InvalidState)?;
    if !permit.valid_for(endpoint) {
        return Err(ErrorCode::Busy.into());
    }
    Ok(receipt)
}

impl<const LIGHTING: bool> power::ClusterAsyncHandler for Power<LIGHTING> {
    const CLUSTER: Cluster<'static> = if LIGHTING {
        power::FULL_CLUSTER.with_features(power::Feature::LIGHTING.bits())
            .with_attrs(with!(required; power::AttributeId::GlobalSceneControl |
                power::AttributeId::OnTime | power::AttributeId::OffWaitTime | power::AttributeId::StartUpOnOff))
            .with_cmds(with!(power::CommandId::Off | power::CommandId::On | power::CommandId::Toggle |
                power::CommandId::OffWithEffect | power::CommandId::OnWithRecallGlobalScene | power::CommandId::OnWithTimedOff))
    } else {
        power::FULL_CLUSTER
            .with_features(0)
            .with_attrs(with!(required))
            .with_cmds(with!(
                power::CommandId::Off | power::CommandId::On | power::CommandId::Toggle
            ))
    };
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn on_off(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        self.view
            .values
            .borrow()
            .get(&crate::model::path(&ctx))
            .map(|v| *v != 0)
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn handle_off(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        dispatch(
            &self.requests,
            ctx.cmd().endpoint_id,
            Operation::Power(PowerCommand::Off),
        )
        .await
    }
    async fn handle_on(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        dispatch(
            &self.requests,
            ctx.cmd().endpoint_id,
            Operation::Power(PowerCommand::On),
        )
        .await
    }
    async fn handle_toggle(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        dispatch(
            &self.requests,
            ctx.cmd().endpoint_id,
            Operation::Power(PowerCommand::Toggle),
        )
        .await
    }
    async fn global_scene_control(&self, ctx: impl ReadContext) -> Result<bool, Error> {
        match self.view.values.borrow().get(&crate::model::path(&ctx)) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
    async fn on_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.timer(ctx, true)
    }
    async fn off_wait_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.timer(ctx, false)
    }
    async fn set_on_time(&self, ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        self.lighting(ctx.attr().endpoint_id, LightingCommand::OnTime(value))
            .await
    }
    async fn set_off_wait_time(&self, ctx: impl WriteContext, value: u16) -> Result<(), Error> {
        self.lighting(ctx.attr().endpoint_id, LightingCommand::OffWaitTime(value))
            .await
    }
    async fn start_up_on_off(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<power::StartUpOnOffEnum>, Error> {
        let value = match read_startup(&self.requests, crate::model::path(&ctx), false).await? {
            0 => Some(power::StartUpOnOffEnum::Off),
            1 => Some(power::StartUpOnOffEnum::On),
            2 => Some(power::StartUpOnOffEnum::Toggle),
            255 => None,
            _ => return Err(ErrorCode::InvalidState.into()),
        };
        Ok(Nullable::new(value))
    }
    async fn set_start_up_on_off(
        &self,
        ctx: impl WriteContext,
        value: Nullable<power::StartUpOnOffEnum>,
    ) -> Result<(), Error> {
        self.lighting(
            ctx.attr().endpoint_id,
            LightingCommand::Startup(value.into_option().map(|value| value as u8)),
        )
        .await
    }
    async fn handle_off_with_effect(
        &self,
        ctx: impl InvokeContext,
        r: power::OffWithEffectRequest<'_>,
    ) -> Result<(), Error> {
        let effect = r.effect_identifier()? as u8;
        let variant = r.effect_variant()?;
        if !matches!((effect, variant), (0, 0..=2) | (1, 0)) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.lighting(
            ctx.cmd().endpoint_id,
            LightingCommand::OffWithEffect { effect, variant },
        )
        .await
    }
    async fn handle_on_with_recall_global_scene(
        &self,
        ctx: impl InvokeContext,
    ) -> Result<(), Error> {
        self.lighting(ctx.cmd().endpoint_id, LightingCommand::RecallGlobalScene)
            .await
    }
    async fn handle_on_with_timed_off(
        &self,
        ctx: impl InvokeContext,
        r: power::OnWithTimedOffRequest<'_>,
    ) -> Result<(), Error> {
        let control = r.on_off_control()?.bits();
        let on_time = r.on_time()?;
        let off_wait_time = r.off_wait_time()?;
        if control > 1 || on_time == u16::MAX || off_wait_time == u16::MAX {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.lighting(
            ctx.cmd().endpoint_id,
            LightingCommand::TimedOff {
                control,
                on_time,
                off_wait_time,
            },
        )
        .await
    }
}
impl<const LIGHTING: bool> Power<LIGHTING> {
    async fn lighting(&self, ep: u16, command: LightingCommand) -> Result<(), Error> {
        if !LIGHTING {
            return Err(ErrorCode::CommandNotFound.into());
        }
        dispatch(&self.requests, ep, Operation::Lighting(command)).await
    }
    fn timer(&self, ctx: impl ReadContext, running_on: bool) -> Result<u16, Error> {
        let path = crate::model::path(&ctx);
        let input = self.input.borrow();
        let sample = input.get(&path).ok_or(ErrorCode::InvalidState)?;
        let age = sample.received.elapsed();
        if age >= self.freshness {
            return Err(ErrorCode::InvalidState.into());
        }
        let ticks = u16::try_from(sample.value.ok_or(ErrorCode::InvalidState)?)
            .map_err(|_| ErrorCode::InvalidState)?;
        let state_sample = input
            .get(&(path.0, 6, 0))
            .filter(|sample| sample.received.elapsed() < self.freshness)
            .ok_or(ErrorCode::InvalidState)?;
        if state_sample.received > sample.received {
            return Err(ErrorCode::InvalidState.into());
        }
        let state = state_sample.value.ok_or(ErrorCode::InvalidState)?;
        if !matches!(state, 0 | 1) {
            return Err(ErrorCode::InvalidState.into());
        }
        // This only represents the observed device timer. Reaching zero never
        // creates an OnOff state change or schedules a host actuator command.
        Ok(if (state == 1) == running_on && ticks != u16::MAX {
            ticks.saturating_sub(u16::try_from(age.as_millis() / 100).unwrap_or(u16::MAX))
        } else {
            ticks
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use tokio::sync::{mpsc, watch};

    #[tokio::test]
    async fn scene_receipt_waits_for_its_projection_without_replaying_command() {
        let (sender, mut backend) = mpsc::channel(1);
        let requests = crate::Commands::new(sender);
        let (projected, _) = watch::channel(1);
        let permit = requests.reserve(2);
        let mut operation = pin!(dispatch_revision_scoped(
            &requests,
            2,
            Operation::Power(PowerCommand::On),
            &projected,
            &permit
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(operation.as_mut().poll(&mut cx).is_pending());
        let request = backend.try_recv().expect("one backend command");
        request
            .reply
            .send(Ok(Receipt {
                revision: 2,
                confirmed: vec![((2, 6, 0), Some(1))],
                settled: None,
            }))
            .expect("receiver alive");
        // Revision 1 belongs to an earlier observation and cannot complete recall.
        assert!(operation.as_mut().poll(&mut cx).is_pending());
        assert!(backend.try_recv().is_err());
        projected.send_replace(2);
        assert!(matches!(
            operation.as_mut().poll(&mut cx),
            Poll::Ready(Ok(Receipt { revision: 2, .. }))
        ));
        assert!(backend.try_recv().is_err());
    }

    #[tokio::test]
    async fn startup_reads_require_exact_command_confirmation() {
        let (sender, mut backend) = mpsc::channel(1);
        let requests = crate::Commands::new(sender);
        for (confirmed, want) in [
            (vec![((2, 6, 0x4003), Some(2))], Some(2)),
            (vec![((3, 6, 0x4003), Some(2))], None),
            (vec![((2, 6, 0x4003), None)], None),
            (vec![], None),
        ] {
            let mut read = pin!(read_startup(&requests, (2, 6, 0x4003), false));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(read.as_mut().poll(&mut cx).is_pending());
            let request = backend.try_recv().unwrap();
            assert!(matches!(
                request.operation,
                Operation::ReadStartup { level: false }
            ));
            request
                .reply
                .send(Ok(Receipt {
                    revision: 1,
                    confirmed,
                    settled: None,
                }))
                .unwrap();
            match read.as_mut().poll(&mut cx) {
                Poll::Ready(result) => assert_eq!(result.ok(), want),
                Poll::Pending => panic!("resolved read must finish"),
            }
        }
    }

    #[tokio::test]
    async fn projection_before_reply_is_not_lost_and_failure_stays_failure() {
        let (sender, mut backend) = mpsc::channel(1);
        let requests = crate::Commands::new(sender);
        let (projected, _) = watch::channel(0);
        for succeeded in [true, false] {
            let permit = requests.reserve(2);
            let mut operation = pin!(dispatch_revision_scoped(
                &requests,
                2,
                Operation::Power(PowerCommand::Off),
                &projected,
                &permit
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(operation.as_mut().poll(&mut cx).is_pending());
            let request = backend.try_recv().expect("backend command");
            projected.send_replace(3);
            request
                .reply
                .send(if succeeded {
                    Ok(Receipt {
                        revision: 2,
                        confirmed: vec![],
                        settled: None,
                    })
                } else {
                    Err(CommandError::Failure)
                })
                .expect("receiver alive");
            match operation.as_mut().poll(&mut cx) {
                Poll::Ready(result) => assert_eq!(result.is_ok(), succeeded),
                Poll::Pending => panic!("already resolved result must be ready"),
            }
        }
    }
}
