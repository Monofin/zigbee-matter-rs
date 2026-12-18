//! Evidence-gated standard thermostats. The physical controller owns its modes,
//! setpoints and occupancy; every mutation requires fresh device confirmation.
use crate::Kind;
use std::collections::BTreeMap;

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
