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

#[derive(Default)]
pub struct Mesh {
    links: BTreeMap<u16, Link>,
    paths: BTreeMap<u64, Path>,
    shorts: BTreeMap<u16, u64>,
    names: BTreeMap<u64, String>,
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
        self.paths.insert(record.ieee, path);
        line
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
                (Some(p), _) => format!("{} (route record {})", self.via(&p.relays), ago(p.at)),
                (None, Some(relays)) => format!("{} (source route table)", self.via(relays)),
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
        lines.push(format!("Devices ({}), weakest last hop first:", rows.len()));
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
        assert_eq!(lines[2], "Devices (3), weakest last hop first:");
        assert!(lines[3].starts_with("  Fridge Lights (0000000000000002): via Hall Light (route record 0 s ago); last-hop LQI 90"));
        assert!(lines[4].starts_with("  Hall Light (0000000000000003): direct (source route table); last-hop LQI 220"));
        assert_eq!(lines[5], "  0000000000000004: path not known yet; not heard since the bridge started");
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
