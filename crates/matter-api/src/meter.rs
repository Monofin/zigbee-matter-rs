//! Electrical Sensor with endpoint-local power topology. Accuracy is a property
//! of the measuring instrument and must be supplied from its calibration.
use std::collections::BTreeMap;

/// Physically distinct quantities stay distinct in both metadata and samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ElectricalQuantity {
    Voltage,
    ActiveCurrent,
    ActivePower,
    ReactivePower,
    ApparentPower,
    RmsVoltage,
    RmsCurrent,
    Frequency,
    /// Signed hundredths of a percent, -10000 through 10000.
    PowerFactor,
}
impl ElectricalQuantity {
    pub fn attribute(self) -> u32 {
        match self {
            Self::Voltage => 4,
            Self::ActiveCurrent => 5,
            Self::ActivePower => 8,
            Self::ReactivePower => 9,
            Self::ApparentPower => 10,
            Self::RmsVoltage => 11,
            Self::RmsCurrent => 12,
            Self::Frequency => 14,
            Self::PowerFactor => 17,
        }
    }
}
/// The physical supply being measured. AC remains the default for existing
/// manifests; DC must be explicit and cannot acquire AC-only quantities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerMode {
    #[default]
    Ac,
    Dc,
}
impl PowerMode {
    pub fn permits(self, quantity: ElectricalQuantity) -> bool {
        self == Self::Ac
            || matches!(
                quantity,
                ElectricalQuantity::Voltage
                    | ElectricalQuantity::ActiveCurrent
                    | ElectricalQuantity::ActivePower
            )
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ElectricalMeasurement {
    pub quantity: ElectricalQuantity,
    pub accuracy: Accuracy,
    #[serde(default)]
    pub power_mode: PowerMode,
}
pub type Calibrations = BTreeMap<u16, BTreeMap<(u32, u32), Accuracy>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Accuracy {
    pub minimum: i64,
    pub maximum: i64,
    /// Absolute maximum error in the same units (mW, mVAR, mVA, mWh, mV,
    /// mA, mHz or hundredths of a percent) over the whole range.
    pub fixed_max: u64,
}
impl Accuracy {
    pub fn valid(self) -> bool {
        self.minimum >= -(1i64 << 62)
            && self.maximum <= 1i64 << 62
            && self.minimum < self.maximum
            && self.fixed_max < 1u64 << 62
    }
    pub fn contains(self, v: i64) -> bool {
        (self.minimum..=self.maximum).contains(&v)
    }
}
