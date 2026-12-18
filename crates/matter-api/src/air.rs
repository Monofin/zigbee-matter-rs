//! Numeric air measurements share the Matter Concentration Measurement base cluster.
//! An overall air-quality rating needs an independent source or a qualified algorithm.

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AirSubstance {
    CarbonMonoxide,
    CarbonDioxide,
    NitrogenDioxide,
    Ozone,
    Formaldehyde,
    Pm25Mass,
}

impl AirSubstance {
    /// The Concentration Measurement cluster for this substance (App 2.10).
    pub fn cluster(self) -> u32 {
        match self {
            Self::CarbonMonoxide => 0x040C,
            Self::CarbonDioxide => 0x040D,
            Self::NitrogenDioxide => 0x0413,
            Self::Ozone => 0x0415,
            Self::Formaldehyde => 0x042B,
            Self::Pm25Mass => 0x042A,
        }
    }
}
