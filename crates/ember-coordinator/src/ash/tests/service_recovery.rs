//! Service-only input follows the same verified reverse recovery as device reports.
use super::{peer::Peer, *};
use crate::device_reports::{self, Activity, Directory};
const DEVICE: u64 = 0x1122334455660001;
const NODE: u16 = 0x1234;

async fn miss_and_probe(p: &mut Peer) -> Result<u8> {
    let lookup = p.request().await?;
    assert_eq!(&lookup[1..5], &[0, 1, 0x61, 0]);
    p.reply(&lookup, 0x61, &[0x94]).await?;
    let probe = p.request().await?;
    assert_eq!(&probe[5..12], &[0, 0x34, 0x12, 0, 0, 1, 0]);
    p.reply(&probe, 0x34, &[0, 1]).await?;
    Ok(probe[21])
}
async fn address(p: &mut Peer, sequence: u8) -> Result<()> {
    let mut body = vec![sequence, 0];
    body.extend(DEVICE.to_le_bytes());
    body.extend(NODE.to_le_bytes());
    let mut cb = vec![0, 0x90, 1, 0x45, 0];
    let mut aps = [0; 19];
    aps[3..5].copy_from_slice(&0x8001u16.to_le_bytes());
    aps[14..16].copy_from_slice(&(NODE + 1).to_le_bytes());
    aps[18] = body.len() as u8;
    cb.extend(aps);
    cb.extend(body);
    p.data(&cb).await
}
async fn rejoin(p: &mut Peer) -> Result<()> {
    let mut cb = vec![0, 0x90, 1, 0x24, 0];
    cb.extend(NODE.to_le_bytes());
    cb.extend(DEVICE.to_le_bytes());
    cb.extend([0, 3, 0, 0]);
    p.data(&cb).await
}

#[tokio::test]
async fn owned_time_and_ota_requests_recover_in_order_without_ncp_slots() -> Result<()> {
    for cancelled in [false, true] {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, owner) = start(&path, dir.path())?;
        let (done, finished) = tokio::sync::oneshot::channel();
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            radio.configure_services(&crate::services::Config::default(), [])?;
            let directory = Directory::for_peers([DEVICE]);
            let Activity::Wake(result) =
                device_reports::next_or(&mut radio, &directory, |_, _| false, finished).await?
            else {
                anyhow::bail!("owned protocol input escaped as a report")
            };
            result?;
            anyhow::Ok(())
        };
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            p.incoming_on(NODE, 10, 0, 1, 0x20, &[0x10, 1, 0, 0, 0])
                .await?;
            let sequence = miss_and_probe(&mut p).await?;
            p.incoming_on(NODE, 10, 0, 1, 0x20, &[0x10, 2, 0, 0, 0])
                .await?;
            if cancelled {
                rejoin(&mut p).await?;
            }
            address(&mut p, sequence).await?;
            let expected: &[u8] = if cancelled { &[] } else { &[1, 2] };
            for &tsn in expected {
                let reply = p.request().await?;
                assert_eq!(&reply[1..5], &[0, 1, 0x34, 0]);
                assert_eq!(&reply[21..24], &[0x18, tsn, 1]);
                assert_ne!(reply[14] & 0x20, 0, "APS protection is preserved");
                p.reply(&reply, 0x34, &[0, 1]).await?;
            }
            // The next request uses the verified session assignment. A rejoin
            // instead requires a new recovery, never an answer to old requests.
            p.incoming_on(
                NODE,
                0x19,
                0,
                1,
                0,
                &[0x11, 3, 1, 0, 1, 0, 2, 0, 3, 0, 0, 0],
            )
            .await?;
            if cancelled {
                let sequence = miss_and_probe(&mut p).await?;
                address(&mut p, sequence).await?;
            }
            let reply = p.request().await?;
            assert_eq!(&reply[1..5], &[0, 1, 0x34, 0]);
            assert_eq!(&reply[21..], &[0x19, 3, 2, 0x98]);
            p.reply(&reply, 0x34, &[0, 1]).await?;
            done.send(()).unwrap();
            anyhow::Ok(())
        };
        timeout(Duration::from_secs(8), async {
            tokio::try_join!(host, ncp)
        })
        .await??;
        owner.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn recovered_tuya_report_is_served_once_and_inventory_controls_publication() -> Result<()> {
    for published in [false, true] {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, owner) = start(&path, dir.path())?;
        let (done, finished) = tokio::sync::oneshot::channel();
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            radio.configure_services(&crate::services::Config::default(), [])?;
            assert!(radio.adapter_mapping(DEVICE, NODE));
            let peer = radio.destination(DEVICE, NODE)?;
            radio.register_tuya(
                &peer,
                "_TZE284_oitavov2",
                "TS0601",
                &zigbee_devices::Endpoint {
                    id: 1,
                    profile: 0x104,
                    servers: &[0, 0xef00],
                    clients: &[],
                },
            )?;
            let directory = Directory::for_peers(if published { vec![DEVICE] } else { vec![] });
            let mut finished = Box::pin(finished);
            if published {
                let Activity::Report(report) =
                    device_reports::next_or(&mut radio, &directory, |_, _| true, finished.as_mut())
                        .await?
                else {
                    anyhow::bail!("lost application observation")
                };
                assert_eq!(report.body, [0x09, 71, 0x11, 2, 0, 0x98]);
                assert_eq!(report.ieee, DEVICE);
            }
            let Activity::Wake(result) =
                device_reports::next_or(&mut radio, &directory, |_, _| true, finished.as_mut())
                    .await?
            else {
                anyhow::bail!("duplicate or unpublished report escaped")
            };
            result?;
            assert_eq!(radio.tuya_version(DEVICE, 1), Some("2.1.8"));
            anyhow::Ok(())
        };
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            rejoin(&mut p).await?;
            p.incoming_on(NODE, 0xef00, 0, 1, 0, &[0x09, 71, 0x11, 2, 0, 0x98])
                .await?;
            let sequence = miss_and_probe(&mut p).await?;
            address(&mut p, sequence).await?;
            let reply = p.request().await?;
            assert_eq!(&reply[21..], &[0x10, 71, 11, 0x11, 0]);
            p.reply(&reply, 0x34, &[0, 1]).await?;
            // A duplicate dispatcher would block on another serial reply
            // instead of returning to observe this completion signal.
            done.send(()).unwrap();
            anyhow::Ok(())
        };
        timeout(Duration::from_secs(8), async {
            tokio::try_join!(host, ncp)
        })
        .await??;
        owner.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn ezsp19_authenticated_service_source_needs_no_address_table_entry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (peer, slave) = SerialStream::pair()?;
    let path = slave.name().context("PTY")?;
    drop(slave);
    let (mut port, owner) = start(&path, dir.path())?;
    let (done, finished) = tokio::sync::oneshot::channel();
    let host = async {
        let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
        radio.configure_services(&crate::services::Config::default(), [])?;
        let Activity::Wake(result) = device_reports::next_or(
            &mut radio,
            &Directory::for_peers([DEVICE]),
            |_, _| false,
            finished,
        )
        .await?
        else {
            unreachable!()
        };
        result?;
        anyhow::Ok(())
    };
    let ncp = async {
        let mut p = Peer::connect_version(peer, 19).await?;
        p.incoming_authenticated(NODE, DEVICE, 10, &[0x10, 9, 0, 0, 0])
            .await?;
        let reply = p.request().await?;
        assert_eq!(
            &reply[1..5],
            &[0, 1, 0x34, 0],
            "no 0x60/0x61 lookup for authenticated source"
        );
        assert_eq!(&reply[22..25], &[0x18, 9, 1]);
        p.reply(&reply, 0x34, &[0, 0, 0, 0, 1]).await?;
        done.send(()).unwrap();
        anyhow::Ok(())
    };
    timeout(Duration::from_secs(8), async {
        tokio::try_join!(host, ncp)
    })
    .await??;
    owner.shutdown().await
}

#[tokio::test]
async fn ias_enrollment_and_ownership_reads_recover_without_a_published_endpoint() -> Result<()> {
    const CIE: u64 = 0x8877665544332211;
    const MARKER: u64 = DEVICE + 1;
    const MARKER_NODE: u16 = NODE + 2;
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    let ledger = store.ias()?;
    let mut startup = Startup::new(store);
    let (peer, slave) = SerialStream::pair()?;
    let path = slave.name().context("PTY")?;
    drop(slave);
    let mut port = Serial::attach(&mut startup, tokio_serial::new(path, 115200))?;
    let owner = startup.start();
    let host = async {
        let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
        radio
            .enable_ias(
                ledger,
                crate::coordinator::Network {
                    pan: 1,
                    channel: 20,
                    extended_pan: [2; 8],
                },
            )
            .await?;
        assert!(radio.adapter_mapping(DEVICE, NODE));
        let peer = radio.destination(DEVICE, NODE)?;
        radio.prepare_ias(&peer, 1, 0x15, CIE, 1, 0)?;
        // Serial ACK only proves that the callback was queued. Wait for a
        // later application frame in that same FIFO to prove service dispatch
        // has consumed the confirmation. The IAS device remains service-only.
        assert!(radio.adapter_mapping(MARKER, MARKER_NODE));
        let _marker = radio.destination(MARKER, MARKER_NODE)?;
        let Activity::Report(marker) = device_reports::next_or(
            &mut radio,
            &Directory::for_peers([MARKER]),
            |_, cluster| cluster == 0x402,
            std::future::pending::<()>(),
        )
        .await?
        else {
            unreachable!()
        };
        assert_eq!(marker.ieee, MARKER);
        assert_eq!(marker.body, [0x18, 99, 10]);
        assert_eq!(
            radio.ias_state(DEVICE, 1),
            crate::ias::EnrollmentState::Confirmed
        );
        anyhow::Ok(())
    };
    let ncp = async {
        let mut p = Peer::connect(peer).await?;
        let request = p.request().await?;
        p.reply(&request, 0x26, &CIE.to_le_bytes()).await?;
        rejoin(&mut p).await?;
        p.incoming_on(NODE, 0x500, 0, 1, 0, &[0x19, 37, 1, 0x15, 0, 0, 0])
            .await?;
        let sequence = miss_and_probe(&mut p).await?;
        address(&mut p, sequence).await?;
        for state in [0, 1] {
            let query = p.request().await?;
            assert_eq!(&query[24..], &[0, 0, 1, 0, 0x10, 0, 0x11, 0]);
            let mut answer = vec![
                0x18, query[22], 1, 0, 0, 0, 0x30, state, 1, 0, 0, 0x31, 0x15, 0, 0x10, 0, 0, 0xf0,
            ];
            answer.extend(CIE.to_le_bytes());
            answer.extend([0x11, 0, 0, 0x20, 0]);
            p.incoming_on(NODE, 0x500, 0, 1, 0, &answer).await?;
            p.reply(&query, 0x34, &[0, 1]).await?;
            if state == 0 {
                let reply = p.request().await?;
                assert_eq!(&reply[21..], &[0x11, 37, 0, 0, 0]);
                p.reply(&reply, 0x34, &[0, 1]).await?;
            }
        }
        p.incoming_on(MARKER_NODE, 0x402, 0, 1, 0, &[0x18, 99, 10])
            .await?;
        anyhow::Ok(())
    };
    timeout(Duration::from_secs(8), async {
        tokio::try_join!(host, ncp)
    })
    .await??;
    owner.shutdown().await
}
