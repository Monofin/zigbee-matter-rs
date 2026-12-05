use super::peer::Peer;
use super::*;
const DEVICE: u64 = 0x1122334455660001;
const NODE: u16 = 0x1234;

#[tokio::test]
async fn time_request_during_an_unrelated_command_preserves_callback_order_and_security()
-> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, controller) = start(&path, dir.path())?;
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            radio.configure_services(&crate::services::Config::default(), [])?;
            let response = radio.command(0x27, &[], Duration::from_secs(2)).await?;
            assert_eq!(response, [0, 0]);
            let cb = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!((cb.id, cb.payload), (0x99, vec![3]));
            // Multicast, wrong local endpoint and DefaultResponse must not reply.
            for _ in 0..3 {
                let cb = radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                assert_eq!(cb.id, 0x45);
            }
            Ok::<_, anyhow::Error>(())
        };
        let ncp = async {
            let mut peer = Peer::connect(peer).await?;
            let request = peer.request().await?;
            // Callback before synchronous response; service must not recursively send.
            peer.incoming_on(NODE, 10, 0, 1, 0x20, &[0x10, 0xa7, 0, 0, 0, 1, 0])
                .await?;
            peer.reply(&request, 0x27, &[0, 0]).await?;
            peer.resolve(DEVICE, NODE).await?;
            let reply = peer.request().await?;
            assert_eq!(reply[14] & 0x20, 0x20, "preserve APS protection");
            assert_eq!(&reply[21..24], &[0x18, 0xa7, 1]);
            assert_eq!(&reply[24..28], &[0, 0, 0, 0xe2]);
            assert_eq!(&reply[32..], &[1, 0, 0, 0x18, 5]);
            peer.reply(&reply, 0x34, &[0, 1]).await?;
            peer.data(&[0, 0x90, 1, 0x99, 0, 3]).await?;
            for (kind, dst, body) in [
                (2, 1, &[0x10, 1, 0, 0, 0][..]),
                (0, 2, &[0x10, 2, 0, 0, 0]),
                (0, 1, &[0x10, 3, 11, 0, 0]),
            ] {
                peer.incoming_on(NODE, 10, kind, dst, 0, body).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await?;
        drop(port);
        let _store = Store::open(dir.path())?;
        Ok(())
    })
    .await
    .context("Time service PTY stalled")?
}

#[tokio::test]
async fn tuya_services_follow_verified_identity_and_retire_version_on_rejoin() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, controller) = start(&path, dir.path())?;
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            radio.configure_services(
                &crate::services::Config {
                    time_zone: "Europe/London".into(),
                    gateway_internet: Some(false),
                },
                [],
            )?;
            assert!(radio.adapter_mapping(DEVICE, NODE));
            let target = radio.destination(DEVICE, NODE)?;
            radio.register_tuya(
                &target,
                "_TZE284_oitavov2",
                "TS0601",
                &zigbee_devices::Endpoint {
                    id: 1,
                    profile: 0x104,
                    servers: &[0, 0xef00],
                    clients: &[],
                },
            )?;
            radio.query_tuya_version(&target, 1).await?;
            let cb = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(cb.id, 0x45);
            assert_eq!(radio.tuya_version(DEVICE, 1), Some("2.1.8"));
            // The gateway request is owned, the final marker is not.
            let cb = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!((cb.id, cb.payload), (0x99, vec![3]));
            let cb = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(cb.id, 0x24);
            assert_eq!(radio.tuya_version(DEVICE, 1), None);
            // Unrelated/old adapter attribution cannot receive a profile-specific reply.
            let cb = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(cb.id, 0x45);
            Ok::<_, anyhow::Error>(())
        };
        let ncp = async {
            let mut peer = Peer::connect(peer).await?;
            let query = peer.request().await?;
            assert_eq!(&query[21..], &[0x11, 0, 0x10, 2, 0]);
            peer.incoming_on(NODE, 0xef00, 0, 1, 0, &[0x19, 0, 0x11, 2, 0, 0x98])
                .await?;
            peer.reply(&query, 0x34, &[0, 1]).await?;
            peer.resolve(DEVICE, NODE).await?;
            peer.incoming_on(NODE, 0xef00, 0, 1, 0, &[0x19, 71, 0x25, 0x12, 0x34])
                .await?;
            peer.resolve(DEVICE, NODE).await?;
            let reply = peer.request().await?;
            assert_eq!(&reply[21..], &[0x11, 71, 0x25, 0x12, 0x34, 0]);
            peer.reply(&reply, 0x34, &[0, 1]).await?;
            peer.data(&[0, 0x90, 1, 0x99, 0, 3]).await?;
            let mut rejoin = vec![0, 0x90, 1, 0x24, 0];
            rejoin.extend(NODE.to_le_bytes());
            rejoin.extend(DEVICE.to_le_bytes());
            rejoin.extend([1, 0, 0, 0]);
            peer.data(&rejoin).await?;
            peer.incoming_on(NODE, 0xef00, 0, 1, 0, &[0x19, 72, 0x25, 0x12, 0x34])
                .await?;
            peer.resolve(DEVICE + 1, NODE).await?;
            // The reused short address belongs to an unconfigured peer: no reply.
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await?;
        drop(port);
        let _store = Store::open(dir.path())?;
        Ok(())
    })
    .await
    .context("Tuya service PTY stalled")?
}

#[tokio::test]
async fn cancelling_a_service_send_retires_the_session_and_releases_resources() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8),async {
        let dir=tempfile::tempdir()?;let (peer,slave)=SerialStream::pair()?;
        let path=slave.name().context("PTY")?;drop(slave);let (mut port,controller)=start(&path,dir.path())?;
        let (sent,seen)=tokio::sync::oneshot::channel();let (released,wait)=tokio::sync::oneshot::channel();
        let host=async {
            let mut radio=Ezsp::connect(&mut port,Duration::from_secs(2)).await?;
            radio.configure_services(&crate::services::Config::default(),[])?;
            {
                let receiving=radio.next_callback();tokio::pin!(receiving);
                tokio::select!{biased;result=seen=>result?, _=&mut receiving=>anyhow::bail!("service unexpectedly returned")}
            }
            assert!(radio.command(0x27,&[],Duration::from_secs(1)).await.is_err());
            drop(radio);controller.shutdown().await?;released.send(()).unwrap();Ok::<_,anyhow::Error>(())
        };
        let ncp=async {
            let mut peer=Peer::connect(peer).await?;
            peer.incoming_on(NODE,10,0,1,0,&[0x10,3,0,0,0]).await?;
            peer.resolve(DEVICE,NODE).await?;
            let request=peer.request().await?;assert_eq!(&request[21..24],&[0x18,3,1]);
            sent.send(()).unwrap();wait.await?;Ok::<_,anyhow::Error>(())
        };
        tokio::try_join!(host,ncp)?;drop(port);let _store=Store::open(dir.path())?;Ok(())
    }).await.context("service cancellation stalled")?
}

#[tokio::test]
async fn consumed_protocol_request_still_retires_the_previous_physical_peer() -> Result<()> {
    use crate::device_reports::{self, Activity, Directory};
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let (mut port, controller) = start(&path, dir.path())?;
        let (finished, finish) = tokio::sync::oneshot::channel();
        let host = async {
            let mut radio = Ezsp::connect(&mut port, Duration::from_secs(2)).await?;
            radio.configure_services(&crate::services::Config::default(), [])?;
            let directory = Directory::default();
            let mut invalidations = directory.subscribe_invalidations();
            let Activity::Report(first) = device_reports::next_or(
                &mut radio,
                &directory,
                |_, _| true,
                std::future::pending::<()>(),
            )
            .await?
            else {
                unreachable!()
            };
            assert_eq!(first.ieee, DEVICE);
            assert!(invalidations.borrow().is_empty());
            // The Time service consumes the successor's request internally.
            // No subsequent application report is needed to wake presentation.
            let Activity::Wake(change) = device_reports::next_or(
                &mut radio,
                &directory,
                |_, _| true,
                invalidations.changed(),
            )
            .await?
            else {
                panic!("protocol service leaked its owned request")
            };
            change?;
            let retired = invalidations.borrow_and_update();
            assert!(retired[&DEVICE] >= first.received);
            assert_eq!(retired.len(), 1);
            finished.send(()).unwrap();
            Ok::<_, anyhow::Error>(())
        };
        let ncp = async {
            let mut peer = Peer::connect(peer).await?;
            peer.incoming_on(NODE, 0x0402, 0, 1, 0, &[0x18, 1, 10])
                .await?;
            let lookup = peer.request().await?;
            let mut identity = vec![0];
            identity.extend(DEVICE.to_le_bytes());
            peer.reply(&lookup, 0x61, &identity).await?;
            peer.incoming_on(NODE, 10, 0, 1, 0, &[0x10, 0xa7, 0, 0, 0])
                .await?;
            peer.resolve(DEVICE + 1, NODE).await?;
            let reply = peer.request().await?;
            assert_eq!(&reply[21..24], &[0x18, 0xa7, 1]);
            peer.reply(&reply, 0x34, &[0, 1]).await?;
            finish.await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await
    })
    .await
    .context("consumed-service retirement PTY stalled")?
}
