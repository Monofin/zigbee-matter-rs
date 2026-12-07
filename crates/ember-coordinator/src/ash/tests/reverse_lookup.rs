//! Drive both NCP address indexes and the real callback FIFO over a serial PTY.
use super::*;
use crate::device_reports::{self, Activity, Directory};
const NODE: u16 = 0x1234;

struct Peer(SerialStream, u8, u8);
impl Peer {
    async fn connect(mut port: SerialStream) -> Result<Self> {
        assert_eq!(receive(&mut port).await?.control, 0xc0);
        send(&mut port, 0xc1, &[2, 0xb]).await?;
        assert_eq!(receive(&mut port).await?.control, 0x80);
        let mut peer = Self(port, 0, 0);
        assert_eq!(peer.request().await?, [0, 0, 0, 13]);
        peer.data(&[0, 0x80, 0, 13, 2, 0, 0]).await?;
        Ok(peer)
    }
    async fn request(&mut self) -> Result<Vec<u8>> {
        let request = receive(&mut self.0).await?;
        assert_eq!(request.control >> 4, self.2);
        self.2 = (self.2 + 1) & 7;
        Ok(request.data)
    }
    async fn data(&mut self, payload: &[u8]) -> Result<()> {
        send(&mut self.0, self.1 << 4 | self.2, payload).await?;
        self.1 = (self.1 + 1) & 7;
        assert_eq!(receive(&mut self.0).await?.control & !8, 0x80 | self.1);
        Ok(())
    }
    async fn report(&mut self, n: u8) -> Result<()> {
        let mut cb = vec![0, 0x90, 1, 0x45, 0];
        let mut aps = [0u8; 19];
        aps[1..7].copy_from_slice(&[4, 1, 2, 4, 1, 1]);
        aps[14..16].copy_from_slice(&NODE.to_le_bytes());
        aps[18] = 1;
        cb.extend(aps);
        cb.push(n);
        self.data(&cb).await
    }
    async fn reply(&mut self, req: &[u8], id: u8, payload: &[u8]) -> Result<()> {
        assert_eq!(&req[1..5], [0, 1, id, 0]);
        let mut buf = vec![req[0], 0x80, 1, id, 0];
        buf.extend(payload);
        self.data(&buf).await
    }
    async fn membership(&mut self, ieee: u64, node: u16, update: u8, decision: u8) -> Result<()> {
        let mut cb = vec![0, 0x90, 1, 0x24, 0];
        cb.extend(node.to_le_bytes());
        cb.extend(ieee.to_le_bytes());
        cb.extend([update, decision, 0, 0]);
        self.data(&cb).await
    }
    async fn reverse(&mut self, ieee: u64) -> Result<()> {
        let req = self.request().await?;
        assert_eq!(&req[5..], NODE.to_le_bytes());
        let mut value = vec![0];
        value.extend(ieee.to_le_bytes());
        self.reply(&req, 0x61, &value).await
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    Ordinary,
    Reassigned,
    WrongForward,
    Backpressure,
}

async fn trial(directory: &Directory, ieee: u64, scenario: Scenario) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (peer, slave) = SerialStream::pair()?;
    let path = slave.name().context("PTY name")?;
    drop(slave);
    let (mut port, owner) = start(&path, dir.path())?;
    let ncp = async {
        let mut p = Peer::connect(peer).await?;
        let req = p.request().await?;
        let count = match scenario {
            Scenario::Backpressure => PAUSE_AT as u8,
            _ => 3,
        };
        for n in 0..count {
            p.report(n).await?;
        }
        p.reply(&req, 0x26, &[0; 8]).await?;
        if matches!(scenario, Scenario::Backpressure) {
            return anyhow::Ok(());
        }
        p.reverse(ieee).await?;
        let forward = p.request().await?;
        assert_eq!(&forward[5..], ieee.to_le_bytes());
        if matches!(scenario, Scenario::Reassigned) {
            // Even an accepted rejoin with exactly the pair returned by the NCP
            // is ambiguous for every report which preceded that callback.
            let mut cb = vec![0, 0x90, 1, 0x24, 0];
            cb.extend(NODE.to_le_bytes());
            cb.extend(ieee.to_le_bytes());
            cb.extend([0, 3, 0, 0]);
            p.data(&cb).await?;
            p.report(3).await?;
        }
        let node = if matches!(scenario, Scenario::WrongForward) {
            NODE + 1
        } else {
            NODE
        };
        p.reply(&forward, 0x60, &node.to_le_bytes()).await?;
        if matches!(scenario, Scenario::WrongForward) {
            p.reverse(ieee).await?;
            let req = p.request().await?;
            p.reply(&req, 0x60, &NODE.to_le_bytes()).await?;
        }
        if matches!(scenario, Scenario::Reassigned) {
            p.reverse(ieee).await?;
        }
        anyhow::Ok(())
    };
    let host = async {
        let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
        radio.command(0x26, &[], Duration::from_secs(2)).await?;
        if matches!(scenario, Scenario::Backpressure) {
            assert!(!radio.sender_lookup_unambiguous(NODE, None));
            return anyhow::Ok(());
        }
        let expected: &[u8] = match scenario {
            Scenario::Ordinary => &[0, 1, 2],
            Scenario::WrongForward => &[1, 2],
            Scenario::Reassigned => &[3],
            Scenario::Backpressure => unreachable!(),
        };
        for n in expected {
            let Activity::Report(r) = device_reports::next_or(
                &mut radio,
                directory,
                |_, _| true,
                std::future::pending::<()>(),
            )
            .await?
            else {
                unreachable!()
            };
            assert_eq!(r.ieee, ieee);
            assert_eq!(r.body, [*n]);
        }
        anyhow::Ok(())
    };
    timeout(Duration::from_secs(12), async {
        tokio::try_join!(ncp, host)
    })
    .await??;
    owner.shutdown().await
}

#[tokio::test]
async fn sender_bursts_keep_order_and_cannot_cross_reassignment_or_session_restart() -> Result<()> {
    let directory = Directory::default();
    for (peer, case) in [
        (11, Scenario::Ordinary),
        (22, Scenario::Reassigned),
        (33, Scenario::WrongForward),
        (44, Scenario::Backpressure),
        (55, Scenario::Ordinary),
    ] {
        trial(&directory, peer, case).await?;
    }
    Ok(())
}

#[tokio::test]
async fn ncp_miss_recovers_original_inputs_through_a_router_and_reuses_the_session_assignment()
-> Result<()> {
    for cancelled in [false, true] {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY name")?;
        drop(slave);
        let (mut port, owner) = start(&path, dir.path())?;
        let ieee = 0x1122334455667788;
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            p.report(0).await?;
            let lookup = p.request().await?;
            p.reply(&lookup, 0x61, &[0x94]).await?;
            let probe = p.request().await?;
            assert_eq!(&probe[1..5], [0, 1, 0x34, 0]);
            assert_eq!(
                &probe[5..21],
                [0, 0x34, 0x12, 0, 0, 1, 0, 0, 0, 0x40, 1, 0, 0, 0, 0xff, 5]
            );
            assert_eq!(&probe[22..], [0x34, 0x12, 0, 0]);
            p.reply(&probe, 0x34, &[0, 0]).await?;
            p.report(1).await?;
            if cancelled {
                // An accepted rejoin invalidates saved input even at the same
                // short; the later address answer cannot resurrect that input.
                p.membership(ieee, NODE, 0, 3).await?;
            }
            let mut body = vec![probe[21], 0];
            body.extend(ieee.to_le_bytes());
            body.extend(NODE.to_le_bytes());
            let mut response = vec![0, 0x90, 1, 0x45, 0];
            let mut aps = [0u8; 19];
            aps[3..5].copy_from_slice(&0x8001u16.to_le_bytes());
            aps[14..16].copy_from_slice(&(NODE + 1).to_le_bytes());
            aps[18] = body.len() as u8;
            response.extend(aps);
            response.extend(body);
            p.data(&response).await?;
            p.report(2).await?;
            if cancelled {
                p.reverse(ieee).await?;
            }
            anyhow::Ok(())
        };
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            let directory = Directory::for_peers([ieee]);
            let expected: &[u8] = if cancelled { &[2] } else { &[0, 1, 2] };
            let mut previous = None;
            for n in expected {
                let Activity::Report(r) = device_reports::next_or(
                    &mut radio,
                    &directory,
                    |_, _| true,
                    std::future::pending::<()>(),
                )
                .await?
                else {
                    unreachable!()
                };
                assert_eq!(r.ieee, ieee);
                assert_eq!(r.body, [*n]);
                assert!(previous.is_none_or(|at| at < r.received));
                previous = Some(r.received);
            }
            anyhow::Ok(())
        };
        timeout(Duration::from_secs(8), async {
            tokio::try_join!(ncp, host)
        })
        .await??;
        owner.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_concurrent_verified_lookup_releases_older_input_before_the_next_frame() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (peer, slave) = SerialStream::pair()?;
    let path = slave.name().context("PTY name")?;
    drop(slave);
    let (mut port, owner) = start(&path, dir.path())?;
    let (ready, wait) = tokio::sync::oneshot::channel();
    let ieee = 0x1122334455667788u64;
    let ncp = async {
        let mut p = Peer::connect(peer).await?;
        p.report(0).await?;
        let lookup = p.request().await?;
        p.reply(&lookup, 0x61, &[0x94]).await?;
        let probe = p.request().await?;
        p.reply(&probe, 0x34, &[0, 0]).await?;
        ready.send(()).unwrap();
        let forward = p.request().await?;
        p.reply(&forward, 0x60, &NODE.to_le_bytes()).await?;
        p.reverse(ieee).await?;
        // The queued IEEE discovery has not answered. A later verified cache
        // hit must not overtake the first input or leave it waiting for that reply.
        p.report(1).await?;
        anyhow::Ok(())
    };
    let host = async {
        let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
        let mut directory = Directory::for_peers([ieee]);
        let Activity::Wake(ready) =
            device_reports::next_or(&mut radio, &directory, |_, _| true, wait).await?
        else {
            anyhow::bail!("unidentified input escaped before discovery")
        };
        ready?;
        directory
            .resolve(
                &mut radio,
                ieee,
                &mut 0,
                std::time::Instant::now() + Duration::from_secs(2),
                &mut |_| Ok(()),
            )
            .await?;
        let mut received = None;
        for expected in [0, 1] {
            let Activity::Report(report) = device_reports::next_or(
                &mut radio,
                &directory,
                |_, _| true,
                std::future::pending::<()>(),
            )
            .await?
            else {
                unreachable!()
            };
            assert_eq!(report.body, [expected]);
            assert_eq!(report.ieee, ieee);
            assert!(received.is_none_or(|old| old < report.received));
            received = Some(report.received);
        }
        anyhow::Ok(())
    };
    timeout(Duration::from_secs(8), async {
        tokio::try_join!(ncp, host)
    })
    .await??;
    owner.shutdown().await
}

#[tokio::test]
async fn passive_reports_retire_on_real_membership_changes_even_when_the_device_goes_quiet()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let (peer, slave) = SerialStream::pair()?;
    let path = slave.name().context("PTY name")?;
    drop(slave);
    let (mut port, owner) = start(&path, dir.path())?;
    let (finished, finish) = tokio::sync::oneshot::channel();
    let ieee = 0x1122334455667788;
    let ncp = async {
        let mut p = Peer::connect(peer).await?;
        p.report(0).await?;
        p.reverse(ieee).await?;
        // Neither another peer's leave nor a denied attempt changes this lease.
        p.membership(99, NODE + 1, 2, 3).await?;
        p.membership(ieee, NODE, 1, 2).await?;
        p.report(1).await?;
        // A secured rejoin retires the old incarnation even at the same address.
        p.membership(ieee, NODE, 0, 3).await?;
        p.report(2).await?;
        p.reverse(ieee).await?;
        p.membership(ieee, NODE, 2, 3).await?;
        // A subsequent lifecycle is independent; it must not be suppressed just
        // because this IEEE already appears in the coalescing notification map.
        p.membership(ieee, NODE, 1, 0).await?;
        p.report(3).await?;
        p.reverse(ieee).await?;
        p.membership(ieee, NODE, 2, 3).await?;
        finish.await?;
        anyhow::Ok(())
    };
    let host = async {
        let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
        let directory = Directory::default();
        let mut changes = directory.subscribe_invalidations();
        for expected in [0, 1] {
            let Activity::Report(report) = device_reports::next_or(
                &mut radio,
                &directory,
                |_, _| true,
                std::future::pending::<()>(),
            )
            .await?
            else {
                unreachable!()
            };
            assert_eq!(report.body, [expected]);
            assert!(changes.borrow().is_empty());
        }
        let mut previous = None;
        for expected in [Some(2), Some(3), None] {
            let early_report = match device_reports::next_or(
                &mut radio,
                &directory,
                |_, _| true,
                changes.changed(),
            )
            .await?
            {
                Activity::Wake(change) => {
                    change?;
                    None
                }
                Activity::Report(report) => {
                    // If radio and wake are both ready, the caller may receive
                    // the successor report first. Its invalidation is already
                    // observable and must be drained before projecting it.
                    assert!(changes.has_changed()?);
                    Some(report)
                }
            };
            let received = changes.borrow_and_update()[&ieee];
            assert!(previous.is_none_or(|earlier| received > earlier));
            previous = Some(received);
            if let Some(expected) = expected {
                let report = if let Some(report) = early_report {
                    report
                } else {
                    let Activity::Report(report) = device_reports::next_or(
                        &mut radio,
                        &directory,
                        |_, _| true,
                        std::future::pending::<()>(),
                    )
                    .await?
                    else {
                        unreachable!()
                    };
                    report
                };
                assert_eq!(report.body, [expected]);
                assert!(report.received >= received);
            } else {
                assert!(
                    early_report.is_none(),
                    "quiet leave needed a further device report"
                );
            }
        }
        assert_eq!(changes.borrow().len(), 1);
        finished.send(()).unwrap();
        anyhow::Ok(())
    };
    timeout(Duration::from_secs(12), async {
        tokio::try_join!(ncp, host)
    })
    .await??;
    owner.shutdown().await
}
