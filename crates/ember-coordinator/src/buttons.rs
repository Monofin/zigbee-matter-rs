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
}

impl Button {
    pub fn resolve(
        maker: &str,
        model: &str,
        ep: &Endpoint<'_>,
        device: u16,
    ) -> Result<Option<Self>> {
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
        }
    }

    pub fn coordinator_endpoint(&self) -> u8 {
        if self.cluster() == 0xfc80 { 5 } else { 1 }
    }

    /// Only reviewed command clients require this admission binding. The Tuya
    /// action server keeps its existing server/reporting setup.
    pub fn command_binding(&self) -> Option<(u16, u8)> {
        matches!(self, Self::Commands { .. }).then(|| (self.cluster(), self.coordinator_endpoint()))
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
