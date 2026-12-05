//! Position-aware lift and tilt control for interviewed window coverings.
use crate::{
    model::View,
    power::{Operation, dispatch},
};
use rs_matter::{
    dm::{
        Cluster, InvokeContext, ReadContext, WriteContext, clusters::decl::window_covering as wc,
    },
    error::{Error, ErrorCode},
    tlv::Nullable,
    with,
};
use std::rc::Rc;

/// Standard device types with confirmed position control on their advertised axes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum CoverType {
    RollerShade = 0,
    RollerShade2Motor = 1,
    RollerShadeExterior = 2,
    RollerShadeExterior2Motor = 3,
    Drapery = 4,
    Awning = 5,
    Shutter = 6,
    TiltBlindTiltOnly = 7,
    TiltBlindLiftAndTilt = 8,
    ProjectorScreen = 9,
}
impl CoverType {
    pub fn tilt(self) -> bool {
        matches!(self, Self::Shutter | Self::TiltBlindTiltOnly)
    }
    pub fn combined(self) -> bool {
        self == Self::TiltBlindLiftAndTilt
    }
    pub fn from_zigbee(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::RollerShade,
            1 => Self::RollerShade2Motor,
            2 => Self::RollerShadeExterior,
            3 => Self::RollerShadeExterior2Motor,
            4 => Self::Drapery,
            5 => Self::Awning,
            6 => Self::Shutter,
            7 => Self::TiltBlindTiltOnly,
            8 => Self::TiltBlindLiftAndTilt,
            9 => Self::ProjectorScreen,
            _ => return None,
        })
    }
    fn matter(self) -> wc::Type {
        match self {
            Self::RollerShade => wc::Type::RollerShade,
            Self::RollerShade2Motor => wc::Type::RollerShade2Motor,
            Self::RollerShadeExterior => wc::Type::RollerShadeExterior,
            Self::RollerShadeExterior2Motor => wc::Type::RollerShadeExterior2Motor,
            Self::Shutter => wc::Type::Shutter,
            Self::TiltBlindTiltOnly => wc::Type::TiltBlindTiltOnly,
            Self::TiltBlindLiftAndTilt => wc::Type::TiltBlindLiftAndTilt,
            Self::Drapery => wc::Type::Drapery,
            Self::Awning => wc::Type::Awning,
            Self::ProjectorScreen => wc::Type::ProjectorScreen,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CoverCommand {
    Open,
    Close,
    Stop,
    Position(u16),
    TiltPosition(u16),
    Mode(u8),
}

pub(crate) struct WindowCover<'a, const TILT: bool, const BOTH: bool = false> {
    pub mode_masks: &'a std::collections::BTreeMap<u16, u8>,
    pub kinds: &'a std::collections::BTreeMap<u16, crate::Kind>,
    pub view: Rc<View>,
    pub requests: crate::Commands,
}

impl<const TILT: bool, const BOTH: bool> WindowCover<'_, TILT, BOTH> {
    fn bits(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        let attr = ctx.attr();
        self.view
            .values
            .borrow()
            .get(&(attr.endpoint_id, 0x102, attr.attr_id))
            .copied()
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn send(&self, ep: u16, op: CoverCommand) -> Result<(), Error> {
        dispatch(&self.requests, ep, Operation::Cover(op)).await
    }
}

impl<const TILT: bool, const BOTH: bool> wc::ClusterAsyncHandler for WindowCover<'_, TILT, BOTH> {
    const CLUSTER: Cluster<'static> = if BOTH {
        wc::FULL_CLUSTER
        .with_features(wc::Feature::LIFT.bits() | wc::Feature::POSITION_AWARE_LIFT.bits()
            | wc::Feature::TILT.bits() | wc::Feature::POSITION_AWARE_TILT.bits())
        .with_attrs(with!(required; wc::AttributeId::CurrentPositionLiftPercentage |
            wc::AttributeId::CurrentPositionLiftPercent100ths | wc::AttributeId::TargetPositionLiftPercent100ths |
            wc::AttributeId::CurrentPositionTiltPercentage | wc::AttributeId::CurrentPositionTiltPercent100ths |
            wc::AttributeId::TargetPositionTiltPercent100ths))
        .with_cmds(with!(wc::CommandId::UpOrOpen | wc::CommandId::DownOrClose |
            wc::CommandId::StopMotion | wc::CommandId::GoToLiftPercentage | wc::CommandId::GoToTiltPercentage))
    } else if TILT {
        wc::FULL_CLUSTER
        .with_features(wc::Feature::TILT.bits() | wc::Feature::POSITION_AWARE_TILT.bits())
        .with_attrs(with!(required; wc::AttributeId::CurrentPositionTiltPercentage |
            wc::AttributeId::CurrentPositionTiltPercent100ths | wc::AttributeId::TargetPositionTiltPercent100ths))
        .with_cmds(with!(wc::CommandId::UpOrOpen | wc::CommandId::DownOrClose |
            wc::CommandId::StopMotion | wc::CommandId::GoToTiltPercentage))
    } else {
        wc::FULL_CLUSTER
        .with_features(wc::Feature::LIFT.bits() | wc::Feature::POSITION_AWARE_LIFT.bits())
        .with_attrs(with!(required; wc::AttributeId::CurrentPositionLiftPercentage |
            wc::AttributeId::CurrentPositionLiftPercent100ths | wc::AttributeId::TargetPositionLiftPercent100ths))
        .with_cmds(with!(wc::CommandId::UpOrOpen | wc::CommandId::DownOrClose |
            wc::CommandId::StopMotion | wc::CommandId::GoToLiftPercentage))
    };
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn r#type(&self, ctx: impl ReadContext) -> Result<wc::Type, Error> {
        match self.kinds.get(&ctx.attr().endpoint_id) {
            Some(crate::Kind::PositionAwareCover(kind)) => Ok(kind.matter()),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
    async fn end_product_type(&self, _: impl ReadContext) -> Result<wc::EndProductType, Error> {
        Ok(wc::EndProductType::Unknown)
    }
    async fn config_status(&self, ctx: impl ReadContext) -> Result<wc::ConfigStatus, Error> {
        Ok(wc::ConfigStatus::from_bits_retain(self.bits(ctx)?))
    }
    async fn operational_status(
        &self,
        ctx: impl ReadContext,
    ) -> Result<wc::OperationalStatus, Error> {
        Ok(wc::OperationalStatus::from_bits_retain(self.bits(ctx)?))
    }
    async fn mode(&self, ctx: impl ReadContext) -> Result<wc::Mode, Error> {
        Ok(wc::Mode::from_bits_retain(self.bits(ctx)?))
    }
    async fn set_mode(&self, ctx: impl WriteContext, value: wc::Mode) -> Result<(), Error> {
        if value.bits()
            & !self
                .mode_masks
                .get(&ctx.attr().endpoint_id)
                .copied()
                .unwrap_or(0x0f)
            != 0
        {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.send(ctx.attr().endpoint_id, CoverCommand::Mode(value.bits()))
            .await
    }
    async fn current_position_lift_percentage(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u8>, Error> {
        self.view.read(ctx)
    }
    async fn current_position_lift_percent_100_ths(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        self.view.read(ctx)
    }
    async fn target_position_lift_percent_100_ths(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        self.view.read(ctx)
    }
    async fn current_position_tilt_percentage(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u8>, Error> {
        self.view.read(ctx)
    }
    async fn current_position_tilt_percent_100_ths(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        self.view.read(ctx)
    }
    async fn target_position_tilt_percent_100_ths(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        self.view.read(ctx)
    }
    async fn handle_up_or_open(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.send(ctx.cmd().endpoint_id, CoverCommand::Open).await
    }
    async fn handle_down_or_close(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.send(ctx.cmd().endpoint_id, CoverCommand::Close).await
    }
    async fn handle_stop_motion(&self, ctx: impl InvokeContext) -> Result<(), Error> {
        self.send(ctx.cmd().endpoint_id, CoverCommand::Stop).await
    }
    async fn handle_go_to_lift_percentage(
        &self,
        ctx: impl InvokeContext,
        req: wc::GoToLiftPercentageRequest<'_>,
    ) -> Result<(), Error> {
        if TILT && !BOTH {
            return Err(ErrorCode::CommandNotFound.into());
        }
        let basis_points = req.lift_percent_100_ths_value()?;
        if basis_points > 10000 {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.send(ctx.cmd().endpoint_id, CoverCommand::Position(basis_points))
            .await
    }
    async fn handle_go_to_lift_value(
        &self,
        _: impl InvokeContext,
        _: wc::GoToLiftValueRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_go_to_tilt_value(
        &self,
        _: impl InvokeContext,
        _: wc::GoToTiltValueRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_go_to_tilt_percentage(
        &self,
        ctx: impl InvokeContext,
        req: wc::GoToTiltPercentageRequest<'_>,
    ) -> Result<(), Error> {
        if !TILT && !BOTH {
            return Err(ErrorCode::CommandNotFound.into());
        }
        let basis_points = req.tilt_percent_100_ths_value()?;
        if basis_points > 10000 {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.send(
            ctx.cmd().endpoint_id,
            if BOTH {
                CoverCommand::TiltPosition(basis_points)
            } else {
                CoverCommand::Position(basis_points)
            },
        )
        .await
    }
}
