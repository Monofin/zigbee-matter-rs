//! What the bridge's devices are asked to do: the On/Off, Level Control and
//! Color Control commands, scenes recalled and settings written, as the
//! operations the Zigbee backend carries out.
//!
//! The node has already checked each command against its cluster's
//! constraints. The checks here are the ones the backend's devices need
//! beyond those, as the bridge made them on rs-matter.
use matter_api::{
    configuration, ColorCommand, ColorFeatures, CoverCommand, HeatCommand, Kind, LevelAction, LevelCommand, LightingCommand, Operation,
    PowerCommand,
};
use weft_im::Status;
use weft_node::app::Effect;
use weft_node::app::door_lock::DoorLockEffect;
use weft_node::app::closure_control as cl;
use weft_node::app::color::ColorEffect;
use weft_node::app::window_covering::Motion;
use weft_tlv::{Tag, Value};

const ON_OFF: u32 = 0x0006;
const LEVEL: u32 = 0x0008;
const COLOR: u32 = 0x0300;
const THERMOSTAT: u32 = 0x0201;
const CONFIGURATION: u32 = configuration::CLUSTER_ID;

/// A command's fields, by context tag.
struct Fields<'a>(&'a [weft_tlv::Element]);

impl<'a> Fields<'a> {
    fn of(v: &'a Value) -> Self {
        match v {
            Value::Structure(e) => Self(e),
            _ => Self(&[]),
        }
    }
    fn get(&self, tag: u8) -> Option<&'a Value> {
        self.0
            .iter()
            .find(|e| e.tag == Tag::Context(tag))
            .map(|e| &e.value)
    }
    fn unsigned<T: TryFrom<u64>>(&self, tag: u8) -> Result<T, Status> {
        match self.get(tag) {
            Some(Value::Unsigned(n)) => T::try_from(*n).map_err(|_| Status::CONSTRAINT_ERROR),
            _ => Err(Status::INVALID_COMMAND),
        }
    }
    fn signed<T: TryFrom<i64> + TryFrom<u64>>(&self, tag: u8) -> Result<T, Status> {
        match self.get(tag) {
            Some(Value::Signed(n)) => T::try_from(*n).map_err(|_| Status::CONSTRAINT_ERROR),
            Some(Value::Unsigned(n)) => T::try_from(*n).map_err(|_| Status::CONSTRAINT_ERROR),
            _ => Err(Status::INVALID_COMMAND),
        }
    }
    fn nullable<T: TryFrom<u64>>(&self, tag: u8) -> Result<Option<T>, Status> {
        match self.get(tag) {
            Some(Value::Null) => Ok(None),
            _ => self.unsigned(tag).map(Some),
        }
    }
    /// OptionsMask and OptionsOverride at `tag` and the next.
    fn options(&self, tag: u8) -> Result<(u8, u8), Status> {
        Ok((self.unsigned(tag)?, self.unsigned(tag + 1)?))
    }
}

/// A transition time: null is the device's default; 0xFFFF is out of range.
fn transition(t: Option<u16>) -> Result<Option<u16>, Status> {
    if t == Some(u16::MAX) {
        return Err(Status::CONSTRAINT_ERROR);
    }
    Ok(t)
}

/// The operation for a command of the On/Off, Level Control, Color Control
/// or configuration cluster on an endpoint of `kind`.
pub fn command(kind: Kind, cluster: u32, command: u32, fields: &Value) -> Result<Operation, Status> {
    let f = Fields::of(fields);
    match cluster {
        ON_OFF => on_off(command, &f),
        LEVEL => level(command, &f).map(Operation::Level),
        COLOR => {
            kind.color().ok_or(Status::UNSUPPORTED_CLUSTER)?;
            color(command, &f).map(Operation::Color)
        }
        THERMOSTAT => raise_lower(command, &f).map(Operation::Heat),
        CONFIGURATION => set_field(kind, command, &f),
        _ => Err(Status::UNSUPPORTED_COMMAND),
    }
}

/// SetpointRaiseLower, in tenths of a degree: the thermostat moves the
/// setpoint it holds now, which its own controls may have changed since it
/// last reported.
fn raise_lower(command: u32, f: &Fields) -> Result<HeatCommand, Status> {
    if command != 0 {
        return Err(Status::UNSUPPORTED_COMMAND);
    }
    Ok(HeatCommand::RaiseMode { mode: f.unsigned(0)?, amount: f.signed(1)? })
}

/// SetField: a field the device has and takes. Its range is the reviewed
/// profile's to check, before anything is sent.
fn set_field(kind: Kind, command: u32, f: &Fields) -> Result<Operation, Status> {
    let Kind::DeviceConfiguration(mask) = kind else {
        return Err(Status::UNSUPPORTED_CLUSTER);
    };
    if command != 0 {
        return Err(Status::UNSUPPORTED_COMMAND);
    }
    let field: u32 = f.unsigned(0)?;
    let value = f.signed(1)?;
    if !configuration::enabled(mask, field)
        || !configuration::field(field).is_some_and(|f| f.writable)
    {
        return Err(Status::CONSTRAINT_ERROR);
    }
    Ok(Operation::Configure { field, value })
}

fn on_off(command: u32, f: &Fields) -> Result<Operation, Status> {
    Ok(match command {
        0x00 => Operation::Power(PowerCommand::Off),
        0x01 => Operation::Power(PowerCommand::On),
        0x02 => Operation::Power(PowerCommand::Toggle),
        0x40 => {
            let (effect, variant) = (f.unsigned(0)?, f.unsigned(1)?);
            if !matches!((effect, variant), (0, 0..=2) | (1, 0)) {
                return Err(Status::CONSTRAINT_ERROR);
            }
            Operation::Lighting(LightingCommand::OffWithEffect { effect, variant })
        }
        0x41 => Operation::Lighting(LightingCommand::RecallGlobalScene),
        0x42 => {
            let control: u8 = f.unsigned(0)?;
            let on_time: u16 = f.unsigned(1)?;
            let off_wait_time: u16 = f.unsigned(2)?;
            if control > 1 || on_time == u16::MAX || off_wait_time == u16::MAX {
                return Err(Status::CONSTRAINT_ERROR);
            }
            Operation::Lighting(LightingCommand::TimedOff {
                control,
                on_time,
                off_wait_time,
            })
        }
        _ => return Err(Status::UNSUPPORTED_COMMAND),
    })
}

fn level(command: u32, f: &Fields) -> Result<LevelCommand, Status> {
    let with_on_off = command & 4 != 0;
    let (action, options) = match command & !4 {
        0 => {
            let level: u8 = f.unsigned(0)?;
            if level == u8::MAX {
                return Err(Status::CONSTRAINT_ERROR);
            }
            let transition = transition(f.nullable(1)?)?;
            (LevelAction::To { level, transition }, f.options(2)?)
        }
        1 => {
            let rate: Option<u8> = f.nullable(1)?;
            if rate == Some(u8::MAX) {
                return Err(Status::CONSTRAINT_ERROR);
            }
            (
                LevelAction::Move {
                    mode: f.unsigned(0)?,
                    rate,
                },
                f.options(2)?,
            )
        }
        2 => (
            LevelAction::Step {
                mode: f.unsigned(0)?,
                size: f.unsigned(1)?,
                transition: transition(f.nullable(2)?)?,
            },
            f.options(3)?,
        ),
        3 => (LevelAction::Stop, f.options(0)?),
        _ => return Err(Status::UNSUPPORTED_COMMAND),
    };
    Ok(LevelCommand::Action {
        action,
        with_on_off,
        mask: options.0,
        overrides: options.1,
    })
}

fn color(command: u32, f: &Fields) -> Result<ColorCommand, Status> {
    let below = |v: u64, max: u64| if v < max { Ok(()) } else { Err(Status::CONSTRAINT_ERROR) };
    Ok(match command {
        0x00 => {
            let (mask, overrides) = f.options(3)?;
            let hue: u8 = f.unsigned(0)?;
            below(hue.into(), 255)?;
            ColorCommand::HueTo {
                hue,
                direction: f.unsigned(1)?,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x01 => {
            let (mask, overrides) = f.options(2)?;
            ColorCommand::HueMove {
                mode: f.unsigned(0)?,
                rate: f.unsigned(1)?,
                mask,
                overrides,
            }
        }
        0x02 => {
            let (mask, overrides) = f.options(3)?;
            ColorCommand::HueStep {
                mode: f.unsigned(0)?,
                size: f.unsigned(1)?,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x03 => {
            let (mask, overrides) = f.options(2)?;
            let saturation: u8 = f.unsigned(0)?;
            below(saturation.into(), 255)?;
            ColorCommand::SaturationTo {
                saturation,
                time: f.unsigned(1)?,
                mask,
                overrides,
            }
        }
        0x04 => {
            let (mask, overrides) = f.options(2)?;
            ColorCommand::SaturationMove {
                mode: f.unsigned(0)?,
                rate: f.unsigned(1)?,
                mask,
                overrides,
            }
        }
        0x05 => {
            let (mask, overrides) = f.options(3)?;
            ColorCommand::SaturationStep {
                mode: f.unsigned(0)?,
                size: f.unsigned(1)?,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x06 => {
            let (mask, overrides) = f.options(3)?;
            let (hue, saturation): (u8, u8) = (f.unsigned(0)?, f.unsigned(1)?);
            below(hue.into(), 255)?;
            below(saturation.into(), 255)?;
            ColorCommand::HueSaturation {
                hue,
                saturation,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x07 => {
            let (mask, overrides) = f.options(3)?;
            let (x, y): (u16, u16) = (f.unsigned(0)?, f.unsigned(1)?);
            below(x.into(), 0xff00)?;
            below(y.into(), 0xff00)?;
            ColorCommand::XyTo {
                x,
                y,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x08 => {
            let (mask, overrides) = f.options(2)?;
            ColorCommand::XyMove {
                x: f.signed(0)?,
                y: f.signed(1)?,
                mask,
                overrides,
            }
        }
        0x09 => {
            let (mask, overrides) = f.options(3)?;
            ColorCommand::XyStep {
                x: f.signed(0)?,
                y: f.signed(1)?,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x0A => {
            let (mask, overrides) = f.options(2)?;
            let mireds: u16 = f.unsigned(0)?;
            below(mireds.into(), 0xff00)?;
            ColorCommand::To {
                mireds,
                time: f.unsigned(1)?,
                mask,
                overrides,
            }
        }
        0x40 => {
            let (mask, overrides) = f.options(3)?;
            ColorCommand::EnhancedHueTo {
                hue: f.unsigned(0)?,
                direction: f.unsigned(1)?,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x41 => {
            let (mask, overrides) = f.options(2)?;
            ColorCommand::EnhancedHueMove {
                mode: f.unsigned(0)?,
                rate: f.unsigned(1)?,
                mask,
                overrides,
            }
        }
        0x42 => {
            let (mask, overrides) = f.options(3)?;
            ColorCommand::EnhancedHueStep {
                mode: f.unsigned(0)?,
                size: f.unsigned(1)?,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x43 => {
            let (mask, overrides) = f.options(3)?;
            let saturation: u8 = f.unsigned(1)?;
            below(saturation.into(), 255)?;
            ColorCommand::EnhancedHueSaturation {
                hue: f.unsigned(0)?,
                saturation,
                time: f.unsigned(2)?,
                mask,
                overrides,
            }
        }
        0x47 => {
            let (mask, overrides) = f.options(0)?;
            ColorCommand::Stop { mask, overrides }
        }
        0x4B => {
            let (mask, overrides) = f.options(4)?;
            ColorCommand::Move {
                mode: f.unsigned(0)?,
                rate: f.unsigned(1)?,
                min: f.unsigned(2)?,
                max: f.unsigned(3)?,
                mask,
                overrides,
            }
        }
        0x4C => {
            let (mask, overrides) = f.options(5)?;
            ColorCommand::Step {
                mode: f.unsigned(0)?,
                size: f.unsigned(1)?,
                time: f.unsigned(2)?,
                min: f.unsigned(3)?,
                max: f.unsigned(4)?,
                mask,
                overrides,
            }
        }
        _ => return Err(Status::UNSUPPORTED_COMMAND),
    })
}

/// Tenths of a second, the Zigbee unit, from milliseconds.
fn tenths(ms: u32) -> u16 {
    u16::try_from(ms.div_ceil(100)).unwrap_or(u16::MAX - 1)
}

/// How a device identifies: whether it does so itself, and whether it
/// shows Identify effects.
#[derive(Clone, Copy, Debug)]
pub struct Identifies {
    pub physically: bool,
    pub effects: bool,
}

/// The operations that carry out the effects of a command of another
/// cluster (a scene recalled, Identify), in order. A scene's values apply
/// even while the lamp is off (ExecuteIfOff in the mask and override), so
/// its level and color are in place before it is turned on. Identify on a
/// device that does not identify itself is the node's alone.
pub fn effects(
    kind: Kind,
    effects: &[Effect],
    identifies: Identifies,
    current: &dyn Fn(u32, u32) -> Option<i64>,
) -> Result<Vec<Operation>, Status> {
    const IF_OFF: (u8, u8) = (1, 1);
    let features = kind.color();
    let mut ops = Vec::new();
    for e in effects {
        ops.push(match *e {
            Effect::OnOff { on, .. } => Operation::Power(if on {
                PowerCommand::On
            } else {
                PowerCommand::Off
            }),
            Effect::OffWithEffect { effect, variant } => {
                Operation::Lighting(LightingCommand::OffWithEffect { effect, variant })
            }
            Effect::Level { level, transition_ms } => Operation::Level(LevelCommand::Action {
                action: LevelAction::To {
                    level,
                    transition: Some(tenths(transition_ms)),
                },
                with_on_off: false,
                mask: IF_OFF.0,
                overrides: IF_OFF.1,
            }),
            Effect::Identify { time } if identifies.physically => Operation::Identify(time),
            Effect::TriggerEffect { effect, .. } if identifies.physically && identifies.effects => {
                Operation::IdentifyEffect(effect)
            }
            Effect::WindowCovering(m) => Operation::Cover(match m {
                Motion::Open => CoverCommand::Open,
                Motion::Close => CoverCommand::Close,
                Motion::Stop => CoverCommand::Stop,
                Motion::Lift(p) => CoverCommand::Position(p),
                Motion::Tilt(p) => CoverCommand::TiltPosition(p),
            }),
            Effect::Color(ref c) => {
                let features = features.ok_or(Status::UNSUPPORTED_CLUSTER)?;
                Operation::Color(scene_color(features, c, IF_OFF).ok_or(Status::FAILURE)?)
            }
            Effect::Thermostat(ref t) => {
                ops.extend(thermostat(t, &|a| current(0x0201, a)));
                continue;
            }
            // A Zigbee fan takes a mode, nothing finer.
            Effect::Fan(ref f) => {
                if current(0x0202, 0) == Some(i64::from(f.mode)) {
                    continue;
                }
                Operation::Fan(f.mode)
            }
            Effect::Mode { cluster: 0x0050, mode } => Operation::SelectMode(mode),
            // The node granted the operation; Zigbee locks have no
            // unbolting.
            Effect::DoorLock(DoorLockEffect::Operate { operation, .. }) => Operation::Lock(
                operation == weft_node::app::door_lock::Operation::Lock,
            ),
            // A barrier moves to fully closed or fully open; its
            // Signature position is the fully open one.
            Effect::ClosureControl(cl::Action::Stop) => Operation::Barrier(None),
            Effect::ClosureControl(cl::Action::MoveTo { position: Some(p), .. }) => {
                Operation::Barrier(Some(match p {
                    cl::target_position::MOVE_TO_FULLY_CLOSED => 0,
                    cl::target_position::MOVE_TO_FULLY_OPEN
                    | cl::target_position::MOVE_TO_SIGNATURE_POSITION => 100,
                    _ => return Err(Status::CONSTRAINT_ERROR),
                }))
            }
            // A Zigbee valve opens and closes with On/Off; the node keeps
            // the open duration and closes it when that runs out.
            Effect::Valve(m) => Operation::Power(if m.open {
                PowerCommand::On
            } else {
                PowerCommand::Off
            }),
            _ => continue,
        });
    }
    Ok(ops)
}

/// The settings a thermostat is to use, as writes of those that differ
/// from what the device holds: SystemMode, then the setpoints. The backend
/// moves the opposite setpoint when the deadband needs it, and confirms
/// each from the device.
pub fn thermostat(
    t: &weft_node::app::thermostat::ThermostatEffect,
    current: &dyn Fn(u32) -> Option<i64>,
) -> Vec<Operation> {
    let mut ops = Vec::new();
    let mut set = |attribute: u16, value: i16| {
        if current(u32::from(attribute)) != Some(i64::from(value)) {
            ops.push(Operation::Heat(HeatCommand::Attribute { attribute, value }));
        }
    };
    set(0x1C, i16::from(t.system_mode));
    for (attribute, value) in [
        (0x12, t.occupied_heating),
        (0x11, t.occupied_cooling),
        (0x14, t.unoccupied_heating),
        (0x13, t.unoccupied_cooling),
    ] {
        if let Some(v) = value {
            set(attribute, v);
        }
    }
    ops
}

fn scene_color(
    f: ColorFeatures,
    c: &ColorEffect,
    (mask, overrides): (u8, u8),
) -> Option<ColorCommand> {
    // The CurrentHue the node serves for an EnhancedCurrentHue (App
    // 3.2.7.12): the nearest of 0 to 254 round the circle.
    let hue8 = |h: u16| ((u32::from(h) * 254 + 32767) / 65535) as u8;
    Some(match *c {
        ColorEffect::HueSaturation {
            hue: Some(hue),
            saturation: Some(saturation),
            enhanced,
            transition_ms,
        } => {
            let time = tenths(transition_ms);
            if enhanced && f.enhanced_hue {
                ColorCommand::EnhancedHueSaturation { hue, saturation, time, mask, overrides }
            } else {
                ColorCommand::HueSaturation { hue: hue8(hue), saturation, time, mask, overrides }
            }
        }
        ColorEffect::HueSaturation {
            hue: Some(hue),
            saturation: None,
            enhanced,
            transition_ms,
        } => {
            let time = tenths(transition_ms);
            if enhanced && f.enhanced_hue {
                ColorCommand::EnhancedHueTo { hue, direction: 0, time, mask, overrides }
            } else {
                ColorCommand::HueTo { hue: hue8(hue), direction: 0, time, mask, overrides }
            }
        }
        ColorEffect::HueSaturation {
            hue: None,
            saturation: Some(saturation),
            transition_ms,
            ..
        } => ColorCommand::SaturationTo {
            saturation,
            time: tenths(transition_ms),
            mask,
            overrides,
        },
        ColorEffect::Xy { point, transition_ms } => ColorCommand::XyTo {
            x: point.x,
            y: point.y,
            time: tenths(transition_ms),
            mask,
            overrides,
        },
        ColorEffect::Temperature { mireds, transition_ms } => ColorCommand::To {
            mireds,
            time: tenths(transition_ms),
            mask,
            overrides,
        },
        _ => return None,
    })
}

/// The operation that keeps a setting a client wrote, for the lamp to hold.
/// `None` for an attribute the node keeps itself.
pub fn written(cluster: u32, attribute: u32, value: &Value) -> Option<Operation> {
    let nullable = |v: &Value| match v {
        Value::Null => Some(None),
        Value::Unsigned(n) => Some(Some(*n)),
        _ => None,
    };
    let signed = |v: &Value| match v {
        Value::Signed(n) => i16::try_from(*n).ok(),
        Value::Unsigned(n) => i16::try_from(*n).ok(),
        _ => None,
    };
    // Thermostat calibration, which the device applies, user setpoint
    // limits and deadband. Setpoints and SystemMode come as the
    // thermostat's effect.
    if cluster == 0x0201 {
        return matches!(attribute, 0x0010 | 0x0015..=0x0019).then(|| {
            signed(value).map(|value| {
                Operation::Heat(HeatCommand::Attribute { attribute: attribute as u16, value })
            })
        })?;
    }
    let n = nullable(value)?;
    let u16v = |n: Option<u64>| n.and_then(|n| u16::try_from(n).ok());
    let u8v = |n: Option<u64>| n.and_then(|n| u8::try_from(n).ok());
    Some(match (cluster, attribute) {
        // A pump's OperationMode and ControlMode.
        (0x0200, 0x20 | 0x21) => Operation::PumpMode { attribute: attribute as u16, value: u8v(n)? },
        (ON_OFF, 0x4001) => Operation::Lighting(LightingCommand::OnTime(u16v(n)?)),
        (ON_OFF, 0x4002) => Operation::Lighting(LightingCommand::OffWaitTime(u16v(n)?)),
        (ON_OFF, 0x4003) => Operation::Lighting(LightingCommand::Startup(match n {
            None => None,
            n => Some(u8v(n)?),
        })),
        (LEVEL, 0x000F) => Operation::Level(LevelCommand::Options(u8v(n)?)),
        (LEVEL, 0x0011) => Operation::Level(LevelCommand::OnLevel(match n {
            None => None,
            n => Some(u8v(n)?),
        })),
        (LEVEL, 0x4000) => Operation::Level(LevelCommand::Startup(match n {
            None => None,
            n => Some(u8v(n)?),
        })),
        (COLOR, 0x000F) => Operation::Color(ColorCommand::Options(u8v(n)?)),
        // Occupancy Sensing HoldTime: the sensor's own hold timer.
        (0x0406, 0x0003) => Operation::HoldTime(u16v(n)?),
        (0x0080, 0x0000) => Operation::Sensitivity(u8v(n)?),
        (0x0204, 0..=2) => Operation::ThermostatUi { attribute: attribute as u16, value: u8v(n)? },
        // Window Covering Mode.
        (0x0102, 0x0017) => Operation::Cover(CoverCommand::Mode(u8v(n)?)),
        (COLOR, 0x4010) => Operation::Color(ColorCommand::Startup(match n {
            None => None,
            n => Some(u16v(n)?),
        })),
        _ => return None,
    })
}

/// Whether a command of `cluster` comes with its fields to carry out, not
/// as effects.
pub fn by_fields(cluster: u32) -> bool {
    matches!(cluster, ON_OFF | LEVEL | COLOR | THERMOSTAT | CONFIGURATION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use weft_tlv::Element;

    fn fields(v: &[(u8, Value)]) -> Value {
        Value::Structure(
            v.iter()
                .map(|(t, v)| Element {
                    tag: Tag::Context(*t),
                    value: v.clone(),
                })
                .collect(),
        )
    }

    #[test]
    fn move_to_level_with_on_off() {
        let f = fields(&[
            (0, Value::Unsigned(128)),
            (1, Value::Null),
            (2, Value::Unsigned(1)),
            (3, Value::Unsigned(0)),
        ]);
        let op = command(Kind::DimmableLight, LEVEL, 4, &f).unwrap();
        assert!(matches!(
            op,
            Operation::Level(LevelCommand::Action {
                action: LevelAction::To { level: 128, transition: None },
                with_on_off: true,
                mask: 1,
                overrides: 0,
            })
        ));
    }

    #[test]
    fn timed_off_limits() {
        let f = fields(&[
            (0, Value::Unsigned(1)),
            (1, Value::Unsigned(u64::from(u16::MAX))),
            (2, Value::Unsigned(0)),
        ]);
        assert_eq!(
            command(Kind::OnOffLight, ON_OFF, 0x42, &f).err(),
            Some(Status::CONSTRAINT_ERROR)
        );
    }

    /// A field the device has and takes goes to it with its whole int64. Any
    /// other is refused here, so nothing is sent.
    #[test]
    fn set_field_takes_the_device_s_writable_fields() {
        let radar = Kind::DeviceConfiguration(504);
        let set = |kind, field, value| {
            command(kind, CONFIGURATION, 0, &fields(&[(0, Value::Unsigned(field)), (1, value)]))
        };
        assert!(matches!(
            set(radar, 7, Value::Signed(1_500_000)),
            Ok(Operation::Configure { field: 7, value: 1_500_000 })
        ));
        assert!(matches!(
            set(Kind::DeviceConfiguration(491_520), 17, Value::Signed(-1)),
            Ok(Operation::Configure { field: 17, value: -1 })
        ));
        // Read-only, another device's, and no field at all.
        for field in [3, 9, 31, u64::from(u32::MAX)] {
            assert_eq!(set(radar, field, Value::Signed(0)).err(), Some(Status::CONSTRAINT_ERROR));
        }
        assert_eq!(
            set(Kind::OnOffLight, 4, Value::Signed(0)).err(),
            Some(Status::UNSUPPORTED_CLUSTER)
        );
    }

    /// A relative change goes to the thermostat as one: an absolute value
    /// worked out here could undo a turn of its knob not yet reported.
    #[test]
    fn a_setpoint_is_raised_by_the_thermostat() {
        let heat = Kind::HeatThermostat(matter_api::HeatLimits { minimum: 500, maximum: 3000 });
        let f = fields(&[(0, Value::Unsigned(0)), (1, Value::Signed(-5))]);
        assert!(by_fields(THERMOSTAT));
        assert!(matches!(
            command(heat, THERMOSTAT, 0, &f),
            Ok(Operation::Heat(HeatCommand::RaiseMode { mode: 0, amount: -5 }))
        ));
    }

    #[test]
    fn color_on_a_light_without_color() {
        let f = fields(&[(0, Value::Unsigned(0)), (1, Value::Unsigned(0))]);
        assert_eq!(
            command(Kind::DimmableLight, COLOR, 0x47, &f).err(),
            Some(Status::UNSUPPORTED_CLUSTER)
        );
    }

    #[test]
    fn scene_sets_level_before_on() {
        let ops = effects(
            Kind::DimmableLight,
            &[
                Effect::Level { level: 40, transition_ms: 1050 },
                Effect::OnOff { on: true, transition_ms: 0 },
            ],
            Identifies { physically: true, effects: true },
            &|_, _| None,
        )
        .unwrap();
        assert!(matches!(
            ops[..],
            [
                Operation::Level(LevelCommand::Action {
                    action: LevelAction::To { level: 40, transition: Some(11) },
                    mask: 1,
                    overrides: 1,
                    ..
                }),
                Operation::Power(PowerCommand::On),
            ]
        ));
    }

    /// A scene's hue reaches the lamp in the mode it was stored in, and as
    /// the CurrentHue that was shown: every one of them, to the unit.
    #[test]
    fn a_scene_s_hue_keeps_its_mode_and_value() {
        let lamp = ColorFeatures {
            hue_saturation: true,
            enhanced_hue: true,
            xy: false,
            temperature: None,
            startup_temperature: false,
        };
        let sent = |hue: u16, enhanced| {
            let e = ColorEffect::HueSaturation { hue: Some(hue), saturation: Some(88), enhanced, transition_ms: 0 };
            scene_color(lamp, &e, (1, 1))
        };
        for shown in 0..=254u8 {
            // As Weft keeps a CurrentHue (App 3.2.7.12).
            let hue = (f64::from(shown) * 65535.0 / 254.0).round() as u16;
            assert!(matches!(sent(hue, false), Some(ColorCommand::HueSaturation { hue, .. }) if hue == shown));
        }
        assert!(matches!(sent(11264, true), Some(ColorCommand::EnhancedHueSaturation { hue: 11264, .. })));
    }

    #[test]
    fn startup_written() {
        assert!(matches!(
            written(ON_OFF, 0x4003, &Value::Null),
            Some(Operation::Lighting(LightingCommand::Startup(None)))
        ));
        assert!(written(ON_OFF, 0x0000, &Value::Bool(true)).is_none());
    }
}

#[cfg(test)]
mod identify_tests {
    use super::*;

    #[test]
    fn identify_goes_to_a_device_that_identifies() {
        let e = [Effect::Identify { time: 3 }];
        let on = Identifies { physically: true, effects: false };
        let off = Identifies { physically: false, effects: false };
        assert!(matches!(effects(Kind::OnOffLight, &e, on, &|_, _| None).unwrap()[..], [Operation::Identify(3)]));
        assert!(effects(Kind::OnOffLight, &e, off, &|_, _| None).unwrap().is_empty());
    }

    #[test]
    fn a_mode_change_goes_to_the_device() {
        let e = [Effect::Mode { cluster: 0x0050, mode: 2 }];
        let off = Identifies { physically: false, effects: false };
        assert!(matches!(effects(Kind::ModeSelect, &e, off, &|_, _| None).unwrap()[..], [Operation::SelectMode(2)]));
    }

    #[test]
    fn a_granted_lock_operation_goes_to_the_lock() {
        use weft_node::app::door_lock::Operation as Op;
        let off = Identifies { physically: false, effects: false };
        let e = |operation| {
            [Effect::DoorLock(DoorLockEffect::Operate {
                operation,
                source: 7,
                user: None,
                credentials: vec![],
                pin: None,
            })]
        };
        assert!(matches!(effects(Kind::DoorLock, &e(Op::Lock), off, &|_, _| None).unwrap()[..], [Operation::Lock(true)]));
        assert!(matches!(effects(Kind::DoorLock, &e(Op::Unlock), off, &|_, _| None).unwrap()[..], [Operation::Lock(false)]));
    }

    #[test]
    fn a_closure_moves_its_barrier_fully() {
        let off = Identifies { physically: false, effects: false };
        let m = |position| {
            [Effect::ClosureControl(cl::Action::MoveTo { position: Some(position), latch: None, speed: None })]
        };
        let run = |e: &[Effect]| effects(Kind::Barrier, e, off, &|_, _| None);
        assert!(matches!(run(&m(0)).unwrap()[..], [Operation::Barrier(Some(0))]));
        assert!(matches!(run(&m(1)).unwrap()[..], [Operation::Barrier(Some(100))]));
        assert!(matches!(run(&m(4)).unwrap()[..], [Operation::Barrier(Some(100))]));
        assert!(run(&m(2)).is_err());
        assert!(matches!(run(&[Effect::ClosureControl(cl::Action::Stop)]).unwrap()[..], [Operation::Barrier(None)]));
    }

    #[test]
    fn a_valve_opens_and_closes_with_on_off() {
        use weft_node::app::valve::Motion;
        let off = Identifies { physically: false, effects: false };
        let m = |open| [Effect::Valve(Motion { open, level: None, duration_s: Some(60) })];
        assert!(matches!(
            effects(Kind::WaterValve, &m(true), off, &|_, _| None).unwrap()[..],
            [Operation::Power(PowerCommand::On)]
        ));
        assert!(matches!(
            effects(Kind::WaterValve, &m(false), off, &|_, _| None).unwrap()[..],
            [Operation::Power(PowerCommand::Off)]
        ));
    }
}

#[cfg(test)]
mod thermostat_tests {
    use super::*;
    use weft_node::app::thermostat::ThermostatEffect;

    #[test]
    fn only_changed_settings_go_to_the_device() {
        let t = ThermostatEffect {
            system_mode: 4,
            occupied_heating: Some(2100),
            occupied_cooling: None,
            unoccupied_heating: Some(1600),
            unoccupied_cooling: None,
        };
        let held = |a: u32| match a {
            0x1C => Some(4),
            0x12 => Some(2000),
            0x14 => Some(1600),
            _ => None,
        };
        let ops = thermostat(&t, &held);
        assert!(matches!(
            ops[..],
            [Operation::Heat(HeatCommand::Attribute { attribute: 0x12, value: 2100 })]
        ));
    }

    #[test]
    fn written_limits_go_to_the_device() {
        assert!(matches!(
            written(0x0201, 0x15, &Value::Signed(700)),
            Some(Operation::Heat(HeatCommand::Attribute { attribute: 0x15, value: 700 }))
        ));
        assert!(written(0x0201, 0x12, &Value::Signed(2100)).is_none());
        assert!(matches!(
            written(0x0201, 0x10, &Value::Signed(-5)),
            Some(Operation::Heat(HeatCommand::Attribute { attribute: 0x10, value: -5 }))
        ));
    }
}
