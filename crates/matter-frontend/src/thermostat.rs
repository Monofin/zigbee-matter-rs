//! Evidence-gated standard thermostats. The physical controller owns its modes,
//! setpoints and occupancy; every mutation requires fresh device confirmation.
use crate::{Kind, Operation, Samples, power::dispatch};
use rs_matter::{
    dm::{
        Attribute, Cluster, Dataver, HandlerContext, InvokeContext, ReadContext, WriteContext,
        clusters::decl::thermostat as th,
    },
    error::{Error, ErrorCode},
    tlv::{Nullable, TLVBuilderParent},
    with,
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeatLimits {
    pub minimum: i16,
    pub maximum: i16,
}
impl HeatLimits {
    pub fn valid(self) -> bool {
        self.minimum >= -27315 && self.minimum <= self.maximum
    }
    pub fn contains(self, value: i16) -> bool {
        self.valid() && (self.minimum..=self.maximum).contains(&value)
    }
}
/// Supported calibration offsets in tenths of a degree Celsius. The backend
/// supplies its physical limits within Matter's SignedTemperature range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CalibrationRange {
    pub minimum: i16,
    pub maximum: i16,
}
impl CalibrationRange {
    pub fn valid(self) -> bool {
        self.minimum >= -127 && self.maximum <= 127 && self.minimum <= self.maximum
    }
    pub fn contains(self, value: i16) -> bool {
        self.valid() && (self.minimum..=self.maximum).contains(&value)
    }
}
/// Capabilities are established by a completed standard-cluster interview.
/// Optional attributes stay absent unless the physical endpoint supplies them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThermostatCapabilities {
    pub control_sequence: u8,
    pub heating: Option<HeatLimits>,
    pub cooling: Option<HeatLimits>,
    #[serde(default)]
    pub occupancy: bool,
    #[serde(default)]
    pub auto_mode: bool,
    #[serde(default)]
    pub calibration: Option<CalibrationRange>,
    #[serde(default)]
    pub running_mode: bool,
    #[serde(default)]
    pub running_state: bool,
    #[serde(default)]
    pub heating_demand: bool,
    #[serde(default)]
    pub cooling_demand: bool,
}
impl From<HeatLimits> for ThermostatCapabilities {
    fn from(limits: HeatLimits) -> Self {
        Self {
            control_sequence: 2,
            heating: Some(limits),
            cooling: None,
            occupancy: false,
            auto_mode: false,
            calibration: None,
            running_mode: false,
            running_state: false,
            heating_demand: false,
            cooling_demand: false,
        }
    }
}
impl ThermostatCapabilities {
    pub fn from_kind(kind: Kind) -> Option<Self> {
        match kind {
            Kind::HeatThermostat(limits) => Some(limits.into()),
            Kind::Thermostat(capabilities) => Some(capabilities),
            _ => None,
        }
    }
    pub fn valid(self) -> bool {
        self.control_sequence <= 5
            && self.heating.is_some() == (self.control_sequence >= 2)
            && self.cooling.is_some() == matches!(self.control_sequence, 0 | 1 | 4 | 5)
            && self.heating.is_none_or(HeatLimits::valid)
            && self.cooling.is_none_or(HeatLimits::valid)
            && self.calibration.is_none_or(CalibrationRange::valid)
            && (!self.auto_mode || (self.heating.is_some() && self.cooling.is_some()))
            && (!self.running_mode || self.auto_mode)
            && (!self.heating_demand || self.heating.is_some())
            && (!self.cooling_demand || self.cooling.is_some())
    }
    pub fn valid_mode(self, mode: i16) -> bool {
        match mode {
            0 => true,
            1 => self.auto_mode,
            3 => self.cooling.is_some(),
            4 => self.heating.is_some(),
            _ => false,
        }
    }
    pub fn supports(self, attr: u16) -> bool {
        match attr {
            0 | 0x1b | 0x1c => true,
            2 => self.occupancy,
            3 | 4 | 0x12 | 0x15 | 0x16 => self.heating.is_some(),
            5 | 6 | 0x11 | 0x17 | 0x18 => self.cooling.is_some(),
            7 => self.cooling_demand,
            8 => self.heating_demand,
            0x10 => self.calibration.is_some(),
            0x13 => self.occupancy && self.cooling.is_some(),
            0x14 => self.occupancy && self.heating.is_some(),
            0x19 => self.auto_mode,
            0x1e => self.running_mode,
            0x29 => self.running_state,
            _ => false,
        }
    }
    pub fn features(self) -> u32 {
        u32::from(self.heating.is_some())
            | (u32::from(self.cooling.is_some()) << 1)
            | (u32::from(self.occupancy) << 2)
            | (u32::from(self.auto_mode) << 5)
    }
    pub fn attributes(self) -> Vec<Attribute> {
        th::FULL_CLUSTER
            .attributes
            .iter()
            .filter(|a| a.id >= 0xfff8 || u16::try_from(a.id).is_ok_and(|id| self.supports(id)))
            .cloned()
            .collect()
    }
    pub fn metadata(self, attributes: &[Attribute]) -> Cluster<'_> {
        Cluster {
            attributes,
            ..th::FULL_CLUSTER
                .with_features(self.features())
                .with_attrs(|_, _, _| true)
                .with_cmds(with!(th::CommandId::SetpointRaiseLower))
                .with_events(with!())
        }
    }
    /// Wire and Matter use the same centidegrees, deci-degree calibration and
    /// percentage demand. Null/unknown sentinels never become a plausible value.
    pub fn valid_value(self, attr: u16, value: i16) -> bool {
        if !self.supports(attr) {
            return false;
        }
        match attr {
            0 => value >= -27315,
            2 => matches!(value, 0 | 1),
            3 | 4 | 0x12 | 0x14 | 0x15 | 0x16 => self.heating.is_some_and(|l| l.contains(value)),
            5 | 6 | 0x11 | 0x13 | 0x17 | 0x18 => self.cooling.is_some_and(|l| l.contains(value)),
            7 | 8 => (0..=100).contains(&value),
            0x10 => self.calibration.is_some_and(|range| range.contains(value)),
            // Matter 1.4.2 §4.3.9: SignedTemperature, 0..12.7 °C.
            // The older 0..2.5 °C ceiling was removed at cluster revision 8.
            0x19 => (0..=127).contains(&value),
            0x1b => value == i16::from(self.control_sequence),
            0x1c => self.valid_mode(value),
            0x1e => matches!(value, 0 | 3 | 4) && self.valid_mode(value),
            0x29 => {
                value >= 0
                    && value & !0x7f == 0
                    && (self.heating.is_some() || value & 0x09 == 0)
                    && (self.cooling.is_some() || value & 0x12 == 0)
            }
            _ => false,
        }
    }
    /// Validate a coherent snapshot before a write. Both occupied and unoccupied
    /// setpoints obey their user limits and the heat/cool separation.
    pub fn valid_state(self, values: &BTreeMap<u16, i16>) -> bool {
        if !self.valid()
            || values.get(&0x1b) != Some(&i16::from(self.control_sequence))
            || !values.get(&0x1c).is_some_and(|v| self.valid_mode(*v))
        {
            return false;
        }
        for (limits, abs_min, abs_max, min, max, occupied, unoccupied) in [
            (self.heating, 3, 4, 0x15, 0x16, 0x12, 0x14),
            (self.cooling, 5, 6, 0x17, 0x18, 0x11, 0x13),
        ] {
            let Some(limits) = limits else {
                continue;
            };
            if values.get(&abs_min) != Some(&limits.minimum)
                || values.get(&abs_max) != Some(&limits.maximum)
            {
                return false;
            }
            let (Some(&lo), Some(&hi), Some(&point)) =
                (values.get(&min), values.get(&max), values.get(&occupied))
            else {
                return false;
            };
            if !limits.contains(lo)
                || !limits.contains(hi)
                || lo > hi
                || !(lo..=hi).contains(&point)
            {
                return false;
            }
            if self.occupancy
                && !values
                    .get(&unoccupied)
                    .is_some_and(|v| (lo..=hi).contains(v))
            {
                return false;
            }
        }
        if self.occupancy && !values.get(&2).is_some_and(|v| matches!(v, 0 | 1)) {
            return false;
        }
        if self.auto_mode {
            let Some(&band) = values.get(&0x19).filter(|v| self.valid_value(0x19, **v)) else {
                return false;
            };
            for (heat, cool) in [(0x12, 0x11), (0x14, 0x13)] {
                if heat == 0x14 && !self.occupancy {
                    continue;
                }
                if !matches!((values.get(&heat),values.get(&cool)), (Some(h),Some(c)) if i32::from(*c)-i32::from(*h)>=i32::from(band)*10)
                {
                    return false;
                }
            }
            for (heat, cool) in [(3, 5), (4, 6), (0x15, 0x17), (0x16, 0x18)] {
                if !matches!((values.get(&heat),values.get(&cool)), (Some(h),Some(c)) if i32::from(*c)-i32::from(*h)>=i32::from(band)*10)
                {
                    return false;
                }
            }
        }
        true
    }
    pub fn writable(self, attr: u16) -> bool {
        self.supports(attr) && matches!(attr, 0x10..=0x18 | 0x1c)
    }
    /// Matter 1.4.2 §4.3.9.12–20: a legal setpoint write moves the opposite
    /// setpoint when necessary; a user-limit write minimally adjusts setpoints.
    /// Return individually safe steps without assuming backend atomic-write
    /// support. Every step still requires physical readback.
    pub fn write_plan(
        self,
        before: &BTreeMap<u16, i16>,
        attribute: u16,
        value: i16,
    ) -> Option<Vec<(u16, i16)>> {
        if !self.writable(attribute) || !self.valid_state(before) {
            return None;
        }
        if attribute == 0x10 && !(-127..=127).contains(&value) {
            return None;
        }
        let value = if attribute == 0x10 {
            let range = self.calibration?;
            value.clamp(range.minimum, range.maximum)
        } else {
            value
        };
        if !self.valid_value(attribute, value) {
            return None;
        }
        let mut after = before.clone();
        after.insert(attribute, value);
        let band = if self.auto_mode {
            i32::from(*before.get(&0x19)?) * 10
        } else {
            0
        };
        if matches!(attribute, 0x15..=0x18) {
            for (lo, hi, occupied, unoccupied, enabled) in [
                (0x15, 0x16, 0x12, 0x14, self.heating.is_some()),
                (0x17, 0x18, 0x11, 0x13, self.cooling.is_some()),
            ] {
                if !enabled {
                    continue;
                }
                let (lo, hi) = (*after.get(&lo)?, *after.get(&hi)?);
                if lo > hi {
                    return None;
                }
                for point in [occupied, unoccupied] {
                    if point == unoccupied && !self.occupancy {
                        continue;
                    }
                    after.insert(point, (*after.get(&point)?).clamp(lo, hi));
                }
            }
        }
        if self.auto_mode {
            for (heat, cool) in [(0x12, 0x11), (0x14, 0x13)] {
                if heat == 0x14 && !self.occupancy {
                    continue;
                }
                let (h, c) = (i32::from(*after.get(&heat)?), i32::from(*after.get(&cool)?));
                if c - h < band {
                    if attribute == heat || attribute == 0x15 {
                        after.insert(cool, i16::try_from(h + band).ok()?);
                    } else if attribute == cool || attribute == 0x18 {
                        after.insert(heat, i16::try_from(c - band).ok()?);
                    }
                }
            }
        }
        if !self.valid_state(&after) {
            return None;
        }
        let mut remaining: Vec<_> = after
            .iter()
            .filter(|(id, value)| before.get(*id) != Some(*value))
            .map(|(id, value)| (*id, *value))
            .collect();
        let mut current = before.clone();
        let mut plan = Vec::new();
        while !remaining.is_empty() {
            let index = remaining.iter().position(|(id, value)| {
                let mut step = current.clone();
                step.insert(*id, *value);
                self.valid_state(&step)
            })?;
            let step = remaining.remove(index);
            current.insert(step.0, step.1);
            plan.push(step);
        }
        Some(plan)
    }
}
#[derive(Clone, Copy, Debug)]
pub enum HeatCommand {
    Mode(u8),
    Setpoint(i16),
    Raise(i8),
    Attribute { attribute: u16, value: i16 },
    RaiseMode { mode: u8, amount: i8 },
}
pub(crate) struct Thermostat<'a> {
    pub kinds: &'a BTreeMap<u16, Kind>,
    pub input: watch::Receiver<Samples>,
    pub requests: crate::Commands,
    pub freshness: Duration,
    pub version: Dataver,
}
impl Thermostat<'_> {
    fn capabilities(&self, ep: u16) -> Result<ThermostatCapabilities, Error> {
        self.kinds
            .get(&ep)
            .copied()
            .and_then(ThermostatCapabilities::from_kind)
            .ok_or(ErrorCode::InvalidState.into())
    }
    fn observed(&self, ep: u16, attr: u32) -> Option<i16> {
        let cap = self.capabilities(ep).ok()?;
        let path = (ep, 0x201, attr);
        crate::validity::value(
            path,
            &self.input.borrow(),
            self.kinds,
            Instant::now(),
            self.freshness,
        )
        .and_then(|v| i16::try_from(v).ok())
        .filter(|v| cap.valid_value(attr as u16, *v))
    }
    fn value(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        self.observed(ctx.attr().endpoint_id, ctx.attr().attr_id)
            .ok_or(ErrorCode::InvalidState.into())
    }
    async fn command(&self, ep: u16, command: HeatCommand) -> Result<(), Error> {
        dispatch(&self.requests, ep, Operation::Heat(command)).await
    }
    async fn write(&self, ctx: impl WriteContext, value: i16) -> Result<(), Error> {
        let ep = ctx.attr().endpoint_id;
        let attr = ctx.attr().attr_id as u16;
        let cap = self.capabilities(ep)?;
        if !cap.writable(attr)
            || (attr != 0x10 && !cap.valid_value(attr, value))
            || (attr == 0x10 && !(-127..=127).contains(&value))
        {
            return Err(ErrorCode::ConstraintError.into());
        }
        let mut state = BTreeMap::new();
        for attr in 0..=0x29 {
            if let Some(value) = self.observed(ep, attr) {
                state.insert(attr as u16, value);
            }
        }
        // Bounds are immutable capabilities, so their evidence survives ordinary state expiry.
        if let Some(l) = cap.heating {
            state.insert(3, l.minimum);
            state.insert(4, l.maximum);
        }
        if let Some(l) = cap.cooling {
            state.insert(5, l.minimum);
            state.insert(6, l.maximum);
        }
        state.insert(0x1b, i16::from(cap.control_sequence));
        if !cap.valid_state(&state) {
            return Err(ErrorCode::InvalidState.into());
        }
        if cap.write_plan(&state, attr, value).is_none() {
            return Err(ErrorCode::ConstraintError.into());
        }
        self.command(
            ep,
            HeatCommand::Attribute {
                attribute: attr,
                value,
            },
        )
        .await
    }
}
impl th::ClusterAsyncHandler for Thermostat<'_> {
    const CLUSTER: Cluster<'static> = th::FULL_CLUSTER
        .with_features(1)
        .with_attrs(with!(required; th::AttributeId::OccupiedHeatingSetpoint |
            th::AttributeId::AbsMinHeatSetpointLimit | th::AttributeId::AbsMaxHeatSetpointLimit))
        .with_cmds(with!(th::CommandId::SetpointRaiseLower))
        .with_events(with!());
    fn dataver(&self) -> u32 {
        self.version.get()
    }
    fn dataver_changed(&self) {
        self.version.changed();
    }
    async fn local_temperature(&self, ctx: impl ReadContext) -> Result<Nullable<i16>, Error> {
        Ok(Nullable::new(self.observed(ctx.attr().endpoint_id, 0)))
    }
    async fn occupancy(&self, ctx: impl ReadContext) -> Result<th::OccupancyBitmap, Error> {
        Ok(th::OccupancyBitmap::from_bits_retain(self.value(ctx)? as u8))
    }
    async fn control_sequence_of_operation(
        &self,
        ctx: impl ReadContext,
    ) -> Result<th::ControlSequenceOfOperationEnum, Error> {
        Ok(
            match self.capabilities(ctx.attr().endpoint_id)?.control_sequence {
                0 => th::ControlSequenceOfOperationEnum::CoolingOnly,
                1 => th::ControlSequenceOfOperationEnum::CoolingWithReheat,
                2 => th::ControlSequenceOfOperationEnum::HeatingOnly,
                3 => th::ControlSequenceOfOperationEnum::HeatingWithReheat,
                4 => th::ControlSequenceOfOperationEnum::CoolingAndHeating,
                5 => th::ControlSequenceOfOperationEnum::CoolingAndHeatingWithReheat,
                _ => return Err(ErrorCode::InvalidState.into()),
            },
        )
    }
    async fn set_control_sequence_of_operation(
        &self,
        _ctx: impl WriteContext,
        _value: th::ControlSequenceOfOperationEnum,
    ) -> Result<(), Error> {
        // Matter requires writes to this capability declaration to be ignored.
        Ok(())
    }
    async fn system_mode(&self, ctx: impl ReadContext) -> Result<th::SystemModeEnum, Error> {
        Ok(match self.value(ctx)? {
            0 => th::SystemModeEnum::Off,
            1 => th::SystemModeEnum::Auto,
            3 => th::SystemModeEnum::Cool,
            4 => th::SystemModeEnum::Heat,
            _ => return Err(ErrorCode::InvalidState.into()),
        })
    }
    async fn set_system_mode(
        &self,
        ctx: impl WriteContext,
        value: th::SystemModeEnum,
    ) -> Result<(), Error> {
        self.write(ctx, value as i16).await
    }
    async fn thermostat_running_mode(
        &self,
        ctx: impl ReadContext,
    ) -> Result<th::ThermostatRunningModeEnum, Error> {
        Ok(match self.value(ctx)? {
            0 => th::ThermostatRunningModeEnum::Off,
            3 => th::ThermostatRunningModeEnum::Cool,
            4 => th::ThermostatRunningModeEnum::Heat,
            _ => return Err(ErrorCode::InvalidState.into()),
        })
    }
    async fn thermostat_running_state(
        &self,
        ctx: impl ReadContext,
    ) -> Result<th::RelayStateBitmap, Error> {
        Ok(th::RelayStateBitmap::from_bits_retain(
            self.value(ctx)? as u16
        ))
    }
    async fn occupied_cooling_setpoint(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_occupied_cooling_setpoint(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn occupied_heating_setpoint(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_occupied_heating_setpoint(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn unoccupied_cooling_setpoint(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_unoccupied_cooling_setpoint(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn unoccupied_heating_setpoint(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_unoccupied_heating_setpoint(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn min_heat_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_min_heat_setpoint_limit(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn max_heat_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_max_heat_setpoint_limit(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn min_cool_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_min_cool_setpoint_limit(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn max_cool_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self.value(ctx)? as i16)
    }
    async fn set_max_cool_setpoint_limit(
        &self,
        ctx: impl WriteContext,
        value: i16,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn min_setpoint_dead_band(&self, ctx: impl ReadContext) -> Result<i8, Error> {
        Ok(self.value(ctx)? as i8)
    }
    async fn set_min_setpoint_dead_band(
        &self,
        _ctx: impl WriteContext,
        _value: i8,
    ) -> Result<(), Error> {
        // The physical thermostat owns its deadband. Matter requires a no-op.
        Ok(())
    }
    async fn local_temperature_calibration(&self, ctx: impl ReadContext) -> Result<i8, Error> {
        Ok(self.value(ctx)? as i8)
    }
    async fn set_local_temperature_calibration(
        &self,
        ctx: impl WriteContext,
        value: i8,
    ) -> Result<(), Error> {
        self.write(ctx, i16::from(value)).await
    }
    async fn pi_cooling_demand(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.value(ctx)? as u8)
    }
    async fn pi_heating_demand(&self, ctx: impl ReadContext) -> Result<u8, Error> {
        Ok(self.value(ctx)? as u8)
    }
    async fn abs_min_heat_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self
            .capabilities(ctx.attr().endpoint_id)?
            .heating
            .ok_or(ErrorCode::AttributeNotFound)?
            .minimum)
    }
    async fn abs_max_heat_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self
            .capabilities(ctx.attr().endpoint_id)?
            .heating
            .ok_or(ErrorCode::AttributeNotFound)?
            .maximum)
    }
    async fn abs_min_cool_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self
            .capabilities(ctx.attr().endpoint_id)?
            .cooling
            .ok_or(ErrorCode::AttributeNotFound)?
            .minimum)
    }
    async fn abs_max_cool_setpoint_limit(&self, ctx: impl ReadContext) -> Result<i16, Error> {
        Ok(self
            .capabilities(ctx.attr().endpoint_id)?
            .cooling
            .ok_or(ErrorCode::AttributeNotFound)?
            .maximum)
    }
    async fn handle_setpoint_raise_lower(
        &self,
        ctx: impl InvokeContext,
        req: th::SetpointRaiseLowerRequest<'_>,
    ) -> Result<(), Error> {
        let cap = self.capabilities(ctx.cmd().endpoint_id)?;
        let mode = req.mode()? as u8;
        if (mode == 0 && cap.heating.is_none()) || (mode == 1 && cap.cooling.is_none()) {
            return Err(ErrorCode::InvalidCommand.into());
        }
        self.command(
            ctx.cmd().endpoint_id,
            HeatCommand::RaiseMode {
                mode,
                amount: req.amount()?,
            },
        )
        .await
    }
    async fn handle_set_weekly_schedule(
        &self,
        _: impl InvokeContext,
        _: th::SetWeeklyScheduleRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_set_active_schedule_request(
        &self,
        _: impl InvokeContext,
        _: th::SetActiveScheduleRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_set_active_preset_request(
        &self,
        _: impl InvokeContext,
        _: th::SetActivePresetRequestRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_remove_thermostat_suggestion(
        &self,
        _: impl InvokeContext,
        _: th::RemoveThermostatSuggestionRequest<'_>,
    ) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_clear_weekly_schedule(&self, _: impl InvokeContext) -> Result<(), Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_get_weekly_schedule<P: TLVBuilderParent>(
        &self,
        _: impl InvokeContext,
        _: th::GetWeeklyScheduleRequest<'_>,
        _: th::GetWeeklyScheduleResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_add_thermostat_suggestion<P: TLVBuilderParent>(
        &self,
        _: impl InvokeContext,
        _: th::AddThermostatSuggestionRequest<'_>,
        _: th::AddThermostatSuggestionResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn handle_atomic_request<P: TLVBuilderParent>(
        &self,
        _: impl InvokeContext,
        _: th::AtomicRequestRequest<'_>,
        _: th::AtomicResponseBuilder<P>,
    ) -> Result<P, Error> {
        Err(ErrorCode::CommandNotFound.into())
    }
    async fn run(&self, ctx: impl HandlerContext) -> Result<(), Error> {
        let mut rx = self.input.clone();
        let mut previous = BTreeMap::new();
        loop {
            let now = Instant::now();
            let expiry = {
                let input = rx.borrow_and_update();
                input
                    .iter()
                    .filter(|((ep, cl, _), _)| {
                        *cl == 0x201
                            && self
                                .kinds
                                .get(ep)
                                .copied()
                                .and_then(ThermostatCapabilities::from_kind)
                                .is_some()
                    })
                    .filter_map(|(&path, s)| {
                        crate::validity::deadline(path, s, &input, self.kinds, now, self.freshness)
                    })
                    .min()
            };
            for (&ep, &kind) in self.kinds {
                let Some(cap) = ThermostatCapabilities::from_kind(kind) else {
                    continue;
                };
                let values: Vec<_> = (0..=0x29)
                    .filter(|a| cap.supports(*a))
                    .map(|a| (a, self.observed(ep, u32::from(a))))
                    .collect();
                if previous.insert(ep, values.clone()) != Some(values) {
                    self.version.changed();
                    ctx.notify_cluster_changed(ep, 0x201);
                }
            }
            let tick = async {
                match expiry {
                    Some(t) => tokio::time::sleep_until(t.into()).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {r=rx.changed()=>r.map_err(|_|ErrorCode::InvalidState)?,_=tick=>()}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn capabilities() -> ThermostatCapabilities {
        ThermostatCapabilities {
            control_sequence: 4,
            heating: Some(HeatLimits {
                minimum: 500,
                maximum: 3000,
            }),
            cooling: Some(HeatLimits {
                minimum: 1600,
                maximum: 3500,
            }),
            occupancy: true,
            auto_mode: true,
            calibration: Some(CalibrationRange {
                minimum: -25,
                maximum: 25,
            }),
            running_mode: true,
            running_state: true,
            heating_demand: true,
            cooling_demand: true,
        }
    }
    fn state() -> BTreeMap<u16, i16> {
        BTreeMap::from([
            (0, 2150),
            (2, 1),
            (3, 500),
            (4, 3000),
            (5, 1600),
            (6, 3500),
            (0x11, 2400),
            (0x12, 2000),
            (0x13, 2800),
            (0x14, 1600),
            (0x15, 700),
            (0x16, 2800),
            (0x17, 1800),
            (0x18, 3300),
            (0x19, 20),
            (0x1b, 4),
            (0x1c, 1),
        ])
    }
    #[test]
    fn standard_metadata_tracks_evidence_without_advertising_schedules() {
        let cap = capabilities();
        let attributes = cap.attributes();
        let meta = cap.metadata(&attributes);
        assert_eq!(meta.feature_map, 39);
        for id in [
            0, 2, 3, 4, 5, 6, 7, 8, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19,
            0x1b, 0x1c, 0x1e, 0x29,
        ] {
            assert!(meta.attribute(id).is_some(), "missing {id:x}");
        }
        for id in [0x20, 0x21, 0x22, 0x25, 0x34, 0x48] {
            assert!(meta.attribute(id).is_none());
        }
        let heat = ThermostatCapabilities::from(HeatLimits {
            minimum: 500,
            maximum: 3000,
        });
        let attributes = heat.attributes();
        let meta = heat.metadata(&attributes);
        assert_eq!(meta.feature_map, 1);
        for id in [2, 5, 6, 7, 8, 0x10, 0x11, 0x13, 0x14, 0x19, 0x1e, 0x29] {
            assert!(meta.attribute(id).is_none());
        }
    }
    #[test]
    fn both_occupancy_setpoint_pairs_obey_bounds_and_deci_degree_deadband() {
        let cap = capabilities();
        let original = state();
        assert!(cap.valid_state(&original));
        for (attr, value) in [
            (0x12, 2300),
            (0x13, 1700),
            (0x15, 2100),
            (0x16, 1900),
            (0x19, 128),
            (0x1b, 2),
            (0x1c, 8),
        ] {
            let mut bad = original.clone();
            bad.insert(attr, value);
            assert!(!cap.valid_state(&bad), "{attr:x} {value}");
        }
        let mut edge = original.clone();
        edge.insert(0x12, 2200);
        assert!(cap.valid_state(&edge));
        edge.insert(0x12, 2201);
        assert!(!cap.valid_state(&edge));
        assert!(!cap.valid_value(0, i16::MIN));
        assert!(!cap.valid_value(7, 255));
        assert!(cap.valid_value(0x10, -25));
        assert!(!cap.valid_value(0x10, -26));
        assert!(cap.valid_value(0x29, 0x7f));
        assert!(!cap.valid_value(0x29, 0x80));
    }
    #[test]
    fn matter_deadbands_are_not_restricted_to_zigbee_limits() {
        let cap = capabilities();
        for band in [0, 5, 26] {
            let mut physical = state();
            physical.insert(0x19, band);
            assert!(cap.valid_value(0x19, band) && cap.valid_state(&physical));
            let plan = cap.write_plan(&physical, 0x12, 2390).unwrap();
            let expected = if band == 0 {
                vec![(0x12, 2390)]
            } else {
                vec![(0x11, 2390 + band * 10), (0x12, 2390)]
            };
            assert_eq!(plan, expected);
            for (attr, value) in plan {
                physical.insert(attr, value);
                assert!(cap.valid_state(&physical));
            }
        }
        // The full Matter range also works when equipment limits permit it.
        let mut wide = cap;
        wide.cooling = Some(HeatLimits {
            minimum: 2500,
            maximum: 5000,
        });
        let mut physical = state();
        physical.extend([
            (5, 2500),
            (6, 5000),
            (0x11, 4000),
            (0x13, 4000),
            (0x17, 2700),
            (0x18, 4800),
            (0x19, 127),
        ]);
        assert!(wide.valid_value(0x19, 127) && wide.valid_state(&physical));
        assert_eq!(
            wide.write_plan(&physical, 0x12, 2100),
            Some(vec![(0x12, 2100)])
        );
        for invalid in [-1, 128] {
            physical.insert(0x19, invalid);
            assert!(!wide.valid_value(0x19, invalid));
            assert!(!wide.valid_state(&physical));
            assert!(wide.write_plan(&physical, 0x12, 2100).is_none());
        }
    }
    #[test]
    fn coupled_writes_adjust_minimally_in_an_individually_safe_order() {
        let cap = capabilities();
        let original = state();
        for (attribute, value, expected) in [
            (0x12, 2300, vec![(0x11, 2500), (0x12, 2300)]),
            (0x11, 2100, vec![(0x12, 1900), (0x11, 2100)]),
            (0x14, 2700, vec![(0x13, 2900), (0x14, 2700)]),
            (0x16, 1800, vec![(0x12, 1800), (0x16, 1800)]),
            (0x17, 2600, vec![(0x11, 2600), (0x17, 2600)]),
            (0x10, 127, vec![(0x10, 25)]),
            (0x10, -127, vec![(0x10, -25)]),
        ] {
            let plan = cap.write_plan(&original, attribute, value).unwrap();
            assert_eq!(plan, expected);
            let mut physical = original.clone();
            for (id, value) in plan {
                physical.insert(id, value);
                assert!(cap.valid_state(&physical));
            }
        }
        for (attribute, value) in [
            (0x12, 2900),
            (0x11, 1700),
            (0x15, 1700),
            (0x18, 2900),
            (0x19, 15),
        ] {
            assert!(cap.write_plan(&original, attribute, value).is_none());
        }
        let mut occupied_and_unoccupied = original.clone();
        occupied_and_unoccupied.insert(0x12, 1000);
        occupied_and_unoccupied.insert(0x14, 1100);
        assert_eq!(
            cap.write_plan(&occupied_and_unoccupied, 0x15, 1500)
                .unwrap(),
            vec![(0x12, 1500), (0x14, 1500), (0x15, 1500)]
        );
    }
    #[test]
    fn calibration_limits_belong_to_the_backend_and_preserve_absence() {
        let mut cap = capabilities();
        cap.calibration = Some(CalibrationRange {
            minimum: -80,
            maximum: 95,
        });
        assert!(cap.valid() && cap.valid_value(0x10, 80));
        assert_eq!(cap.write_plan(&state(), 0x10, 80), Some(vec![(0x10, 80)]));
        assert_eq!(cap.write_plan(&state(), 0x10, 127), Some(vec![(0x10, 95)]));
        assert_eq!(
            cap.write_plan(&state(), 0x10, -127),
            Some(vec![(0x10, -80)])
        );
        assert!(cap.write_plan(&state(), 0x10, -128).is_none());
        for (minimum, maximum) in [(1, -1), (-128, 25), (-25, 128)] {
            cap.calibration = Some(CalibrationRange { minimum, maximum });
            assert!(!cap.valid());
            assert!(!cap.valid_value(0x10, 0));
            assert!(cap.write_plan(&state(), 0x10, 0).is_none());
        }
        cap.calibration = None;
        assert!(cap.valid() && !cap.supports(0x10));
        assert!(cap.write_plan(&state(), 0x10, 0).is_none());
        let attributes = cap.attributes();
        assert!(cap.metadata(&attributes).attribute(0x10).is_none());
    }
    #[test]
    fn optional_features_cannot_claim_unsupported_hardware_or_modes() {
        let mut heat = ThermostatCapabilities::from(HeatLimits {
            minimum: 500,
            maximum: 3000,
        });
        assert!(heat.valid() && !heat.valid_mode(1) && !heat.valid_mode(3));
        heat.cooling_demand = true;
        assert!(!heat.valid());
        heat.cooling_demand = false;
        heat.auto_mode = true;
        assert!(!heat.valid());
        heat.auto_mode = false;
        heat.running_mode = true;
        assert!(!heat.valid());
    }
}
