//! Controller commands that a newer one makes redundant before they reach the radio.
//!
//! A slider in a controller sends one absolute command per position. The bridge sends a
//! light one command at a time, and each takes the command, its answer and the read-back,
//! so a drag used to play every position in turn and fall further behind the finger.
//!
//! Only absolute "move to" commands qualify. Their result does not depend on the state
//! before them: Matter Level Control (Move to Level) and Color Control (Move to Hue,
//! Saturation, Hue and Saturation, Color, Color Temperature, and the Enhanced forms) each
//! set the target value, and a new one replaces a transition still in progress (the
//! connectedhomeip reference servers stop the active transition before starting the new
//! one). So when two of the same kind wait for one light, the light ends in the same state
//! whether it gets both or only the newer one. Relative commands (Move, Step, Stop,
//! Toggle) and anything else always run, in order.
//!
//! Waiting commands of other kinds stay in their place, and the newer command takes its
//! own place at the back, so what the light receives is the original sequence with the
//! redundant entries left out. One more case is excluded: Move to Level with On/Off can
//! switch the light on or off, and a colour or level command that does not execute while
//! the light is off (Options ExecuteIfOff, Level Control 1.6.6.9 / Color Control 3.2.8.3)
//! depends on which of the two ran first. An older command that would change that order is
//! kept.
use matter_frontend::{ColorCommand, LevelAction, LevelCommand, Operation};

/// What a command sets, and how. Two commands supersede each other only when they agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setting {
    Level { with_on_off: bool, mask: u8, overrides: u8 },
    Color { kind: ColorKind, mask: u8, overrides: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorKind {
    Hue,
    EnhancedHue,
    Saturation,
    HueSaturation,
    EnhancedHueSaturation,
    Xy,
    Temperature,
}

fn setting(op: Operation) -> Option<Setting> {
    match op {
        Operation::Level(LevelCommand::Action {
            action: LevelAction::To { .. },
            with_on_off,
            mask,
            overrides,
        }) => Some(Setting::Level { with_on_off, mask, overrides }),
        Operation::Color(command) => {
            let (kind, mask, overrides) = match command {
                ColorCommand::HueTo { mask, overrides, .. } => (ColorKind::Hue, mask, overrides),
                ColorCommand::EnhancedHueTo { mask, overrides, .. } => {
                    (ColorKind::EnhancedHue, mask, overrides)
                }
                ColorCommand::SaturationTo { mask, overrides, .. } => {
                    (ColorKind::Saturation, mask, overrides)
                }
                ColorCommand::HueSaturation { mask, overrides, .. } => {
                    (ColorKind::HueSaturation, mask, overrides)
                }
                ColorCommand::EnhancedHueSaturation { mask, overrides, .. } => {
                    (ColorKind::EnhancedHueSaturation, mask, overrides)
                }
                ColorCommand::XyTo { mask, overrides, .. } => (ColorKind::Xy, mask, overrides),
                ColorCommand::To { mask, overrides, .. } => {
                    (ColorKind::Temperature, mask, overrides)
                }
                _ => return None,
            };
            Some(Setting::Color { kind, mask, overrides })
        }
        _ => None,
    }
}

/// Whether a waiting command of this kind may be dropped for a newer one of the same kind.
pub fn absolute(op: Operation) -> bool {
    setting(op).is_some()
}

/// Whether the command executes even while the light is off, whatever the light's own
/// Options attribute says: bit 0 (ExecuteIfOff) is in the mask and set in the override.
fn runs_while_off(setting: Setting) -> bool {
    match setting {
        Setting::Level { with_on_off: true, .. } => true,
        Setting::Level { mask, overrides, .. } | Setting::Color { mask, overrides, .. } => {
            mask & 1 != 0 && overrides & 1 != 0
        }
    }
}

/// Whether the command may switch the light on or off.
fn switches(setting: Setting) -> bool {
    matches!(setting, Setting::Level { with_on_off: true, .. })
}

/// The position in `waiting` (endpoint, operation and whether it may be dropped, for each
/// waiting command, oldest first) of the command that `newer` for `endpoint` makes
/// redundant, if any. A command that may not be dropped, such as one from a scene that
/// needs its own receipt, is kept and is not crossed.
pub fn superseded(
    waiting: impl IntoIterator<Item = (u16, Operation, bool)>,
    endpoint: u16,
    newer: Operation,
) -> Option<usize> {
    let wanted = setting(newer)?;
    let mut candidate = None;
    for (i, (ep, op, droppable)) in waiting.into_iter().enumerate() {
        if ep != endpoint {
            continue;
        }
        match setting(op) {
            Some(s) if s == wanted && droppable => candidate = Some(i),
            Some(s) if s == wanted => candidate = None,
            // Something whose effect could depend on the older command: keep it.
            None => candidate = None,
            // Between the two, a command that may switch the light on or off and one
            // that does not execute while off must keep their order relative to each other.
            Some(s) => {
                if switches(wanted) && !runs_while_off(s) || switches(s) && !runs_while_off(wanted) {
                    candidate = None;
                }
            }
        }
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;
    use matter_frontend::PowerCommand;

    fn level(level: u8) -> Operation {
        Operation::Level(LevelCommand::Action {
            action: LevelAction::To { level, transition: None },
            with_on_off: true,
            mask: 0,
            overrides: 0,
        })
    }
    fn hs(hue: u8, mask: u8, overrides: u8) -> Operation {
        Operation::Color(ColorCommand::HueSaturation { hue, saturation: 100, time: 0, mask, overrides })
    }
    fn mireds(mireds: u16) -> Operation {
        Operation::Color(ColorCommand::To { mireds, time: 0, mask: 1, overrides: 1 })
    }

    #[test]
    fn newer_slider_position_replaces_the_waiting_one() {
        assert_eq!(superseded([(56, level(100), true)], 56, level(120)), Some(0));
        assert_eq!(superseded([(56, mireds(300), true)], 56, mireds(320)), Some(0));
        // Another light's command is never touched.
        assert_eq!(superseded([(57, level(100), true)], 56, level(120)), None);
        // Different kinds of colour command are not merged.
        assert_eq!(superseded([(56, hs(10, 1, 1), true)], 56, mireds(320)), None);
    }

    #[test]
    fn interleaved_brightness_and_colour_each_keep_only_their_newest() {
        // What Apple Home sends while a colour is dragged: brightness, then colour, repeated.
        let waiting = [(56, level(155), true), (56, hs(30, 1, 1), true)];
        assert_eq!(superseded(waiting, 56, level(155)), Some(0));
        assert_eq!(superseded(waiting, 56, hs(35, 1, 1)), Some(1));
    }

    #[test]
    fn relative_and_other_commands_are_never_dropped_or_crossed() {
        let step = Operation::Level(LevelCommand::Action {
            action: LevelAction::Step { mode: 0, size: 10, transition: None },
            with_on_off: true,
            mask: 0,
            overrides: 0,
        });
        assert!(!absolute(step));
        assert_eq!(superseded([(56, step, true)], 56, step), None);
        let toggle = Operation::Power(PowerCommand::Toggle);
        assert_eq!(superseded([(56, level(100), true), (56, toggle, true)], 56, level(120)), None);
        // A Toggle before the older command does not stop it being replaced.
        assert_eq!(superseded([(56, toggle, true), (56, level(100), true)], 56, level(120)), Some(1));
    }

    #[test]
    fn switching_on_is_kept_for_a_colour_command_that_waits_for_on() {
        // Level with On/Off may switch the light on; a colour command that only executes
        // while on must still find it on.
        assert_eq!(superseded([(56, level(100), true), (56, hs(30, 0, 0), true)], 56, level(120)), None);
        assert_eq!(superseded([(56, level(100), true), (56, hs(30, 1, 1), true)], 56, level(120)), Some(0));
        // Nor may a colour command that waits for on cross a level that may switch off.
        assert_eq!(superseded([(56, hs(30, 0, 0), true), (56, level(0), true)], 56, hs(35, 0, 0)), None);
        // Colour that runs while off may cross it.
        assert_eq!(superseded([(56, hs(30, 1, 1), true), (56, level(0), true)], 56, hs(35, 1, 1)), Some(0));
    }

    #[test]
    fn a_scene_command_is_neither_dropped_nor_crossed() {
        assert_eq!(superseded([(56, level(100), false)], 56, level(120)), None);
        assert_eq!(superseded([(56, level(90), true), (56, level(100), false)], 56, level(120)), None);
    }

    #[test]
    fn options_must_agree() {
        let plain = Operation::Level(LevelCommand::Action {
            action: LevelAction::To { level: 100, transition: None },
            with_on_off: false,
            mask: 0,
            overrides: 0,
        });
        assert_eq!(superseded([(56, plain, true)], 56, level(120)), None);
        assert_eq!(superseded([(56, hs(30, 0, 0), true)], 56, hs(35, 1, 1)), None);
    }
}
