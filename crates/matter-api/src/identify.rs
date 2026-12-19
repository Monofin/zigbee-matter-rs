//! Present the identification method verified for a particular physical endpoint.


#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presentation {
    LightOutput,
    VisibleIndicator,
    AudibleBeep,
    Display,
    Actuator,
}

