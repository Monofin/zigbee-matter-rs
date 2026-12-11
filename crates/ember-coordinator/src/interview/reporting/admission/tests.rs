use super::*;
use std::collections::VecDeque;

#[derive(Clone, Copy, Default)]
enum Behaviour {
    #[default]
    Cooperative,
    Refuse,
    Asleep,
    Rejoin,
    DisabledReadback,
    DuplicateValue,
    RefuseRead,
}

#[derive(Default)]
struct Sensor {
    replies: VecDeque<Callback>,
    configured: BTreeSet<u16>,
    reads: Vec<u16>,
    bindings: Vec<u16>,
    writes: Vec<u16>,
    behaviour: Behaviour,
}

impl Sensor {
    fn response(&mut self, request: &[u8], cluster: u16, body: &[u8]) {
        let mut header = vec![0; 19];
        header[1..3].copy_from_slice(&request[3..5]);
        header[3..5].copy_from_slice(&cluster.to_le_bytes());
        header[5..7].copy_from_slice(&[request[8], request[7]]);
        header[14..16].copy_from_slice(&request[1..3]);
        header[18] = body.len() as u8;
        header.extend(body);
        self.replies.push_back(Callback {
            received: std::time::Instant::now(),
            id: 0x45,
            payload: header,
        });
    }
}

impl InterviewIo for Sensor {
    async fn send(&mut self, args: &[u8]) -> Result<Vec<u8>> {
        assert_eq!(&args[1..3], &[0x34, 0x12]);
        let cluster = u16::from_le_bytes(args[5..7].try_into()?);
        let sequence = args[14];
        let body = &args[16..];
        match cluster {
            5 => self.response(args, 0x8005, &[sequence, 0, 0x34, 0x12, 1, 7]),
            4 => self.response(
                args,
                0x8004,
                &[
                    sequence, 0, 0x34, 0x12, 12, 7, 4, 1, 2, 3, 0, 2, 2, 4, 5, 4, 0,
                ],
            ),
            0x21 => {
                let bound = u16::from_le_bytes(body[10..12].try_into()?);
                assert_eq!(&body[1..10], &[&[17; 8][..], &[7]].concat());
                assert_eq!(&body[12..], &[&[3][..], &[34; 8], &[1]].concat());
                self.bindings.push(bound);
                match self.behaviour {
                    Behaviour::Asleep => {}
                    Behaviour::Rejoin => {
                        let mut payload = vec![0x78, 0x56];
                        payload.extend([17; 8]);
                        payload.extend([1, 0, 0, 0]);
                        self.replies.push_back(Callback {
                            received: std::time::Instant::now(),
                            id: 0x24,
                            payload,
                        });
                    }
                    _ => self.response(
                        args,
                        0x8021,
                        &[
                            sequence,
                            if matches!(self.behaviour, Behaviour::Refuse) {
                                0x8c
                            } else {
                                0
                            },
                        ],
                    ),
                }
            }
            0x0402 | 0x0405 => {
                let frame = Frame::decode(body)?;
                let ty = if cluster == 0x0402 { 0x29 } else { 0x21 };
                match frame.header.general_command().unwrap() {
                    GeneralCommand::ReadAttributes => {
                        self.reads.push(cluster);
                        assert_eq!(frame.payload, &[0, 0]);
                        let mut response = vec![0x18, sequence, 1, 0, 0, 0, ty, 0xd0, 7];
                        if matches!(self.behaviour, Behaviour::DuplicateValue) {
                            response.extend([0, 0, 0x86]);
                        } else if matches!(self.behaviour, Behaviour::RefuseRead) {
                            response = vec![0x18, sequence, 0x0b, 0, 0x81];
                        }
                        self.response(args, cluster, &response);
                    }
                    GeneralCommand::ReadReportingConfiguration => {
                        assert_eq!(frame.payload, &[0, 0, 0]);
                        let mut body = vec![0x18, sequence, 9];
                        if self.configured.contains(&cluster) {
                            let maximum = if matches!(self.behaviour, Behaviour::DisabledReadback) {
                                u16::MAX
                            } else {
                                600u16
                            };
                            body.extend([0, 0, 0, 0, ty, 8, 0]);
                            body.extend(maximum.to_le_bytes());
                            body.extend([25, 0]);
                        } else {
                            body.extend([0x8b, 0, 0, 0]);
                        }
                        self.response(args, cluster, &body);
                    }
                    GeneralCommand::ConfigureReporting => {
                        self.writes.push(cluster);
                        self.configured.insert(cluster);
                        self.response(args, cluster, &[0x18, sequence, 7, 0]);
                    }
                    other => panic!("unexpected sensor request {other:?}"),
                }
            }
            other => panic!("unexpected cluster {other:#x}"),
        }
        Ok(vec![0, 1])
    }
    async fn receive(&mut self, _: Instant) -> Result<Option<Callback>> {
        Ok(self.replies.pop_front())
    }
}

async fn admit(sensor: &mut Sensor, observations: &mut Vec<Observation>) -> Result<()> {
    crate::interview::interview_admitted(
        sensor,
        0x1234,
        [17; 8],
        u64::from_le_bytes([34; 8]),
        &mut |o| {
            observations.push(o);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn admission_probes_supported_values_binds_and_verifies_without_replacing_valid_intervals()
-> Result<()> {
    let mut sensor = Sensor::default();
    let mut observations = Vec::new();
    admit(&mut sensor, &mut observations).await?;
    assert_eq!(sensor.bindings, [0x0402, 0x0405]);
    assert_eq!(sensor.writes, [0x0402, 0x0405]);
    for cluster in [0x0402, 0x0405] {
        assert!(observations.iter().any(|o| matches!(o, Observation::ReportingReadback {
            endpoint: 7, cluster: c, attribute: 0, minimum: 8, maximum: 600, change: Some(change), ..
        } if *c == cluster && change == &[25, 0])));
        assert!(observations.iter().any(|o| matches!(o, Observation::BindingReadback { endpoint: 7, cluster: c, status: 0, .. } if *c == cluster)));
    }
    // A completed interview is published only after its receipt and key cleanup are checked.
    assert!(
        !observations
            .iter()
            .any(|o| matches!(o, Observation::Finished))
    );
    observations.clear();
    admit(&mut sensor, &mut observations).await?;
    assert_eq!(
        sensor.writes.len(),
        2,
        "readback preserves the existing 8/600/25 policy"
    );
    let (bindings, reads) = (sensor.bindings.len(), sensor.reads.len());
    crate::interview::interview(
        &mut sensor,
        0x1234,
        [17; 8],
        IdentitySource::DeviceReply,
        &mut |_| Ok(()),
    )
    .await?;
    assert_eq!(
        (sensor.bindings.len(), sensor.reads.len()),
        (bindings, reads),
        "observational rechecks cannot configure reporting"
    );
    Ok(())
}

#[tokio::test]
async fn refusal_is_not_configuration_and_sleep_stops_the_whole_setup_pass() -> Result<()> {
    for behaviour in [
        Behaviour::Refuse,
        Behaviour::Asleep,
        Behaviour::DisabledReadback,
    ] {
        let mut sensor = Sensor {
            behaviour,
            ..Default::default()
        };
        let mut observations = Vec::new();
        admit(&mut sensor, &mut observations).await?;
        assert!(
            !observations
                .iter()
                .any(|o| matches!(o, Observation::ReportingReadback { .. }))
        );
        match behaviour {
            Behaviour::Asleep => {
                assert_eq!(sensor.bindings, [0x0402]);
                assert_eq!(sensor.reads, [0x0402]);
                assert!(observations.iter().any(|o| matches!(
                    o,
                    Observation::ReportingDeferred {
                        endpoint: Some(7),
                        cluster: Some(0x0402)
                    }
                )));
                assert!(sensor.writes.is_empty());
            }
            Behaviour::Refuse => {
                assert!(sensor.writes.is_empty());
                assert_eq!(sensor.bindings.len(), 2);
            }
            _ => assert_eq!(sensor.writes.len(), 2),
        }
    }
    Ok(())
}

#[tokio::test]
async fn membership_change_cancels_setup_without_retrying_the_old_short_address() {
    let mut sensor = Sensor {
        behaviour: Behaviour::Rejoin,
        ..Default::default()
    };
    let error = admit(&mut sensor, &mut Vec::new()).await.unwrap_err();
    assert!(error.to_string().contains("membership changed"));
    assert_eq!(sensor.bindings, [0x0402]);
    assert!(sensor.writes.is_empty());
}

#[tokio::test]
async fn ambiguous_values_cannot_authorize_bindings_or_reporting() -> Result<()> {
    let mut sensor = Sensor {
        behaviour: Behaviour::DuplicateValue,
        ..Default::default()
    };
    let mut observations = Vec::new();
    admit(&mut sensor, &mut observations).await?;
    assert_eq!(sensor.reads, [0x0402, 0x0405]);
    assert!(sensor.bindings.is_empty() && sensor.writes.is_empty());
    Ok(())
}

#[tokio::test]
async fn default_refusal_during_interview_is_not_retried_by_setup() -> Result<()> {
    let mut sensor = Sensor {
        behaviour: Behaviour::RefuseRead,
        ..Default::default()
    };
    let mut evidence = Evidence::default();
    let mut record = |o: Observation| {
        evidence.observe(&o);
        Ok(())
    };
    crate::interview::interview(
        &mut sensor,
        0x1234,
        [17; 8],
        IdentitySource::Announcement,
        &mut record,
    )
    .await?;
    Target {
        node: 0x1234,
        ieee: [17; 8],
        seq: 30,
        record: &mut record,
    }
    .read(&mut sensor, HA, 7, 0x0402, &[0])
    .await?;
    sensor.behaviour = Behaviour::Cooperative;
    admitted(
        &mut sensor,
        0x1234,
        [17; 8],
        u64::from_le_bytes([34; 8]),
        &mut evidence,
        &mut |_| Ok(()),
    )
    .await?;
    assert_eq!(
        sensor.reads,
        [0x0402, 0x0405],
        "the declined temperature read must not be repeated"
    );
    assert_eq!(sensor.bindings, [0x0405]);
    Ok(())
}

#[test]
fn absent_refused_wrong_type_and_nonreportable_attributes_never_enter_a_plan() {
    let mut evidence = Evidence::default();
    let candidate = Attribute { id: 0, ty: 0x29 };
    assert!(!evidence.supported(7, 0x0402, candidate));
    for result in [
        AttributeResult::Omitted,
        AttributeResult::Error { status: 0x86 },
        AttributeResult::Value {
            data_type: 0x21,
            bytes: vec![0, 0],
        },
    ] {
        evidence.attributes.insert((7, 0x0402, 0), result);
        assert!(!evidence.supported(7, 0x0402, candidate));
    }
    evidence.attributes.insert(
        (7, 0x0402, 0),
        AttributeResult::Value {
            data_type: 0x29,
            bytes: vec![0, 0],
        },
    );
    assert!(evidence.supported(7, 0x0402, candidate));
    evidence.access.insert((7, 0x0402, 0), (0x29, 1));
    assert!(!evidence.supported(7, 0x0402, candidate));
}

#[tokio::test]
async fn reviewed_command_buttons_bind_once_to_the_complementary_endpoint() -> Result<()> {
    struct ButtonPeer {
        sensor: Sensor,
        bindings: Vec<(u8, u16, u8)>,
        status: Option<u8>,
    }
    impl InterviewIo for ButtonPeer {
        async fn send(&mut self, args: &[u8]) -> Result<Vec<u8>> {
            assert_eq!(u16::from_le_bytes(args[5..7].try_into()?), 0x21);
            let body = &args[16..];
            assert_eq!(&body[1..9], &[17; 8]);
            assert_eq!(&body[12..21], &[&[3][..], &[34; 8]].concat());
            self.bindings.push((
                body[9],
                u16::from_le_bytes(body[10..12].try_into()?),
                body[21],
            ));
            if let Some(status) = self.status {
                self.sensor.response(args, 0x8021, &[args[14], status]);
            }
            Ok(vec![0, 1])
        }
        async fn receive(&mut self, _: Instant) -> Result<Option<Callback>> {
            Ok(self.sensor.replies.pop_front())
        }
    }
    for (ep, maker, status, expected) in [
        (1, "IKEA of Sweden", Some(0), true),
        (2, "IKEA of Sweden", Some(0x8c), true),
        (1, "IKEA of Sweden", None, true),
        (1, "unknown", Some(0), false),
    ] {
        let mut evidence = Evidence::default();
        evidence.listed.insert(ep);
        evidence.descriptors.insert(
            ep,
            Descriptor {
                profile: 0x104,
                device: 6,
                version: 0,
                servers: vec![0, 0xfc80],
                clients: vec![0xfc80],
            },
        );
        for (attribute, text) in [(4, maker), (5, "SOMRIG shortcut button")] {
            evidence.attributes.insert(
                (ep, 0, attribute),
                AttributeResult::Value {
                    data_type: 0x42,
                    bytes: [&[text.len() as u8][..], text.as_bytes()].concat(),
                },
            );
        }
        let mut peer = ButtonPeer {
            sensor: Sensor::default(),
            bindings: vec![],
            status,
        };
        let mut observations = vec![];
        admitted(
            &mut peer,
            0x1234,
            [17; 8],
            u64::from_le_bytes([34; 8]),
            &mut evidence,
            &mut |o| {
                observations.push(o);
                Ok(())
            },
        )
        .await?;
        assert_eq!(
            peer.bindings,
            if expected {
                vec![(ep, 0xfc80, 5)]
            } else {
                vec![]
            }
        );
        assert_eq!(
            observations
                .iter()
                .any(|o| matches!(o, Observation::ReportingDeferred { .. })),
            expected && status.is_none()
        );
        if expected && let Some(status) = status {
            assert!(observations.iter().any(|o| matches!(o,Observation::BindingReadback { destination_endpoint:5, status:s, .. } if *s == status)));
        }
    }
    Ok(())
}

#[tokio::test]
async fn command_outputs_of_sensors_and_switches_bind_to_the_coordinator() -> Result<()> {
    struct Peer {
        sensor: Sensor,
        bindings: Vec<(u8, u16, u8)>,
    }
    impl InterviewIo for Peer {
        async fn send(&mut self, args: &[u8]) -> Result<Vec<u8>> {
            assert_eq!(u16::from_le_bytes(args[5..7].try_into()?), 0x21);
            let body = &args[16..];
            assert_eq!(&body[1..9], &[17; 8]);
            assert_eq!(&body[12..21], &[&[3][..], &[34; 8]].concat());
            self.bindings.push((
                body[9],
                u16::from_le_bytes(body[10..12].try_into()?),
                body[21],
            ));
            self.sensor.response(args, 0x8021, &[args[14], 0]);
            Ok(vec![0, 1])
        }
        async fn receive(&mut self, _: Instant) -> Result<Option<Callback>> {
            Ok(self.sensor.replies.pop_front())
        }
    }
    // A TRÅDFRI motion sensor signals motion with On/Off commands; a plain
    // lamp has no command outputs and must not be bound.
    for (clients, expected) in [
        (vec![3, 4, 6, 8, 0x19, 0x1000], vec![(1, 6, 1), (1, 8, 1)]),
        (
            vec![5, 6, 8, 0x300],
            vec![(1, 6, 1), (1, 8, 1), (1, 5, 1), (1, 0x300, 1)],
        ),
        (vec![0x19], vec![]),
    ] {
        let mut evidence = Evidence::default();
        evidence.listed.insert(1);
        evidence.descriptors.insert(
            1,
            Descriptor {
                profile: 0x104,
                device: 0x0850,
                version: 1,
                servers: vec![0, 3],
                clients,
            },
        );
        let mut peer = Peer {
            sensor: Sensor::default(),
            bindings: vec![],
        };
        let mut observations = vec![];
        admitted(
            &mut peer,
            0x1234,
            [17; 8],
            u64::from_le_bytes([34; 8]),
            &mut evidence,
            &mut |o| {
                observations.push(o);
                Ok(())
            },
        )
        .await?;
        assert_eq!(peer.bindings, expected);
        assert_eq!(
            observations
                .iter()
                .filter(|o| matches!(o, Observation::BindingReadback { status: 0, .. }))
                .count(),
            expected.len()
        );
    }
    Ok(())
}

#[tokio::test]
async fn reviewed_light_level_on_an_unlisted_server_is_probed_bound_and_configured() -> Result<()> {
    // VALLHORN lists only Occupancy Sensing on endpoint 3, yet reports light level there.
    #[derive(Default)]
    struct Vallhorn {
        sensor: Sensor,
        reads: Vec<(u8, u16)>,
        bindings: Vec<(u8, u16)>,
        configured: Vec<(u8, u16, Vec<u8>)>,
    }
    impl InterviewIo for Vallhorn {
        async fn send(&mut self, args: &[u8]) -> Result<Vec<u8>> {
            let cluster = u16::from_le_bytes(args[5..7].try_into()?);
            let (sequence, body) = (args[14], &args[16..]);
            if cluster == 0x21 {
                self.bindings
                    .push((body[9], u16::from_le_bytes(body[10..12].try_into()?)));
                self.sensor.response(args, 0x8021, &[sequence, 0]);
                return Ok(vec![0, 1]);
            }
            let ep = args[8];
            let frame = Frame::decode(body)?;
            match (cluster, frame.header.general_command().unwrap()) {
                (0x0400, GeneralCommand::ReadAttributes) => {
                    self.reads.push((ep, cluster));
                    let reply = [0x18, sequence, 1, 0, 0, 0, 0x21, 0x10, 0x27];
                    self.sensor.response(args, cluster, &reply);
                }
                (0x0400, GeneralCommand::ReadReportingConfiguration) => {
                    let reply = [0x18, sequence, 9, 0x8b, 0, 0, 0];
                    self.sensor.response(args, cluster, &reply);
                }
                // Occupancy is not under test here.
                (0x0406, GeneralCommand::ReadAttributes) => {
                    self.sensor
                        .response(args, cluster, &[0x18, sequence, 1, 0, 0, 0x86]);
                }
                (0x0400, GeneralCommand::ConfigureReporting) => {
                    self.configured.push((ep, cluster, frame.payload.to_vec()));
                    self.sensor.response(args, cluster, &[0x18, sequence, 7, 0]);
                }
                (cluster, command) => panic!("unexpected {cluster:#x} {command:?}"),
            }
            Ok(vec![0, 1])
        }
        async fn receive(&mut self, _: Instant) -> Result<Option<Callback>> {
            Ok(self.sensor.replies.pop_front())
        }
    }
    for (model, expected) in [
        ("VALLHORN Wireless Motion Sensor", true),
        ("unreviewed motion sensor", false),
    ] {
        let mut evidence = Evidence::default();
        evidence.listed.insert(3);
        evidence.descriptors.insert(
            3,
            Descriptor {
                profile: 0x104,
                device: 0x0107,
                version: 0,
                servers: vec![0, 3, 0x0406],
                clients: vec![3],
            },
        );
        for (attribute, text) in [(4, "IKEA of Sweden"), (5, model)] {
            evidence.attributes.insert(
                (3, 0, attribute),
                AttributeResult::Value {
                    data_type: 0x42,
                    bytes: [&[text.len() as u8][..], text.as_bytes()].concat(),
                },
            );
        }
        let mut peer = Vallhorn::default();
        admitted(
            &mut peer,
            0x1234,
            [17; 8],
            u64::from_le_bytes([34; 8]),
            &mut evidence,
            &mut |_| Ok(()),
        )
        .await?;
        if expected {
            assert_eq!(peer.reads, [(3, 0x0400)]);
            assert_eq!(peer.bindings, [(3, 0x0400)]);
            // MeasuredValue, uint16, 5 s .. 1 h, any change.
            assert_eq!(
                peer.configured,
                [(3, 0x0400, vec![0, 0, 0, 0x21, 5, 0, 0x10, 0x0e, 1, 0])]
            );
        } else {
            assert!(peer.reads.is_empty() && peer.bindings.is_empty());
            assert!(peer.configured.is_empty());
        }
    }
    Ok(())
}
