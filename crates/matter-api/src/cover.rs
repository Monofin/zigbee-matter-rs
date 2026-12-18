//! Position-aware lift and tilt control for interviewed window coverings.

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

