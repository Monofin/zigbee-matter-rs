//! The legacy cover protocol distinguishes a requested position (DP 2) from an
//! arrived position (DP 3). Do not flatten the two into a measured position or
//! manufacture a stopped report after a quiet interval.
//!
//! Reviewed reference: zigbee-herdsman-converters@ed29f800, lib/legacy.ts,
//! `tuya_cover`, and its manufacturer-documentation discussion in issue #1159.
//! The shared Device still owns manufacturer selection and every write encoding.
use crate::{controls::Mutation, observed::Observation};
use anyhow::{Result, ensure};
use ember_coordinator::{
    ash::Ezsp,
    device_reports::{Directory, Report},
};
use matter_frontend::{CoverCommand, Operation};
use std::time::Instant;
use zigbee_devices::tuya::household::{CLUSTER, Device, Family};
use zigbee_zcl::Frame;

const MATTER: u32 = 0x0102;

/// Find every standard cover view affected by a control, including the optional
/// configuration interface. Both interfaces operate the same physical motor.
pub fn targets(
    routes: &crate::tuya::Routes,
    endpoint: u16,
    operation: Operation,
) -> Vec<(u16, &crate::tuya::Projection, CoverCommand)> {
    let (source, command) = match operation {
        Operation::Cover(command) => match routes.cover(endpoint) {
            Some(source) => (source, command),
            None => return vec![],
        },
        Operation::Configure { field, value } => {
            let Some(source) = routes.configuration(endpoint) else {
                return vec![];
            };
            if source.device.family() != Family::Cover {
                return vec![];
            }
            let command = match matter_frontend::configuration::field(field).map(|f| f.name) {
                Some("position") if (0..=100).contains(&value) => {
                    CoverCommand::Position((100 - value) as u16 * 100)
                }
                Some("state") => match value {
                    0 => CoverCommand::Close,
                    1 => CoverCommand::Open,
                    2 => CoverCommand::Stop,
                    _ => return vec![],
                },
                Some("reverse_direction") if (0..=1).contains(&value) => {
                    CoverCommand::Mode(value as u8)
                }
                _ => return vec![],
            };
            (source, command)
        }
        _ => return vec![],
    };
    routes
        .0
        .iter()
        .flat_map(|(&id, projections)| {
            projections
                .iter()
                .filter(move |p| p.peer == source.peer && p.cover.is_some())
                .map(move |p| (id, p, command))
        })
        .collect()
}

#[derive(Clone, Default)]
pub struct Reports {
    /// An arrival establishes a stationary origin. The next move consumes it;
    /// it cannot establish direction after an intervening unobserved movement.
    arrival: Option<u16>,
    moving: Option<(u16, i64)>,
    /// Radio arrival order is independent of command completion order.
    received: Option<Instant>,
    /// Reports queued before a possibly-applied command cannot restore its old
    /// stationary origin. Reports received during that command remain evidence.
    admitted: Option<Instant>,
}

/// Only DP 3 is an observation of current position. This is also used to keep
/// the development configuration API from confirming a move on its DP 2 echo.
pub fn arrived(frame: Frame<'_>) -> Result<Option<u8>> {
    Ok(positions(frame)?
        .into_iter()
        .rev()
        .find_map(|(dp, position)| (dp == 3).then_some(position)))
}

fn positions(frame: Frame<'_>) -> Result<Vec<(u8, u8)>> {
    let records = zigbee_devices::tuya::decode(
        frame
            .payload
            .get(2..)
            .ok_or_else(|| anyhow::anyhow!("missing Tuya transaction"))?,
    )?;
    let mut values = Vec::new();
    for dp in records {
        if matches!(dp.id, 2 | 3) {
            ensure!(dp.kind == 2, "invalid cover position datatype");
            let bytes: [u8; 4] = dp.bytes.try_into()?;
            let value = u32::from_be_bytes(bytes);
            ensure!(value <= 100, "invalid cover position");
            values.push((dp.id, value as u8));
        }
    }
    Ok(values)
}

/// Whether the motor says in DP 1 that it has stopped. It says so after its
/// arrival, and after a stop, without saying where it stands.
fn stopped(device: Device, frame: Frame<'_>) -> Result<bool> {
    let stop = request(device, CoverCommand::Stop, 0)?;
    let records = zigbee_devices::tuya::decode(
        frame
            .payload
            .get(2..)
            .ok_or_else(|| anyhow::anyhow!("missing Tuya transaction"))?,
    )?;
    Ok(records
        .iter()
        .rev()
        .find(|dp| dp.id == 1)
        .is_some_and(|dp| dp.kind == 4 && Some(dp.bytes) == stop.last_chunk::<1>().map(|b| &b[..])))
}

/// Standing still, at a position that is not known. The position from before
/// the move is the one place the motor is known to have left.
fn stopped_somewhere(at: Instant) -> Vec<Observation> {
    [(8, None), (14, None), (11, None), (10, Some(0))]
        .map(|(attr, value)| Observation {
            cluster: MATTER,
            attr,
            value,
            received: at,
        })
        .into()
}

/// The complete stationary tuple at `closed` (percent100ths closed), stamped
/// together. Controllers keep a cover's position only while its status says
/// stationary at the same instant as the position (validity::retained), so a
/// stationary status without the position beside it would let the position
/// lapse even though the motor did not move.
fn stationary_tuple(closed: u16, at: Instant) -> Vec<Observation> {
    vec![
        Observation::known(MATTER, 8, closed / 100, at),
        Observation::known(MATTER, 14, closed, at),
        Observation::known(MATTER, 11, closed, at),
        Observation::known(MATTER, 10, 0, at),
    ]
}

/// The position `endpoint` is published as stationary at, and since when: its
/// OperationalStatus is 0 and CurrentPositionLiftPercent100ths was stamped by
/// the same arrival. Any later target, movement or uncertain control stamps a
/// newer status, so a coherent tuple means no movement is known since then.
pub fn published_stationary(samples: &matter_frontend::Samples, endpoint: u16) -> Option<(u16, Instant)> {
    let status = samples.get(&(endpoint, MATTER, 10))?;
    let position = samples.get(&(endpoint, MATTER, 14))?;
    (status.value == Some(0) && position.received == status.received)
        .then_some(())
        .and(position.value)
        .and_then(|v| u16::try_from(v).ok())
        .filter(|&v| v <= 10000)
        .map(|v| (v, position.received))
}

impl Reports {
    /// Resume from a stationary position published before a restart (the
    /// state cache), when nothing has been learned since start. The motor
    /// sends no arrival when commanded to where it already is, so without the
    /// origin a Close to a closed cover would leave its status unknown.
    pub fn resume(&mut self, origin: u16, at: Instant) {
        if self.received.is_none() && self.admitted.is_none() && self.arrival.is_none() {
            self.arrival = Some(origin);
            self.received = Some(at);
        }
    }

    pub fn observe(
        &mut self,
        device: Device,
        frame: Frame<'_>,
        at: Instant,
    ) -> Result<Vec<Observation>> {
        if device.family() != Family::Cover
            || !device.accepts(frame)
            || self.received.is_some_and(|previous| at <= previous)
            || self.admitted.is_some_and(|since| at < since)
        {
            return Ok(vec![]);
        }
        // Validate the whole DP batch before changing state or publishing anything.
        let positions = positions(frame)?;
        let mut result = Vec::new();
        // The arrival comes just before the motor says it stopped. Without one
        // since the last move began, that report was lost, and is not sent again.
        if positions.is_empty() && self.arrival.is_none() && stopped(device, frame)? {
            self.moving = None;
            self.received = Some(at);
            return Ok(stopped_somewhere(at));
        }
        for (dp, percent_open) in positions {
            let closed = u16::from(100 - percent_open) * 100;
            if dp == 3 {
                self.arrival = Some(closed);
                self.moving = None;
                for (attr, value) in [
                    (8, i64::from(closed / 100)),
                    (14, i64::from(closed)),
                    (11, i64::from(closed)),
                    (10, 0),
                ] {
                    result.push(Observation::known(MATTER, attr, value, at));
                }
            } else if self.arrival == Some(closed) {
                // A target equal to the position the motor last arrived at
                // needs no travel. The motor stays put and will not send an
                // arrival, so it is stationary at that position.
                result.extend(stationary_tuple(closed, at));
            } else {
                let motion = self
                    .arrival
                    .take()
                    .and_then(|origin| {
                        // A target equal to the origin was handled above.
                        if closed < origin { Some(5) } else { Some(10) }
                    })
                    .or_else(|| {
                        self.moving
                            .filter(|(target, _)| *target == closed)
                            .map(|(_, direction)| direction)
                    });
                self.moving = motion.map(|direction| (closed, direction));
                result.push(Observation::known(MATTER, 11, closed, at));
                result.push(Observation {
                    cluster: MATTER,
                    attr: 10,
                    value: motion,
                    received: at,
                });
            }
            self.received = Some(at);
        }
        // One radio batch has one arrival time. The shared observation merger
        // deliberately ignores equal timestamps, so collapse repeated paths here
        // to preserve the final DP in the batch instead of the first one.
        let mut seen = std::collections::BTreeSet::new();
        result.reverse();
        result.retain(|value| seen.insert(value.attr));
        result.reverse();
        Ok(result)
    }

    /// An uncertain mutation may have moved the motor. Retire inference based
    /// on its earlier stationary position. A report received since admission is
    /// stronger evidence than a missing acknowledgement and must survive it.
    pub fn uncertain(&mut self, since: Instant, completed: Instant) -> Vec<Observation> {
        debug_assert!(completed >= since);
        if self.admitted.is_some_and(|previous| since < previous) {
            return vec![];
        }
        self.admitted = Some(since);
        if self.received.is_some_and(|seen| seen >= since) {
            return vec![];
        }
        self.arrival = None;
        self.moving = None;
        vec![
            Observation {
                cluster: MATTER,
                attr: 11,
                value: None,
                received: since,
            },
            Observation {
                cluster: MATTER,
                attr: 10,
                value: None,
                received: since,
            },
        ]
    }

    /// A command acknowledgement establishes a target, never measured motion.
    /// Stop and reversal invalidate direction inference until a fresh arrival.
    pub fn accepted(&mut self, command: CoverCommand, receipt: Acceptance) -> Vec<Observation> {
        debug_assert!(receipt.received >= receipt.sent);
        // Stamp inferred state at admission, not at acknowledgement: a physical
        // report received during this exchange may be delivered afterwards.
        let at = receipt.sent;
        if self.admitted.is_some_and(|previous| at < previous) {
            return vec![];
        }
        self.admitted = Some(at);
        // Physical target/arrival reports received during this transaction are
        // stronger evidence than its later command acknowledgement.
        if self.received.is_some_and(|seen| seen >= receipt.sent) {
            return vec![];
        }
        let origin = self.arrival.take();
        self.moving = None;
        let target = match command {
            CoverCommand::Open => Some(0),
            CoverCommand::Close => Some(10000),
            CoverCommand::Position(value) => Some(((value + 50) / 100) * 100),
            CoverCommand::Stop | CoverCommand::Mode(_) | CoverCommand::TiltPosition(_) => {
                return vec![
                    Observation {
                        cluster: MATTER,
                        attr: 11,
                        value: None,
                        received: at,
                    },
                    Observation {
                        cluster: MATTER,
                        attr: 10,
                        value: None,
                        received: at,
                    },
                ];
            }
        };
        let target = target.unwrap();
        if origin == Some(target) {
            // Commanded to where it already stopped: the motor does not move
            // and sends no arrival. Keep the origin and report it stationary.
            self.arrival = origin;
            return stationary_tuple(target, at);
        }
        vec![
            Observation::known(MATTER, 11, target, at),
            Observation {
                cluster: MATTER,
                attr: 10,
                value: None,
                received: at,
            },
        ]
    }
}

fn request(device: Device, command: CoverCommand, seq: u8) -> Result<Vec<u8>> {
    use serde_json::json;
    ensure!(
        device.family() == Family::Cover,
        "not a reviewed Tuya cover"
    );
    let (property, value) = match command {
        CoverCommand::TiltPosition(_) => anyhow::bail!("Tuya lift-only cover has no tilt axis"),
        CoverCommand::Open => ("state", json!("OPEN")),
        CoverCommand::Close => ("state", json!("CLOSE")),
        CoverCommand::Stop => ("state", json!("STOP")),
        CoverCommand::Position(closed) => {
            ensure!(closed <= 10000, "invalid lift percentage");
            ("position", json!(100 - ((closed + 50) / 100)))
        }
        CoverCommand::Mode(bits) => {
            // Unsupported modes must fail rather than silently performing only
            // the reversal part (Matter Window Covering 5.3.6.21).
            ensure!(bits <= 1, "unsupported cover mode");
            ("options", json!({"reverse_direction":bits != 0}))
        }
    };
    let mut requests = device.set(property, &value, seq)?;
    ensure!(requests.len() == 1, "cover operation must be one write");
    let mut frame = requests.remove(0).frame;
    frame[0] &= !0x10;
    Ok(frame)
}

#[derive(Clone, Copy)]
pub struct Acceptance {
    pub sent: Instant,
    pub received: Instant,
}

pub async fn execute(
    radio: &mut Ezsp<'_>,
    directory: &mut Directory,
    peer: (u64, u8),
    device: Device,
    command: CoverCommand,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&Report) -> Result<()>,
    mutation: &mut Mutation,
) -> Result<Acceptance> {
    // All semantic/range validation precedes address resolution and mutation.
    let mut frame = request(device, command, *seq)?;
    let member = crate::controls::resolve(radio, directory, peer.0, seq, until, other).await?;
    let sent = Instant::now();
    let received = crate::controls::command_ack(
        radio, directory, &member, peer, CLUSTER, &mut frame, seq, until, other, mutation,
    )
    .await?;
    Ok(Acceptance { sent, received })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn device(maker: &str) -> Device {
        Device::resolve(
            maker,
            "TS0601",
            &zigbee_devices::Endpoint {
                id: 1,
                profile: 0x0104,
                servers: &[CLUSTER],
                clients: &[],
            },
        )
        .unwrap()
        .unwrap()
    }
    fn frame(dp: u8, value: u32) -> Vec<u8> {
        let mut result = vec![0x19, 1, 2, 0, 1, dp, 2, 0, 4];
        result.extend(value.to_be_bytes());
        result
    }
    fn values(values: &[Observation]) -> Vec<(u32, Option<i64>)> {
        values.iter().map(|v| (v.attr, v.value)).collect()
    }
    #[test]
    fn target_echo_does_not_become_position_and_only_arrival_proves_stopped() {
        let d = device("_TZE200_cowvfni3");
        let mut state = Reports::default();
        let now = Instant::now();
        assert_eq!(
            values(
                &state
                    .observe(d, Frame::decode(&frame(2, 75)).unwrap(), now)
                    .unwrap()
            ),
            vec![(11, Some(2500)), (10, None)]
        );
        assert_eq!(
            arrived(Frame::decode(&frame(2, 75)).unwrap()).unwrap(),
            None
        );
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(3, 75)).unwrap(),
                        now + Duration::from_secs(1)
                    )
                    .unwrap()
            ),
            vec![
                (8, Some(25)),
                (14, Some(2500)),
                (11, Some(2500)),
                (10, Some(0))
            ]
        );
        assert_eq!(
            arrived(Frame::decode(&frame(3, 75)).unwrap()).unwrap(),
            Some(75)
        );
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 100)).unwrap(),
                        now + Duration::from_secs(2)
                    )
                    .unwrap()
            ),
            vec![(11, Some(0)), (10, Some(5))]
        );
        // Same target remains a moving report; silence never creates a stop.
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 100)).unwrap(),
                        now + Duration::from_secs(20)
                    )
                    .unwrap()
            ),
            vec![(11, Some(0)), (10, Some(5))]
        );
        // A different target after unobserved travel cannot establish direction.
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 80)).unwrap(),
                        now + Duration::from_secs(21)
                    )
                    .unwrap()
            ),
            vec![(11, Some(2000)), (10, None)]
        );
        assert!(
            state
                .observe(d, Frame::decode(&frame(3, 0)).unwrap(), now)
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn an_arrival_in_the_same_batch_wins_over_the_earlier_target() {
        let d = device("_TZE200_cowvfni3");
        let mut batch = frame(2, 90);
        batch.extend_from_slice(&frame(3, 90)[5..]);
        let result = Reports::default()
            .observe(d, Frame::decode(&batch).unwrap(), Instant::now())
            .unwrap();
        let projected: std::collections::BTreeMap<_, _> = values(&result).into_iter().collect();
        assert_eq!(result.len(), 4);
        assert_eq!(projected[&10], Some(0));
        assert_eq!(projected[&11], Some(1000));
        assert_eq!(projected[&14], Some(1000));
    }
    #[test]
    fn a_bad_batch_cannot_partially_update_the_origin() {
        let d = device("_TZE200_rddyvrci");
        let now = Instant::now();
        let mut state = Reports::default();
        let mut batch = frame(3, 20);
        batch.extend_from_slice(&frame(3, 256)[5..]);
        assert!(
            state
                .observe(d, Frame::decode(&batch).unwrap(), now)
                .is_err()
        );
        assert_eq!(
            values(
                &state
                    .observe(d, Frame::decode(&frame(2, 30)).unwrap(), now)
                    .unwrap()
            ),
            vec![(11, Some(7000)), (10, None)]
        );
    }
    #[test]
    fn a_wrong_position_datatype_rejects_the_whole_batch() {
        let d = device("_TZE200_rddyvrci");
        let now = Instant::now();
        let mut state = Reports::default();
        let mut batch = frame(3, 20);
        batch.extend_from_slice(&[2, 4, 0, 1, 30]);
        assert!(
            state
                .observe(d, Frame::decode(&batch).unwrap(), now)
                .is_err()
        );
        assert!(arrived(Frame::decode(&batch).unwrap()).is_err());
        assert_eq!(
            values(
                &state
                    .observe(d, Frame::decode(&frame(2, 30)).unwrap(), now)
                    .unwrap()
            ),
            vec![(11, Some(7000)), (10, None)]
        );
    }
    #[test]
    fn accepted_movement_consumes_the_old_origin_even_without_a_target_report() {
        let d = device("_TZE200_cowvfni3");
        let now = Instant::now();
        let mut state = Reports::default();
        state
            .observe(d, Frame::decode(&frame(3, 20)).unwrap(), now)
            .unwrap();
        let receipt = Acceptance {
            sent: now + Duration::from_secs(1),
            received: now + Duration::from_secs(3),
        };
        state.accepted(CoverCommand::Open, receipt);
        // The motor may now be beyond this target. Its old arrival cannot say
        // which direction a later target requires, even if the ACK was received.
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 50)).unwrap(),
                        now + Duration::from_secs(4)
                    )
                    .unwrap()
            ),
            vec![(11, Some(5000)), (10, None)]
        );
    }
    #[test]
    fn delayed_radio_evidence_wins_over_ack_or_timeout_without_reviving_old_reports() {
        use crate::observed::Latest;
        use matter_frontend::Samples;
        let d = device("_TZE200_cowvfni3");
        for acknowledged in [false, true] {
            let now = Instant::now();
            let since = now + Duration::from_secs(2);
            let completed = now + Duration::from_secs(4);
            let mut state = Reports::default();
            let mut latest = Latest::default();
            let mut samples = Samples::new();
            let old = state
                .observe(d, Frame::decode(&frame(3, 20)).unwrap(), now)
                .unwrap();
            for observation in old {
                latest.merge(&mut samples, 1, observation);
            }
            let inferred = if acknowledged {
                state.accepted(
                    CoverCommand::Open,
                    Acceptance {
                        sent: since,
                        received: completed,
                    },
                )
            } else {
                state.uncertain(since, completed)
            };
            for observation in inferred {
                latest.merge(&mut samples, 1, observation);
            }
            assert!(
                state
                    .observe(
                        d,
                        Frame::decode(&frame(3, 30)).unwrap(),
                        now + Duration::from_secs(1)
                    )
                    .unwrap()
                    .is_empty()
            );
            // Delivery after command completion must not turn this real arrival
            // into an old report: its radio timestamp follows admission.
            let observed = since + Duration::from_secs(1);
            let actual = state
                .observe(d, Frame::decode(&frame(3, 80)).unwrap(), observed)
                .unwrap();
            assert_eq!(actual.len(), 4);
            for observation in actual {
                latest.merge(&mut samples, 1, observation);
            }
            for (attr, expected) in [(8, 20), (14, 2000), (11, 2000), (10, 0)] {
                assert_eq!(samples[&(1, MATTER, attr)].value, Some(expected));
                assert_eq!(samples[&(1, MATTER, attr)].received, observed);
            }
        }
    }
    #[test]
    fn a_later_ack_does_not_erase_an_arrival_routed_during_the_stop() {
        let d = device("_TZE200_cowvfni3");
        let now = Instant::now();
        let mut state = Reports::default();
        state
            .observe(
                d,
                Frame::decode(&frame(3, 50)).unwrap(),
                now + Duration::from_millis(1),
            )
            .unwrap();
        assert!(
            state
                .accepted(
                    CoverCommand::Stop,
                    Acceptance {
                        sent: now,
                        received: now + Duration::from_millis(2)
                    }
                )
                .is_empty()
        );
        // That same old report cannot confirm a subsequent command.
        assert_eq!(
            values(&state.accepted(
                CoverCommand::Stop,
                Acceptance {
                    sent: now + Duration::from_secs(1),
                    received: now + Duration::from_secs(2)
                }
            )),
            vec![(11, None), (10, None)]
        );
    }
    #[test]
    fn uncertain_control_retires_an_old_stationary_origin() {
        let d = device("_TZE200_cowvfni3");
        let now = Instant::now();
        let mut state = Reports::default();
        state
            .observe(d, Frame::decode(&frame(3, 50)).unwrap(), now)
            .unwrap();
        assert_eq!(
            values(&state.uncertain(
                now + Duration::from_millis(500),
                now + Duration::from_secs(1)
            )),
            vec![(11, None), (10, None)]
        );
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 90)).unwrap(),
                        now + Duration::from_secs(2)
                    )
                    .unwrap()
            ),
            vec![(11, Some(1000)), (10, None)]
        );
    }
    #[test]
    fn a_missing_ack_preserves_reports_since_command_admission() {
        let d = device("_TZE200_cowvfni3");
        let now = Instant::now();
        let since = now + Duration::from_secs(1);
        let mut state = Reports::default();
        state
            .observe(d, Frame::decode(&frame(3, 50)).unwrap(), now)
            .unwrap();
        // The new arrival is independent evidence even though the write's ACK
        // is lost. It remains a valid origin for the next reported target.
        state
            .observe(d, Frame::decode(&frame(3, 80)).unwrap(), since)
            .unwrap();
        assert!(
            state
                .uncertain(since, since + Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 90)).unwrap(),
                        since + Duration::from_secs(2)
                    )
                    .unwrap()
            ),
            vec![(11, Some(1000)), (10, Some(5))]
        );
        // A target report also wins over the missing ACK; it still cannot prove
        // arrival or stopped motion.
        assert!(
            state
                .uncertain(since, since + Duration::from_secs(3))
                .is_empty()
        );
        assert!(state.arrival.is_none());
        assert_eq!(state.moving, Some((1000, 5)));
    }
    #[test]
    fn a_command_to_the_stopped_position_reports_stationary() {
        // 2026-12-09: Close sent to closed AM43 motors left OperationalStatus
        // unknown (Apple Home "Updating…"); the motor never sends an arrival.
        let d = device("_TZE200_rddyvrci");
        let now = Instant::now();
        let mut state = Reports::default();
        state
            .observe(d, Frame::decode(&frame(3, 0)).unwrap(), now)
            .unwrap();
        assert_eq!(
            values(&state.accepted(
                CoverCommand::Close,
                Acceptance {
                    sent: now + Duration::from_secs(1),
                    received: now + Duration::from_secs(2)
                }
            )),
            vec![(8, Some(100)), (14, Some(10000)), (11, Some(10000)), (10, Some(0))]
        );
        // The target echo for the same position stays stationary.
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 0)).unwrap(),
                        now + Duration::from_secs(3)
                    )
                    .unwrap()
            ),
            vec![(8, Some(100)), (14, Some(10000)), (11, Some(10000)), (10, Some(0))]
        );
        // A real move from that origin still infers direction.
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 40)).unwrap(),
                        now + Duration::from_secs(4)
                    )
                    .unwrap()
            ),
            vec![(11, Some(6000)), (10, Some(5))]
        );
    }
    #[test]
    fn a_target_report_equal_to_the_arrival_is_stationary_without_a_command() {
        let d = device("_TZE200_cowvfni3");
        let now = Instant::now();
        let mut state = Reports::default();
        state
            .observe(d, Frame::decode(&frame(3, 75)).unwrap(), now)
            .unwrap();
        assert_eq!(
            values(
                &state
                    .observe(
                        d,
                        Frame::decode(&frame(2, 75)).unwrap(),
                        now + Duration::from_secs(1)
                    )
                    .unwrap()
            ),
            vec![(8, Some(25)), (14, Some(2500)), (11, Some(2500)), (10, Some(0))]
        );
    }
    #[test]
    fn a_restart_resumes_the_published_stationary_origin() {
        // 2026-12-14: after a bridge restart, Close to the already-closed
        // Muservatory Curtains left OperationalStatus unknown and positions
        // lapsed; Home Assistant showed the cover unavailable.
        let d = device("_TZE200_rddyvrci");
        let now = Instant::now();
        let mut samples = matter_frontend::Samples::new();
        for (attr, value) in [(8, 100), (14, 10000), (11, 10000), (10, 0)] {
            samples.insert((69, MATTER, attr), matter_frontend::Sample { value: Some(value), received: now });
        }
        let (origin, at) = published_stationary(&samples, 69).unwrap();
        assert_eq!((origin, at), (10000, now));
        let mut state = Reports::default();
        state.resume(origin, at);
        assert_eq!(
            values(&state.accepted(
                CoverCommand::Close,
                Acceptance { sent: now + Duration::from_secs(1), received: now + Duration::from_secs(2) }
            )),
            vec![(8, Some(100)), (14, Some(10000)), (11, Some(10000)), (10, Some(0))]
        );
        // A moving or target-only status is not a stationary origin.
        samples.insert((69, MATTER, 10), matter_frontend::Sample { value: None, received: now + Duration::from_secs(5) });
        assert_eq!(published_stationary(&samples, 69), None);
        // Resume never overrides what the running bridge has learned itself.
        let mut learned = Reports::default();
        learned.observe(d, Frame::decode(&frame(3, 40)).unwrap(), now).unwrap();
        learned.resume(10000, now);
        assert_eq!(
            values(&learned.accepted(
                CoverCommand::Close,
                Acceptance { sent: now + Duration::from_secs(1), received: now + Duration::from_secs(2) }
            )),
            vec![(11, Some(10000)), (10, None)]
        );
    }
    #[test]
    fn configuration_aliases_target_only_the_same_physical_cover() {
        use crate::tuya::{Binding, Projection, Routes};
        use matter_frontend::{CoverType, Kind};
        let mut routes = Routes::default();
        let make = |ieee, property: &str, kind| {
            Projection::new(
                (ieee, 1),
                &zigbee_devices::Endpoint {
                    id: 1,
                    profile: 0x104,
                    servers: &[CLUSTER],
                    clients: &[],
                },
                "_TZE200_cowvfni3",
                "TS0601",
                &Binding {
                    property: property.into(),
                    radar_hold_time_default: None,
                },
                kind,
            )
            .unwrap()
        };
        routes
            .insert(
                160,
                make(1, "position", Kind::PositionAwareCover(CoverType::Drapery)),
            )
            .unwrap();
        routes
            .insert(
                124,
                make(1, "configuration", Kind::DeviceConfiguration(491520)),
            )
            .unwrap();
        routes
            .insert(
                161,
                make(2, "position", Kind::PositionAwareCover(CoverType::Drapery)),
            )
            .unwrap();
        let commands = [
            (15, 36, CoverCommand::Position(6400)),
            (17, 0, CoverCommand::Close),
            (17, 1, CoverCommand::Open),
            (17, 2, CoverCommand::Stop),
            (18, 1, CoverCommand::Mode(1)),
        ];
        for (field, value, expected) in commands {
            let targets = targets(&routes, 124, Operation::Configure { field, value });
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].0, 160);
            assert_eq!(format!("{:?}", targets[0].2), format!("{expected:?}"));
        }
        assert_eq!(
            targets(&routes, 160, Operation::Cover(CoverCommand::Open))[0].0,
            160
        );
        for (field, value) in [(15, 101), (17, 3), (18, 2), (16, 100)] {
            assert!(targets(&routes, 124, Operation::Configure { field, value }).is_empty());
        }
        // The alias uses the very same report state, rather than leaving a
        // separate standard projection claiming that its motor is stopped.
        let now = Instant::now();
        let (endpoint, p, command) = targets(
            &routes,
            124,
            Operation::Configure {
                field: 17,
                value: 1,
            },
        )[0];
        assert_eq!(endpoint, 160);
        let mut reports = p.cover.as_ref().unwrap().borrow_mut();
        reports
            .observe(p.device, Frame::decode(&frame(3, 50)).unwrap(), now)
            .unwrap();
        let receipt = Acceptance {
            sent: now + Duration::from_secs(1),
            received: now + Duration::from_secs(2),
        };
        assert_eq!(
            values(&reports.accepted(command, receipt)),
            vec![(11, Some(0)), (10, None)]
        );
        reports
            .observe(
                p.device,
                Frame::decode(&frame(3, 80)).unwrap(),
                receipt.sent,
            )
            .unwrap();
        assert!(reports.accepted(CoverCommand::Mode(1), receipt).is_empty());
    }
    #[test]
    fn a_stop_without_an_arrival_leaves_the_position_unknown() {
        // 2026-12-28: a close whose arrival was lost showed as closing until
        // the next move, although the motor had said that it stopped.
        for (maker, stop, close) in [("_TZE200_rddyvrci", 0, 1), ("_TZE200_cowvfni3", 1, 0)] {
            let d = device(maker);
            let state = |value: u8| vec![0x09, 7, 2, 0, 0, 1, 4, 0, 1, value];
            let now = Instant::now();
            let t = |s| now + Duration::from_secs(s);
            let mut reports = Reports::default();
            let mut see = |r: &mut Reports, body: &[u8], at| values(&r.observe(d, Frame::decode(body).unwrap(), at).unwrap());
            // The usual end of a move: it arrives, then says that it stopped.
            assert_eq!(see(&mut reports, &frame(3, 100), t(0)).len(), 4);
            assert!(see(&mut reports, &state(stop), t(1)).is_empty());
            reports.accepted(CoverCommand::Close, Acceptance { sent: t(10), received: t(11) });
            // Its echo of the command is no stop.
            assert!(see(&mut reports, &state(close), t(12)).is_empty());
            let lost = see(&mut reports, &state(stop), t(28));
            assert_eq!(lost, vec![(8, None), (14, None), (11, None), (10, Some(0))]);
            // The next move ends with a position again.
            reports.accepted(CoverCommand::Open, Acceptance { sent: t(40), received: t(41) });
            assert_eq!(
                see(&mut reports, &frame(3, 100), t(58)),
                vec![(8, Some(0)), (14, Some(0)), (11, Some(0)), (10, Some(0))]
            );
            // Nor is it known where a cover stands that was moving when the
            // bridge started.
            assert_eq!(see(&mut Reports::default(), &state(stop), t(60)), lost);
        }
    }
    #[test]
    fn an_unknown_position_is_not_a_stationary_origin() {
        let now = Instant::now();
        let mut samples = matter_frontend::Samples::new();
        for o in stopped_somewhere(now) {
            samples.insert((67, MATTER, o.attr), matter_frontend::Sample { value: o.value, received: o.received });
        }
        assert_eq!(published_stationary(&samples, 67), None);
    }
    #[test]
    fn a_message_without_a_position_says_why() {
        use crate::tuya::{Binding, Projection, Routes};
        use matter_frontend::{CoverType, Kind};
        let mut routes = Routes::default();
        let endpoint = zigbee_devices::Endpoint { id: 1, profile: 0x104, servers: &[CLUSTER], clients: &[] };
        let binding = Binding { property: "position".into(), radar_hold_time_default: None };
        let kind = Kind::PositionAwareCover(CoverType::Drapery);
        let p = Projection::new((1, 1), &endpoint, "_TZE200_rddyvrci", "TS0601", &binding, kind).unwrap();
        routes.insert(160, p).unwrap();
        let now = Instant::now();
        let report = |ieee, cluster, body: Vec<u8>, received| Report {
            received,
            ieee,
            profile: 0x104,
            destination: 1,
            endpoint: 1,
            cluster,
            body,
        };
        let why = |r: &Report| {
            assert!(routes.observe(r).is_empty());
            routes.unused_cover(r).map(|(ep, why)| (ep, why.split(" (").next().unwrap().to_owned()))
        };
        // Another datapoint, a position out of range, and another cluster.
        let other = report(1, CLUSTER, frame(7, 1), now);
        assert_eq!(why(&other), Some((160, "no position in it".into())));
        assert!(routes.unused_cover(&other).unwrap().1.ends_with(": 19010200010702000400000001"));
        assert_eq!(why(&report(1, CLUSTER, frame(3, 101), now)), Some((160, "rejected: invalid cover position".into())));
        assert_eq!(why(&report(1, 10, vec![0, 1, 0, 0, 0], now)), Some((160, "not a datapoint message".into())));
        assert_eq!(why(&report(1, CLUSTER, vec![0x19], now)).unwrap().0, 160);
        // An arrival is used; one received before it is not.
        assert!(!routes.observe(&report(1, CLUSTER, frame(3, 0), now + Duration::from_secs(1))).is_empty());
        let late = why(&report(1, CLUSTER, frame(3, 100), now)).unwrap().1;
        assert_eq!(late, "100% open, but older than what is already known");
        // Not a cover.
        assert_eq!(why(&report(2, CLUSTER, frame(7, 1), now)), None);
    }
    #[test]
    fn accepted_move_retires_old_stopped_status_but_keeps_new_radio_evidence() {
        let d = device("_TZE200_rddyvrci");
        let now = Instant::now();
        let mut state = Reports::default();
        state
            .observe(d, Frame::decode(&frame(3, 20)).unwrap(), now)
            .unwrap();
        let receipt = Acceptance {
            sent: now + Duration::from_secs(1),
            received: now + Duration::from_secs(3),
        };
        assert_eq!(
            values(&state.accepted(CoverCommand::Open, receipt)),
            vec![(11, Some(0)), (10, None)]
        );
        state
            .observe(
                d,
                Frame::decode(&frame(3, 90)).unwrap(),
                now + Duration::from_secs(2),
            )
            .unwrap();
        assert!(state.accepted(CoverCommand::Open, receipt).is_empty());
    }
    #[test]
    fn controls_keep_the_model_enum_and_matter_percent_closed_convention() {
        for (maker, close, stop) in [("_TZE200_rddyvrci", 1, 0), ("_TZE200_cowvfni3", 0, 1)] {
            let d = device(maker);
            for (op, expected) in [
                (CoverCommand::Open, 2),
                (CoverCommand::Close, close),
                (CoverCommand::Stop, stop),
            ] {
                let wire = request(d, op, 7).unwrap();
                assert_eq!(&wire[5..], &[1, 4, 0, 1, expected]);
                assert_eq!(wire[0] & 0x10, 0);
            }
            let wire = request(d, CoverCommand::Position(6350), 7).unwrap();
            assert_eq!(&wire[5..], &[2, 2, 0, 4, 0, 0, 0, 36]);
            assert!(request(d, CoverCommand::Position(10001), 7).is_err());
            for bits in 2..=15 {
                assert!(request(d, CoverCommand::Mode(bits), 7).is_err());
            }
        }
    }
}
