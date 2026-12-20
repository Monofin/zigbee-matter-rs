use super::*;
use crate::{
    ash::{DestinationRetired, Next},
    device_reports::Member,
    received_frame::{Aps, incoming},
};
use anyhow::bail;
use zigbee_zcl::{
    Direction, Frame, FrameType, Header,
    cluster::{CharacterString, Command, Counted, Groups},
    foundation::{GeneralCommand, Payload},
};

pub(super) struct Session<'a, 's> {
    pub radio: &'a mut Ezsp<'s>,
    pub directory: &'a Directory,
    pub source: Member,
    pub target: Option<Member>,
    pub sequence: u8,
    pub until: Instant,
    pub other: &'a mut dyn FnMut(&Report) -> Result<()>,
}

#[derive(Debug)]
struct AdapterDeclined(u8);
impl std::fmt::Display for AdapterDeclined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "adapter declined unicast ({:#04x})", self.0)
    }
}
impl std::error::Error for AdapterDeclined {}
#[derive(Debug)]
struct PossiblySent;
impl std::fmt::Display for PossiblySent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request may already have reached the device")
    }
}
impl std::error::Error for PossiblySent {}

impl Session<'_, '_> {
    fn guard(&self) -> Result<()> {
        ensure!(
            Instant::now() < self.until,
            "administration deadline expired"
        );
        ensure!(
            self.source.current(self.radio)
                && self.target.as_ref().is_none_or(|m| m.current(self.radio)),
            DestinationRetired
        );
        Ok(())
    }

    async fn transfer(
        &mut self,
        member: &Member,
        aps: Aps,
        mut body: Vec<u8>,
        mutating: bool,
        accept: impl Fn(&[u8]) -> bool,
    ) -> Result<Option<Vec<u8>>> {
        self.guard()?;
        let target = member.destination();
        let seq = (0..=255)
            .map(|_| {
                self.sequence = self.sequence.wrapping_add(1);
                self.sequence
            })
            .find(|seq| {
                *seq != 0xff
                    && self.radio.application_sequence_free(
                        target,
                        aps.profile,
                        aps.cluster,
                        (aps.src, aps.dst),
                        *seq,
                    )
            })
            .context("administration sequence pool busy")?;
        let at = sequence_at(aps.profile, &body);
        body[at] = seq;
        let mut args = vec![0];
        args.extend(target.short().to_le_bytes());
        args.extend(aps.profile.to_le_bytes());
        args.extend(aps.cluster.to_le_bytes());
        args.extend([
            aps.src,
            aps.dst,
            0x40,
            1,
            0,
            0,
            0,
            seq,
            body.len().try_into()?,
        ]);
        args.extend(body);
        match self.radio.submit_to(target, &args).await?.as_slice() {
            [0, _] => {}
            [status, _] => return Err(AdapterDeclined(*status).into()),
            _ => bail!("unicast acceptance unknown: invalid adapter response"),
        }
        async {
            let _reservation = self.radio.hold_application_sequence(
                target,
                aps.profile,
                aps.cluster,
                (aps.src, aps.dst),
                seq,
            )?;
            let remaining = self.until.saturating_duration_since(Instant::now());
            let wait = if mutating { remaining / 2 } else { remaining };
            let end = Instant::now() + wait.min(Duration::from_secs(8));
            loop {
                self.guard()?;
                let (activity, source) = self
                    .radio
                    .input_or(tokio::time::sleep_until(end.into()))
                    .await
                    .map_err(|e| anyhow::anyhow!("administration callback: {e:?}"))?;
                self.guard()?;
                let Next::Callback(cb) = activity else {
                    return Ok(None);
                };
                if cb.id == 0x45
                    && let Ok(msg) = incoming(&cb.payload)
                    && matches!(msg.kind, 0 | 1)
                    && msg.sender == target.short()
                    && source.is_none_or(|ieee| ieee == target.ieee())
                    && msg.aps
                        == (Aps {
                            profile: aps.profile,
                            cluster: if aps.profile == 0 {
                                aps.cluster | 0x8000
                            } else {
                                aps.cluster
                            },
                            src: aps.dst,
                            dst: aps.src,
                        })
                    && msg.body.get(sequence_at(aps.profile, msg.body)) == Some(&seq)
                    && accept(msg.body)
                {
                    return Ok(Some(msg.body.to_vec()));
                }
                if let Some(report) =
                    crate::device_reports::decode(self.radio, cb, source, self.directory, |_, _| {
                        true
                    })
                    .await?
                {
                    (self.other)(&report)?;
                }
            }
        }
        .await
        .map_err(|error: anyhow::Error| error.context(PossiblySent))
    }

    async fn zdo(
        &mut self,
        member: &Member,
        cluster: u16,
        tail: &[u8],
        mutating: bool,
        accept: impl Fn(&[u8]) -> bool,
    ) -> Result<Option<Vec<u8>>> {
        let mut body = vec![0];
        body.extend(tail);
        self.transfer(
            member,
            Aps {
                profile: 0,
                cluster,
                src: 0,
                dst: 0,
            },
            body,
            mutating,
            accept,
        )
        .await
    }

    async fn descriptor(&mut self, member: &Member, ep: u8) -> Result<Descriptor> {
        let short = member.destination().short();
        let [lo, hi] = short.to_le_bytes();
        let raw = self.zdo(member, 4, &[lo, hi, ep], false, |b| {
            matches!(b, [_, status, a, b, len, rest @ ..] if [*a,*b] == [lo,hi] && rest.len() == usize::from(*len)
                && (*status != 0 || rest.first() == Some(&ep)))
        }).await?.context("descriptor response timed out")?;
        ensure!(
            raw[1] == 0,
            "descriptor rejected with ZDO status {:#x}",
            raw[1]
        );
        let d = crate::interview::descriptor(ep, &raw[5..])?;
        ensure!(
            matches!(d.profile, 0x104 | 0xc05e),
            "unsupported current application profile"
        );
        Ok(d)
    }

    async fn group(
        &mut self,
        member: &Member,
        profile: u16,
        ep: u8,
        command: Groups,
        mutating: bool,
    ) -> Result<Option<Vec<u8>>> {
        let sent = Command::Groups(command);
        let key = sent.key();
        let payload = sent.encode()?;
        let mut bytes = Vec::new();
        Frame {
            header: Header {
                frame_type: FrameType::ClusterSpecific,
                direction: Direction::ClientToServer,
                manufacturer: None,
                disable_default_response: false,
                sequence: 0,
                command_id: key.command,
            },
            payload: &payload,
        }
        .encode_into(&mut bytes);
        self.transfer(member, Aps { profile, cluster: 4, src: crate::interview::client_endpoint(4), dst: ep }, bytes, mutating, |b| {
            let Ok(frame) = Frame::decode(b) else { return false; };
            if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() { return false; }
            if frame.header.general_command() == Some(GeneralCommand::DefaultResponse) {
                return matches!(Payload::decode(frame), Ok(Payload::DefaultResponse(r)) if r.command_id == key.command && r.status != 0);
            }
            match (&sent, Command::decode(4, frame)) {
                (Command::Groups(Groups::GetGroupMembership { .. }), Ok(Command::Groups(Groups::GetGroupMembershipResponse { .. }))) => true,
                (Command::Groups(Groups::ViewGroup { group_id }), Ok(Command::Groups(Groups::ViewGroupResponse { group_id: got, .. }))) => *group_id == got,
                (Command::Groups(Groups::AddGroup { group_id, .. }), Ok(Command::Groups(Groups::AddGroupResponse { group_id: got, .. }))) => *group_id == got,
                (Command::Groups(Groups::RemoveGroup { group_id }), Ok(Command::Groups(Groups::RemoveGroupResponse { group_id: got, .. }))) => *group_id == got,
                _ => false,
            }
        }).await
    }

    async fn membership(
        &mut self,
        member: &Member,
        profile: u16,
        ep: u8,
        groups: Vec<u16>,
    ) -> Result<Value> {
        let body = self
            .group(
                member,
                profile,
                ep,
                Groups::GetGroupMembership {
                    group_list: Counted(groups.clone()),
                },
                false,
            )
            .await?
            .context("group membership response timed out")?;
        let frame = Frame::decode(&body)?;
        let Command::Groups(Groups::GetGroupMembershipResponse {
            capacity,
            group_list,
        }) = Command::decode(4, frame)?
        else {
            bail!("group membership rejected");
        };
        let mut seen = BTreeSet::new();
        for group in &group_list.0 {
            group_id(*group)?;
            ensure!(
                seen.insert(*group) && (groups.is_empty() || groups.contains(group)),
                "invalid group membership response"
            );
        }
        Ok(json!({"capacity": capacity, "groups": group_list.0}))
    }

    async fn group_view(
        &mut self,
        member: &Member,
        profile: u16,
        ep: u8,
        group: u16,
    ) -> Result<(u8, Value)> {
        let raw = self
            .group(
                member,
                profile,
                ep,
                Groups::ViewGroup { group_id: group },
                false,
            )
            .await?
            .context("group view response timed out")?;
        let Command::Groups(Groups::ViewGroupResponse {
            status,
            group_id,
            group_name,
        }) = Command::decode(4, Frame::decode(&raw)?)?
        else {
            bail!("group view rejected");
        };
        let name = match group_name {
            CharacterString::NonValue => Value::Null,
            CharacterString::Bytes(b) => json!(String::from_utf8(b)?),
        };
        Ok((status, json!({"group":group_id,"name":name})))
    }

    async fn bindings(&mut self, member: &Member) -> Result<std::result::Result<Vec<Binding>, u8>> {
        let mut rows = Vec::new();
        let mut total = None;
        let mut start = 0u8;
        loop {
            let body = self
                .zdo(member, 0x33, &[start], false, |b| {
                    matches!(b, [_, status] if *status != 0)
                        || matches!(b, [_, 0, _, index, _, ..] if *index == start)
                })
                .await?
                .context("binding table response timed out")?;
            if body[1] != 0 {
                return Ok(Err(body[1]));
            }
            let (count, next) = parse_bindings(&body, start)?;
            ensure!(
                total.is_none_or(|old| old == count),
                "binding table changed during pagination"
            );
            total = Some(count);
            rows.extend(next);
            ensure!(
                rows.len() <= usize::from(count),
                "binding table exceeded advertised length"
            );
            if rows.len() == usize::from(count) {
                return Ok(Ok(rows));
            }
            let index = u8::try_from(rows.len())?;
            ensure!(index > start, "binding table pagination made no progress");
            start = index;
        }
    }

    /// SONOFF's private protocolData command (0xfc11/0x01, manufacturer
    /// specific). The relay answers with a Default Response.
    async fn sonoff(
        &mut self,
        member: &Member,
        profile: u16,
        ep: u8,
        data: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let mut bytes = Vec::new();
        Frame {
            header: Header {
                frame_type: FrameType::ClusterSpecific,
                direction: Direction::ClientToServer,
                manufacturer: Some(SONOFF_MANUFACTURER),
                disable_default_response: false,
                sequence: 0,
                command_id: 0x01,
            },
            payload: data,
        }
        .encode_into(&mut bytes);
        let aps = Aps {
            profile,
            cluster: SONOFF_CLUSTER,
            src: crate::interview::client_endpoint(SONOFF_CLUSTER),
            dst: ep,
        };
        self.transfer(member, aps, bytes, true, |b| {
            let Ok(frame) = Frame::decode(b) else { return false };
            frame.header.direction == Direction::ServerToClient
                && frame.header.general_command() == Some(GeneralCommand::DefaultResponse)
                && matches!(Payload::decode(frame), Ok(Payload::DefaultResponse(r)) if r.command_id == 0x01)
        })
        .await
    }

    pub(super) async fn execute(&mut self, request: &Request) -> Result<Response> {
        let member = self.source.clone();
        match request {
            Request::SonoffInching {
                peer,
                enabled,
                mode,
                seconds,
            } => {
                let d = self.descriptor(&member, peer.endpoint).await?;
                ensure!(
                    d.servers.contains(&SONOFF_CLUSTER),
                    "current endpoint has no SONOFF private cluster"
                );
                let data = inching_payload(*enabled, *mode, *seconds, 0)?;
                let sent = self.sonoff(&member, d.profile, peer.endpoint, &data).await;
                Ok(match mutation_status(sent, false)? {
                    Mutation::Accepted => Response {
                        outcome: Outcome::Acknowledged,
                        device_status: Some(0),
                        detail:
                            "Device acknowledged; it cannot report its inching setting, so test it"
                                .into(),
                        data: json!({"enabled": enabled, "mode": mode, "seconds": seconds}),
                    },
                    Mutation::Rejected(s) => Response::rejected(s),
                    Mutation::Unknown(reason) => Response {
                        outcome: Outcome::Indeterminate,
                        device_status: None,
                        detail: reason,
                        data: Value::Null,
                    },
                })
            }
            Request::Bindings { .. } => match self.bindings(&member).await? {
                Ok(rows) => Ok(Response::read(json!({"bindings":rows}))),
                Err(s) => Ok(Response::rejected(s)),
            },
            Request::GroupList { peer }
            | Request::GroupView { peer, .. }
            | Request::GroupAdd { peer, .. }
            | Request::GroupRemove { peer, .. } => {
                let d = self.descriptor(&member, peer.endpoint).await?;
                ensure!(
                    d.servers.contains(&4),
                    "current endpoint has no Groups server"
                );
                match request {
                    Request::GroupList { .. } => Ok(Response::read(
                        self.membership(&member, d.profile, peer.endpoint, vec![])
                            .await?,
                    )),
                    Request::GroupView { group, .. } => {
                        let (status, data) = self
                            .group_view(&member, d.profile, peer.endpoint, *group)
                            .await?;
                        if status != 0 {
                            return Ok(Response::rejected(status));
                        }
                        Ok(Response::read(data))
                    }
                    _ => {
                        let (id, add, command) = match request {
                            Request::GroupAdd { group, name, .. } => (
                                *group,
                                true,
                                Groups::AddGroup {
                                    group_id: *group,
                                    group_name: CharacterString::Bytes(name.as_bytes().into()),
                                },
                            ),
                            Request::GroupRemove { group, .. } => {
                                (*group, false, Groups::RemoveGroup { group_id: *group })
                            }
                            _ => unreachable!(),
                        };
                        let sent = self
                            .group(&member, d.profile, peer.endpoint, command, true)
                            .await;
                        let status = mutation_status(sent, false)?;
                        if let Mutation::Rejected(s) = status {
                            return Ok(Response::rejected(s));
                        }
                        let readback = async {
                            let mut data = self
                                .membership(&member, d.profile, peer.endpoint, vec![id])
                                .await?;
                            let present = data["groups"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|v| v.as_u64() == Some(id.into()));
                            let mut matches = present == add;
                            if let Request::GroupAdd { name, .. } = request {
                                let (status, view) = self
                                    .group_view(&member, d.profile, peer.endpoint, id)
                                    .await?;
                                matches &=
                                    status == 0 && view["name"].as_str() == Some(name.as_str());
                                data["view"] = view;
                                data["view_status"] = json!(status);
                            }
                            Ok((matches, data))
                        }
                        .await;
                        Ok(finish(status, readback))
                    }
                }
            }
            Request::Bind {
                source,
                cluster,
                target,
            }
            | Request::Unbind {
                source,
                cluster,
                target,
            } => {
                let remove = matches!(request, Request::Unbind { .. });
                let d = self.descriptor(&member, source.endpoint).await?;
                ensure!(
                    remove || d.servers.contains(cluster) || d.clients.contains(cluster),
                    "current source lacks binding cluster"
                );
                let destination = match target {
                    BindingTarget::Coordinator => {
                        let endpoint = local_endpoint(&d, *cluster)
                            .context("coordinator has no complementary cluster")?;
                        let raw = crate::coordinator::request(self.radio, 0x26, &[]).await?;
                        let ieee = u64::from_le_bytes(raw.as_slice().try_into()?);
                        ensure!(ieee != 0 && ieee != u64::MAX, "invalid coordinator IEEE");
                        Destination::Device {
                            peer: Endpoint {
                                ieee: Ieee(ieee),
                                endpoint,
                            },
                        }
                    }
                    BindingTarget::Device { peer } => {
                        if !remove {
                            let target = self
                                .target
                                .clone()
                                .context("missing destination membership")?;
                            let other = self.descriptor(&target, peer.endpoint).await?;
                            compatible(&d, &other, *cluster)?;
                        }
                        Destination::Device { peer: *peer }
                    }
                    BindingTarget::Group { group } => {
                        ensure!(
                            remove || d.clients.contains(cluster),
                            "current source lacks client cluster"
                        );
                        Destination::Group { group: *group }
                    }
                };
                let row = Binding {
                    source: *source,
                    cluster: *cluster,
                    destination,
                };
                let tail = binding_payload(&row);
                let sent = self
                    .zdo(
                        &member,
                        if remove { 0x22 } else { 0x21 },
                        &tail,
                        true,
                        |b| b.len() == 2,
                    )
                    .await;
                let status = mutation_status(sent, true)?;
                if let Mutation::Rejected(s) = status {
                    return Ok(Response::rejected(s));
                }
                let readback = match self.bindings(&member).await {
                    Ok(Ok(rows)) => Ok((rows.contains(&row) != remove, json!({"bindings":rows}))),
                    Ok(Err(s)) => Err(anyhow::anyhow!(
                        "binding readback declined with ZDO status {s:#04x}"
                    )),
                    Err(e) => Err(e),
                };
                Ok(finish(status, readback))
            }
        }
    }
}

/// Where a frame's transaction sequence number sits: ZDO's first byte, or
/// ZCL's after the frame control and any manufacturer code.
fn sequence_at(profile: u16, body: &[u8]) -> usize {
    match profile {
        0 => 0,
        _ if body.first().is_some_and(|fc| fc & 0x04 != 0) => 3,
        _ => 1,
    }
}

enum Mutation {
    Accepted,
    Rejected(u8),
    Unknown(String),
}
fn mutation_status(result: Result<Option<Vec<u8>>>, zdo: bool) -> Result<Mutation> {
    let raw = match result {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(Mutation::Unknown("device acknowledgement timed out".into())),
        Err(e)
            if !e.is::<PossiblySent>()
                && (e.is::<AdapterDeclined>()
                    || crate::ash::locally_refused(&e)
                    || e.downcast_ref::<crate::ash::ProbeError>()
                        .is_some_and(|e| e.delivery == crate::ash::Delivery::Unsent)) =>
        {
            return Err(e);
        }
        Err(e) => {
            return Ok(Mutation::Unknown(format!(
                "submission or reply uncertain: {e}"
            )));
        }
    };
    let status = if zdo {
        raw[1]
    } else {
        let frame = Frame::decode(&raw)?;
        if let Ok(Payload::DefaultResponse(r)) = Payload::decode(frame) {
            r.status
        } else {
            match Command::decode(4, frame)? {
                Command::Groups(
                    Groups::AddGroupResponse { status, .. }
                    | Groups::RemoveGroupResponse { status, .. },
                ) => status,
                _ => bail!("unexpected group mutation response"),
            }
        }
    };
    Ok(if status == 0 {
        Mutation::Accepted
    } else {
        Mutation::Rejected(status)
    })
}

fn finish(status: Mutation, readback: Result<(bool, Value)>) -> Response {
    let accepted = matches!(status, Mutation::Accepted);
    let device_status = accepted.then_some(0);
    match readback {
        Ok((true, data)) => Response {
            outcome: Outcome::Confirmed,
            device_status,
            detail: if accepted {
                "Device acknowledged and readback confirms the requested state".into()
            } else {
                "Readback confirms the requested state; original acknowledgement was unavailable"
                    .into()
            },
            data,
        },
        Ok((false, data)) => Response {
            outcome: Outcome::Indeterminate,
            device_status,
            detail: "Readback does not match the requested state; no mutation was retried".into(),
            data,
        },
        Err(error) => Response {
            outcome: if accepted {
                Outcome::Acknowledged
            } else {
                Outcome::Indeterminate
            },
            device_status,
            detail: format!(
                "{}; readback unavailable: {error}",
                match status {
                    Mutation::Unknown(reason) => reason,
                    _ => "Device acknowledged the request".into(),
                }
            ),
            data: Value::Null,
        },
    }
}

fn binding_payload(binding: &Binding) -> Vec<u8> {
    let mut body = binding.source.ieee.0.to_le_bytes().to_vec();
    body.push(binding.source.endpoint);
    body.extend(binding.cluster.to_le_bytes());
    match binding.destination {
        Destination::Group { group } => {
            body.push(1);
            body.extend(group.to_le_bytes());
        }
        Destination::Device { peer } => {
            body.push(3);
            body.extend(peer.ieee.0.to_le_bytes());
            body.push(peer.endpoint);
        }
    }
    body
}

fn parse_bindings(body: &[u8], expected_start: u8) -> Result<(u8, Vec<Binding>)> {
    let [_, 0, total, start, count, tail @ ..] = body else {
        bail!("invalid binding table header");
    };
    let mut rest = tail;
    ensure!(
        *start == expected_start && u16::from(*start) + u16::from(*count) <= u16::from(*total),
        "inconsistent binding table page"
    );
    let mut rows = Vec::new();
    for _ in 0..*count {
        ensure!(rest.len() >= 12, "truncated binding entry");
        let source = Endpoint {
            ieee: Ieee(u64::from_le_bytes(rest[..8].try_into()?)),
            endpoint: rest[8],
        };
        ensure!(
            source.ieee.0 != 0 && source.ieee.0 != u64::MAX && (1..=240).contains(&source.endpoint),
            "invalid binding source"
        );
        let cluster = u16::from_le_bytes(rest[9..11].try_into()?);
        let mode = rest[11];
        rest = &rest[12..];
        let destination = match mode {
            1 => {
                ensure!(rest.len() >= 2, "truncated group destination");
                let group = u16::from_le_bytes(rest[..2].try_into()?);
                group_id(group)?;
                rest = &rest[2..];
                Destination::Group { group }
            }
            3 => {
                ensure!(rest.len() >= 9, "truncated endpoint destination");
                let peer = Endpoint {
                    ieee: Ieee(u64::from_le_bytes(rest[..8].try_into()?)),
                    endpoint: rest[8],
                };
                ensure!(
                    peer.ieee.0 != 0
                        && peer.ieee.0 != u64::MAX
                        && (1..=240).contains(&peer.endpoint),
                    "invalid binding destination"
                );
                rest = &rest[9..];
                Destination::Device { peer }
            }
            _ => bail!("unsupported binding address mode"),
        };
        rows.push(Binding {
            source,
            cluster,
            destination,
        });
    }
    ensure!(rest.is_empty(), "trailing binding table data");
    Ok((*total, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binding_table_parser_rejects_truncation_wrong_index_and_extra_data() {
        let binding = Binding {
            source: Endpoint {
                ieee: Ieee(1),
                endpoint: 1,
            },
            cluster: 6,
            destination: Destination::Device {
                peer: Endpoint {
                    ieee: Ieee(2),
                    endpoint: 1,
                },
            },
        };
        let mut body = vec![1, 0, 1, 0, 1];
        body.extend(binding_payload(&binding));
        assert_eq!(parse_bindings(&body, 0).unwrap(), (1, vec![binding]));
        for n in 0..body.len() {
            assert!(parse_bindings(&body[..n], 0).is_err());
        }
        assert!(parse_bindings(&body, 1).is_err());
        body.push(0);
        assert!(parse_bindings(&body, 0).is_err());
    }
}
