//! Matter Level Control on an endpoint that also exposes On/Off.

#[derive(Clone, Copy, Debug)]
pub enum LevelAction {
    To {
        level: u8,
        transition: Option<u16>,
    },
    Move {
        mode: u8,
        rate: Option<u8>,
    },
    Step {
        mode: u8,
        size: u8,
        transition: Option<u16>,
    },
    Stop,
}
#[derive(Clone, Copy, Debug)]
pub enum LevelCommand {
    Action {
        action: LevelAction,
        with_on_off: bool,
        mask: u8,
        overrides: u8,
    },
    Options(u8),
    OnLevel(Option<u8>),
    Startup(Option<u8>),
}
