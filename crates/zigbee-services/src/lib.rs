//! Transport-independent Zigbee server services. No MQTT, Matter, serial I/O or
//! background tasks: the session owner supplies identity, time and delivery.
pub mod ota;
mod responses;
mod time;
pub use jiff::Timestamp;
use responses::Outcome;
use serde::Deserialize;
use zigbee_devices::tuya::{self, household::Device};
use zigbee_zcl::{Direction, Frame, FrameType};

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// IANA zone, explicitly independent of the container's local timezone.
    pub time_zone: String,
    /// Site policy, not inferred from transport connectivity. None is unknown.
    pub gateway_internet: Option<bool>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            time_zone: "UTC".into(),
            gateway_internet: None,
        }
    }
}

#[derive(Default)]
pub struct Dispatch {
    /// An owned request must not be offered to an unrelated transaction waiter.
    pub consumed: bool,
    pub reply: Option<Vec<u8>>,
    /// Some(None) explicitly clears a previously known MCU version.
    pub mcu_version: Option<Option<String>>,
}
pub struct Server {
    time: time::Server,
    gateway_internet: Option<bool>,
}
impl Server {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            time: time::Server::new(&config.time_zone)?,
            gateway_internet: config.gateway_internet,
        })
    }
    /// A frame is eligible for this service before any identity lookup. The
    /// caller must still verify membership, profile and endpoints before handle.
    pub fn interested(cluster: u16, body: &[u8]) -> bool {
        let Ok(frame) = Frame::decode(body) else {
            return false;
        };
        let h = frame.header;
        h.manufacturer.is_none()
            && match cluster {
                ota::CLUSTER => {
                    h.direction == Direction::ClientToServer
                        && h.frame_type == FrameType::ClusterSpecific
                }
                0x000a => {
                    h.direction == Direction::ClientToServer
                        && h.frame_type == FrameType::General
                        && !matches!(h.command_id, 1 | 4 | 7 | 9 | 11 | 13 | 16 | 18 | 20 | 22)
                }
                0xef00 => {
                    h.direction == Direction::ServerToClient
                        && h.frame_type == FrameType::ClusterSpecific
                        && matches!(h.command_id, 1 | 2 | 5 | 6 | 0x0a | 0x11 | 0x24 | 0x25)
                }
                _ => false,
            }
    }
    pub fn handle(
        &mut self,
        kind: u8,
        cluster: u16,
        body: &[u8],
        device: Option<Device>,
        now: Timestamp,
    ) -> Dispatch {
        if !matches!(kind, 0 | 1) || !Self::interested(cluster, body) {
            return Dispatch::default();
        }
        let frame = Frame::decode(body).expect("validated header");
        if cluster == time::CLUSTER {
            return Dispatch {
                consumed: true,
                reply: match self.time.handle(frame, now) {
                    Ok(reply) => reply,
                    Err(outcome) => outcome.default_reply(kind, frame),
                },
                mcu_version: None,
            };
        }
        let Some(device) = device else {
            return Dispatch::default();
        };
        let mut result = Dispatch::default();
        let outcome = match frame.header.command_id {
            0x24 => {
                let Some(epoch) = device.time_epoch() else {
                    return result;
                };
                result.consumed = true;
                match epoch.response(frame, now.as_second(), self.time.utc_offset_seconds(now)) {
                    Ok(wire) => {
                        result.reply = Some(wire);
                        return result;
                    }
                    Err(tuya::TimeError::Malformed) => Outcome::Malformed,
                    Err(tuya::TimeError::Unavailable) => Outcome::Failure,
                }
            }
            0x25 if device.supports(tuya::Service::GatewayStatus) => {
                result.consumed = true;
                match (frame.payload.len(), self.gateway_internet) {
                    (2, Some(online)) => {
                        result.reply = tuya::services::gateway_reply(frame, online);
                        return result;
                    }
                    (2, None) => Outcome::Failure,
                    _ => Outcome::Malformed,
                }
            }
            0x11 if device.supports(tuya::Service::McuVersion) => match frame.payload {
                [_, _, v] => {
                    result.mcu_version = Some(tuya::services::version(*v));
                    Outcome::Success
                }
                _ => Outcome::Malformed,
            },
            _ if device.accepts(frame) => match device.observe(frame) {
                Ok(_) => Outcome::Success,
                Err(_) => Outcome::Malformed,
            },
            _ => return result,
        };
        // Reports and version responses remain available to a correlated waiter
        // and the application. A protocol ACK is not a Matter datapoint mapping.
        result.reply = outcome.default_reply(kind, frame);
        result
    }
}

/// Tuya Zigbee Generic Interfaces: TY_DATA_QUERY (0x03) has no payload.
/// Enable the read-all request for the reviewed mains outlet families only.
/// It is not a retry or a claim that every firmware will answer.
pub fn datapoint_query(device: Device, sequence: u8) -> Option<[u8; 3]> {
    use tuya::household::Family;
    matches!(
        device.family(),
        // Covers too: a curtain motor reports its position only after it moves,
        // so without a read-all a controller would see it unreachable until then.
        Family::MeteredSwitch | Family::DoubleSocket | Family::Cover
    )
    .then_some([0x11, sequence, 0x03])
}

#[cfg(test)]
mod tests {
    use super::*;
    fn device(maker: &str) -> Device {
        Device::resolve(
            maker,
            "TS0601",
            &zigbee_devices::Endpoint {
                id: 1,
                profile: 0x104,
                servers: &[0, 0xef00],
                clients: &[],
            },
        )
        .unwrap()
        .unwrap()
    }
    fn server(internet: Option<bool>) -> Server {
        Server::new(&Config {
            time_zone: "Europe/London".into(),
            gateway_internet: internet,
        })
        .unwrap()
    }
    fn now() -> Timestamp {
        "2026-07-01T12:00:00Z".parse().unwrap()
    }
    #[test]
    fn tuya_clock_is_profile_selected_and_echoes_both_sequences() {
        let mut server = server(None);
        let frame = [0x19, 0x43, 0x24, 0x12, 0x34];
        let curtain = device("_TZE200_cowvfni3");
        let result = server.handle(0, 0xef00, &frame, Some(curtain), now());
        let reply = result.reply.unwrap();
        assert!(result.consumed);
        assert_eq!(&reply[..5], &[0x11, 0x43, 0x24, 0x12, 0x34]);
        let utc = u32::from_be_bytes(reply[5..9].try_into().unwrap());
        let local = u32::from_be_bytes(reply[9..13].try_into().unwrap());
        assert_eq!(utc, i64::try_from(now().as_second()).unwrap() as u32);
        assert_eq!(local - utc, 3600);
        for profile in [None, Some(device("_TZE284_oitavov2"))] {
            assert!(
                server
                    .handle(0, 0xef00, &frame, profile, now())
                    .reply
                    .is_none()
            );
        }
        for kind in [2, 3, 4, 5] {
            assert!(
                server
                    .handle(kind, 0xef00, &frame, Some(curtain), now())
                    .reply
                    .is_none()
            );
        }
        let bad = server
            .handle(0, 0xef00, &frame[..4], Some(curtain), now())
            .reply
            .unwrap();
        assert_eq!(bad, [0x10, 0x43, 11, 0x24, 0x80]);
    }
    #[test]
    fn gateway_status_is_explicit_policy_and_version_is_not_a_mqtt_property() {
        let peer = Some(device("_TZE284_oitavov2"));
        for (policy, tail) in [
            (Some(false), vec![0x25, 1, 2, 0]),
            (Some(true), vec![0x25, 1, 2, 1]),
            (None, vec![11, 0x25, 1]),
        ] {
            let answer = server(policy).handle(0, 0xef00, &[0x19, 8, 0x25, 1, 2], peer, now());
            assert_eq!(answer.reply.unwrap()[2..], tail);
        }
        let mut server = server(None);
        let reply = server.handle(0, 0xef00, &[0x09, 8, 0x11, 1, 2, 0x98], peer, now());
        assert_eq!(reply.mcu_version, Some(Some("2.1.8".into())));
        assert!(!reply.consumed);
        assert_eq!(reply.reply.unwrap(), [0x10, 8, 11, 0x11, 0]);
        assert_eq!(
            server
                .handle(0, 0xef00, &[0x19, 8, 0x11, 1, 2, 0], peer, now())
                .mcu_version,
            Some(None)
        );
        assert!(
            server
                .handle(0, 0xef00, &[0x19, 8, 0x11, 1], peer, now())
                .mcu_version
                .is_none()
        );
    }
    #[test]
    fn reports_keep_the_application_path_and_default_responses_do_not_loop() {
        let mut server = server(None);
        let peer = Some(device("_TZE284_oitavov2"));
        for command in [2, 5, 6, 10] {
            let frame = [0x09, 7, command, 0, 2, 3, 2, 0, 4, 0, 0, 0, 42];
            let dispatch = server.handle(0, 0xef00, &frame, peer, now());
            assert!(!dispatch.consumed);
            assert_eq!(dispatch.reply.unwrap(), [0x10, 7, 11, command, 0]);
            assert_eq!(
                server
                    .handle(0, 0xef00, &frame[..12], peer, now())
                    .reply
                    .unwrap()[4],
                0x80
            );
        }
        for cluster in [10, 0xef00] {
            for bytes in [
                &[0x10, 3, 11, 0, 0][..],
                &[0x18, 3, 11, 0, 0],
                &[0x1c, 1, 2, 3, 0],
            ] {
                assert!(
                    server
                        .handle(0, cluster, bytes, peer, now())
                        .reply
                        .is_none()
                );
            }
        }
    }
    #[test]
    fn standard_time_preserves_direction_tsn_and_rejects_partial_responses() {
        let mut server = server(None);
        let reply = server
            .handle(0, 10, &[0x10, 91, 0, 0, 0, 7, 0], None, now())
            .reply
            .unwrap();
        assert_eq!(&reply[..3], &[0x18, 91, 1]);
        let utc = u32::from_le_bytes(reply[7..11].try_into().unwrap());
        assert_eq!(i64::from(utc), now().as_second() - 946684800);
        assert_eq!(
            u32::from_le_bytes(reply[15..19].try_into().unwrap()) - utc,
            3600
        );
        let mut oversized = vec![0x10, 9, 0];
        for id in 0..9u16 {
            oversized.extend(id.to_le_bytes());
        }
        // Includes unsupported 8: this still fits. Repeated maximum-width values don't.
        oversized.extend([0, 0]);
        assert_eq!(
            server.handle(0, 10, &oversized, None, now()).reply.unwrap(),
            [0x18, 9, 11, 0, 0x89]
        );
        assert!(
            Server::new(&Config {
                time_zone: "Not/AZone".into(),
                gateway_internet: None
            })
            .is_err()
        );
    }
}
