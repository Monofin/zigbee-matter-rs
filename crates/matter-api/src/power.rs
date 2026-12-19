//! An invoke waits for the Zigbee backend's correlated response. A full queue
//! refuses the request before the backend can change a device.
use std::time::Instant;
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug)]
pub enum PowerCommand {
    Off,
    On,
    Toggle,
}
/// Lighting semantics are owned by the physical OnOff server. No host task
/// sends a delayed Off or reconstructs a global scene from cached values.
#[derive(Clone, Copy, Debug)]
pub enum LightingCommand {
    OffWithEffect {
        effect: u8,
        variant: u8,
    },
    RecallGlobalScene,
    TimedOff {
        control: u8,
        on_time: u16,
        off_wait_time: u16,
    },
    OnTime(u16),
    OffWaitTime(u16),
    Startup(Option<u8>),
}
#[derive(Clone, Copy, Debug)]
pub enum Operation {
    SelectMode(u8),
    Sensitivity(u8),
    HoldTime(u16),
    Configure { field: u32, value: i64 },
    Heat(crate::HeatCommand),
    Fan(u8),
    /// A Thermostat User Interface Configuration setting: attribute, value.
    ThermostatUi { attribute: u16, value: u8 },
    /// Lock (true) or unlock a door lock.
    Lock(bool),
    /// Move a barrier to a percentage open, or stop it (`None`).
    Barrier(Option<u8>),
    /// A pump's OperationMode (0x20) or ControlMode (0x21).
    PumpMode { attribute: u16, value: u8 },
    Power(PowerCommand),
    Lighting(LightingCommand),
    ReadStartup { level: bool },
    Level(crate::LevelCommand),
    Color(crate::ColorCommand),
    Identify(u16),
    IdentifyEffect(u8),
    Cover(crate::CoverCommand),
}
#[derive(Clone, Copy, Debug)]
pub enum CommandError {
    Busy,
    Failure,
}
impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Busy => "device busy",
                Self::Failure => "command failed",
            }
        )
    }
}
impl std::error::Error for CommandError {}
/// Readbacks obtained by this command, separate from unrelated cached state.
#[derive(Debug)]
pub struct Receipt {
    pub revision: u64,
    pub confirmed: Vec<(crate::AttributePath, Option<i64>)>,
    /// For a command answered before its read-back: the revision of the
    /// samples that include it, once known. Closes unanswered if the command
    /// gives up.
    pub settled: Option<oneshot::Receiver<u64>>,
}
pub struct Request {
    pub permit: Option<crate::CommandPermit>,
    pub endpoint: u16,
    pub operation: Operation,
    pub submitted: Instant,
    pub deadline: Instant,
    pub reply: oneshot::Sender<Result<Receipt, CommandError>>,
}

