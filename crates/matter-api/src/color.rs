//! Standard colour features selected from the physical endpoint capabilities.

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

