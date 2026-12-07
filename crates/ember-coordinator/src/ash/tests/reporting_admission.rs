//! A complete admission over the real ASH/EZSP port, including key verification
//! while reporting setup is waiting for its own response.
use super::{peer::Peer, *};
use crate::interview_log::Observation;
use std::collections::BTreeMap;

const DEVICE: u64 = 0x1122334455667788;
const COORDINATOR: u64 = 0x8877665544332211;
const NODE: u16 = 0x1234;

async fn callback(peer: &mut Peer, id: u16, payload: &[u8]) -> Result<()> {
    let mut raw = vec![0, 0x90, 1];
    raw.extend(id.to_le_bytes());
    raw.extend(payload);
    peer.data(&raw).await
}

async fn incoming(
    peer: &mut Peer,
    profile: u16,
    cluster: u16,
    src: u8,
    dst: u8,
    body: &[u8],
) -> Result<()> {
    let mut aps = vec![0; 19];
    aps[1..3].copy_from_slice(&profile.to_le_bytes());
    aps[3..5].copy_from_slice(&cluster.to_le_bytes());
    aps[5..7].copy_from_slice(&[src, dst]);
    aps[14..16].copy_from_slice(&NODE.to_le_bytes());
    aps[18] = body.len().try_into()?;
    aps.extend(body);
    callback(peer, 0x45, &aps).await
}

#[tokio::test]
async fn explicit_admission_records_setup_and_completes_keys_during_reporting() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, controller) = start(&path, dir.path())?;
        let (finished, mut done) = tokio::sync::oneshot::channel();
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            let mut observations = Vec::new();
            let receipt = crate::interview::interview_for_admission(&mut radio, |o| {
                observations.push(o);
                Ok(())
            })
            .await?;
            assert!(radio.current(&receipt.0));
            assert!(matches!(observations.last(), Some(Observation::Finished)));
            assert_eq!(
                observations
                    .iter()
                    .filter(|o| matches!(o, Observation::Finished))
                    .count(),
                1
            );
            assert!(observations.iter().any(|o| matches!(
                o,
                Observation::BindingReadback {
                    endpoint: 7,
                    cluster: 0x0402,
                    status: 0,
                    ..
                }
            )));
            assert!(observations.iter().any(|o| matches!(
                o,
                Observation::ReportingReadback {
                    endpoint: 7,
                    cluster: 0x0402,
                    attribute: 0,
                    minimum: 5,
                    maximum: 3600,
                    ..
                }
            )));
            finished.send(()).unwrap();
            anyhow::Ok(())
        };
        let ncp = async {
            let mut peer = Peer::connect(peer).await?;
            let mut policies = BTreeMap::new();
            let mut configured = false;
            let mut verified = false;
            let mut cleared = false;
            let mut joined = false;
            loop {
                let request = tokio::select! {
                    request = peer.request() => request?,
                    _ = &mut done => break,
                };
                let id = u16::from_le_bytes(request[3..5].try_into()?);
                let args = &request[5..];
                let result = match id {
                    0xf1 => vec![0; 34],
                    0x55 => {
                        policies.insert(args[0], args[1]);
                        vec![0]
                    }
                    0x56 => vec![0, policies[&args[0]]],
                    0x111 => vec![0; 4],
                    0x22 => vec![0],
                    0x26 => COORDINATOR.to_le_bytes().to_vec(),
                    0x6b => {
                        assert!(verified);
                        cleared = true;
                        vec![]
                    }
                    0x34 => vec![0, 1],
                    other => panic!("unexpected command {other:#x}"),
                };
                let mut reply = vec![request[0], 0x80, 1];
                reply.extend(id.to_le_bytes());
                reply.extend(result);
                peer.data(&reply).await?;
                if id == 0x22 && args == [180] {
                    assert!(!joined);
                    joined = true;
                    let mut joined = NODE.to_le_bytes().to_vec();
                    joined.extend(DEVICE.to_le_bytes());
                    joined.extend([1, 0, 0, 0]);
                    callback(&mut peer, 0x24, &joined).await?;
                    let mut announcement = vec![1];
                    announcement.extend(NODE.to_le_bytes());
                    announcement.extend(DEVICE.to_le_bytes());
                    announcement.push(0x80);
                    incoming(&mut peer, 0, 0x13, 0, 0, &announcement).await?;
                }
                if id != 0x34 {
                    continue;
                }
                assert_eq!(&args[1..3], &NODE.to_le_bytes());
                let cluster = u16::from_le_bytes(args[5..7].try_into()?);
                let sequence = args[14];
                match cluster {
                    5 => {
                        incoming(&mut peer, 0, 0x8005, 0, 0, &[sequence, 0, 0x34, 0x12, 1, 7])
                            .await?
                    }
                    4 => {
                        incoming(
                            &mut peer,
                            0,
                            0x8004,
                            0,
                            0,
                            &[sequence, 0, 0x34, 0x12, 10, 7, 4, 1, 2, 3, 0, 1, 2, 4, 0],
                        )
                        .await?
                    }
                    0x21 => incoming(&mut peer, 0, 0x8021, 0, 0, &[sequence, 0]).await?,
                    0x0402 => {
                        let body = match args[18] {
                            0 => vec![0x18, sequence, 1, 0, 0, 0, 0x29, 0xd0, 7],
                            8 if !configured => {
                                assert!(!verified);
                                verified = true;
                                let mut key = DEVICE.to_le_bytes().to_vec();
                                key.push(0x34);
                                callback(&mut peer, 0x9b, &key).await?;
                                // Key cleanup happens before the still-pending reporting
                                // response. Service the full-duplex command before sending it.
                                let cleanup = peer.request().await?;
                                peer.reply(&cleanup, 0x6b, &[]).await?;
                                cleared = true;
                                vec![0x18, sequence, 9, 0x8b, 0, 0, 0]
                            }
                            6 => {
                                assert!(
                                    cleared,
                                    "key completion must not wait behind reporting setup"
                                );
                                configured = true;
                                vec![0x18, sequence, 7, 0]
                            }
                            8 => vec![0x18, sequence, 9, 0, 0, 0, 0, 0x29, 5, 0, 0x10, 0x0e, 10, 0],
                            other => panic!("unexpected foundation request {other}"),
                        };
                        incoming(&mut peer, 0x104, 0x0402, 7, 1, &body).await?;
                    }
                    other => panic!("unexpected cluster {other:#x}"),
                }
            }
            assert!(configured && cleared);
            anyhow::Ok(())
        };
        let (host, ncp) = tokio::join!(host, ncp);
        host?;
        ncp?;
        controller.shutdown().await?;
        anyhow::Ok(())
    })
    .await
    .context("admission PTY stalled")?
}
