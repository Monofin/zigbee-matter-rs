//! Standard settings for radar occupancy sensors. The physical sensor owns its
//! detection and hold timers; a write waits for the backend's fresh confirmation.

/// Physical capabilities supplied by the backend, in standard Matter units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub sensitivity_levels: u8,
    pub hold_time: Option<HoldLimits>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoldLimits {
    pub minimum: u16,
    pub maximum: u16,
    pub default: u16,
}
impl HoldLimits {
    pub fn valid(self) -> bool {
        self.minimum >= 1
            && self.maximum >= self.minimum.max(10)
            && (self.minimum..=self.maximum).contains(&self.default)
    }
    pub fn contains(self, value: i64) -> bool {
        (i64::from(self.minimum)..=i64::from(self.maximum)).contains(&value)
    }
}
impl Settings {
    pub fn valid(self) -> bool {
        (2..=10).contains(&self.sensitivity_levels) && self.hold_time.is_none_or(HoldLimits::valid)
    }
    pub fn supports_sensitivity(self, value: i64) -> bool {
        (0..i64::from(self.sensitivity_levels)).contains(&value)
    }
}
