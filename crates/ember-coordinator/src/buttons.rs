//! Completed gestures from the shared, reviewed device profiles. Physical press
//! edges are not inferred from unrelated On/Off traffic or replayed on restart.
use anyhow::Result;
use std::{cell::RefCell, time::Instant};
use zigbee_devices::{
    Endpoint,
    input::{Input, Inputs},
    tuya::{Button as Tuya, ButtonAction},
};
use zigbee_zcl::Frame;

pub enum Button {
    Tuya(Tuya),
    Commands {
        input: RefCell<Input>,
        cluster: u16,
        endpoint: u8,
    },
    /// One physical key of a multi-key IKEA remote. Each key is its own Matter
    /// switch. A hold completes at the release that follows this key's hold.
    Key {
        input: RefCell<Input>,
        clusters: &'static [u16],
        endpoint: u8,
        key: &'static Key,
        holding: std::cell::Cell<bool>,
    },
}

/// The upstream decoder's actions that belong to one physical key.
pub struct Key {
    pub name: &'static str,
    press: &'static str,
    hold: &'static str,
    release: &'static str,
}

const fn key(
    name: &'static str,
    press: &'static str,
    hold: &'static str,
    release: &'static str,
) -> Key {
    Key {
        name,
        press,
        hold,
        release,
    }
}

// The switch's release names no key, so it ends whichever key was held.
static IKEA_SWITCH: [Key; 2] = [
    key("on", "on", "brightness_move_up", "brightness_stop"),
    key("off", "off", "brightness_move_down", "brightness_stop"),
];
static IKEA_REMOTE: [Key; 5] = [
    key("toggle", "toggle", "toggle_hold", "toggle_hold"),
    key(
        "up",
        "brightness_up_click",
        "brightness_up_hold",
        "brightness_up_release",
    ),
    key(
        "down",
        "brightness_down_click",
        "brightness_down_hold",
        "brightness_down_release",
    ),
    key(
        "left",
        "arrow_left_click",
        "arrow_left_hold",
        "arrow_left_release",
    ),
    key(
        "right",
        "arrow_right_click",
        "arrow_right_hold",
        "arrow_right_release",
    ),
];

/// Keys of a reviewed multi-key remote, with the clusters its commands use.
fn keyed(maker: &str, model: &str) -> Option<(&'static [Key], &'static [u16])> {
    match (maker, model) {
        ("IKEA of Sweden", "TRADFRI on/off switch") => Some((&IKEA_SWITCH, &[6, 8])),
        ("IKEA of Sweden", "TRADFRI remote control") => Some((&IKEA_REMOTE, &[5, 6, 8])),
        _ => None,
    }
}

/// The key names a source must choose from, or none for a single-key button.
pub fn keys(maker: &str, model: &str) -> Vec<&'static str> {
    keyed(maker, model).map_or_else(Vec::new, |(keys, _)| keys.iter().map(|k| k.name).collect())
}

impl Button {
    pub fn resolve(
        maker: &str,
        model: &str,
        ep: &Endpoint<'_>,
        device: u16,
    ) -> Result<Option<Self>> {
        Self::resolve_key(maker, model, ep, device, None)
    }

    /// A multi-key remote needs `key`; a single-key button refuses one.
    pub fn resolve_key(
        maker: &str,
        model: &str,
        ep: &Endpoint<'_>,
        device: u16,
        key: Option<&str>,
    ) -> Result<Option<Self>> {
        if let Some((keys, clusters)) = keyed(maker, model) {
            let Some(key) = key.and_then(|name| keys.iter().find(|k| k.name == name)) else {
                return Ok(None);
            };
            let Some(input) = Inputs::builtin()?.resolve(maker, model, ep, device) else {
                return Ok(None);
            };
            return Ok(Some(Self::Key {
                input: RefCell::new(input),
                clusters,
                endpoint: ep.id,
                key,
                holding: std::cell::Cell::new(false),
            }));
        }
        if key.is_some() {
            return Ok(None);
        }
        if let Some(button) = Tuya::resolve(maker, model, ep) {
            return Ok(Some(Self::Tuya(button)));
        }
        let Some(input) = Inputs::builtin()?.resolve(maker, model, ep, device) else {
            return Ok(None);
        };
        // Both families report a completed single/double gesture. SOMRIG also
        // reports press/hold edges; wait for its release to complete a hold.
        let cluster = match (maker, model) {
            ("eWeLink", "SNZB-01P") => 6,
            ("IKEA of Sweden", "SOMRIG shortcut button") => 0xfc80,
            _ => return Ok(None),
        };
        Ok(Some(Self::Commands {
            input: RefCell::new(input),
            cluster,
            endpoint: ep.id,
        }))
    }

    pub fn cluster(&self) -> u16 {
        match self {
            Self::Tuya(_) => 6,
            Self::Commands { cluster, .. } => *cluster,
            Self::Key { .. } => 6,
        }
    }

    /// Every cluster whose commands can carry this button's gestures.
    pub fn clusters(&self) -> Vec<u16> {
        match self {
            Self::Key { clusters, .. } => clusters.to_vec(),
            _ => vec![self.cluster()],
        }
    }

    pub fn coordinator_endpoint(&self) -> u8 {
        if self.cluster() == 0xfc80 { 5 } else { 1 }
    }

    /// Only reviewed command clients require this admission binding. The Tuya
    /// action server keeps its existing server/reporting setup.
    pub fn command_binding(&self) -> Option<(u16, u8)> {
        matches!(self, Self::Commands { .. } | Self::Key { .. })
            .then(|| (self.cluster(), self.coordinator_endpoint()))
    }

    pub fn action(
        &self,
        profile: u16,
        cluster: u16,
        source: u8,
        destination: u8,
        frame: Frame<'_>,
        received: Instant,
    ) -> Option<ButtonAction> {
        match self {
            Self::Tuya(button) => button.action(profile, cluster, source, destination, frame),
            Self::Commands {
                input,
                cluster: expected,
                endpoint,
            } => {
                if profile != 0x0104
                    || cluster != *expected
                    || source != *endpoint
                    || !(matches!(destination, 1 | 0xff)
                        || destination == self.coordinator_endpoint())
                {
                    return None;
                }
                let effects = input.borrow_mut().handle(cluster, frame, received).ok()?;
                effects.into_iter().find_map(|(name, value)| {
                    if name != "action" {
                        return None;
                    }
                    match value.as_str()? {
                        "single" | "1_short_release" | "2_short_release" => {
                            Some(ButtonAction::Single)
                        }
                        "double" | "1_double_press" | "2_double_press" => {
                            Some(ButtonAction::Double)
                        }
                        "long" | "1_long_release" | "2_long_release" => Some(ButtonAction::Hold),
                        _ => None,
                    }
                })
            }
            Self::Key {
                input,
                clusters,
                endpoint,
                key,
                holding,
            } => {
                if profile != 0x0104
                    || !clusters.contains(&cluster)
                    || source != *endpoint
                    || !matches!(destination, 1 | 0xff)
                {
                    return None;
                }
                let effects = input.borrow_mut().handle(cluster, frame, received).ok()?;
                let action = effects
                    .into_iter()
                    .find_map(|(name, value)| (name == "action").then_some(value))?;
                let action = action.as_str()?;
                if action == key.press {
                    holding.set(false);
                    Some(ButtonAction::Single)
                } else if action == key.hold && key.hold == key.release {
                    // This key reports only the completed hold.
                    holding.set(false);
                    Some(ButtonAction::Hold)
                } else if action == key.hold {
                    holding.set(true);
                    None
                } else if action == key.release && holding.replace(false) {
                    Some(ButtonAction::Hold)
                } else {
                    // Another key's press or hold ends any hold of this one.
                    holding.set(false);
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn receive(button: &Button, source: u8, body: &[u8]) -> Option<ButtonAction> {
        button.action(
            0x104,
            button.cluster(),
            source,
            1,
            Frame::decode(body).unwrap(),
            Instant::now(),
        )
    }
    #[test]
    fn sonoff_completed_commands_need_the_reviewed_fingerprint() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[6],
        };
        let button = Button::resolve("eWeLink", "SNZB-01P", &ep, 0)?.unwrap();
        for (command, action) in [
            (2, ButtonAction::Single),
            (1, ButtonAction::Double),
            (0, ButtonAction::Hold),
        ] {
            assert_eq!(receive(&button, 1, &[0x11, 1, command]), Some(action));
            assert_eq!(receive(&button, 2, &[0x11, 1, command]), None);
            assert_eq!(receive(&button, 1, &[0x19, 1, command]), None);
        }
        assert!(Button::resolve("other", "SNZB-01P", &ep, 0)?.is_none());
        assert!(Button::resolve("eWeLink", "SNZB-01P", &ep, 2)?.is_none());
        Ok(())
    }
    #[test]
    fn ikea_switch_keys_are_separate_switches_and_holds_complete_on_release() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[6, 8],
        };
        let model = "TRADFRI on/off switch";
        let maker = "IKEA of Sweden";
        assert!(Button::resolve(maker, model, &ep, 0x0820)?.is_none());
        assert!(Button::resolve_key(maker, model, &ep, 0x0820, Some("left"))?.is_none());
        assert_eq!(keys(maker, model), ["on", "off"]);
        let on = Button::resolve_key(maker, model, &ep, 0x0820, Some("on"))?.unwrap();
        let off = Button::resolve_key(maker, model, &ep, 0x0820, Some("off"))?.unwrap();
        assert_eq!(on.clusters(), [6, 8]);
        let send = |button: &Button, cluster: u16, body: &[u8]| {
            button.action(
                0x104,
                cluster,
                1,
                1,
                Frame::decode(body).unwrap(),
                Instant::now(),
            )
        };
        let (press_on, press_off) = ([0x01, 1, 1], [0x01, 2, 0]);
        let (move_up, move_down, stop) = ([0x01, 3, 5, 0, 83], [0x01, 4, 1, 1, 83], [0x01, 5, 7]);
        assert_eq!(send(&on, 6, &press_on), Some(ButtonAction::Single));
        assert_eq!(send(&off, 6, &press_on), None);
        assert_eq!(send(&off, 6, &press_off), Some(ButtonAction::Single));
        assert_eq!(send(&on, 8, &move_up), None);
        assert_eq!(send(&off, 8, &move_up), None);
        assert_eq!(send(&on, 8, &stop), Some(ButtonAction::Hold));
        assert_eq!(send(&off, 8, &stop), None);
        assert_eq!(send(&off, 8, &move_down), None);
        assert_eq!(send(&off, 8, &stop), Some(ButtonAction::Hold));
        assert_eq!(
            send(&on, 8, &stop),
            None,
            "a release without a hold is no gesture"
        );
        assert!(Button::resolve_key("eWeLink", "SNZB-01P", &ep, 0, Some("on"))?.is_none());
        Ok(())
    }
    #[test]
    fn ikea_remote_arrows_use_the_scene_cluster() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[5, 6, 8],
        };
        let (maker, model) = ("IKEA of Sweden", "TRADFRI remote control");
        assert_eq!(
            keys(maker, model),
            ["toggle", "up", "down", "left", "right"]
        );
        let left = Button::resolve_key(maker, model, &ep, 0x0820, Some("left"))?.unwrap();
        let toggle = Button::resolve_key(maker, model, &ep, 0x0820, Some("toggle"))?.unwrap();
        let send = |button: &Button, cluster: u16, body: &[u8]| {
            button.action(
                0x104,
                cluster,
                1,
                1,
                Frame::decode(body).unwrap(),
                Instant::now(),
            )
        };
        let arrow_left = [0x05, 0x7c, 0x11, 1, 7, 1, 1, 13, 0];
        assert_eq!(send(&left, 5, &arrow_left), Some(ButtonAction::Single));
        assert_eq!(send(&toggle, 5, &arrow_left), None);
        assert_eq!(send(&toggle, 6, &[0x01, 2, 2]), Some(ButtonAction::Single));
        assert_eq!(send(&left, 6, &[0x01, 2, 2]), None);
        Ok(())
    }
    #[test]
    fn somrig_each_endpoint_emits_only_completed_gestures() -> Result<()> {
        for endpoint in [1, 2] {
            let ep = Endpoint {
                id: endpoint,
                profile: 0x104,
                servers: &[0, 0xfc80],
                clients: &[0xfc80],
            };
            let button =
                Button::resolve("IKEA of Sweden", "SOMRIG shortcut button", &ep, 6)?.unwrap();
            for (command, expected) in [
                (1, None),
                (3, Some(ButtonAction::Single)),
                (6, Some(ButtonAction::Double)),
                (1, None),
                (2, None),
                (4, Some(ButtonAction::Hold)),
            ] {
                let frame = [0x15, 0x7c, 0x11, 1, command, 0];
                assert_eq!(receive(&button, endpoint, &frame), expected);
            }
            // A manufacturer mismatch cannot become a legitimate button action.
            assert_eq!(
                receive(&button, endpoint, &[0x15, 0x7d, 0x11, 1, 3, 0]),
                None
            );
        }
        Ok(())
    }
}
