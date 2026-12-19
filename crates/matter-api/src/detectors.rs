//! Each detector keeps its physical semantics at the Matter boundary.

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Technology {
    Radar,
    Pir,
    Ultrasonic,
    PirAndUltrasonic,
    PhysicalContact,
}


