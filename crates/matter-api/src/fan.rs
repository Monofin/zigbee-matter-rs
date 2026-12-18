//! Standard Zigbee fan sequences projected through Matter mode/percent controls.
//! Percent ranges use the pinned Matter implementation's standard helpers.

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FanSequence {
    LowMediumHigh,
    LowHigh,
    LowMediumHighAuto,
    LowHighAuto,
    OnAuto,
}
impl FanSequence {
    pub fn wire(self) -> u8 {
        match self {
            Self::LowMediumHigh => 0,
            Self::LowHigh => 1,
            Self::LowMediumHighAuto => 2,
            Self::LowHighAuto => 3,
            Self::OnAuto => 4,
        }
    }
    pub fn valid_mode(self, mode: u8) -> bool {
        matches!(mode, 0 | 3)
            || (mode == 1 && self != Self::OnAuto)
            || (mode == 2 && matches!(self, Self::LowMediumHigh | Self::LowMediumHighAuto))
            || (mode == 5 && self.auto())
    }
    pub fn auto(self) -> bool {
        matches!(
            self,
            Self::LowMediumHighAuto | Self::LowHighAuto | Self::OnAuto
        )
    }
    /// Zigbee's Off/On/Auto uses mode 4 where Matter uses the High mode.
    pub fn from_wire(self, value: u8) -> Option<u8> {
        let value = if self == Self::OnAuto {
            match value {
                0 => 0,
                4 => 3,
                5 => 5,
                _ => return None,
            }
        } else {
            value
        };
        self.valid_mode(value).then_some(value)
    }
    pub fn to_wire(self, value: u8) -> Option<u8> {
        self.valid_mode(value)
            .then_some(if self == Self::OnAuto && value == 3 {
                4
            } else {
                value
            })
    }
}

