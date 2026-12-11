//! Reporting is an explicit admission step, never a startup maintenance sweep.
//! Reuse the donor's reviewed measurement, equipment and HVAC definitions. A
//! descriptor permits a probe; only a typed answer permits configuration.
use super::*;
use std::collections::BTreeSet;
use zigbee_devices::{equipment, hvac, measurement};

#[derive(Default)]
pub(in crate::interview) struct Evidence {
    listed: BTreeSet<u8>,
    descriptors: BTreeMap<u8, Descriptor>,
    attributes: BTreeMap<(u8, u16, u16), AttributeResult>,
    attempted: BTreeSet<(u8, u16, u16)>,
    access: BTreeMap<(u8, u16, u16), (u8, u8)>,
    last_request: Option<u8>,
    silent: bool,
}

impl Evidence {
    /// The manufacturer and model this endpoint's Basic server answered with.
    fn identity(&self, ep: u8) -> Option<(&str, &str)> {
        let text = |attribute| {
            self.attributes
                .get(&(ep, 0, attribute))
                .and_then(AttributeResult::character_string)
        };
        Some((text(4)?, text(5)?))
    }
    fn input(&self, ep: u8, descriptor: &Descriptor) -> Result<Option<crate::buttons::Button>> {
        let Some((maker, model)) = self.identity(ep) else {
            return Ok(None);
        };
        crate::buttons::Button::resolve(
            maker,
            model,
            &zigbee_devices::Endpoint {
                id: ep,
                profile: descriptor.profile,
                servers: &descriptor.servers,
                clients: &descriptor.clients,
            },
            descriptor.device,
        )
    }
    pub(in crate::interview) fn observe(&mut self, observation: &Observation) {
        match observation {
            Observation::ActiveEndpoints { endpoints, .. } => {
                self.listed.extend(endpoints);
            }
            Observation::SimpleDescriptor {
                endpoint,
                descriptor,
                ..
            } => {
                self.descriptors.insert(*endpoint, descriptor.clone());
            }
            Observation::Attribute {
                endpoint,
                cluster,
                attribute,
                result,
                ..
            } => {
                self.attributes
                    .insert((*endpoint, *cluster, *attribute), result.clone());
            }
            Observation::AttributeAccess {
                endpoint,
                cluster,
                attribute,
                data_type,
                access,
            } => {
                self.access
                    .insert((*endpoint, *cluster, *attribute), (*data_type, *access));
            }
            Observation::Request {
                sequence,
                profile,
                endpoint,
                cluster,
                payload,
            } => {
                self.last_request = Some(*sequence);
                self.silent = false;
                if *profile != 0
                    && let Ok(frame) = Frame::decode(payload)
                    && let Ok(Payload::ReadAttributes(ids)) = Payload::decode(frame)
                {
                    self.attempted
                        .extend(ids.into_iter().map(|id| (*endpoint, *cluster, id)));
                }
            }
            Observation::Timeout { sequence } if self.last_request == Some(*sequence) => {
                self.silent = true;
            }
            _ => {}
        }
    }

    /// Measurement servers a reviewed input profile documents on an endpoint
    /// whose descriptor omits them. IKEA VALLHORN reports light level from
    /// endpoint 3 but lists only Occupancy Sensing there. Like a listed server,
    /// this only permits the probe: configuration still needs a typed answer.
    fn unlisted_servers(&self, ep: u8, descriptor: &Descriptor) -> Result<Vec<u16>> {
        let Some((maker, model)) = self.identity(ep) else {
            return Ok(Vec::new());
        };
        let endpoint = zigbee_devices::Endpoint {
            id: ep,
            profile: descriptor.profile,
            servers: &descriptor.servers,
            clients: &descriptor.clients,
        };
        let Some(input) = zigbee_devices::input::Inputs::builtin()?.resolve(
            maker,
            model,
            &endpoint,
            descriptor.device,
        ) else {
            return Ok(Vec::new());
        };
        Ok([ILLUMINANCE]
            .into_iter()
            .filter(|&cluster| input.handles(cluster) && !descriptor.servers.contains(&cluster))
            .collect())
    }

    fn supported(&self, ep: u8, cluster: u16, attribute: Attribute) -> bool {
        self.attributes
            .get(&(ep, cluster, attribute.id))
            .is_some_and(|result| {
                matches!(result, AttributeResult::Value { data_type, bytes }
                if *data_type == attribute.ty && (*data_type).try_into()
                    .ok().is_some_and(|ty| Value::from_bytes(ty, bytes).is_ok()))
            })
            && self
                .access
                .get(&(ep, cluster, attribute.id))
                .is_none_or(|(ty, access)| *ty == attribute.ty && access & 4 != 0)
    }
}

fn candidates(ep: u8, descriptor: &Descriptor) -> BTreeMap<u16, Vec<Attribute>> {
    let endpoint = zigbee_devices::Endpoint {
        id: ep,
        profile: descriptor.profile,
        servers: &descriptor.servers,
        clients: &descriptor.clients,
    };
    let mut attrs = BTreeMap::new();
    let mut add = |cluster, id, ty| {
        if descriptor.servers.contains(&cluster)
            && supports_cluster(cluster, Direction::ServerToClient)
            && (Attribute { id, ty }).desired(cluster).is_ok()
        {
            attrs.insert((cluster, id), Attribute { id, ty });
        }
    };
    for r in measurement::environment::for_endpoint(&endpoint).filter(|r| r.attribute == 0) {
        add(r.cluster, r.attribute, r.wire_type());
    }
    for (cluster, id) in [
        (1, 0x20),
        (1, 0x21),
        (6, 0),
        (8, 0),
        (0x0300, 0),
        (0x0300, 1),
        (0x0300, 3),
        (0x0300, 4),
        (0x0300, 7),
        (0x0300, 8),
        (0x0300, 0x4000),
        (0x0300, 0x4001),
        (0x0102, 8),
        (0x0102, 9),
        (0x0402, 0),
        (0x0403, 0),
        (0x0405, 0),
        (0x0201, 0x13),
        (0x0201, 0x14),
        (0x0201, 0x29),
        (0x0702, 0),
        (0x0702, 1),
        (0x0702, 0x0400),
        (0x0b04, 0x0300),
        (0x0b04, 0x0306),
        (0x0b04, 0x0505),
        (0x0b04, 0x0508),
        (0x0b04, 0x050b),
        (0x0b04, 0x050e),
        (0x0b04, 0x050f),
        (0x0b04, 0x0905),
        (0x0b04, 0x0908),
        (0x0b04, 0x090b),
        (0x0b04, 0x090e),
        (0x0b04, 0x090f),
        (0x0b04, 0x0a05),
        (0x0b04, 0x0a08),
        (0x0b04, 0x0a0b),
        (0x0b04, 0x0a0e),
        (0x0b04, 0x0a0f),
    ] {
        if let Some(ty) = zigbee_zcl::standard_attributes::wire_type(cluster, id) {
            add(cluster, id, ty);
        }
    }
    for p in hvac::PROPERTIES {
        let (cluster, id) = p.address();
        if let Some(ty) = zigbee_zcl::standard_attributes::wire_type(cluster, id) {
            add(cluster, id, ty);
        }
    }
    for f in equipment::FIELDS.iter().filter(|f| f.reportable) {
        if let Some(ty) = zigbee_zcl::standard_attributes::wire_type(f.cluster, f.id) {
            add(f.cluster, f.id, ty);
        }
    }
    // Basic I/O PresentValue has a cluster-defined type and explicit access evidence.
    for &cluster in &descriptor.servers {
        if zigbee_devices::basic_io::supported(cluster)
            && let Some(ty) = zigbee_zcl::standard_attributes::wire_type(
                cluster,
                zigbee_devices::basic_io::PRESENT,
            )
        {
            add(cluster, zigbee_devices::basic_io::PRESENT, ty);
        }
    }
    let mut clusters = BTreeMap::<u16, Vec<Attribute>>::new();
    for ((cluster, _), attribute) in attrs {
        clusters.entry(cluster).or_default().push(attribute);
    }
    clusters
}

/// Illuminance Measurement.
const ILLUMINANCE: u16 = 0x0400;

/// Command clusters a switch, remote or sensor uses to signal input. Without a
/// binding the device sends them wherever its own table points (often nowhere,
/// or a group the coordinator is not in), so input silently never arrives.
const COMMAND_OUTPUTS: [u16; 4] = [6, 8, 5, 0x0300];

/// Bind each command output the coordinator can receive: a reviewed button's
/// own binding first, then every standard command client on the endpoint.
fn command_outputs(button: Option<(u16, u8)>, descriptor: &Descriptor) -> Vec<(u16, u8)> {
    let mut outputs: Vec<(u16, u8)> = button.into_iter().collect();
    for cluster in COMMAND_OUTPUTS {
        if descriptor.clients.contains(&cluster)
            && accepts_cluster(1, cluster, zigbee_zcl::Direction::ClientToServer)
            && !outputs.iter().any(|(bound, _)| *bound == cluster)
        {
            outputs.push((cluster, 1));
        }
    }
    outputs
}

pub(in crate::interview) async fn admitted(
    link: &mut impl InterviewIo,
    node: u16,
    ieee: [u8; 8],
    coordinator: u64,
    evidence: &mut Evidence,
    record: &mut Recorder<'_>,
) -> Result<()> {
    if evidence.silent {
        return record(Observation::ReportingDeferred {
            endpoint: None,
            cluster: None,
        });
    }
    let descriptors = evidence.descriptors.clone();
    for (ep, descriptor) in descriptors {
        if !evidence.listed.contains(&ep)
            || !(1..=240).contains(&ep)
            || !matches!(descriptor.profile, HA | 0xc05e)
        {
            continue;
        }
        for (cluster, destination_endpoint) in command_outputs(
            evidence
                .input(ep, &descriptor)?
                .and_then(|button| button.command_binding()),
            &descriptor,
        ) {
            let seq = evidence
                .last_request
                .map_or(FIRST_SEQUENCE, |s| s.wrapping_add(1));
            let mut body = vec![0];
            body.extend(ieee);
            body.push(ep);
            body.extend(cluster.to_le_bytes());
            body.push(3);
            body.extend(coordinator.to_le_bytes());
            body.push(destination_endpoint);
            let mut observe = |observation| {
                evidence.observe(&observation);
                record(observation)
            };
            let response = Target {
                node,
                ieee,
                seq,
                record: &mut observe,
            }
            .exchange(
                link,
                Aps {
                    profile: 0,
                    cluster: 0x21,
                    src: 0,
                    dst: 0,
                },
                0x8021,
                body,
            )
            .await?;
            if let Some([_, status]) = response.as_deref() {
                record(Observation::BindingReadback {
                    endpoint: ep,
                    cluster,
                    destination: coordinator,
                    destination_endpoint,
                    status: *status,
                })?;
            }
            if response.is_none() {
                return record(Observation::ReportingDeferred {
                    endpoint: Some(ep),
                    cluster: Some(cluster),
                });
            }
        }
        let mut probed = descriptor.clone();
        probed
            .servers
            .extend(evidence.unlisted_servers(ep, &descriptor)?);
        for (cluster, candidates) in candidates(ep, &probed) {
            // Lock reporting inherits the interview's APS policy gate.
            if cluster == equipment::DOOR_LOCK
                && !evidence
                    .attributes
                    .get(&(ep, cluster, equipment::SECURITY_LEVEL))
                    .is_some_and(AttributeResult::allows_lock_network_security)
            {
                continue;
            }
            let missing: Vec<_> = candidates
                .iter()
                .filter(|a| {
                    !evidence.attributes.contains_key(&(ep, cluster, a.id))
                        && !evidence.attempted.contains(&(ep, cluster, a.id))
                })
                .map(|a| a.id)
                .collect();
            for page in missing.chunks(6) {
                let seq = evidence
                    .last_request
                    .map_or(FIRST_SEQUENCE, |s| s.wrapping_add(1));
                let mut observe = |observation| {
                    evidence.observe(&observation);
                    record(observation)
                };
                Target {
                    node,
                    ieee,
                    seq,
                    record: &mut observe,
                }
                .read(link, descriptor.profile, ep, cluster, page)
                .await?;
                if evidence.silent {
                    return record(Observation::ReportingDeferred {
                        endpoint: Some(ep),
                        cluster: Some(cluster),
                    });
                }
            }
            let attributes: Vec<_> = candidates
                .into_iter()
                .filter(|a| evidence.supported(ep, cluster, *a))
                .collect();
            if attributes.is_empty() {
                continue;
            }
            let plan = Endpoint {
                endpoint: ep,
                profile: descriptor.profile,
                cluster,
                attributes,
                discover_cover: false,
            };
            let seq = evidence
                .last_request
                .map_or(FIRST_SEQUENCE, |s| s.wrapping_add(1));
            let mut observe = |observation| {
                evidence.observe(&observation);
                record(observation)
            };
            if !reconcile(link, node, ieee, coordinator, seq, &[plan], &mut observe).await? {
                return record(Observation::ReportingDeferred {
                    endpoint: Some(ep),
                    cluster: Some(cluster),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
