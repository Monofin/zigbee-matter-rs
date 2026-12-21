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

/// What the device's own answers say about the battery's role, as Power
/// Source Status (PowerSourceStatusEnum, Core 11.7.5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceStatus {
    /// Nothing says whether the battery powers the device now.
    Unspecified,
    /// Basic PowerSource names a battery as the primary source.
    Active,
    /// Basic PowerSource names a wired primary with a battery backup.
    Standby,
}
impl SourceStatus {
    pub const fn value(self) -> u8 {
        match self {
            Self::Unspecified => 0,
            Self::Active => 1,
            Self::Standby => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub cell: PrimaryCell,
    pub quantity: u8,
    pub voltage: bool,
    pub percentage: bool,
    pub status: SourceStatus,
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
            status: SourceStatus::Active,
        }
    }
    pub fn valid(self) -> bool {
        (match self.cell {
            PrimaryCell::Unspecified => self.quantity == 0,
            _ => (1..=254).contains(&self.quantity),
        }) && (self.voltage || self.percentage)
    }
}
