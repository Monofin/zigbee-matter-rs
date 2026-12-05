//! Matter Level Control on an endpoint that also exposes On/Off.
use crate::{
    model::{View, path},
    power::{Operation, dispatch},
};
use rs_matter::{
    dm::{
        Cluster, InvokeContext, ReadContext, WriteContext, clusters::decl::level_control as level,
    },
    error::{Error, ErrorCode},
    tlv::Nullable,
    with,
};
use std::rc::Rc;

#[derive(Clone, Copy, Debug)]
pub enum LevelAction {
    To {
        level: u8,
        transition: Option<u16>,
    },
    Move {
        mode: u8,
        rate: Option<u8>,
    },
    Step {
        mode: u8,
        size: u8,
        transition: Option<u16>,
    },
    Stop,
}
#[derive(Clone, Copy, Debug)]
pub enum LevelCommand {
    Action {
        action: LevelAction,
        with_on_off: bool,
        mask: u8,
        overrides: u8,
    },
    Options(u8),
    OnLevel(Option<u8>),
    Startup(Option<u8>),
}

pub(crate) struct Level<const STARTUP: bool = false> {
    pub view: Rc<View>,
    pub requests: crate::Commands,
    pub input: tokio::sync::watch::Receiver<crate::Samples>,
    pub freshness: std::time::Duration,
}

pub(crate) fn remaining_time(
    input: &tokio::sync::watch::Receiver<crate::Samples>,
    ctx: impl ReadContext,
    freshness: std::time::Duration,
) -> Result<u16, Error> {
    let samples = input.borrow();
    let sample = samples.get(&path(&ctx)).ok_or(ErrorCode::InvalidState)?;
    let age = sample.received.elapsed();
    if age >= freshness {
        return Err(ErrorCode::InvalidState.into());
    }
    let observed = u16::try_from(sample.value.ok_or(ErrorCode::InvalidState)?)
        .map_err(|_| ErrorCode::InvalidState)?;
    if observed == u16::MAX {
        return Ok(observed);
    }
    let elapsed = u16::try_from(age.as_millis() / 100).unwrap_or(u16::MAX);
    Ok(observed.saturating_sub(elapsed))
}
fn transition(value: Nullable<u16>) -> Result<Option<u16>, Error> {
    let value = value.into_option();
    if value == Some(u16::MAX) {
        return Err(ErrorCode::ConstraintError.into());
    }
    Ok(value)
}
macro_rules! action {
    ($r:ident, to) => {{
        let level = $r.level()?;
        if level == u8::MAX {
            return Err(ErrorCode::ConstraintError.into());
        }
        LevelAction::To {
            level,
            transition: transition($r.transition_time()?)?,
        }
    }};
    ($r:ident, mov) => {{
        let rate = $r.rate()?.into_option();
        if rate == Some(u8::MAX) {
            return Err(ErrorCode::ConstraintError.into());
        }
        LevelAction::Move {
            mode: $r.move_mode()? as u8,
            rate,
        }
    }};
    ($r:ident, step) => {
        LevelAction::Step {
            mode: $r.step_mode()? as u8,
            size: $r.step_size()?,
            transition: transition($r.transition_time()?)?,
        }
    };
    ($r:ident, stop) => {
        LevelAction::Stop
    };
}
macro_rules! handle {
    ($method:ident,$req:ty,$action:ident,$with:expr) => {
        async fn $method(&self, ctx: impl InvokeContext, r: $req) -> Result<(), Error> {
            let op = LevelCommand::Action {
                action: action!(r, $action),
                with_on_off: $with,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            };
            dispatch(&self.requests, ctx.cmd().endpoint_id, Operation::Level(op)).await
        }
    };
}
impl<const STARTUP: bool> level::ClusterAsyncHandler for Level<STARTUP> {
    const CLUSTER: Cluster<'static> = if STARTUP {
        level::FULL_CLUSTER.with_features(level::Feature::ON_OFF.bits()|level::Feature::LIGHTING.bits())
            .with_attrs(with!(required;level::AttributeId::RemainingTime|level::AttributeId::MaxLevel|level::AttributeId::StartUpCurrentLevel))
            .with_cmds(with!(level::CommandId::MoveToLevel|level::CommandId::Move|level::CommandId::Step|level::CommandId::Stop|
                level::CommandId::MoveToLevelWithOnOff|level::CommandId::MoveWithOnOff|level::CommandId::StepWithOnOff|level::CommandId::StopWithOnOff))
    } else {
        level::FULL_CLUSTER.with_features(level::Feature::ON_OFF.bits())
            .with_attrs(with!(required;level::AttributeId::RemainingTime|level::AttributeId::MinLevel|level::AttributeId::MaxLevel))
            .with_cmds(with!(level::CommandId::MoveToLevel|level::CommandId::Move|level::CommandId::Step|level::CommandId::Stop|
                level::CommandId::MoveToLevelWithOnOff|level::CommandId::MoveWithOnOff|level::CommandId::StepWithOnOff|level::CommandId::StopWithOnOff))
    };
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn current_level(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        // ZCL 0xff explicitly invalidates the preceding observation.
        let value = self
            .view
            .read::<u8>(ctx)?
            .into_option()
            .filter(|&v| (1..=254).contains(&v));
        Ok(Nullable::new(value))
    }
    async fn remaining_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        remaining_time(&self.input, ctx, self.freshness)
    }
    async fn min_level(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(1)
    }
    async fn max_level(&self, _ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(254)
    }
    async fn options(&self, ctx: impl ReadContext) -> Result<level::OptionsBitmap, Error> {
        let raw: u8 = self
            .view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState)?;
        Ok(level::OptionsBitmap::from_bits_retain(raw))
    }
    async fn set_options(
        &self,
        ctx: impl WriteContext,
        value: level::OptionsBitmap,
    ) -> Result<(), Error> {
        if value.bits() & !3 != 0 {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(
            &self.requests,
            ctx.attr().endpoint_id,
            Operation::Level(LevelCommand::Options(value.bits())),
        )
        .await
    }
    async fn on_level(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        let values = self.view.values.borrow();
        match values.get(&path(&ctx)) {
            Some(&0) | Some(&255) | None => Ok(Nullable::none()),
            Some(&v) => Ok(Nullable::some(
                u8::try_from(v).map_err(|_| ErrorCode::InvalidState)?,
            )),
        }
    }
    async fn set_on_level(&self, ctx: impl WriteContext, value: Nullable<u8>) -> Result<(), Error> {
        let value = value.into_option();
        if matches!(value, Some(0 | 255)) {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(
            &self.requests,
            ctx.attr().endpoint_id,
            Operation::Level(LevelCommand::OnLevel(value)),
        )
        .await
    }
    async fn start_up_current_level(&self, ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        match crate::power::read_startup(&self.requests, path(&ctx), true).await? {
            255 => Ok(Nullable::none()),
            value => Ok(Nullable::some(
                u8::try_from(value).map_err(|_| ErrorCode::InvalidState)?,
            )),
        }
    }
    async fn set_start_up_current_level(
        &self,
        ctx: impl WriteContext,
        value: Nullable<u8>,
    ) -> Result<(), Error> {
        if !STARTUP {
            return Err(ErrorCode::AttributeNotFound.into());
        }
        let value = value.into_option();
        if value == Some(255) {
            return Err(ErrorCode::ConstraintError.into());
        }
        dispatch(
            &self.requests,
            ctx.attr().endpoint_id,
            Operation::Level(LevelCommand::Startup(value)),
        )
        .await
    }
    handle!(
        handle_move_to_level,
        level::MoveToLevelRequest<'_>,
        to,
        false
    );
    handle!(handle_move, level::MoveRequest<'_>, mov, false);
    handle!(handle_step, level::StepRequest<'_>, step, false);
    handle!(handle_stop, level::StopRequest<'_>, stop, false);
    handle!(
        handle_move_to_level_with_on_off,
        level::MoveToLevelWithOnOffRequest<'_>,
        to,
        true
    );
    handle!(
        handle_move_with_on_off,
        level::MoveWithOnOffRequest<'_>,
        mov,
        true
    );
    handle!(
        handle_step_with_on_off,
        level::StepWithOnOffRequest<'_>,
        step,
        true
    );
    handle!(
        handle_stop_with_on_off,
        level::StopWithOnOffRequest<'_>,
        stop,
        true
    );
    async fn handle_move_to_closest_frequency(
        &self,
        _: impl InvokeContext,
        _: level::MoveToClosestFrequencyRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
}
