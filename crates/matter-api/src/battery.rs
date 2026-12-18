//! Battery readings without inferring chemistry or replacement from percentage.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimaryCell {
    /// The source reports charge but does not identify its physical battery.
    Unspecified,
    Aa,
    Aaa,
    C,
    D,
    Cr2,
    Cr123a,
}
impl PrimaryCell {
    pub fn description(self) -> &'static str {
        match self {
            Self::Unspecified => "Battery",
            Self::Aa => "AA primary cell",
            Self::Aaa => "AAA primary cell",
            Self::C => "C primary cell",
            Self::D => "D primary cell",
            Self::Cr2 => "CR2 primary lithium cell",
            Self::Cr123a => "CR123A primary lithium cell",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub cell: PrimaryCell,
    pub quantity: u8,
    pub voltage: bool,
    pub percentage: bool,
}
impl Battery {
    /// Percentage and a charge-level indication do not establish cell chemistry,
    /// quantity, replaceability or a replacement-needed alarm.
    pub const fn reported_percentage() -> Self {
        Self {
            cell: PrimaryCell::Unspecified,
            quantity: 0,
            voltage: false,
            percentage: true,
        }
    }
    pub fn valid(self) -> bool {
        (match self.cell {
            PrimaryCell::Unspecified => self.quantity == 0,
            _ => (1..=254).contains(&self.quantity),
        }) && (self.voltage || self.percentage)
    }
}
