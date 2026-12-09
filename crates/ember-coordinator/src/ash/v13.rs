//! Extended EZSP 13/19 headers, following the initial legacy VERSION exchange.
use super::*;
use std::collections::VecDeque;

#[derive(Clone)]
pub struct Callback {
    /// Monotonic host time when ASH accepted the serial frame, before callback buffering.
    pub received: std::time::Instant,
    pub id: u16,
    pub payload: Vec<u8>,
}

pub(crate) enum Next<T> {
    Callback(Callback),
    Wake(T),
}

pub struct Ezsp<'a> {
    pub(super) link: Link<'a>,
    pub(super) recent_requests: super::destination::RecentRequests,
    pub(super) standalone: super::destination::Standalone,
    pub(super) incarnation: std::sync::Arc<()>,
    pub(crate) services: Option<crate::services::Services>,
    sequence: u8,
    usable: bool,
    pub version: Version,
    pub(super) protocol: u8,
    /// Copies of every callback the application reads, for an observer that
    /// must see traffic without consuming it (live pairing's join watch).
    tap: Option<Vec<Callback>>,
    /// Callbacks a nested reader (a live interview) read but did not own.
    capture: Option<Vec<(Callback, Option<u64>)>>,
    /// Captured callbacks handed back to the application, oldest first,
    /// ahead of anything the adapter delivered later.
    replay: VecDeque<(Callback, Option<u64>)>,
    /// This host opened joining and has not finished closing it.
    joining: bool,
}

impl<'a> Ezsp<'a> {
    /// Protocol offered in the first legacy VERSION exchange.
    pub const PROTOCOL: u8 = 13;
    pub async fn connect(port: &'a mut Serial, limit: Duration) -> Result<Self, ProbeError> {
        let end = tokio::time::Instant::now() + limit;
        let mut link = Link::new(port);
        let version = tokio::time::timeout_at(end, link.run(Self::PROTOCOL, 0))
            .await
            .unwrap_or(Err(Failure::Timeout))
            .and_then(|v| {
                if supports_protocol(v.protocol) && v.stack_type == 2 {
                    Ok(v)
                } else {
                    Err(Failure::UnsupportedVersion)
                }
            })
            .map_err(|cause| ProbeError {
                cause,
                delivery: link.delivery,
            })?;
        let mut session = Self {
            link,
            standalone: Default::default(),
            recent_requests: Default::default(),
            incarnation: Default::default(),
            services: None,
            sequence: 1,
            usable: true,
            protocol: version.protocol,
            version,
            tap: None,
            capture: None,
            replay: VecDeque::new(),
            joining: false,
        };
        if version.protocol != Self::PROTOCOL {
            let remaining = end.saturating_duration_since(tokio::time::Instant::now());
            let reply = session.command(0, &[version.protocol], remaining).await?;
            let [lo, hi] = version.stack_version.to_le_bytes();
            if reply != [version.protocol, version.stack_type, lo, hi] {
                return Err(ProbeError {
                    cause: Failure::InvalidVersionResponse,
                    delivery: session.link.delivery,
                });
            }
        }
        Ok(session)
    }

    pub(crate) async fn runtime_command(
        &mut self,
        id: u16,
        args: &[u8],
        limit: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        self.runtime_checked(id, args, limit).await
    }

    pub(super) async fn runtime_checked(
        &mut self,
        id: u16,
        args: &[u8],
        limit: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        if self.protocol == 19 {
            let encoded = ezsp19::encode(id, args)?;
            let body = self.command_inner(id, &encoded, limit).await?;
            ezsp19::response(id, body)
        } else {
            Ok(self.command_inner(id, args, limit).await?)
        }
    }

    /// Send native EZSP parameters and return the native response payload.
    /// Cancellation, timeout and link errors retire the session. A successor
    /// must reacquire the port and reset the NCP before issuing commands.
    pub async fn command(
        &mut self,
        id: u16,
        args: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, ProbeError> {
        if id == 0x34 {
            return Err(ProbeError {
                cause: Failure::InvalidSession,
                delivery: Delivery::Unsent,
            });
        }
        self.command_inner(id, args, limit).await
    }

    async fn command_inner(
        &mut self,
        id: u16,
        args: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, ProbeError> {
        if !self.usable || args.len() > super::frame::MAX_DATA - 5 {
            return Err(ProbeError {
                cause: Failure::InvalidSession,
                delivery: Delivery::Unsent,
            });
        }
        self.usable = false;
        let seq = self.sequence;
        self.sequence = seq.wrapping_add(1);
        let [lo, hi] = id.to_le_bytes();
        let mut request = vec![seq, 0, 1, lo, hi];
        request.extend_from_slice(args);
        let result = timeout(
            limit,
            self.link.exchange(&request, |link, data| {
                let (sequence, callback, frame, payload) = header(data)?;
                if callback {
                    store_callback(&mut link.callbacks, frame, payload)?;
                    if let Some(cb) = link.callbacks.back() {
                        self.standalone.observe(cb, self.protocol);
                    }
                    return Ok(None);
                }
                if sequence != seq {
                    return Ok(None);
                }
                if frame != id {
                    return Err(Failure::InvalidResponse);
                }
                Ok(Some(payload.to_vec()))
            }),
        )
        .await
        .unwrap_or(Err(Failure::Timeout));
        self.usable = result.is_ok();
        result.map_err(|cause| ProbeError {
            cause,
            delivery: self.link.delivery,
        })
    }

    /// Callbacks received while waiting for an earlier command's reply.
    pub(crate) fn has_buffered_callbacks(&self) -> bool {
        !self.link.callbacks.is_empty() || !self.replay.is_empty()
    }

    /// Whether this host opened joining and has not finished closing it.
    pub fn joining_opened(&self) -> bool {
        self.joining
    }

    pub(crate) fn set_joining_opened(&mut self, opened: bool) {
        self.joining = opened;
    }

    /// Start or stop copying every callback the application reads.
    pub(crate) fn set_tap(&mut self, on: bool) {
        self.tap = on.then(Vec::new);
    }

    /// Callbacks copied since the last call.
    pub(crate) fn tapped(&mut self) -> Vec<Callback> {
        self.tap.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Keep a copy of every callback a nested reader receives, so the
    /// application can still process it afterwards.
    pub(crate) fn begin_capture(&mut self) {
        self.capture.get_or_insert_with(Vec::new);
    }

    /// Hand captured callbacks back to the application's reader, in order.
    pub(crate) fn end_capture(&mut self) -> usize {
        let captured = self.capture.take().unwrap_or_default();
        let count = captured.len();
        self.replay.extend(captured);
        count
    }

    /// A short-only report predates these queued callbacks. The command reader
    /// appends to this FIFO and never consumes it, so checking the full suffix
    /// again after lookup covers everything observed on either side of its reply.
    pub(crate) fn sender_lookup_unambiguous(&self, short: u16, candidate: Option<u64>) -> bool {
        self.usable
            && self.link.refresh_pause.is_none()
            && (1..0xfff8).contains(&short)
            && self
                .link
                .callbacks
                .iter()
                .chain(self.replay.iter().map(|(cb, _)| cb))
                .all(|later| ordinary_peer_activity(later, self.protocol, short, candidate))
    }

    /// Receive all native callback fields, including full-width EZSP 19 message
    /// tags and packet metadata. Pair this method with native `command` calls.
    pub async fn next_raw_callback(&mut self) -> Result<Callback, Failure> {
        match self.raw_callback_or(std::future::pending::<()>()).await? {
            Next::Callback(cb) => Ok(cb),
            Next::Wake(()) => unreachable!("pending future cannot wake"),
        }
    }

    /// Receive a callback in the coordinator runtime's parameter model.
    /// Dropping a pending call retires the session just like a cancelled command.
    pub async fn next_callback(&mut self) -> Result<Callback, Failure> {
        self.receive(None).await?.ok_or(Failure::InvalidSession)
    }

    /// Only the idle byte receive can expire. The decoder retains partial frames,
    /// and a started acknowledgement completes before the session is reused.
    pub async fn callback_until(
        &mut self,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Callback>, Failure> {
        self.receive(Some(deadline)).await
    }

    async fn receive(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Option<Callback>, Failure> {
        let wake = async {
            match deadline {
                Some(end) => tokio::time::sleep_until(end).await,
                None => std::future::pending::<()>().await,
            }
        };
        Ok(match self.callback_or(wake).await? {
            Next::Callback(cb) => Some(cb),
            Next::Wake(()) => None,
        })
    }

    /// Race another input only while waiting for raw bytes. Once a frame has
    /// arrived, update the ASH receive window and finish its ACK before yielding.
    pub(crate) async fn callback_or<T>(
        &mut self,
        wake: impl std::future::Future<Output = T>,
    ) -> Result<Next<T>, Failure> {
        Ok(self.callback_or_with_sender(wake).await?.0)
    }

    pub(crate) async fn callback_or_with_sender<T>(
        &mut self,
        wake: impl std::future::Future<Output = T>,
    ) -> Result<(Next<T>, Option<u64>), Failure> {
        tokio::pin!(wake);
        loop {
            let (next, source) = self.input_or(wake.as_mut()).await?;
            if let Next::Callback(cb) = &next
                && self.dispatch_services(cb, source).await?
            {
                continue;
            }
            if let (Next::Callback(cb), Some(capture)) = (&next, self.capture.as_mut()) {
                capture.push((cb.clone(), source));
            }
            return Ok((next, source));
        }
    }

    /// Directory consumers own attribution and deferred FIFO recovery before
    /// services run. Other consumers retain immediate service dispatch above.
    pub(crate) async fn input_or<T>(
        &mut self,
        wake: impl std::future::Future<Output = T>,
    ) -> Result<(Next<T>, Option<u64>), Failure> {
        tokio::pin!(wake);
        if self.capture.is_none()
            && let Some((cb, source)) = self.replay.pop_front()
        {
            if let Some(tap) = self.tap.as_mut() {
                tap.push(cb.clone());
            }
            return Ok((Next::Callback(cb), source));
        }
        let (next, source) = self.native_input_or(wake).await?;
        // A capture is replayed through here later; copy it once, then.
        if let (Next::Callback(cb), Some(tap), None) = (&next, self.tap.as_mut(), &self.capture) {
            tap.push(cb.clone());
        }
        Ok((next, source))
    }

    async fn native_input_or<T>(
        &mut self,
        wake: impl std::future::Future<Output = T>,
    ) -> Result<(Next<T>, Option<u64>), Failure> {
        tokio::pin!(wake);
        loop {
            return Ok(match self.raw_callback_or(wake.as_mut()).await? {
                Next::Callback(raw) if self.protocol == 19 => {
                    let Some(mut cb) = ezsp19::callback(raw.id, &raw.payload)? else {
                        continue;
                    };
                    cb.received = raw.received;
                    let source = ezsp19::source_eui(raw.id, &raw.payload);
                    (Next::Callback(cb), source)
                }
                next => (next, None),
            });
        }
    }

    pub(crate) async fn dispatch_services(
        &mut self,
        cb: &Callback,
        source: Option<u64>,
    ) -> Result<bool, Failure> {
        if let Some(mut services) = self.services.take() {
            let handled = services.handle(self, cb, source).await;
            self.services = Some(services);
            match handled {
                Ok(consumed) => return Ok(consumed),
                Err(error)
                    if crate::ash::locally_refused(&error)
                        || error.is::<crate::services::DeliveryRefused>() =>
                {
                    eprintln!("protocol peer no longer available: {error}");
                }
                Err(error) => {
                    eprintln!("protocol service stopped: {error:#}");
                    self.usable = false;
                    return Err(Failure::InvalidSession);
                }
            }
        }
        Ok(false)
    }

    async fn raw_callback_or<T>(
        &mut self,
        wake: impl std::future::Future<Output = T>,
    ) -> Result<Next<T>, Failure> {
        if !self.usable {
            return Err(Failure::InvalidSession);
        }
        tokio::pin!(wake);
        if self.link.refresh_pause.is_some() {
            // Drain already accepted callbacks before admitting new work while
            // the NCP is paused. Cancellation during a control write retires the link.
            self.usable = false;
            let next = self.link.callbacks.pop_front();
            if self.link.callbacks.len() <= RESUME_AT
                || self
                    .link
                    .refresh_pause
                    .is_some_and(|at| Instant::now() >= at)
            {
                self.link.acknowledge(false).await?;
            }
            self.usable = true;
            if let Some(cb) = next {
                return Ok(Next::Callback(cb));
            }
        }
        if !self.link.callbacks.is_empty() {
            // A busy radio can queue more callbacks on each command. Give
            // another ready source a turn even while callbacks are buffered.
            if self
                .link
                .callbacks
                .iter()
                .any(|c| matches!(c.id, 0x19 | 0x24 | 0x7c))
            {
                return Ok(Next::Callback(
                    self.link
                        .callbacks
                        .pop_front()
                        .expect("queued lifecycle callback"),
                ));
            }
            tokio::select! {
                input = &mut wake => return Ok(Next::Wake(input)),
                _ = std::future::ready(()) => {
                    return Ok(Next::Callback(self.link.callbacks.pop_front().expect("queued callback")));
                }
            }
        }
        self.usable = false;
        loop {
            let event = tokio::select! {
                input = &mut wake => {self.usable = true; return Ok(Next::Wake(input));},
                event = self.link.next() => event?,
            };
            // Between commands only the current (next outbound) ACK number is valid.
            let action = self.link.rx.receive(event)?;
            match action {
                Action::Deliver(data) => {
                    let (_, callback, id, body) = header(&data)?;
                    let received = std::time::Instant::now();
                    self.link.acknowledge(false).await?;
                    if callback {
                        self.usable = true;
                        let cb = Callback {
                            received,
                            id,
                            payload: body.to_vec(),
                        };
                        self.standalone.observe(&cb, self.protocol);
                        return Ok(Next::Callback(cb));
                    }
                }
                Action::Ack => self.link.acknowledge(false).await?,
                Action::Nak => self.link.acknowledge(true).await?,
                Action::Ignore | Action::Retry => (),
            }
        }
    }
}

/// Keep unknown callback types, network-wide changes, ZDO and all membership
/// events as barriers. Even an announcement that agrees with the lookup may
/// describe a *replacement* owner of the short after the unidentified report.
fn ordinary_peer_activity(cb: &Callback, protocol: u8, short: u16, candidate: Option<u64>) -> bool {
    if cb.id == 0x3f {
        return true;
    } // completion of a host transmission
    if cb.id != 0x45 {
        return false;
    }
    let normalized;
    let body = match protocol {
        13 => cb.payload.as_slice(),
        19 => {
            let Ok(Some(packet)) = ezsp19::callback(cb.id, &cb.payload) else {
                return false;
            };
            normalized = packet;
            normalized.payload.as_slice()
        }
        _ => return false,
    };
    let Ok(msg) = crate::received_frame::incoming(body) else {
        return false;
    };
    matches!(msg.aps.profile, 0x0104 | 0xc05e)
        && (protocol == 13
            || ezsp19::source_eui(cb.id, &cb.payload).is_none_or(|id| {
                valid_pair(id, msg.sender) && msg.sender != short && candidate != Some(id)
            }))
}

fn header(data: &[u8]) -> Result<(u8, bool, u16, &[u8]), Failure> {
    let [seq, ctrl, 1, lo, hi, payload @ ..] = data else {
        return Err(Failure::InvalidResponse);
    };
    if ctrl & 0xe3 != 0x80 {
        return Err(Failure::InvalidResponse);
    }
    Ok((
        *seq,
        ctrl & 0x18 != 0,
        u16::from_le_bytes([*lo, *hi]),
        payload,
    ))
}

fn store_callback(queue: &mut VecDeque<Callback>, id: u16, payload: &[u8]) -> Result<(), Failure> {
    if queue.len() >= CALLBACK_CAPACITY {
        return Err(Failure::CallbackOverflow);
    }
    queue.push_back(Callback {
        received: std::time::Instant::now(),
        id,
        payload: payload.to_vec(),
    });
    Ok(())
}

#[cfg(test)]
mod sender_window_tests {
    use super::*;

    fn message(sender: u16, eui: Option<u64>, profile: u16) -> Callback {
        let mut payload = vec![0; 31];
        payload[1..3].copy_from_slice(&profile.to_le_bytes());
        payload[12..14].copy_from_slice(&sender.to_le_bytes());
        if let Some(id) = eui {
            payload[7..9].copy_from_slice(&0x0400u16.to_le_bytes());
            payload[14..22].copy_from_slice(&id.to_le_bytes());
        }
        Callback {
            received: std::time::Instant::now(),
            id: 0x45,
            payload,
        }
    }
    #[test]
    fn sender_window_treats_same_short_or_relocated_ieee_as_an_ordering_barrier() {
        let safe = |cb| ordinary_peer_activity(&cb, 19, 5, Some(12));
        assert!(safe(message(5, None, 0x0104)));
        assert!(safe(message(6, Some(13), 0x0104)));
        assert!(!safe(message(5, Some(12), 0x0104)));
        assert!(!safe(message(5, Some(13), 0x0104)));
        assert!(!safe(message(6, Some(12), 0x0104)));
        assert!(!safe(message(6, None, 0))); // includes ownership announcements
        assert!(!safe(message(6, Some(u64::MAX), 0x0104)));
        assert!(!safe(Callback {
            received: std::time::Instant::now(),
            id: 0x45,
            payload: vec![]
        }));
        for id in [0x19, 0x24, 0x7c, 0xbeef] {
            assert!(!safe(Callback {
                received: std::time::Instant::now(),
                id,
                payload: vec![]
            }));
        }
    }
}
