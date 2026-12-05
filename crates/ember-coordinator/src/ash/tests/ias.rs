//! Real ASH/EZSP PTY: enrollment can arrive during another command's reply wait.
use super::*;
use crate::ias::EnrollmentState;
const DEVICE: u64 = 0x1122334455660001;
const CIE: u64 = 0x8877665544332211;
const NODE: u16 = 0x1234;
use super::peer::Peer;
impl Peer {
    async fn incoming(&mut self, body: &[u8]) -> Result<()> {
        let mut raw = vec![0, 0x90, 1, 0x45, 0];
        let mut aps = [0u8; 19];
        aps[1..7].copy_from_slice(&[4, 1, 0, 5, 1, 1]);
        aps[14..16].copy_from_slice(&NODE.to_le_bytes());
        aps[18] = body.len() as u8;
        raw.extend(aps);
        raw.extend(body);
        self.data(&raw).await
    }
    async fn verification(&mut self) -> Result<()> {
        self.state(CIE, 1, 0).await
    }
    async fn state(&mut self, cie: u64, state: u8, id: u8) -> Result<()> {
        let query = self.request().await?;
        assert_eq!(&query[21..24], &[0x10, query[22], 0]);
        assert_eq!(&query[24..], &[0, 0, 1, 0, 0x10, 0, 0x11, 0]);
        let mut answer = vec![
            0x18, query[22], 1, 0, 0, 0, 0x30, state, 1, 0, 0, 0x31, 0x15, 0, 0x10, 0, 0, 0xf0,
        ];
        answer.extend(cie.to_le_bytes());
        answer.extend([0x11, 0, 0, 0x20, id]);
        // Queued callback precedes the sendUnicast synchronous response.
        self.incoming(&answer).await?;
        self.reply(&query, 0x34, &[0, 1]).await
    }
}
#[tokio::test]
async fn enrollment_dispatch_preserves_tsn_and_interleaved_callbacks() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let ledger = store.ias()?;
        let mut startup = Startup::new(store);
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let mut port = Serial::attach(&mut startup, tokio_serial::new(path, 115200))?;
        let controller = startup.start();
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
            let target = radio.destination(DEVICE, NODE)?;
            assert_eq!(
                radio.prepare_ias(&target, 1, 0x15, 0, 0, 255)?,
                Some((CIE, 0, false))
            );
            radio.command(0x27, &[], Duration::from_secs(2)).await?;
            let remaining = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(remaining.id, 0x99);
            assert_eq!(remaining.payload, [3]);
            assert_eq!(radio.ias_state(DEVICE, 1), EnrollmentState::Confirmed);
            // Duplicate request gets the same durable ID, not another allocation.
            let remaining = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(remaining.id, 0x99);
            assert_eq!(remaining.payload, [4]);
            assert_eq!(radio.ias_state(DEVICE, 1), EnrollmentState::Confirmed);
            drop(radio);
            anyhow::Ok(())
        };
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            let request = p.request().await?;
            p.reply(&request, 0x26, &CIE.to_le_bytes()).await?;
            let request = p.request().await?;
            p.incoming(&[0x19, 0x81, 1, 0x15, 0, 0x34, 0x12]).await?;
            p.reply(&request, 0x27, &[0, 0]).await?;
            for (tsn, marker) in [(0x81, 3), (0x74, 4)] {
                if marker == 4 {
                    p.incoming(&[0x19, tsn, 1, 0x15, 0, 0x34, 0x12]).await?;
                }
                let reply = p.request().await?;
                assert_eq!(&reply[21..], &[0x11, tsn, 0, 0, 0]);
                assert_eq!(reply[19], 0xff);
                p.reply(&reply, 0x34, &[0, 1]).await?;
                p.verification().await?;
                p.data(&[0, 0x90, 1, 0x99, 0, marker]).await?;
            }
            anyhow::Ok(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await?;
        drop(port);
        let mut reopened = Store::open(dir.path())?;
        assert!(reopened.ias().is_ok());
        Ok(())
    })
    .await
    .context("IAS PTY stalled")?
}

#[tokio::test]
async fn known_zone_after_rejoin_rechecks_foreign_cie_before_reply() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let ledger = store.ias()?;
        let mut startup = Startup::new(store);
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let mut port = Serial::attach(&mut startup, tokio_serial::new(path, 115200))?;
        let controller = startup.start();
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
            let target = radio.destination(DEVICE, NODE)?;
            radio.prepare_ias(&target, 1, 0x15, CIE, 1, 0)?;
            let lifecycle = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(lifecycle.id, 0x24);
            assert_eq!(radio.ias_state(DEVICE, 1), EnrollmentState::Unverified);
            let marker = radio
                .next_callback()
                .await
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            assert_eq!(marker.id, 0x99);
            assert_eq!(radio.ias_state(DEVICE, 1), EnrollmentState::Unverified);
            // No delayed enrollment response is sent after the foreign-CIE refusal.
            radio.command(0x27, &[], Duration::from_secs(2)).await?;
            drop(radio);
            anyhow::Ok(())
        };
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            let req = p.request().await?;
            p.reply(&req, 0x26, &CIE.to_le_bytes()).await?;
            let mut joined = vec![0, 0x90, 1, 0x24, 0];
            joined.extend(NODE.to_le_bytes());
            joined.extend(DEVICE.to_le_bytes());
            joined.extend([0, 3, 0, 0]);
            p.data(&joined).await?;
            p.incoming(&[0x19, 0x55, 1, 0x15, 0, 0, 0]).await?;
            let req = p.request().await?;
            let mut reply = vec![0];
            reply.extend(DEVICE.to_le_bytes());
            p.reply(&req, 0x61, &reply).await?;
            let req = p.request().await?;
            p.reply(&req, 0x60, &NODE.to_le_bytes()).await?;
            let query = p.request().await?;
            assert_eq!(query[21], 0x10); // read, not enrollment success
            // Duplicate before ownership response cannot skip the ownership check.
            p.incoming(&[0x19, 0x56, 1, 0x15, 0, 0, 0]).await?;
            p.reply(&query, 0x34, &[0, 1]).await?;
            let mut answer = vec![
                0x18, query[22], 1, 0, 0, 0, 0x30, 1, 1, 0, 0, 0x31, 0x15, 0, 0x10, 0, 0, 0xf0,
            ];
            answer.extend((CIE + 1).to_le_bytes());
            answer.extend([0x11, 0, 0, 0x20, 0]);
            p.incoming(&answer).await?;
            p.data(&[0, 0x90, 1, 0x99, 0, 1]).await?;
            let req = p.request().await?;
            p.reply(&req, 0x27, &[0, 0]).await?;
            anyhow::Ok(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await?;
        drop(port);
        Ok(())
    })
    .await
    .context("IAS rejoin ownership PTY stalled")?
}

#[tokio::test]
async fn early_enroll_request_waits_for_interview_without_denial() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let ledger = store.ias()?;
        let mut startup = Startup::new(store);
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let mut port = Serial::attach(&mut startup, tokio_serial::new(path, 115200))?;
        let controller = startup.start();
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
            assert_eq!(
                radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?
                    .id,
                0x24
            );
            assert_eq!(
                radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?
                    .id,
                0x99
            );
            let target = radio.destination(DEVICE, NODE)?;
            radio.prepare_ias(&target, 1, 0x15, 0, 0, 255)?;
            radio.command(0x27, &[], Duration::from_secs(2)).await?;
            assert_eq!(
                radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?
                    .id,
                0x99
            );
            assert_eq!(
                radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?
                    .id,
                0x99
            );
            assert_eq!(radio.ias_state(DEVICE, 1), EnrollmentState::Confirmed);
            drop(radio);
            anyhow::Ok(())
        };
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            let req = p.request().await?;
            p.reply(&req, 0x26, &CIE.to_le_bytes()).await?;
            let mut joined = vec![0, 0x90, 1, 0x24, 0];
            joined.extend(NODE.to_le_bytes());
            joined.extend(DEVICE.to_le_bytes());
            joined.extend([1, 0, 0, 0]);
            p.data(&joined).await?;
            p.incoming(&[0x19, 0x66, 1, 0x15, 0, 0, 0]).await?;
            let req = p.request().await?;
            let mut reply = vec![0];
            reply.extend(DEVICE.to_le_bytes());
            p.reply(&req, 0x61, &reply).await?;
            let req = p.request().await?;
            p.reply(&req, 0x60, &NODE.to_le_bytes()).await?;
            p.data(&[0, 0x90, 1, 0x99, 0, 1]).await?;
            let req = p.request().await?;
            p.reply(&req, 0x27, &[0, 0]).await?;
            p.data(&[0, 0x90, 1, 0x99, 0, 2]).await?;
            let reply = p.request().await?;
            assert_eq!(&reply[21..], &[0x11, 0x66, 0, 0, 0]);
            p.reply(&reply, 0x34, &[0, 1]).await?;
            p.verification().await?;
            p.data(&[0, 0x90, 1, 0x99, 0, 3]).await?;
            anyhow::Ok(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await?;
        drop(port);
        Ok(())
    })
    .await
    .context("IAS early-request PTY stalled")?
}

async fn reset_trial(confirm: bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let ledger = store.ias()?;
        let mut startup = Startup::new(store);
        let (peer, slave) = SerialStream::pair()?;
        let path = slave.name().context("PTY")?;
        drop(slave);
        let mut port = Serial::attach(&mut startup, tokio_serial::new(path, 115200))?;
        let controller = startup.start();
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
            let target = radio.destination(DEVICE, NODE)?;
            radio.prepare_ias(&target, 1, 0x15, CIE, 1, 0)?;
            assert_eq!(
                radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?
                    .id,
                0x24
            );
            assert_eq!(
                radio
                    .next_callback()
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?
                    .id,
                0x99
            );
            assert_eq!(
                radio.ias_state(DEVICE, 1),
                if confirm {
                    EnrollmentState::Confirmed
                } else {
                    EnrollmentState::AwaitingConfirmation
                }
            );
            radio.command(0x27, &[], Duration::from_secs(2)).await?;
            drop(radio);
            anyhow::Ok(())
        };
        let ncp = async {
            let mut p = Peer::connect(peer).await?;
            let req = p.request().await?;
            p.reply(&req, 0x26, &CIE.to_le_bytes()).await?;
            let mut joined = vec![0, 0x90, 1, 0x24, 0];
            joined.extend(NODE.to_le_bytes());
            joined.extend(DEVICE.to_le_bytes());
            joined.extend([0, 3, 0, 0]);
            p.data(&joined).await?;
            p.incoming(&[0x19, 0x55, 1, 0x15, 0, 0, 0]).await?;
            let req = p.request().await?;
            let mut reply = vec![0];
            reply.extend(DEVICE.to_le_bytes());
            p.reply(&req, 0x61, &reply).await?;
            let req = p.request().await?;
            p.reply(&req, 0x60, &NODE.to_le_bytes()).await?;
            p.state(0, 0, 255).await?;
            let write = p.request().await?;
            assert_eq!(&write[23..27], &[2, 0x10, 0, 0xf0]);
            assert_eq!(&write[27..], &CIE.to_le_bytes());
            // The sensor starts enrollment before either the send acknowledgement or
            // ZCL write response. Only the send acknowledgement arrives; no write reply.
            p.incoming(&[0x19, 0x56, 1, 0x15, 0, 0, 0]).await?;
            p.reply(&write, 0x34, &[0, 1]).await?;
            if confirm {
                p.state(CIE, 0, 255).await?;
                let response = p.request().await?;
                assert_eq!(&response[21..], &[0x11, 0x55, 0, 0, 0]);
                p.reply(&response, 0x34, &[0, 1]).await?;
                p.verification().await?;
            } else {
                let query = p.request().await?;
                assert_eq!(query[23], 0);
                p.reply(&query, 0x34, &[0, 1]).await?;
            }
            p.data(&[0, 0x90, 1, 0x99, 0, 1]).await?;
            let req = p.request().await?;
            p.reply(&req, 0x27, &[0, 0]).await?;
            anyhow::Ok(())
        };
        tokio::try_join!(host, ncp)?;
        controller.shutdown().await?;
        drop(port);
        Ok(())
    })
    .await
    .context("IAS reset recovery PTY stalled")?
}

#[tokio::test]
async fn reset_zone_writes_cie_once_and_reconciles_when_write_reply_is_lost() -> Result<()> {
    reset_trial(true).await?;
    reset_trial(false).await
}

#[tokio::test]
async fn cancelled_service_send_retires_session_and_releases_port_and_store() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(8),async {
        let dir=tempfile::tempdir()?;let mut store=Store::open(dir.path())?;let ledger=store.ias()?;
        let mut startup=Startup::new(store);let (peer,slave)=SerialStream::pair()?;let path=slave.name().context("PTY")?;drop(slave);
        let mut port=Serial::attach(&mut startup,tokio_serial::new(path,115200))?;let controller=startup.start();
        let (sent,seen)=tokio::sync::oneshot::channel();
        let host=async {
            let mut radio=Ezsp::connect(&mut port,Duration::from_secs(2)).await?;
            radio.enable_ias(ledger,crate::coordinator::Network{pan:1,channel:20,extended_pan:[2;8]}).await?;
            assert!(radio.adapter_mapping(DEVICE,NODE));let target=radio.destination(DEVICE,NODE)?;
            radio.prepare_ias(&target,1,0x15,0,0,255)?;
            {
                let waiting=radio.next_callback();tokio::pin!(waiting);
                tokio::select! {biased; result=seen=>result?, _=&mut waiting=>anyhow::bail!("service unexpectedly completed")}
            }
            assert!(radio.command(0x27,&[],Duration::from_secs(1)).await.is_err());drop(radio);anyhow::Ok(())
        };
        let ncp=async {
            let mut p=Peer::connect(peer).await?;let req=p.request().await?;p.reply(&req,0x26,&CIE.to_le_bytes()).await?;
            p.incoming(&[0x19,0x71,1,0x15,0,0,0]).await?;
            let reply=p.request().await?;assert_eq!(&reply[21..],&[0x11,0x71,0,0,0]);
            sent.send(()).map_err(|_|anyhow::anyhow!("cancellation observer closed"))?;anyhow::Ok(())
        };
        tokio::try_join!(host,ncp)?;controller.shutdown().await?;drop(port);
        assert!(Store::open(dir.path()).is_ok());Ok(())
    }).await.context("IAS cancellation PTY stalled")?
}
