//! Operator operations through real ASH/EZSP13 and 19 pseudo-terminals.
use super::{peer::Peer, *};
use crate::{
    admin::{
        self, Binding, BindingTarget, Destination as BindDestination, Endpoint, Ieee, Inventory,
        Outcome, Request,
    },
    interview_log::{Descriptor, Entry, IdentitySource, InterviewReport, Observation},
};
use std::collections::BTreeSet;
use zigbee_zcl::{
    Frame as ZclFrame,
    cluster::{Command, Groups},
};
const SOURCE: u64 = 0x1122334455667788;
const TARGET: u64 = 0x2233445566778899;
const COORDINATOR: u64 = 0x3344556677889900;
const NODE: u16 = 0x1234;
fn source() -> Endpoint {
    Endpoint {
        ieee: Ieee(SOURCE),
        endpoint: 1,
    }
}
fn descriptor() -> Descriptor {
    Descriptor {
        profile: 0x104,
        device: 0x100,
        version: 1,
        servers: vec![4, 6],
        clients: vec![6, 8],
    }
}
fn inventory() -> Result<Inventory> {
    let mut result = Inventory::default();
    for ieee in [SOURCE, TARGET] {
        let facts = vec![
            Observation::Target {
                ieee: format!("{ieee:016x}"),
                short: 99,
                identity_source: IdentitySource::Announcement,
            },
            Observation::ActiveEndpoints {
                sequence: 1,
                endpoints: vec![1],
            },
            Observation::SimpleDescriptor {
                sequence: 2,
                endpoint: 1,
                descriptor: descriptor(),
            },
            Observation::Finished,
        ];
        result.insert(&InterviewReport {
            finished: true,
            entries: facts
                .into_iter()
                .map(|observation| Entry {
                    unix_ms: 1,
                    observation,
                })
                .collect(),
        })?;
    }
    Ok(result)
}
#[derive(Clone, Copy, PartialEq)]
enum Behaviour {
    Normal,
    LostReply,
    WrongReplies,
    Reject,
    Rejoin,
    RejoinTarget,
    NoReadback,
    AddressMiss,
    Service,
    DescriptorChanged,
    TableChanged,
}

async fn reply(peer: &mut Peer, request: &[u8], id: u8, bytes: &[u8], version: u8) -> Result<()> {
    if version == 13 || id == 0x26 {
        return peer.reply(request, id, bytes).await;
    }
    let mut native = vec![0; 4];
    native.extend(if id == 0x60 { bytes } else { &bytes[1..] });
    peer.reply(request, id, &native).await
}
async fn incoming(
    peer: &mut Peer,
    version: u8,
    ieee: u64,
    short: u16,
    aps: (u16, u16, u8, u8),
    body: &[u8],
) -> Result<()> {
    let mut raw = vec![0, 0x90, 1, 0x45, 0];
    let mut header = vec![0; if version == 13 { 19 } else { 31 }];
    header[1..3].copy_from_slice(&aps.0.to_le_bytes());
    header[3..5].copy_from_slice(&aps.1.to_le_bytes());
    header[5..7].copy_from_slice(&[aps.2, aps.3]);
    if version == 13 {
        header[14..16].copy_from_slice(&short.to_le_bytes());
        header[18] = body.len() as u8;
    } else {
        header[7..9].copy_from_slice(&0x0400u16.to_le_bytes());
        header[12..14].copy_from_slice(&short.to_le_bytes());
        header[14..22].copy_from_slice(&ieee.to_le_bytes());
        header[30] = body.len() as u8;
    }
    raw.extend(header);
    raw.extend(body);
    peer.data(&raw).await
}
fn binding_bytes(row: &Binding) -> Vec<u8> {
    let mut result = row.source.ieee.0.to_le_bytes().to_vec();
    result.push(row.source.endpoint);
    result.extend(row.cluster.to_le_bytes());
    match row.destination {
        BindDestination::Device { peer } => {
            result.push(3);
            result.extend(peer.ieee.0.to_le_bytes());
            result.push(peer.endpoint);
        }
        BindDestination::Group { group } => {
            result.push(1);
            result.extend(group.to_le_bytes());
        }
    }
    result
}
fn planned_binding(request: &Request) -> Option<Binding> {
    let (Request::Bind {
        source,
        cluster,
        target,
    }
    | Request::Unbind {
        source,
        cluster,
        target,
    }) = request
    else {
        return None;
    };
    let destination = match target {
        BindingTarget::Coordinator => BindDestination::Device {
            peer: Endpoint {
                ieee: Ieee(COORDINATOR),
                endpoint: 1,
            },
        },
        BindingTarget::Device { peer } => BindDestination::Device { peer: *peer },
        BindingTarget::Group { group } => BindDestination::Group { group: *group },
    };
    Some(Binding {
        source: *source,
        cluster: *cluster,
        destination,
    })
}

async fn run(
    request: Request,
    behaviour: Behaviour,
    version: u8,
) -> Result<(admin::Response, usize, usize)> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, owner) = start(&path, dir.path())?;
        let (finished, mut done) = tokio::sync::oneshot::channel();
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            radio.configure_services(&crate::services::Config::default(), [])?;
            let mut other = 0;
            let result = admin::execute(
                &mut radio,
                &inventory()?,
                &request,
                Duration::from_secs(1),
                &mut |_| {
                    other += 1;
                    Ok(())
                },
            )
            .await;
            finished.send(()).unwrap();
            Ok::<_, anyhow::Error>((result?, other))
        };
        let ncp = async {
            let mut p = Peer::connect_version(peer, version).await?;
            let mut groups = if matches!(request, Request::GroupRemove { .. }) {
                BTreeSet::from([7u16])
            } else {
                BTreeSet::new()
            };
            let mut group_name = b"desk".to_vec();
            let row = planned_binding(&request);
            let mut bound = matches!(request, Request::Unbind { .. });
            let mut mutations = 0;
            loop {
                let req = tokio::select! { req = p.request() => req?, _ = &mut done => break };
                let id = u16::from_le_bytes(req[3..5].try_into()?);
                let mut args = req[5..].to_vec();
                match id {
                    0x60 => {
                        let ieee = u64::from_le_bytes(args.as_slice().try_into()?);
                        assert!(
                            ieee == SOURCE || ieee == TARGET,
                            "never resolve an old unbind destination"
                        );
                        let short = if behaviour == Behaviour::AddressMiss {
                            0xffffu16
                        } else if ieee == SOURCE {
                            NODE
                        } else {
                            NODE + 1
                        };
                        reply(&mut p, &req, 0x60, &short.to_le_bytes(), version).await?;
                    }
                    0x61 => {
                        let mut raw = vec![0];
                        raw.extend(
                            if args == NODE.to_le_bytes() {
                                SOURCE
                            } else {
                                TARGET
                            }
                            .to_le_bytes(),
                        );
                        reply(&mut p, &req, 0x61, &raw, version).await?;
                    }
                    0x26 => reply(&mut p, &req, 0x26, &COORDINATOR.to_le_bytes(), version).await?,
                    0x36 => {
                        assert_eq!(version, 13);
                        assert_eq!(&args[17..25], &SOURCE.to_le_bytes());
                        reply(&mut p, &req, 0x36, &[0, 1], version).await?;
                        let mut body = vec![args[16], 0];
                        body.extend(SOURCE.to_le_bytes());
                        body.extend(NODE.to_le_bytes());
                        incoming(
                            &mut p,
                            version,
                            0x4455667788990011,
                            NODE + 10,
                            (0, 0x8000, 0, 0),
                            &body,
                        )
                        .await?;
                    }
                    0x34 => {
                        if version == 19 {
                            assert_eq!(args.remove(15), 0);
                        }
                        let short = u16::from_le_bytes(args[1..3].try_into()?);
                        let ieee = if short == NODE { SOURCE } else { TARGET };
                        let profile = u16::from_le_bytes(args[3..5].try_into()?);
                        let cluster = u16::from_le_bytes(args[5..7].try_into()?);
                        let seq = args[14];
                        let body = &args[16..];
                        reply(&mut p, &req, 0x34, &[0, 1], version).await?;
                        if profile == 0 {
                            let response = match cluster {
                                4 => {
                                    let mut b = vec![seq, 0];
                                    b.extend(short.to_le_bytes());
                                    b.extend([
                                        16,
                                        1,
                                        4,
                                        1,
                                        0,
                                        1,
                                        1,
                                        2,
                                        if behaviour == Behaviour::DescriptorChanged {
                                            5
                                        } else {
                                            4
                                        },
                                        0,
                                        6,
                                        0,
                                        2,
                                        6,
                                        0,
                                        8,
                                        0,
                                    ]);
                                    b
                                }
                                0x21 | 0x22 => {
                                    mutations += 1;
                                    assert_eq!(&body[1..], &binding_bytes(row.as_ref().unwrap()));
                                    if matches!(
                                        behaviour,
                                        Behaviour::Rejoin | Behaviour::RejoinTarget
                                    ) {
                                        let (node, id) = if behaviour == Behaviour::Rejoin {
                                            (NODE, SOURCE)
                                        } else {
                                            (NODE + 1, TARGET)
                                        };
                                        let mut cb = vec![0, 0x90, 1, 0x24, 0];
                                        cb.extend(node.to_le_bytes());
                                        cb.extend(id.to_le_bytes());
                                        cb.extend([0, 3, 0, 0]);
                                        p.data(&cb).await?;
                                        continue;
                                    }
                                    if behaviour != Behaviour::Reject {
                                        bound = cluster == 0x21;
                                    }
                                    if behaviour == Behaviour::LostReply {
                                        continue;
                                    }
                                    vec![
                                        seq,
                                        if behaviour == Behaviour::Reject {
                                            0x84
                                        } else {
                                            0
                                        },
                                    ]
                                }
                                0x33 => {
                                    if behaviour == Behaviour::NoReadback {
                                        vec![seq, 0x84]
                                    } else {
                                        let mut rows = vec![
                                            Binding {
                                                source: source(),
                                                cluster: 8,
                                                destination: BindDestination::Group { group: 11 },
                                            },
                                            Binding {
                                                source: source(),
                                                cluster: 6,
                                                destination: BindDestination::Group { group: 12 },
                                            },
                                        ];
                                        if bound {
                                            rows.push(row.clone().unwrap());
                                        }
                                        let index = usize::from(body[1]);
                                        let total =
                                            if behaviour == Behaviour::TableChanged && index > 0 {
                                                rows.len() - 1
                                            } else {
                                                rows.len()
                                            };
                                        let mut b = vec![seq, 0, total as u8, body[1], 1];
                                        b.extend(binding_bytes(&rows[index]));
                                        b
                                    }
                                }
                                other => panic!("unexpected ZDO {other:#x}"),
                            };
                            incoming(
                                &mut p,
                                version,
                                ieee,
                                short,
                                (0, cluster | 0x8000, 0, 0),
                                &response,
                            )
                            .await?;
                        } else {
                            let frame = ZclFrame::decode(body)?;
                            let response = match Command::decode(4, frame)? {
                                Command::Groups(Groups::AddGroup {
                                    group_id,
                                    group_name: zigbee_zcl::cluster::CharacterString::Bytes(name),
                                }) => {
                                    mutations += 1;
                                    groups.insert(group_id);
                                    group_name = name;
                                    if behaviour == Behaviour::Service {
                                        incoming(
                                            &mut p,
                                            version,
                                            ieee,
                                            short,
                                            (profile, 10, 1, 1),
                                            &[0x10, 99, 0, 0, 0],
                                        )
                                        .await?;
                                        let served = p.request().await?;
                                        assert_eq!(&served[10..12], &10u16.to_le_bytes());
                                        assert_eq!(&served[21..24], &[0x18, 99, 1]);
                                        reply(&mut p, &served, 0x34, &[0, 1], version).await?;
                                    }
                                    if behaviour == Behaviour::LostReply {
                                        continue;
                                    }
                                    if behaviour == Behaviour::WrongReplies {
                                        incoming(
                                            &mut p,
                                            version,
                                            ieee,
                                            short,
                                            (profile, 4, 1, 1),
                                            &[0x19, seq.wrapping_sub(1), 0, 0, 7, 0],
                                        )
                                        .await?;
                                        incoming(
                                            &mut p,
                                            version,
                                            ieee,
                                            short,
                                            (profile, 4, 1, 1),
                                            &[0x19, seq, 0, 0, 8, 0],
                                        )
                                        .await?;
                                    }
                                    vec![0x19, seq, 0, 0, group_id as u8, (group_id >> 8) as u8]
                                }
                                Command::Groups(Groups::RemoveGroup { group_id }) => {
                                    mutations += 1;
                                    groups.remove(&group_id);
                                    vec![0x19, seq, 3, 0, group_id as u8, (group_id >> 8) as u8]
                                }
                                Command::Groups(Groups::GetGroupMembership { group_list }) => {
                                    let selected: Vec<_> = groups
                                        .iter()
                                        .filter(|g| {
                                            group_list.0.is_empty() || group_list.0.contains(g)
                                        })
                                        .copied()
                                        .collect();
                                    let mut b = vec![0x19, seq, 2, 20, selected.len() as u8];
                                    for g in selected {
                                        b.extend(g.to_le_bytes());
                                    }
                                    b
                                }
                                Command::Groups(Groups::ViewGroup { group_id }) => {
                                    let mut b = vec![0x19, seq, 1, 0];
                                    b.extend(group_id.to_le_bytes());
                                    b.push(group_name.len() as u8);
                                    b.extend(&group_name);
                                    b
                                }
                                other => panic!("unexpected command {other:?}"),
                            };
                            incoming(&mut p, version, ieee, short, (profile, 4, 1, 1), &response)
                                .await?;
                        }
                    }
                    other => panic!("unexpected NCP request {other:#x}"),
                }
            }
            if behaviour == Behaviour::DescriptorChanged {
                assert_eq!(mutations, 0);
            }
            Ok::<_, anyhow::Error>(mutations)
        };
        let (host, ncp) = tokio::join!(host, ncp);
        let ((response, other), mutations) = (host?, ncp?);
        owner.shutdown().await?;
        Ok((response, mutations, other))
    })
    .await
    .context("operator PTY stalled")?
}

#[tokio::test]
async fn groups_correlate_and_read_back_add_remove_and_queries_on_both_protocols() -> Result<()> {
    for version in [13, 19] {
        for request in [
            Request::GroupAdd {
                peer: source(),
                group: 7,
                name: "desk".into(),
            },
            Request::GroupRemove {
                peer: source(),
                group: 7,
            },
            Request::GroupList { peer: source() },
            Request::GroupView {
                peer: source(),
                group: 7,
            },
        ] {
            let writes = matches!(
                request,
                Request::GroupAdd { .. } | Request::GroupRemove { .. }
            );
            let (response, mutations, _) = run(request, Behaviour::Normal, version).await?;
            assert_eq!(
                response.outcome,
                if writes {
                    Outcome::Confirmed
                } else {
                    Outcome::Read
                }
            );
            assert_eq!(mutations, usize::from(writes));
        }
    }
    let (response, mutations, other) = run(
        Request::GroupAdd {
            peer: source(),
            group: 7,
            name: String::new(),
        },
        Behaviour::WrongReplies,
        13,
    )
    .await?;
    assert_eq!(
        (response.outcome, mutations, other),
        (Outcome::Confirmed, 1, 2)
    );
    let (response, mutations, _) = run(
        Request::GroupAdd {
            peer: source(),
            group: 7,
            name: String::new(),
        },
        Behaviour::Service,
        13,
    )
    .await?;
    assert_eq!((response.outcome, mutations), (Outcome::Confirmed, 1));
    assert!(
        run(
            Request::GroupAdd {
                peer: source(),
                group: 7,
                name: String::new()
            },
            Behaviour::DescriptorChanged,
            13
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn binding_reads_are_paged_and_stale_unbind_never_contacts_the_old_target() -> Result<()> {
    for version in [13, 19] {
        for target in [
            BindingTarget::Coordinator,
            BindingTarget::Group { group: 7 },
            BindingTarget::Device {
                peer: Endpoint {
                    ieee: Ieee(TARGET),
                    endpoint: 1,
                },
            },
        ] {
            let (response, mutations, _) = run(
                Request::Bind {
                    source: source(),
                    cluster: 6,
                    target,
                },
                Behaviour::Normal,
                version,
            )
            .await?;
            assert_eq!((response.outcome, mutations), (Outcome::Confirmed, 1));
            assert_eq!(response.data["bindings"].as_array().unwrap().len(), 3);
        }
        let (response, mutations, _) = run(
            Request::Unbind {
                source: source(),
                cluster: 0x1234,
                target: BindingTarget::Device {
                    peer: Endpoint {
                        ieee: Ieee(0x5566778899001122),
                        endpoint: 2,
                    },
                },
            },
            Behaviour::Normal,
            version,
        )
        .await?;
        assert_eq!((response.outcome, mutations), (Outcome::Confirmed, 1));
    }
    Ok(())
}

#[tokio::test]
async fn recovery_reads_never_replay_mutations_and_membership_change_stops_followups() -> Result<()>
{
    for binding in [false, true] {
        let request = if binding {
            Request::Bind {
                source: source(),
                cluster: 6,
                target: BindingTarget::Coordinator,
            }
        } else {
            Request::GroupAdd {
                peer: source(),
                group: 7,
                name: String::new(),
            }
        };
        let (response, mutations, _) = run(request, Behaviour::LostReply, 13).await?;
        assert_eq!(
            (response.outcome, response.device_status, mutations),
            (Outcome::Confirmed, None, 1)
        );
    }
    for (behaviour, outcome) in [
        (Behaviour::Reject, Outcome::Rejected),
        (Behaviour::Rejoin, Outcome::Indeterminate),
        (Behaviour::NoReadback, Outcome::Acknowledged),
        (Behaviour::TableChanged, Outcome::Acknowledged),
    ] {
        let (response, mutations, _) = run(
            Request::Bind {
                source: source(),
                cluster: 6,
                target: BindingTarget::Coordinator,
            },
            behaviour,
            13,
        )
        .await?;
        assert_eq!((response.outcome, mutations), (outcome, 1));
    }
    let (response, mutations, _) = run(
        Request::Bind {
            source: source(),
            cluster: 6,
            target: BindingTarget::Device {
                peer: Endpoint {
                    ieee: Ieee(TARGET),
                    endpoint: 1,
                },
            },
        },
        Behaviour::RejoinTarget,
        13,
    )
    .await?;
    assert_eq!((response.outcome, mutations), (Outcome::Indeterminate, 1));
    let (response, mutations, _) = run(
        Request::GroupList { peer: source() },
        Behaviour::AddressMiss,
        13,
    )
    .await?;
    assert_eq!((response.outcome, mutations), (Outcome::Read, 0));
    Ok(())
}
