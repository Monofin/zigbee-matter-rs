//! Standard colour features selected from the physical endpoint capabilities.
use crate::{
    Kind,
    model::View,
    power::{Operation, dispatch},
};
use rs_matter::{
    dm::{
        Cluster, InvokeContext, ReadContext, WriteContext, clusters::decl::color_control as color,
    },
    error::{Error, ErrorCode},
    tlv::Nullable,
    with,
};
use std::{collections::BTreeMap, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColorLimits {
    pub min_mireds: u16,
    pub max_mireds: u16,
}
/// Only implemented standard features are exposed; proprietary colour modes and
/// optional enhanced-hue/loop features are not implied by ordinary HS support.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ColorFeatures {
    pub hue_saturation: bool,
    #[serde(default)]
    pub enhanced_hue: bool,
    pub xy: bool,
    pub temperature: Option<ColorLimits>,
    #[serde(default)]
    pub startup_temperature: bool,
}
impl From<ColorLimits> for ColorFeatures {
    fn from(value: ColorLimits) -> Self {
        Self {
            hue_saturation: false,
            enhanced_hue: false,
            xy: false,
            temperature: Some(value),
            startup_temperature: true,
        }
    }
}
impl ColorFeatures {
    pub fn bits(self) -> u32 {
        u32::from(self.hue_saturation)
            | (u32::from(self.enhanced_hue) << 1)
            | (u32::from(self.xy) << 3)
            | (u32::from(self.temperature.is_some()) << 4)
    }
}
#[derive(Clone, Copy, Debug)]
pub enum ColorCommand {
    EnhancedHueTo {
        hue: u16,
        direction: u8,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    EnhancedHueMove {
        mode: u8,
        rate: u16,
        mask: u8,
        overrides: u8,
    },
    EnhancedHueStep {
        mode: u8,
        size: u16,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    EnhancedHueSaturation {
        hue: u16,
        saturation: u8,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    HueTo {
        hue: u8,
        direction: u8,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    HueMove {
        mode: u8,
        rate: u8,
        mask: u8,
        overrides: u8,
    },
    HueStep {
        mode: u8,
        size: u8,
        time: u8,
        mask: u8,
        overrides: u8,
    },
    SaturationTo {
        saturation: u8,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    SaturationMove {
        mode: u8,
        rate: u8,
        mask: u8,
        overrides: u8,
    },
    SaturationStep {
        mode: u8,
        size: u8,
        time: u8,
        mask: u8,
        overrides: u8,
    },
    HueSaturation {
        hue: u8,
        saturation: u8,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    XyTo {
        x: u16,
        y: u16,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    XyMove {
        x: i16,
        y: i16,
        mask: u8,
        overrides: u8,
    },
    XyStep {
        x: i16,
        y: i16,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    To {
        mireds: u16,
        time: u16,
        mask: u8,
        overrides: u8,
    },
    Move {
        mode: u8,
        rate: u16,
        min: u16,
        max: u16,
        mask: u8,
        overrides: u8,
    },
    Step {
        mode: u8,
        size: u16,
        time: u16,
        min: u16,
        max: u16,
        mask: u8,
        overrides: u8,
    },
    Stop {
        mask: u8,
        overrides: u8,
    },
    Options(u8),
    Startup(Option<u16>),
}
impl ColorCommand {
    pub fn transition_time(self) -> Option<u16> {
        match self {
            Self::EnhancedHueTo { time, .. }
            | Self::EnhancedHueStep { time, .. }
            | Self::EnhancedHueSaturation { time, .. }
            | Self::To { time, .. }
            | Self::Step { time, .. }
            | Self::HueTo { time, .. }
            | Self::SaturationTo { time, .. }
            | Self::HueSaturation { time, .. }
            | Self::XyTo { time, .. }
            | Self::XyStep { time, .. } => Some(time),
            Self::HueStep { time, .. } | Self::SaturationStep { time, .. } => Some(u16::from(time)),
            _ => None,
        }
    }
    pub fn is_configuration(self) -> bool {
        matches!(self, Self::Options(_) | Self::Startup(_))
    }
}
pub(crate) struct Color<'a> {
    pub view: Rc<View>,
    pub requests: crate::Commands,
    pub kinds: &'a BTreeMap<u16, Kind>,
    pub input: tokio::sync::watch::Receiver<crate::Samples>,
    pub freshness: std::time::Duration,
}
impl Color<'_> {
    fn features(&self, ep: u16) -> Result<ColorFeatures, Error> {
        match self.kinds.get(&ep) {
            Some(Kind::ColorTemperatureLight(limits)) => Ok((*limits).into()),
            Some(Kind::ExtendedColorLight(features)) => Ok(*features),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
    fn limits(&self, ep: u16) -> Result<ColorLimits, Error> {
        self.features(ep)?
            .temperature
            .ok_or(ErrorCode::AttributeNotFound.into())
    }
    async fn command(&self, ep: u16, cmd: ColorCommand) -> Result<(), Error> {
        let features = self.features(ep)?;
        let supported = match cmd {
            ColorCommand::EnhancedHueTo { .. }
            | ColorCommand::EnhancedHueMove { .. }
            | ColorCommand::EnhancedHueStep { .. }
            | ColorCommand::EnhancedHueSaturation { .. } => features.enhanced_hue,
            ColorCommand::HueTo { .. }
            | ColorCommand::HueMove { .. }
            | ColorCommand::HueStep { .. }
            | ColorCommand::SaturationTo { .. }
            | ColorCommand::SaturationMove { .. }
            | ColorCommand::SaturationStep { .. }
            | ColorCommand::HueSaturation { .. } => features.hue_saturation,
            ColorCommand::XyTo { .. }
            | ColorCommand::XyMove { .. }
            | ColorCommand::XyStep { .. } => features.xy,
            ColorCommand::To { .. } | ColorCommand::Move { .. } | ColorCommand::Step { .. } => {
                features.temperature.is_some()
            }
            ColorCommand::Startup(_) => {
                features.temperature.is_some() && features.startup_temperature
            }
            _ => true,
        };
        if !supported {
            return Err(ErrorCode::CommandNotFound.into());
        }
        dispatch(&self.requests, ep, Operation::Color(cmd)).await
    }
}
pub(crate) fn cluster(features: ColorFeatures) -> Cluster<'static> {
    use color::ClusterAsyncHandler;
    let cluster = Color::CLUSTER.with_features(features.bits());
    if features.startup_temperature {
        cluster
    } else {
        cluster.with_attrs(|attr, revision, features| {
            let required: rs_matter::dm::WithAttrs = with!(required);
            attr.id != 0x4010
                && (required(attr, revision, features)
                    || attr.id == 2
                    || features & 1 != 0 && matches!(attr.id, 0 | 1)
                    || features & 2 != 0 && attr.id == 0x4000
                    || features & 8 != 0 && matches!(attr.id, 3 | 4)
                    || features & 16 != 0 && matches!(attr.id, 7 | 0x400b | 0x400c | 0x400d))
        })
    }
}
macro_rules! unsupported{
    ($($method:ident($req:ident)),+$(,)?)=>{$(
        async fn $method(&self,_:impl InvokeContext,_:color::$req<'_>)->Result<(),Error>{Err(ErrorCode::CommandNotFound.into())}
    )+};
}
impl color::ClusterAsyncHandler for Color<'_> {
    const CLUSTER: Cluster<'static> = color::FULL_CLUSTER
        .with_features(16)
        .with_attrs(|attr, revision, features| {
            let required: rs_matter::dm::WithAttrs = with!(required);
            required(attr, revision, features)
                || attr.id == 2
                || features & 1 != 0 && matches!(attr.id, 0 | 1)
                || features & 2 != 0 && attr.id == 0x4000
                || features & 8 != 0 && matches!(attr.id, 3 | 4)
                || features & 16 != 0 && matches!(attr.id, 7 | 0x400b | 0x400c | 0x400d | 0x4010)
        })
        .with_cmds(|cmd, _, features| match cmd.id {
            0..=6 => features & 1 != 0,
            0x40..=0x43 => features & 2 != 0,
            7..=9 => features & 8 != 0,
            10 | 0x4b | 0x4c => features & 16 != 0,
            0x47 => true,
            _ => false,
        });
    fn dataver(&self) -> u32 {
        self.view.measurement_version.get()
    }
    fn dataver_changed(&self) {
        self.view.measurement_version.changed();
    }
    async fn remaining_time(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        let remaining = crate::level::remaining_time(&self.input, ctx, self.freshness)?;
        if remaining == u16::MAX {
            return Err(ErrorCode::InvalidState.into());
        }
        Ok(remaining)
    }
    async fn color_temperature_mireds(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn current_hue(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        self.view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn enhanced_current_hue(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn current_saturation(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        self.view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn current_x(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn current_y(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        self.view
            .read(ctx)?
            .into_option()
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn color_mode(&self, ctx: impl ReadContext) -> Result<color::ColorModeEnum, Error> {
        if self.features(ctx.attr().endpoint_id)?.bits() == 16 {
            return Ok(color::ColorModeEnum::ColorTemperatureMireds);
        }
        match self.view.read::<u8>(ctx)?.into_option() {
            Some(0) => Ok(color::ColorModeEnum::CurrentHueAndCurrentSaturation),
            Some(1) => Ok(color::ColorModeEnum::CurrentXAndCurrentY),
            Some(2) => Ok(color::ColorModeEnum::ColorTemperatureMireds),
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
    async fn enhanced_color_mode(
        &self,
        ctx: impl ReadContext,
    ) -> Result<color::EnhancedColorModeEnum, Error> {
        let features = self.features(ctx.attr().endpoint_id)?;
        if features.bits() == 16 {
            return Ok(color::EnhancedColorModeEnum::ColorTemperatureMireds);
        }
        match self.view.read::<u8>(ctx)?.into_option() {
            Some(0) => Ok(color::EnhancedColorModeEnum::CurrentHueAndCurrentSaturation),
            Some(1) => Ok(color::EnhancedColorModeEnum::CurrentXAndCurrentY),
            Some(2) => Ok(color::EnhancedColorModeEnum::ColorTemperatureMireds),
            Some(3) if features.enhanced_hue => {
                Ok(color::EnhancedColorModeEnum::EnhancedCurrentHueAndCurrentSaturation)
            }
            _ => Err(ErrorCode::InvalidState.into()),
        }
    }
    async fn color_capabilities(
        &self,
        ctx: impl ReadContext,
    ) -> Result<color::ColorCapabilitiesBitmap, Error> {
        Ok(color::ColorCapabilitiesBitmap::from_bits_retain(
            self.features(ctx.attr().endpoint_id)?.bits() as u16,
        ))
    }
    async fn number_of_primaries(&self, _ctx: impl ReadContext) -> Result<Nullable<u8>, Error> {
        Ok(Nullable::none())
    }
    async fn color_temp_physical_min_mireds(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        Ok(self.limits(ctx.attr().endpoint_id)?.min_mireds)
    }
    async fn color_temp_physical_max_mireds(&self, ctx: impl ReadContext) -> Result<u16, Error> {
        Ok(self.limits(ctx.attr().endpoint_id)?.max_mireds)
    }
    async fn couple_color_temp_to_level_min_mireds(
        &self,
        ctx: impl ReadContext,
    ) -> Result<u16, Error> {
        let limits = self.limits(ctx.attr().endpoint_id)?;
        // A lamp without a physical coupling floor couples from its minimum.
        Ok(self
            .view
            .read::<u16>(ctx)
            .ok()
            .and_then(|v| v.into_option())
            .filter(|v| (limits.min_mireds..=limits.max_mireds).contains(v))
            .unwrap_or(limits.min_mireds))
    }
    async fn options(&self, ctx: impl ReadContext) -> Result<color::OptionsBitmap, Error> {
        Ok(color::OptionsBitmap::from_bits_retain(
            self.view
                .read(ctx)?
                .into_option()
                .ok_or(ErrorCode::InvalidState)?,
        ))
    }
    async fn set_options(
        &self,
        ctx: impl WriteContext,
        v: color::OptionsBitmap,
    ) -> Result<(), Error> {
        if v.bits() & !1 != 0 {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(ctx.attr().endpoint_id, ColorCommand::Options(v.bits()))
            .await
    }
    async fn start_up_color_temperature_mireds(
        &self,
        ctx: impl ReadContext,
    ) -> Result<Nullable<u16>, Error> {
        startup_setting(self.view.read::<u16>(ctx)?.into_option())
    }
    async fn set_start_up_color_temperature_mireds(
        &self,
        ctx: impl WriteContext,
        v: Nullable<u16>,
    ) -> Result<(), Error> {
        let ep = ctx.attr().endpoint_id;
        let limits = self.limits(ep)?;
        let v = v.into_option();
        if v.is_some_and(|v| !(limits.min_mireds..=limits.max_mireds).contains(&v)) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(ep, ColorCommand::Startup(v)).await
    }
    async fn handle_move_to_color_temperature(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveToColorTemperatureRequest<'_>,
    ) -> Result<(), Error> {
        let ep = ctx.cmd().endpoint_id;
        let mireds = r.color_temperature_mireds()?;
        if mireds > 0xfeff {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ep,
            ColorCommand::To {
                mireds,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_color_temperature(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveColorTemperatureRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::Move {
                mode: r.move_mode()? as _,
                rate: r.rate()?,
                min: r.color_temperature_minimum_mireds()?,
                max: r.color_temperature_maximum_mireds()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_step_color_temperature(
        &self,
        ctx: impl InvokeContext,
        r: color::StepColorTemperatureRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::Step {
                mode: r.step_mode()? as _,
                size: r.step_size()?,
                time: r.transition_time()?,
                min: r.color_temperature_minimum_mireds()?,
                max: r.color_temperature_maximum_mireds()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_stop_move_step(
        &self,
        ctx: impl InvokeContext,
        r: color::StopMoveStepRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::Stop {
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_to_hue(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveToHueRequest<'_>,
    ) -> Result<(), Error> {
        if !(r.hue()? < 255) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::HueTo {
                hue: r.hue()?,
                direction: r.direction()? as u8,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_hue(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveHueRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::HueMove {
                mode: r.move_mode()? as u8,
                rate: r.rate()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_step_hue(
        &self,
        ctx: impl InvokeContext,
        r: color::StepHueRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::HueStep {
                mode: r.step_mode()? as u8,
                size: r.step_size()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_to_saturation(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveToSaturationRequest<'_>,
    ) -> Result<(), Error> {
        if !(r.saturation()? < 255) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::SaturationTo {
                saturation: r.saturation()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_saturation(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveSaturationRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::SaturationMove {
                mode: r.move_mode()? as u8,
                rate: r.rate()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_step_saturation(
        &self,
        ctx: impl InvokeContext,
        r: color::StepSaturationRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::SaturationStep {
                mode: r.step_mode()? as u8,
                size: r.step_size()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_to_hue_and_saturation(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveToHueAndSaturationRequest<'_>,
    ) -> Result<(), Error> {
        if !(r.hue()? < 255 && r.saturation()? < 255) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::HueSaturation {
                hue: r.hue()?,
                saturation: r.saturation()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_to_color(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveToColorRequest<'_>,
    ) -> Result<(), Error> {
        if !(r.color_x()? <= 0xfeff && r.color_y()? <= 0xfeff) {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::XyTo {
                x: r.color_x()?,
                y: r.color_y()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_move_color(
        &self,
        ctx: impl InvokeContext,
        r: color::MoveColorRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::XyMove {
                x: r.rate_x()?,
                y: r.rate_y()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_step_color(
        &self,
        ctx: impl InvokeContext,
        r: color::StepColorRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::XyStep {
                x: r.step_x()?,
                y: r.step_y()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_enhanced_move_to_hue(
        &self,
        ctx: impl InvokeContext,
        r: color::EnhancedMoveToHueRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::EnhancedHueTo {
                hue: r.enhanced_hue()?,
                direction: r.direction()? as u8,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_enhanced_move_hue(
        &self,
        ctx: impl InvokeContext,
        r: color::EnhancedMoveHueRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::EnhancedHueMove {
                mode: r.move_mode()? as u8,
                rate: r.rate()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_enhanced_step_hue(
        &self,
        ctx: impl InvokeContext,
        r: color::EnhancedStepHueRequest<'_>,
    ) -> Result<(), Error> {
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::EnhancedHueStep {
                mode: r.step_mode()? as u8,
                size: r.step_size()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    async fn handle_enhanced_move_to_hue_and_saturation(
        &self,
        ctx: impl InvokeContext,
        r: color::EnhancedMoveToHueAndSaturationRequest<'_>,
    ) -> Result<(), Error> {
        if r.saturation()? == 255 {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ctx.cmd().endpoint_id,
            ColorCommand::EnhancedHueSaturation {
                hue: r.enhanced_hue()?,
                saturation: r.saturation()?,
                time: r.transition_time()?,
                mask: r.options_mask()?.bits(),
                overrides: r.options_override()?.bits(),
            },
        )
        .await
    }
    unsupported!(handle_color_loop_set(ColorLoopSetRequest));
}

fn startup_setting(value: Option<u16>) -> Result<Nullable<u16>, Error> {
    match value {
        Some(u16::MAX) => Ok(Nullable::none()),
        Some(value) => Ok(Nullable::some(value)),
        None => Err(ErrorCode::InvalidState.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_unknown_is_not_the_confirmed_restore_previous_setting() {
        assert!(startup_setting(None).is_err());
        assert_eq!(startup_setting(Some(u16::MAX)).unwrap().into_option(), None);
        assert_eq!(startup_setting(Some(250)).unwrap().into_option(), Some(250));
    }
    #[test]
    fn enhanced_hue_metadata_is_selected_only_with_physical_evidence() {
        let features = ColorFeatures {
            hue_saturation: true,
            enhanced_hue: true,
            xy: true,
            temperature: None,
            startup_temperature: false,
        };
        let metadata = cluster(features);
        assert_eq!(metadata.feature_map, 11);
        let attrs: Vec<_> = metadata.attributes().map(|a| a.id).collect();
        assert!(attrs.contains(&0x4000));
        let commands: Vec<_> = metadata.commands().map(|c| c.id).collect();
        for id in 0x40..=0x43 {
            assert!(commands.contains(&id));
        }
        assert!(!commands.contains(&0x44));
    }
    #[test]
    fn metadata_contains_only_the_selected_colour_features() {
        for (hs, xy, ct, startup) in [
            (true, false, false, false),
            (false, true, false, false),
            (true, true, true, false),
            (true, true, true, true),
        ] {
            let features = ColorFeatures {
                hue_saturation: hs,
                enhanced_hue: false,
                xy,
                temperature: ct.then_some(ColorLimits {
                    min_mireds: 153,
                    max_mireds: 500,
                }),
                startup_temperature: startup,
            };
            let metadata = cluster(features);
            let attrs: Vec<_> = metadata.attributes().map(|attr| attr.id).collect();
            let commands: Vec<_> = metadata.commands().map(|cmd| cmd.id).collect();
            assert_eq!(attrs.contains(&0), hs);
            assert_eq!(attrs.contains(&1), hs);
            assert_eq!(attrs.contains(&3), xy);
            assert_eq!(attrs.contains(&4), xy);
            assert_eq!(attrs.contains(&7), ct);
            assert_eq!(attrs.contains(&0x400d), ct);
            assert_eq!(attrs.contains(&0x4010), startup);
            for id in 0..=6 {
                assert_eq!(commands.contains(&id), hs);
            }
            for id in 7..=9 {
                assert_eq!(commands.contains(&id), xy);
            }
            for id in [10, 0x4b, 0x4c] {
                assert_eq!(commands.contains(&id), ct);
            }
            assert!(commands.contains(&0x47));
            assert!(!commands.iter().any(|id| (0x40..=0x44).contains(id)));
        }
    }
}
