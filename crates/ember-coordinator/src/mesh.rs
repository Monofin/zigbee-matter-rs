//! Live view of the mesh as the coordinator hears it, with no extra radio
//! traffic: the last-hop LQI of every received frame, and each device's path
//! to the coordinator from the radio's route records (many-to-one routing).
//!
//! LQI is the one link metric kept. The coordinator's own neighbour and source
//! route tables are read from the radio over serial on request.
use std::collections::{BTreeMap, VecDeque};
use std::time::Instant;

/// Frames kept per device for its lowest and average LQI.
pub const RECENT_FRAMES: usize = 32;
/// Devices tracked. Bounds the state when unconfigured devices are heard.
const MAX_DEVICES: usize = 1024;

/// EZSP incomingRouteRecordHandler.
pub const ROUTE_RECORD: u16 = 0x59;

/// The last-hop LQI of one device's recent frames, as measured at the coordinator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub ieee: Option<u64>,
    recent: VecDeque<u8>,
    pub at: Instant,
}

impl Link {
    pub fn latest(&self) -> u8 {
        *self.recent.back().expect("a link holds at least one frame")
    }
    pub fn lowest(&self) -> u8 {
        *self.recent.iter().min().expect("a link holds at least one frame")
    }
    pub fn average(&self) -> u8 {
        let sum: usize = self.recent.iter().map(|&q| usize::from(q)).sum();
        (sum / self.recent.len()) as u8
    }
    pub fn frames(&self) -> usize {
        self.recent.len()
    }
}

/// A device's relays toward the coordinator, nearest the device first, as the
/// radio's route record gave them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    pub short: u16,
    pub relays: Vec<u16>,
    /// LQI of the last hop into the coordinator for the route record itself.
    pub lqi: u8,
    pub at: Instant,
}

/// One decoded route record.
#[derive(Debug, PartialEq, Eq)]
pub struct RouteRecord {
    pub short: u16,
    pub ieee: u64,
    pub lqi: u8,
    pub relays: Vec<u16>,
}

/// source16, sourceEui64, lastHopLqi, lastHopRssi, relayCount, relayList16[].
/// The same layout in every EZSP version the bridge speaks.
pub fn route_record(payload: &[u8]) -> Option<RouteRecord> {
    let [lo, hi, eui @ .., lqi, _rssi, count] = payload.get(..13)? else {
        return None;
    };
    let relays = payload.get(13..)?;
    if relays.len() != usize::from(*count) * 2 {
        return None;
    }
    Some(RouteRecord {
        short: u16::from_le_bytes([*lo, *hi]),
        ieee: u64::from_le_bytes(eui.try_into().ok()?),
        lqi: *lqi,
        relays: relays
            .chunks_exact(2)
            .map(|r| u16::from_le_bytes([r[0], r[1]]))
            .collect(),
    })
}

/// An entry of the coordinator's neighbour table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Neighbour {
    pub short: u16,
    pub ieee: u64,
    pub lqi: u8,
    pub in_cost: u8,
    pub out_cost: u8,
    /// Aging periods (16 s each in EmberZNet) since its last link status.
    pub age: u8,
}

/// shortId16, averageLqi, inCost, outCost, age, longId64.
pub fn neighbour(entry: &[u8]) -> Option<Neighbour> {
    let [lo, hi, lqi, in_cost, out_cost, age, eui @ ..] = entry else {
        return None;
    };
    Some(Neighbour {
        short: u16::from_le_bytes([*lo, *hi]),
        ieee: u64::from_le_bytes(eui.try_into().ok()?),
        lqi: *lqi,
        in_cost: *in_cost,
        out_cost: *out_cost,
        age: *age,
    })
}

/// The coordinator's source route table: (destination, index of the entry one
/// hop closer to the coordinator, or 0xff for a neighbour of the coordinator).
/// Returns each destination's relays, nearest the destination first.
pub fn source_routes(entries: &[(u16, u8)]) -> BTreeMap<u16, Vec<u16>> {
    let mut paths = BTreeMap::new();
    for &(destination, mut closer) in entries {
        let mut relays = Vec::new();
        // A malformed table could loop; a path never has more hops than entries.
        while let Some(&(relay, next)) = entries.get(usize::from(closer)) {
            if relays.len() == entries.len() {
                relays.clear();
                break;
            }
            relays.push(relay);
            closer = next;
        }
        paths.insert(destination, relays);
    }
    paths
}

/// ZDO Mgmt_Lqi_req / rsp: a router's neighbour table, paged.
pub const MGMT_LQI_REQ: u16 = 0x0031;
pub const MGMT_LQI_RSP: u16 = 0x8031;
/// ZDO Mgmt_Rtg_req / rsp: a router's routing table, paged. Optional in the spec.
pub const MGMT_RTG_REQ: u16 = 0x0032;
pub const MGMT_RTG_RSP: u16 = 0x8032;

/// One entry of a router's neighbour table (Mgmt_Lqi_rsp).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heard {
    pub ieee: u64,
    pub short: u16,
    /// Device type 1: a router (0 coordinator, 2 end device).
    pub device_type: u8,
    /// RxOnWhenIdle as the router recorded it: for its own child, the MAC
    /// capability the child gave when it associated or rejoined. None when
    /// the router says unknown.
    pub receiver_on: Option<bool>,
    /// 0 parent, 1 child, 2 sibling, 3 none, 4 previous child.
    pub relationship: u8,
    pub depth: u8,
    pub lqi: u8,
}

/// One entry of a router's routing table (Mgmt_Rtg_rsp).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub destination: u16,
    /// 0 active, 1 discovery underway, 2 discovery failed, 3 inactive, 4 validation underway.
    pub status: u8,
    pub many_to_one: bool,
    pub next_hop: u16,
}

/// One page of a paged ZDO table answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Page<T> {
    Entries { total: u8, start: u8, entries: Vec<T> },
    /// A ZDO status other than SUCCESS, such as NOT_SUPPORTED (0x84).
    Refused(u8),
}

impl<T> Page<T> {
    /// The start index of the next page, when this one is not the last.
    pub fn next(&self) -> Option<u8> {
        match self {
            Page::Entries { total, start, entries } if !entries.is_empty() => {
                let next = usize::from(*start) + entries.len();
                (next < usize::from(*total)).then(|| next as u8)
            }
            _ => None,
        }
    }
}

fn page<T>(body: &[u8], size: usize, entry: impl Fn(&[u8]) -> T) -> Option<Page<T>> {
    let [_tsn, status, rest @ ..] = body else {
        return None;
    };
    if *status != 0 {
        return Some(Page::Refused(*status));
    }
    let [total, start, count, list @ ..] = rest else {
        return None;
    };
    let list = list.get(..usize::from(*count) * size)?;
    Some(Page::Entries {
        total: *total,
        start: *start,
        entries: list.chunks_exact(size).map(entry).collect(),
    })
}

/// tsn, status, total, start, count, then 22-byte entries: extended PAN 8,
/// IEEE 8, NWK 2, type/receiver/relationship, permit joining, depth, LQI.
pub fn lqi_page(body: &[u8]) -> Option<Page<Heard>> {
    page(body, 22, |e| Heard {
        ieee: u64::from_le_bytes(e[8..16].try_into().unwrap()),
        short: u16::from_le_bytes([e[16], e[17]]),
        device_type: e[18] & 0x03,
        receiver_on: match (e[18] >> 2) & 0x03 {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        relationship: (e[18] >> 4) & 0x07,
        depth: e[20],
        lqi: e[21],
    })
}

/// tsn, status, total, start, count, then 5-byte entries: destination 2,
/// status and flags, next hop 2.
pub fn rtg_page(body: &[u8]) -> Option<Page<Route>> {
    page(body, 5, |e| Route {
        destination: u16::from_le_bytes([e[0], e[1]]),
        status: e[2] & 0x07,
        many_to_one: e[2] & 0x10 != 0,
        next_hop: u16::from_le_bytes([e[3], e[4]]),
    })
}

/// What one router last told us about its neighbours and routes.
#[derive(Clone, Debug, Default)]
pub struct Table {
    pub neighbours: Vec<Heard>,
    pub routes: Vec<Route>,
    pub neighbours_at: Option<Instant>,
    pub routes_refused: Option<u8>,
}

#[derive(Default)]
pub struct Mesh {
    links: BTreeMap<u16, Link>,
    paths: BTreeMap<u64, Path>,
    shorts: BTreeMap<u16, u64>,
    names: BTreeMap<u64, String>,
    tables: BTreeMap<u64, Table>,
    /// Routers whose tables a path change wants, oldest first, each once.
    wanted: VecDeque<u64>,
}

impl Mesh {
    /// Names used in log lines: the devices' Home names.
    pub fn set_names(&mut self, names: BTreeMap<u64, String>) {
        self.names = names;
    }

    /// Record a received frame's last-hop LQI.
    pub fn frame(&mut self, short: u16, ieee: Option<u64>, lqi: u8, at: Instant) {
        if let Some(ieee) = ieee {
            self.learn(short, ieee);
        }
        if !self.links.contains_key(&short) && self.links.len() >= MAX_DEVICES {
            return;
        }
        let link = self.links.entry(short).or_insert_with(|| Link {
            ieee: None,
            recent: VecDeque::with_capacity(RECENT_FRAMES),
            at,
        });
        if ieee.is_some() && link.ieee != ieee {
            // Another device now has this address: its history starts here.
            link.recent.clear();
            link.ieee = ieee;
        }
        if link.recent.len() == RECENT_FRAMES {
            link.recent.pop_front();
        }
        link.recent.push_back(lqi);
        link.at = at;
    }

    /// Record a route record. Returns a log line when the device's path is new
    /// or has changed.
    pub fn route(&mut self, record: RouteRecord, at: Instant) -> Option<String> {
        self.learn(record.short, record.ieee);
        if !self.paths.contains_key(&record.ieee) && self.paths.len() >= MAX_DEVICES {
            return None;
        }
        let path = Path {
            short: record.short,
            relays: record.relays,
            lqi: record.lqi,
            at,
        };
        let line = match self.paths.get(&record.ieee) {
            Some(old) if old.relays == path.relays => None,
            Some(old) => Some(format!(
                "Path to {} now {} (was {})",
                self.device(record.ieee),
                self.via(&path.relays),
                self.via(&old.relays)
            )),
            None => Some(format!(
                "Path to {} is {}",
                self.device(record.ieee),
                self.via(&path.relays)
            )),
        };
        if line.as_deref().is_some_and(|l| l.contains(" now ")) {
            self.want_path(record.ieee, &path.relays);
        }
        self.paths.insert(record.ieee, path);
        line
    }

    /// After a path change, ask the routers on the new path whose tables do not
    /// yet show the hop into them. Sleepy devices are never relays, so never asked.
    fn want_path(&mut self, device: u64, relays: &[u16]) {
        let mut child = Some(device);
        for &relay in relays {
            let router = self.ieee(relay);
            if let Some(router) = router {
                let explained = child.is_some_and(|c| {
                    self.tables.get(&router).is_some_and(|t| t.neighbours.iter().any(|h| h.ieee == c))
                });
                if !explained {
                    self.want(router);
                }
            }
            child = router;
        }
    }

    /// Queue a router's tables, unless already queued.
    pub fn want(&mut self, router: u64) {
        if !self.wanted.contains(&router) && self.wanted.len() < MAX_DEVICES {
            self.wanted.push_back(router);
        }
    }

    pub fn has_wanted(&self) -> bool {
        !self.wanted.is_empty()
    }

    /// Routers a table names as routers.
    pub fn routers_heard_by(&self, router: u64) -> Vec<u64> {
        self.tables
            .get(&router)
            .map(|t| t.neighbours.iter().filter(|h| h.device_type == 1).map(|h| h.ieee).collect())
            .unwrap_or_default()
    }

    /// The next router to ask, oldest request first.
    pub fn next_wanted(&mut self) -> Option<u64> {
        self.wanted.pop_front()
    }

    /// Every router known: relays on any path and the coordinator's
    /// neighbours, plus routers named in tables already received.
    pub fn routers(&self, coordinator: &[Neighbour]) -> Vec<u64> {
        let mut all = std::collections::BTreeSet::new();
        all.extend(coordinator.iter().map(|n| n.ieee));
        for path in self.paths.values() {
            all.extend(path.relays.iter().filter_map(|&r| self.ieee(r)));
        }
        for table in self.tables.values() {
            all.extend(table.neighbours.iter().filter(|h| h.device_type == 1).map(|h| h.ieee));
        }
        all.into_iter().collect()
    }

    /// Store one page of a router's neighbour table. Returns a log line once
    /// the whole table has arrived.
    pub fn neighbours_page(&mut self, router: u64, page: &Page<Heard>, at: Instant) -> Option<String> {
        if let Page::Refused(status) = page {
            return Some(format!(
                "Neighbour table of {}: refused (ZDO status {status:#04x})",
                self.device(router)
            ));
        }
        let table = self.tables.entry(router).or_default();
        match page {
            Page::Refused(_) => {}
            Page::Entries { start, entries, .. } => {
                if *start == 0 {
                    table.neighbours.clear();
                }
                table.neighbours.extend(entries.iter().cloned());
                table.neighbours_at = Some(at);
            }
        }
        let heard: Vec<(u16, u64)> = match page {
            Page::Entries { entries, .. } => entries.iter().map(|h| (h.short, h.ieee)).collect(),
            Page::Refused(_) => Vec::new(),
        };
        for (short, ieee) in heard {
            if crate::ash::valid_pair(ieee, short) {
                self.learn(short, ieee);
            }
        }
        if page.next().is_some() {
            return None;
        }
        let mut sorted = self.tables[&router].neighbours.clone();
        sorted.sort_by_key(|h| std::cmp::Reverse(h.lqi));
        let list: Vec<_> = sorted
            .iter()
            .map(|h| {
                let kind = match (h.device_type, h.relationship) {
                    (_, 0) => " parent",
                    (_, 1) => " child",
                    (2, _) => " end device",
                    _ => "",
                };
                format!("{} {}{kind}", self.node(h.short), h.lqi)
            })
            .collect();
        Some(format!(
            "Neighbours of {} ({}), LQI: {}",
            self.device(router),
            sorted.len(),
            if list.is_empty() { "none".into() } else { list.join(", ") }
        ))
    }

    /// Store one page of a router's routing table. Returns a log line once
    /// the whole table has arrived: where it sends traffic for the coordinator.
    pub fn routes_page(&mut self, router: u64, page: &Page<Route>) -> Option<String> {
        if let Page::Refused(status) = page {
            self.tables.entry(router).or_default().routes_refused = Some(*status);
            return Some(format!(
                "Routing table of {}: not given (ZDO status {status:#04x})",
                self.device(router)
            ));
        }
        let table = self.tables.entry(router).or_default();
        match page {
            Page::Refused(_) => {}
            Page::Entries { start, entries, .. } => {
                if *start == 0 {
                    table.routes.clear();
                }
                table.routes_refused = None;
                table.routes.extend(entries.iter().cloned());
            }
        }
        if page.next().is_some() {
            return None;
        }
        let routes = &self.tables[&router].routes;
        // Inactive entries are free slots (often zero-filled, so they look like
        // routes to 0x0000); only the others are routes in use.
        let in_use = routes.iter().filter(|r| r.status != 3).count();
        let to_coordinator: Vec<_> = routes
            .iter()
            .filter(|r| r.destination == 0 && r.status != 3)
            .map(|r| {
                let status = ["active", "discovering", "discovery failed", "inactive", "validating"]
                    .get(usize::from(r.status))
                    .copied()
                    .unwrap_or("unknown");
                format!("next hop {} ({status})", self.node(r.next_hop))
            })
            .collect();
        Some(format!(
            "Routing table of {} ({} entries, {in_use} in use): to the coordinator {}",
            self.device(router),
            routes.len(),
            if to_coordinator.is_empty() { "not listed".into() } else { to_coordinator.join(", ") }
        ))
    }

    /// LQI of the hop from `child` into `router`, as the router measured it.
    pub fn hop_lqi(&self, router: u64, child: u64) -> Option<u8> {
        self.tables.get(&router)?.neighbours.iter().find(|h| h.ieee == child).map(|h| h.lqi)
    }

    /// The relays with the LQI each measured for the hop into it, when known.
    pub fn via_measured(&self, device: u64, relays: &[u16]) -> String {
        if relays.is_empty() {
            return "direct".into();
        }
        let mut child = Some(device);
        let mut hops = Vec::new();
        for &relay in relays {
            let router = self.ieee(relay);
            let lqi = router.zip(child).and_then(|(r, c)| self.hop_lqi(r, c));
            hops.push(match lqi {
                Some(q) => format!("{} [{q}]", self.node(relay)),
                None => self.node(relay),
            });
            child = router;
        }
        format!("via {}", hops.join(", "))
    }

    fn learn(&mut self, short: u16, ieee: u64) {
        if self.shorts.get(&short) != Some(&ieee) {
            self.shorts.retain(|_, known| *known != ieee);
            if self.shorts.len() < MAX_DEVICES {
                self.shorts.insert(short, ieee);
            }
        }
    }

    pub fn ieee(&self, short: u16) -> Option<u64> {
        self.shorts.get(&short).copied()
    }

    /// "Fridge Lights (a4c1389fb1a41311)", or the bare IEEE when unnamed.
    pub fn device(&self, ieee: u64) -> String {
        match self.names.get(&ieee) {
            Some(name) => format!("{name} ({ieee:016x})"),
            None => format!("{ieee:016x}"),
        }
    }

    /// A network address as a name, or as the address when not yet matched.
    pub fn node(&self, short: u16) -> String {
        if short == 0 {
            return "coordinator".into();
        }
        match self.ieee(short) {
            Some(ieee) => self.names.get(&ieee).cloned().unwrap_or_else(|| format!("{ieee:016x}")),
            None => format!("{short:#06x}"),
        }
    }

    pub fn via(&self, relays: &[u16]) -> String {
        if relays.is_empty() {
            return "direct".into();
        }
        let names: Vec<_> = relays.iter().map(|&r| self.node(r)).collect();
        format!("via {}", names.join(", "))
    }

    pub fn links(&self) -> impl Iterator<Item = (u16, &Link)> {
        self.links.iter().map(|(&s, l)| (s, l))
    }

    pub fn paths(&self) -> impl Iterator<Item = (u64, &Path)> {
        self.paths.iter().map(|(&i, p)| (i, p))
    }

    pub fn path(&self, ieee: u64) -> Option<&Path> {
        self.paths.get(&ieee)
    }

    /// When a frame from the device last arrived, at any address.
    pub fn heard(&self, ieee: u64) -> Option<Instant> {
        self.links
            .values()
            .filter(|link| link.ieee == Some(ieee))
            .map(|link| link.at)
            .max()
    }

    pub fn link(&self, short: u16) -> Option<&Link> {
        self.links.get(&short)
    }

    /// The devices this view knows, by IEEE, with their current address.
    pub fn known(&self) -> BTreeMap<u64, u16> {
        self.shorts.iter().map(|(&s, &i)| (i, s)).collect()
    }

    /// Learn addresses from the coordinator's neighbour table.
    pub fn learn_neighbours(&mut self, neighbours: &[Neighbour]) {
        for n in neighbours {
            self.learn(n.short, n.ieee);
        }
    }

    /// A readable table for `--mesh`: the coordinator's neighbours, then every
    /// device in `peers` and every other device heard, with its path and LQI.
    pub fn report(
        &self,
        peers: impl IntoIterator<Item = u64>,
        neighbours: &[Neighbour],
        table: &[(u16, u8)],
        now: Instant,
    ) -> Vec<String> {
        let ago = |at: Instant| format!("{} s ago", now.saturating_duration_since(at).as_secs());
        let mut lines = vec![format!(
            "Coordinator neighbours ({}), from its own table:",
            neighbours.len()
        )];
        let mut sorted: Vec<_> = neighbours.iter().collect();
        sorted.sort_by_key(|n| std::cmp::Reverse(n.lqi));
        for n in sorted {
            lines.push(format!(
                "  {} at {:#06x}: LQI {}, in cost {}, out cost {}, age {}",
                self.device(n.ieee),
                n.short,
                n.lqi,
                n.in_cost,
                n.out_cost,
                n.age
            ));
        }
        let routes = source_routes(table);
        let known = self.known();
        let mut devices: std::collections::BTreeSet<u64> = peers.into_iter().collect();
        devices.extend(known.keys());
        devices.extend(self.paths.keys());
        let mut rows = Vec::new();
        for ieee in devices {
            let short = self.paths.get(&ieee).map(|p| p.short).or(known.get(&ieee).copied());
            let path = match (self.paths.get(&ieee), short.and_then(|s| routes.get(&s))) {
                (Some(p), _) => format!("{} (route record {})", self.via_measured(ieee, &p.relays), ago(p.at)),
                (None, Some(relays)) => format!("{} (source route table)", self.via_measured(ieee, relays)),
                (None, None) if neighbours.iter().any(|n| n.ieee == ieee) => "direct (neighbour table)".into(),
                (None, None) => "path not known yet".into(),
            };
            let link = short.and_then(|s| self.links.get(&s)).filter(|l| l.ieee.is_none_or(|i| i == ieee));
            let quality = match link {
                Some(l) => format!(
                    "last-hop LQI {} (lowest {}, average {} over {} frames), heard {}",
                    l.latest(),
                    l.lowest(),
                    l.average(),
                    l.frames(),
                    ago(l.at)
                ),
                None => "not heard since the bridge started".into(),
            };
            rows.push((link.map_or(u16::MAX, |l| u16::from(l.latest())), format!("  {}: {path}; {quality}", self.device(ieee))));
        }
        // Weakest last hop first; devices not heard at the end.
        rows.sort_by_key(|(q, _)| *q);
        lines.push(format!(
            "Devices ({}), weakest last hop first; [n] is the LQI a relay measured for the hop into it:",
            rows.len()
        ));
        lines.extend(rows.into_iter().map(|(_, l)| l));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(short: u16, ieee: u64, relays: &[u16]) -> Vec<u8> {
        let mut p = short.to_le_bytes().to_vec();
        p.extend(ieee.to_le_bytes());
        p.extend([200, 0xc4, relays.len() as u8]);
        for r in relays {
            p.extend(r.to_le_bytes());
        }
        p
    }

    #[test]
    fn route_records_decode_and_reject_wrong_lengths() {
        let raw = record(0x1234, 0xa4c1_389f_b1a4_1311, &[0x5678, 0x9abc]);
        assert_eq!(
            route_record(&raw),
            Some(RouteRecord {
                short: 0x1234,
                ieee: 0xa4c1_389f_b1a4_1311,
                lqi: 200,
                relays: vec![0x5678, 0x9abc],
            })
        );
        assert_eq!(route_record(&raw[..raw.len() - 1]), None);
        assert_eq!(route_record(&raw[..12]), None);
        assert!(route_record(&record(1, 2, &[])).is_some_and(|r| r.relays.is_empty()));
    }

    #[test]
    fn path_changes_are_logged_once_with_names() {
        let mut mesh = Mesh::default();
        let now = Instant::now();
        mesh.set_names(BTreeMap::from([(2, "Fridge Lights".into()), (3, "Hall Light".into())]));
        mesh.frame(0x30, Some(3), 180, now);
        let first = route_record(&record(0x20, 2, &[0x30])).unwrap();
        assert_eq!(
            mesh.route(first, now).as_deref(),
            Some("Path to Fridge Lights (0000000000000002) is via Hall Light")
        );
        let same = route_record(&record(0x20, 2, &[0x30])).unwrap();
        assert_eq!(mesh.route(same, now), None);
        let moved = route_record(&record(0x20, 2, &[0x40, 0x30])).unwrap();
        assert_eq!(
            mesh.route(moved, now).as_deref(),
            Some("Path to Fridge Lights (0000000000000002) now via 0x0040, Hall Light (was via Hall Light)")
        );
        let direct = route_record(&record(0x20, 2, &[])).unwrap();
        assert!(mesh.route(direct, now).unwrap().contains("now direct"));
    }

    #[test]
    fn link_quality_keeps_recent_frames_and_restarts_for_a_new_owner() {
        let mut mesh = Mesh::default();
        let now = Instant::now();
        for q in 0..40u8 {
            mesh.frame(0x10, Some(7), 100 + q, now);
        }
        let link = mesh.link(0x10).unwrap();
        assert_eq!((link.frames(), link.latest(), link.lowest()), (RECENT_FRAMES, 139, 108));
        assert_eq!(link.average(), 123);
        // An unattributed frame joins the current history.
        mesh.frame(0x10, None, 50, now);
        assert_eq!(mesh.link(0x10).unwrap().lowest(), 50);
        // A different device on the same address starts afresh.
        mesh.frame(0x10, Some(8), 90, now);
        let link = mesh.link(0x10).unwrap();
        assert_eq!((link.frames(), link.ieee), (1, Some(8)));
        assert_eq!(mesh.ieee(0x10), Some(8));
    }

    #[test]
    fn source_route_chains_unwind_and_loops_are_dropped() {
        // 0x20 -> 0x30 -> coordinator; 0x30 neighbours the coordinator.
        let routes = source_routes(&[(0x30, 0xff), (0x20, 0), (0x10, 1)]);
        assert_eq!(routes[&0x30], Vec::<u16>::new());
        assert_eq!(routes[&0x20], vec![0x30]);
        assert_eq!(routes[&0x10], vec![0x20, 0x30]);
        let looped = source_routes(&[(0x30, 1), (0x20, 0)]);
        assert!(looped[&0x30].is_empty());
    }

    #[test]
    fn report_lists_neighbours_and_devices_weakest_first() {
        let mut mesh = Mesh::default();
        let now = Instant::now();
        mesh.set_names(BTreeMap::from([(2, "Fridge Lights".into()), (3, "Hall Light".into())]));
        mesh.frame(0x30, Some(3), 220, now);
        mesh.frame(0x20, Some(2), 90, now);
        mesh.route(route_record(&record(0x20, 2, &[0x30])).unwrap(), now);
        let n = Neighbour { short: 0x30, ieee: 3, lqi: 230, in_cost: 1, out_cost: 1, age: 0 };
        let lines = mesh.report([2, 3, 4], &[n], &[(0x30, 0xff)], now);
        assert_eq!(lines[0], "Coordinator neighbours (1), from its own table:");
        assert!(lines[1].starts_with("  Hall Light (0000000000000003) at 0x0030: LQI 230"));
        assert!(lines[2].starts_with("Devices (3), weakest last hop first;"));
        assert!(lines[3].starts_with("  Fridge Lights (0000000000000002): via Hall Light (route record 0 s ago); last-hop LQI 90"));
        assert!(lines[4].starts_with("  Hall Light (0000000000000003): direct (source route table); last-hop LQI 220"));
        assert_eq!(lines[5], "  0000000000000004: path not known yet; not heard since the bridge started");
    }


    fn heard(ieee: u64, short: u16, device_type: u8, relationship: u8, lqi: u8) -> Vec<u8> {
        let mut e = vec![0xdd; 8];
        e.extend(ieee.to_le_bytes());
        e.extend(short.to_le_bytes());
        e.extend([device_type | 0x04 | (relationship << 4), 0x02, 2, lqi]);
        e
    }

    #[test]
    fn neighbour_table_pages_decode_and_join() {
        let mut first = vec![7, 0, 3, 0, 2];
        first.extend(heard(3, 0x30, 1, 2, 200));
        first.extend(heard(2, 0x20, 2, 1, 90));
        let page = lqi_page(&first).unwrap();
        assert_eq!(page.next(), Some(2));
        let Page::Entries { ref entries, .. } = page else { panic!() };
        assert_eq!(entries[1], Heard { ieee: 2, short: 0x20, device_type: 2, receiver_on: Some(true), relationship: 1, depth: 2, lqi: 90 });
        let mut mesh = Mesh::default();
        mesh.set_names(BTreeMap::from([(9, "Drinks Cabinet".into()), (2, "Fridge Lights".into())]));
        let now = Instant::now();
        assert_eq!(mesh.neighbours_page(9, &page, now), None, "waits for the last page");
        let mut last = vec![8, 0, 3, 2, 1];
        last.extend(heard(4, 0x40, 1, 3, 150));
        let line = mesh.neighbours_page(9, &lqi_page(&last).unwrap(), now).unwrap();
        assert_eq!(
            line,
            "Neighbours of Drinks Cabinet (0000000000000009) (3), LQI: 0000000000000003 200, 0000000000000004 150, Fridge Lights 90 child"
        );
        assert_eq!(mesh.hop_lqi(9, 2), Some(90));
        assert_eq!(mesh.ieee(0x40), Some(4), "addresses learnt from the table");
        let mut sleeper = vec![9, 0, 1, 0, 1];
        sleeper.extend(heard(5, 0x50, 2, 1, 120));
        sleeper[5 + 18] &= !0x0c;
        let Some(Page::Entries { entries, .. }) = lqi_page(&sleeper) else { panic!() };
        assert_eq!(entries[0].receiver_on, Some(false), "receiver off when idle");
        sleeper[5 + 18] |= 0x08;
        let Some(Page::Entries { entries, .. }) = lqi_page(&sleeper) else { panic!() };
        assert_eq!(entries[0].receiver_on, None, "unknown");
        assert_eq!(lqi_page(&[1, 0x84]), Some(Page::Refused(0x84)));
        assert_eq!(lqi_page(&[1, 0, 3, 0, 2, 1, 2]), None, "truncated");
    }

    #[test]
    fn routing_table_reports_the_route_to_the_coordinator() {
        let mut mesh = Mesh::default();
        mesh.frame(0x30, Some(3), 200, Instant::now());
        mesh.set_names(BTreeMap::from([(3, "Hall Light".into())]));
        // A many-to-one route to the coordinator, one inactive entry, and a free
        // zero-filled slot (inactive, "to 0x0000") that must not count.
        let body = [1, 0, 3, 0, 3, 0x00, 0x00, 0x10, 0x30, 0x00, 0x34, 0x12, 0x03, 0x30, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00];
        let page = rtg_page(&body).unwrap();
        assert_eq!(page.next(), None);
        assert_eq!(
            mesh.routes_page(9, &page).unwrap(),
            "Routing table of 0000000000000009 (3 entries, 1 in use): to the coordinator next hop Hall Light (active)"
        );
        assert!(mesh.routes_page(9, &Page::Refused(0x84)).unwrap().contains("not given (ZDO status 0x84)"));
    }

    #[test]
    fn a_path_change_asks_only_routers_whose_tables_do_not_show_the_hop() {
        let mut mesh = Mesh::default();
        let now = Instant::now();
        mesh.frame(0x30, Some(3), 200, now);
        mesh.frame(0x40, Some(4), 200, now);
        mesh.route(route_record(&record(0x20, 2, &[0x30])).unwrap(), now);
        assert_eq!(mesh.next_wanted(), None, "a first path asks nothing");
        // Router 4 already lists router 3; router 3 has no table yet.
        let mut t = vec![1, 0, 1, 0, 1];
        t.extend(heard(3, 0x30, 1, 2, 120));
        mesh.neighbours_page(4, &lqi_page(&t).unwrap(), now);
        mesh.route(route_record(&record(0x20, 2, &[0x30, 0x40])).unwrap(), now);
        assert_eq!(mesh.next_wanted(), Some(3));
        assert_eq!(mesh.next_wanted(), None);
        // Asked twice while queued: once.
        mesh.want(3);
        mesh.want(3);
        assert_eq!((mesh.next_wanted(), mesh.next_wanted()), (Some(3), None));
        assert!(mesh.via_measured(2, &[0x30, 0x40]).ends_with(", 0000000000000004 [120]"));
    }

    #[test]
    fn neighbour_entries_decode() {
        let mut e = vec![0x34, 0x12, 210, 1, 3, 2];
        e.extend(0x00178801_0ea2b87d_u64.to_le_bytes());
        assert_eq!(
            neighbour(&e),
            Some(Neighbour { short: 0x1234, ieee: 0x00178801_0ea2b87d, lqi: 210, in_cost: 1, out_cost: 3, age: 2 })
        );
        assert_eq!(neighbour(&e[..13]), None);
    }
}
