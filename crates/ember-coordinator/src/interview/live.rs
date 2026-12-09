//! Pairing inside the running bridge. The bridge keeps reading the radio while
//! joining is open: this session only watches copies of what it reads. Once a
//! newly admitted device announces itself, joining closes and that device is
//! interviewed on the spot. Everything else the radio delivers during the
//! interview is handed back to the bridge afterwards, in order, so no other
//! device's report is lost.
use super::*;
use crate::store::Interviews;
use std::path::PathBuf;

/// What an operator is told while a session runs.
pub enum Event {
    Note(String),
    /// The session is over: joining is closed and the transient key is cleared.
    Finished(Result<Paired, String>),
}

pub struct Paired {
    pub ieee: u64,
    pub short: u16,
    pub interview: PathBuf,
}

pub struct LivePairing {
    keys: Commissioning,
    admitted: BTreeMap<[u8; 8], Destination>,
    /// End of the join window while joining is open.
    window_end: Option<Instant>,
    log: Option<crate::interview_log::InterviewLog>,
    outcome: Option<Result<InterviewReceipt, String>>,
}

impl LivePairing {
    /// Open joining for the Zigbee permit-join window, on the coordinator and
    /// on every router, so a device can join through its nearest parent.
    pub async fn open(link: &mut Ezsp<'_>) -> Result<(Self, Vec<Event>)> {
        counters(link).await?;
        link.set_tap(true);
        link.set_joining_opened(true);
        let mut keys = Commissioning::opened();
        if let Err(error) = open(link, WINDOW).await {
            link.set_tap(false);
            close(link).await?;
            link.set_joining_opened(false);
            keys.admissions_closed(None, Instant::now());
            clear_transient_keys(link).await?;
            return Err(error);
        }
        let mut events = vec![Event::Note(format!(
            "Pairing open for {WINDOW} s; put the device in pairing mode now."
        ))];
        if let Err(error) = permit_routers(link, WINDOW).await {
            events.push(Event::Note(format!(
                "Routers were not asked to open joining ({error:#}); the device must join next to the coordinator."
            )));
        }
        Ok((
            Self {
                keys,
                admitted: BTreeMap::new(),
                window_end: Some(Instant::now() + Duration::from_secs(WINDOW.into())),
                log: None,
                outcome: None,
            },
            events,
        ))
    }

    /// When the session next needs attention even if the radio stays quiet.
    pub fn deadline(&self) -> Option<Instant> {
        self.window_end.or(self.keys.deadline())
    }

    /// Process what the bridge read since the last call. An error means the
    /// radio could not close joining or clear the key: the bridge must stop.
    pub async fn advance(
        &mut self,
        link: &mut Ezsp<'_>,
        interviews: &Interviews,
    ) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        let mut announced = None;
        for cb in link.tapped() {
            self.keys.observe(&cb);
            if self.window_end.is_none() || announced.is_some() {
                continue;
            }
            if let Some((ieee, short, MemberUpdate::Admission)) = cb.member_update()
                && let Ok(dest) = link.destination(ieee, short)
                && link.current(&dest)
            {
                self.admitted.insert(ieee.to_le_bytes(), dest);
            }
            if cb.id != 0x45 {
                continue;
            }
            let Ok(msg) = incoming(&cb.payload) else {
                continue;
            };
            if msg.aps
                != (Aps {
                    profile: 0,
                    cluster: 0x13,
                    src: 0,
                    dst: 0,
                })
            {
                continue;
            }
            if let [_, lo, hi, ieee @ .., _cap] = msg.body
                && msg.sender == word(*lo, *hi)
                && let Ok(ieee) = <[u8; 8]>::try_from(ieee)
                && let Some(dest) = self.admitted.get(&ieee)
                && dest.short() == msg.sender
                && link.current(dest)
            {
                announced = Some(dest.clone());
            }
        }
        if let Some(destination) = announced {
            self.close_joining(link, Some(destination.ieee().to_le_bytes()))
                .await?;
            let (node, ieee) = (destination.short(), destination.ieee().to_le_bytes());
            events.push(Event::Note(format!(
                "Device {:016x} joined at {node:#06x}; pairing closed, interviewing it now.",
                destination.ieee()
            )));
            self.outcome = Some(self.interview(link, interviews, destination, node, ieee).await);
            match &self.outcome {
                Some(Ok(_)) => events.push(Event::Note("Interview complete.".into())),
                Some(Err(e)) => events.push(Event::Note(format!("Interview failed: {e}"))),
                None => {}
            }
        } else if self.window_end.is_some_and(|end| Instant::now() >= end) {
            self.close_joining(link, None).await?;
            self.outcome = Some(Err("no new device joined and announced itself within the join window".into()));
        }
        if self.window_end.is_some() {
            return Ok(events);
        }
        self.keys.clean_if_due(link).await?;
        if self.keys.deadline().is_some() {
            return Ok(events);
        }
        link.set_tap(false);
        // The stack's NETWORK_OPENED for this session has been read by now.
        link.set_joining_opened(false);
        let finished = match self.outcome.take() {
            Some(Ok(receipt)) if link.current(&receipt.0) => {
                let log = self.log.as_mut().expect("an interview has its log");
                match log.record(Observation::Finished) {
                    Ok(()) => Ok(Paired {
                        ieee: receipt.0.ieee(),
                        short: receipt.0.short(),
                        interview: log.path().to_path_buf(),
                    }),
                    Err(e) => Err(format!("cannot finish the interview record: {e:#}")),
                }
            }
            Some(Ok(_)) => Err("the device left or changed address during key cleanup".into()),
            Some(Err(e)) => Err(e),
            None => Err("pairing ended without an outcome".into()),
        };
        events.push(Event::Finished(finished));
        Ok(events)
    }

    async fn close_joining(&mut self, link: &mut Ezsp<'_>, joined: Option<[u8; 8]>) -> Result<()> {
        self.window_end = None;
        // The coordinator's trust centre policy is what refuses joins; a
        // router that misses this only keeps relaying requests it will deny.
        if let Err(error) = permit_routers(link, 0).await {
            eprintln!("Routers were not asked to close joining: {error:#}");
        }
        if let Err(error) = close(link).await {
            clear_transient_keys(link)
                .await
                .context("clearing keys after failed pairing closure")?;
            return Err(error);
        }
        self.keys.admissions_closed(joined, Instant::now());
        Ok(())
    }

    async fn interview(
        &mut self,
        link: &mut Ezsp<'_>,
        interviews: &Interviews,
        destination: Destination,
        node: u16,
        ieee: [u8; 8],
    ) -> Result<InterviewReceipt, String> {
        let log = match interviews.begin() {
            Ok(log) => self.log.insert(log),
            Err(e) => return Err(format!("cannot create the interview record: {e:#}")),
        };
        link.begin_capture();
        let attempt = async {
            let own = request(link, 0x26, &[]).await?;
            let coordinator = u64::from_le_bytes(
                own.try_into()
                    .map_err(|_| anyhow::anyhow!("invalid coordinator IEEE reply"))?,
            );
            interview_admitted(
                &mut Wire {
                    link,
                    keys: &mut self.keys,
                    target: WireTarget::Device(&destination),
                },
                node,
                ieee,
                coordinator,
                &mut |o| log.record(o),
            )
            .await
        }
        .await;
        let replayed = link.end_capture();
        println!("Live interview: {replayed} callbacks handed back to the bridge");
        attempt
            .map(|()| InterviewReceipt(destination))
            .map_err(|e| format!("{e:#}"))
    }
}

/// ZDO Mgmt_Permit_Joining_req to all routers (0xfffc), trust centre
/// significance set. The coordinator's own window is set separately.
async fn permit_routers(link: &mut Ezsp<'_>, seconds: u8) -> Result<()> {
    use std::sync::atomic::{AtomicU8, Ordering};
    static SEQUENCE: AtomicU8 = AtomicU8::new(0x40);
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut args = 0xfffc_u16.to_le_bytes().to_vec();
    // APS frame: profile 0, cluster 0x0036, endpoints 0, options, group, sequence; default radius.
    args.extend([0, 0, 0x36, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    args.extend([0xfe, 3, seq, seconds, 1]);
    ensure!(
        matches!(request(link, 0x36, &args).await?.as_slice(), [0, _]),
        "permit-joining broadcast rejected"
    );
    Ok(())
}
