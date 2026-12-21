//! ZCL Power Configuration source 1. Voltage is in 100 mV and percentage in half-percent units.
//! Replacement applies only with the separate user-replaceable-primary installation assertion.
//! A device that reports only a percentage gets a percentage-only Power Source.
//!
//! Without an installation assertion, a device has a battery when its own
//! answers say so ([`discover`]): Basic PowerSource names a battery, or its
//! Power Configuration server holds a battery's voltage or percentage. Such a
//! battery is described no further than that: no cell, quantity, replacement
//! or alarm is claimed, and every value stays null until the device sends it.
use anyhow::{Context, Result, ensure};
use ember_coordinator::interview_log::{AttributeResult, InterviewReport, Observation};
use matter_frontend::{Battery, PrimaryCell, SourceStatus};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use zigbee_devices::Endpoint;
use zigbee_zcl::{Direction, Frame, foundation::Payload};

/// Explicit installation metadata; cell chemistry does not prove user access.
#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Installation {
    UserReplaceablePrimary,
    /// The device's only power source is a battery whose cell, quantity and
    /// alarm are unknown; only the reported percentage is projected.
    ReportedPercentage,
}

pub const CLUSTER: u16 = 1;

pub fn classify(
    report: &InterviewReport,
    ep: &Endpoint<'_>,
    installation: Installation,
) -> Result<Option<Battery>> {
    if !report.finished
        || !(1..=240).contains(&ep.id)
        || !matches!(ep.profile, 0x104 | 0xc05e)
        || !ep.servers.contains(&CLUSTER)
    {
        return Ok(None);
    }
    let mut observed = std::collections::BTreeMap::new();
    for entry in &report.entries {
        if let Observation::Attribute {
            endpoint,
            cluster,
            attribute,
            result: AttributeResult::Value { data_type, bytes },
            ..
        } = &entry.observation
        {
            if *endpoint == ep.id && ((*cluster == 0 && *attribute == 7) || *cluster == CLUSTER) {
                let key = (*cluster, *attribute);
                let value = (*data_type, bytes.as_slice());
                if let Some(previous) = observed.insert(key, value) {
                    ensure!(
                        previous == value,
                        "conflicting battery evidence in interview"
                    );
                }
            }
        }
    }
    // This version describes one primary source, not a mains device with a backup battery.
    if observed.get(&(0, 7)) != Some(&(0x30, &[3][..])) {
        return Ok(None);
    }
    if let Installation::ReportedPercentage = installation {
        let percentage = matches!(observed.get(&(1, 0x21)), Some((0x20, [_])));
        return Ok(percentage.then(Battery::reported_percentage));
    }
    let cell = match observed.get(&(1, 0x31)) {
        Some((0x30, [3])) => PrimaryCell::Aa,
        Some((0x30, [4])) => PrimaryCell::Aaa,
        Some((0x30, [5])) => PrimaryCell::C,
        Some((0x30, [6])) => PrimaryCell::D,
        Some((0x30, [7])) => PrimaryCell::Cr2,
        Some((0x30, [8])) => PrimaryCell::Cr123a,
        _ => return Ok(None),
    };
    let quantity = match observed.get(&(1, 0x33)) {
        Some((0x20, [value @ 1..=254])) => *value,
        _ => return Ok(None),
    };
    // A percentage alone does not establish a low-battery alarm.
    if !matches!(observed.get(&(1, 0x3e)), Some((0x1b, [_, _, _, _]))) {
        return Ok(None);
    }
    if !matches!(observed.get(&(1, 0x35)), Some((0x18, [mask])) if mask & 1 != 0) {
        return Ok(None);
    }
    let valid = |attr| matches!(observed.get(&(1, attr)), Some((0x20, [_])));
    let battery = Battery {
        cell,
        quantity,
        voltage: valid(0x20),
        percentage: valid(0x21),
        status: SourceStatus::Active,
    };
    Ok(battery.valid().then_some(battery))
}

/// BatteryVoltage and BatteryPercentageRemaining of battery source 1 (ZCL 3.3.2.2.3).
pub const LEVELS: [u16; 2] = [0x20, 0x21];

/// An endpoint of the interviewed device: its ID, profile and servers.
pub struct Described<'a> {
    pub id: u8,
    pub profile: u16,
    pub servers: &'a [u16],
}

/// The battery of a device with no installation assertion, from its own
/// answers: the interview, and the battery levels the bridge has since
/// received from it (`seen`). Gives the endpoint of the Power Configuration
/// server, preferring `preferred`, and the battery.
///
/// Basic PowerSource (ZCL 3.2.2.2.8) decides when the device gave it: a
/// battery primary is the Active source, a wired primary with the battery
/// bit (bit 7) a Standby one, and any other value means no battery. Without
/// it, a level the server holds shows a battery whose role is Unspecified.
/// Only levels shown to exist are served, or, when Basic alone shows the
/// battery, the ones the device did not refuse; each stays null until the
/// device sends it.
pub fn discover(
    report: &InterviewReport,
    endpoints: &[Described<'_>],
    preferred: u8,
    seen: Option<&Levels>,
) -> Option<(u8, Battery)> {
    if !report.finished {
        return None;
    }
    let standard = |e: &&Described<'_>| (1..=240).contains(&e.id) && matches!(e.profile, 0x104 | 0xc05e);
    let server = endpoints
        .iter()
        .filter(standard)
        .filter(|e| e.servers.contains(&CLUSTER))
        .min_by_key(|e| (e.id != preferred, e.id))?
        .id;
    let mut basic = BTreeSet::new();
    let mut shown = BTreeSet::new();
    let mut refused = BTreeSet::new();
    for entry in &report.entries {
        match &entry.observation {
            Observation::Attribute { endpoint, cluster: 0, attribute: 7, result: AttributeResult::Value { data_type: 0x30, bytes }, .. } => {
                if let ([value], true) = (bytes.as_slice(), endpoints.iter().filter(standard).any(|e| e.id == *endpoint)) {
                    basic.insert(*value);
                }
            }
            Observation::Attribute { endpoint, cluster: CLUSTER, attribute, result, .. }
                if *endpoint == server && LEVELS.contains(attribute) =>
            {
                match result {
                    AttributeResult::Value { data_type: 0x20, bytes } if bytes.len() == 1 => {
                        shown.insert(*attribute);
                    }
                    // UNSUPPORTED_ATTRIBUTE (ZCL 2.6.3).
                    AttributeResult::Error { status: 0x86 } => {
                        refused.insert(*attribute);
                    }
                    _ => {}
                }
            }
            // The device took a reporting configuration of the level, or
            // read one back as an unsigned 8-bit value: it holds the level.
            Observation::ReportingConfigured { endpoint, cluster: CLUSTER, attribute }
            | Observation::ReportingReadback { endpoint, cluster: CLUSTER, attribute, data_type: 0x20, .. }
                if *endpoint == server && LEVELS.contains(attribute) =>
            {
                shown.insert(*attribute);
            }
            _ => {}
        }
    }
    if let Some(levels) = seen.filter(|l| l.endpoint == server) {
        shown.extend(levels.attributes.iter().filter(|a| LEVELS.contains(a)));
    }
    shown.retain(|a| !refused.contains(a));
    // One device, one PowerSource: differing answers say nothing.
    let status = match *basic.iter().copied().collect::<Vec<u8>>().as_slice() {
        [value] if value & 0x7f == 3 => Some(SourceStatus::Active),
        [value] if value & 0x80 != 0 => Some(SourceStatus::Standby),
        [_] => return None,
        _ => None,
    };
    let levels: BTreeSet<u16> = match status {
        Some(_) if shown.is_empty() => LEVELS.iter().copied().filter(|a| !refused.contains(a)).collect(),
        _ => shown,
    };
    let battery = Battery {
        cell: PrimaryCell::Unspecified,
        quantity: 0,
        voltage: levels.contains(&0x20),
        percentage: levels.contains(&0x21),
        status: status.unwrap_or(SourceStatus::Unspecified),
    };
    battery.valid().then_some((server, battery))
}

/// Battery levels a device sent the bridge after its interview, on one
/// endpoint's Power Configuration server.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Levels {
    pub endpoint: u8,
    pub attributes: BTreeSet<u16>,
}

/// The instance file of levels received from devices the bridge serves no
/// battery for yet, by IEEE address in hex. Their batteries are served from
/// the next start.
pub const SEEN: &str = "battery-levels.json";

pub fn load_seen(dir: &Path) -> Result<BTreeMap<u64, Levels>> {
    let path = dir.join(SEEN);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let raw: BTreeMap<String, Levels> =
        serde_json::from_slice(&text).with_context(|| format!("parsing {}", path.display()))?;
    raw.into_iter()
        .map(|(ieee, levels)| {
            ensure!(
                (1..=240).contains(&levels.endpoint)
                    && !levels.attributes.is_empty()
                    && levels.attributes.iter().all(|a| LEVELS.contains(a)),
                "invalid battery levels for {ieee}"
            );
            Ok((u64::from_str_radix(&ieee, 16).with_context(|| format!("invalid IEEE {ieee}"))?, levels))
        })
        .collect()
}

/// Add the levels of `ieee` to the instance file, written whole and synced.
/// Returns whether anything was new.
pub fn record_seen(dir: &Path, ieee: u64, levels: &Levels) -> Result<bool> {
    use std::io::Write;
    let mut all = load_seen(dir)?;
    let entry = all.entry(ieee).or_insert_with(|| Levels { endpoint: levels.endpoint, attributes: BTreeSet::new() });
    if entry.endpoint != levels.endpoint || levels.attributes.is_subset(&entry.attributes) {
        return Ok(false);
    }
    entry.attributes.extend(levels.attributes.iter().copied());
    let raw: BTreeMap<String, &Levels> = all.iter().map(|(ieee, l)| (format!("{ieee:016x}"), l)).collect();
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(&serde_json::to_vec_pretty(&raw)?)?;
    pending.write_all(b"\n")?;
    pending.as_file().sync_all()?;
    pending.persist(dir.join(SEEN))?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(true)
}

/// The battery levels of source 1 a report carries, with a valid type.
pub fn levels_in(body: &[u8]) -> BTreeSet<u16> {
    let Ok(frame) = Frame::decode(body) else {
        return BTreeSet::new();
    };
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return BTreeSet::new();
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return BTreeSet::new();
    };
    attrs
        .iter()
        .filter(|a| LEVELS.contains(&a.id) && a.value.data_type().id() == 0x20)
        .map(|a| a.id)
        .collect()
}

pub fn reports(
    endpoint: u16,
    battery: Battery,
    body: &[u8],
) -> Vec<(matter_frontend::AttributePath, Option<i32>)> {
    let Ok(frame) = Frame::decode(body) else {
        return vec![];
    };
    if frame.header.direction != Direction::ServerToClient || frame.header.manufacturer.is_some() {
        return vec![];
    }
    let Ok(Payload::ReportAttributes(attrs)) = Payload::decode(frame) else {
        return vec![];
    };
    let mut values = Vec::new();
    for attr in attrs {
        let ty = attr.value.data_type().id();
        let bytes = attr.value.as_bytes();
        match (attr.id, ty, bytes) {
            (0x20, 0x20, [raw]) if battery.voltage => values.push((
                (endpoint, 0x2f, 11),
                (*raw != 255).then_some(i32::from(*raw) * 100),
            )),
            (0x21, 0x20, [raw @ 0..=200]) if battery.percentage => {
                values.push(((endpoint, 0x2f, 12), Some(i32::from(*raw))))
            }
            (0x21, 0x20, [255]) if battery.percentage => values.push(((endpoint, 0x2f, 12), None)),
            (0x3e, 0x1b, [a, b, c, d]) => {
                let state = u32::from_le_bytes([*a, *b, *c, *d]);
                let low = state & 0xf;
                let charge = if low & 1 != 0 {
                    2
                } else if low != 0 {
                    1
                } else {
                    0
                };
                values.push(((endpoint, 0x2f, 14), Some(charge)));
                values.push(((endpoint, 0x2f, 15), Some(i32::from(low & 1 != 0))));
            }
            _ => (),
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::Installation::{ReportedPercentage, UserReplaceablePrimary};
    use super::*;
    fn evidence() -> InterviewReport {
        use ember_coordinator::interview_log::Entry;
        InterviewReport {
            finished: true,
            entries: [
                (0, 7, 0x30, vec![3]),
                (1, 0x31, 0x30, vec![7]),
                (1, 0x33, 0x20, vec![1]),
                (1, 0x35, 0x18, vec![1]),
                (1, 0x3e, 0x1b, vec![0; 4]),
                (1, 0x21, 0x20, vec![255]),
            ]
            .into_iter()
            .map(|(cluster, attribute, data_type, bytes)| Entry {
                unix_ms: 0,
                observation: Observation::Attribute {
                    sequence: 1,
                    endpoint: 1,
                    cluster,
                    attribute,
                    result: AttributeResult::Value { data_type, bytes },
                },
            })
            .collect(),
        }
    }
    #[test]
    fn profile_requires_typed_single_source_evidence_without_inventing_instruments() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[],
        };
        let proof = evidence();
        let battery = classify(&proof, &ep, UserReplaceablePrimary)?.expect("complete evidence");
        assert!(battery.percentage);
        assert!(!battery.voltage);
        for index in 0..proof.entries.len() {
            let mut incomplete = evidence();
            incomplete.entries.remove(index);
            assert_eq!(classify(&incomplete, &ep, UserReplaceablePrimary)?, None, "missing entry {index}");
        }
        for index in 0..proof.entries.len() {
            let mut incorrect = evidence();
            if let Observation::Attribute { endpoint, .. } =
                &mut incorrect.entries[index].observation
            {
                *endpoint = 2;
            }
            assert_eq!(classify(&incorrect, &ep, UserReplaceablePrimary)?, None);
        }
        for (index, ty, raw) in [
            (0, 0x30, vec![1]),
            (1, 0x30, vec![2]),
            (2, 0x20, vec![0]),
            (3, 0x18, vec![2]),
            (4, 0x23, vec![0; 4]),
            (5, 0x21, vec![100, 0]),
        ] {
            let mut incorrect = evidence();
            if let Observation::Attribute { result, .. } = &mut incorrect.entries[index].observation
            {
                *result = AttributeResult::Value {
                    data_type: ty,
                    bytes: raw,
                };
            }
            assert_eq!(classify(&incorrect, &ep, UserReplaceablePrimary)?, None);
        }
        let mut conflict = evidence();
        let mut extra = evidence().entries.remove(1);
        if let Observation::Attribute {
            result: AttributeResult::Value { bytes, .. },
            ..
        } = &mut extra.observation
        {
            bytes[0] = 8;
        }
        conflict.entries.push(extra);
        assert!(classify(&conflict, &ep, UserReplaceablePrimary).is_err());
        Ok(())
    }
    #[test]
    fn percentage_only_device_needs_battery_source_and_typed_percentage() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[],
        };
        // A SONOFF SWV: cell, quantity and alarm attributes are unsupported.
        let percent_only = || {
            let mut report = evidence();
            report.entries.retain(|entry| {
                !matches!(entry.observation, Observation::Attribute { cluster: 1, attribute, .. } if attribute != 0x21)
            });
            report
        };
        let report = percent_only();
        assert_eq!(classify(&report, &ep, UserReplaceablePrimary)?, None);
        assert_eq!(
            classify(&report, &ep, ReportedPercentage)?,
            Some(Battery::reported_percentage())
        );
        for index in 0..report.entries.len() {
            let mut incomplete = percent_only();
            incomplete.entries.remove(index);
            assert_eq!(classify(&incomplete, &ep, ReportedPercentage)?, None);
        }
        let mut mains = report;
        if let Observation::Attribute { result, .. } = &mut mains.entries[0].observation {
            *result = AttributeResult::Value {
                data_type: 0x30,
                bytes: vec![1],
            };
        }
        assert_eq!(classify(&mains, &ep, ReportedPercentage)?, None);
        let ep = Endpoint {
            servers: &[0],
            ..ep
        };
        assert_eq!(classify(&evidence(), &ep, ReportedPercentage)?, None);
        Ok(())
    }
    #[test]
    fn standard_primary_sizes_share_units_without_claiming_chemistry() -> Result<()> {
        let ep = Endpoint {
            id: 1,
            profile: 0x104,
            servers: &[0, 1],
            clients: &[],
        };
        for (size, cell) in [
            (3, PrimaryCell::Aa),
            (4, PrimaryCell::Aaa),
            (5, PrimaryCell::C),
            (6, PrimaryCell::D),
            (7, PrimaryCell::Cr2),
            (8, PrimaryCell::Cr123a),
        ] {
            let mut report = evidence();
            if let Observation::Attribute { result, .. } = &mut report.entries[1].observation {
                *result = AttributeResult::Value {
                    data_type: 0x30,
                    bytes: vec![size],
                };
            }
            assert_eq!(classify(&report, &ep, UserReplaceablePrimary)?.unwrap().cell, cell);
        }
        Ok(())
    }
    fn log(rows: &[Observation]) -> InterviewReport {
        use ember_coordinator::interview_log::Entry;
        InterviewReport {
            finished: true,
            entries: rows
                .iter()
                .cloned()
                .map(|observation| Entry { unix_ms: 0, observation })
                .collect(),
        }
    }
    fn attr(endpoint: u8, cluster: u16, attribute: u16, result: AttributeResult) -> Observation {
        Observation::Attribute { sequence: 1, endpoint, cluster, attribute, result }
    }
    fn value(data_type: u8, byte: u8) -> AttributeResult {
        AttributeResult::Value { data_type, bytes: vec![byte] }
    }
    #[test]
    fn discovery_follows_the_devices_own_answers() {
        let sensor = [Described { id: 1, profile: 0x104, servers: &[0, 1, 0x402] }];
        // A SONOFF sensor adopted from Z2M: only its battery reporting is known.
        let adopted = log(&[Observation::ReportingConfigured { endpoint: 1, cluster: 1, attribute: 0x21 }]);
        assert_eq!(
            discover(&adopted, &sensor, 1, None),
            Some((
                1,
                Battery {
                    cell: PrimaryCell::Unspecified,
                    quantity: 0,
                    voltage: false,
                    percentage: true,
                    status: SourceStatus::Unspecified,
                }
            ))
        );
        // Basic names a battery: Active, and both levels as nothing refused them.
        let basic = log(&[attr(1, 0, 7, value(0x30, 3))]);
        let (_, b) = discover(&basic, &sensor, 1, None).unwrap();
        assert_eq!((b.status, b.voltage, b.percentage), (SourceStatus::Active, true, true));
        // A refused level is never served.
        let refused = log(&[attr(1, 0, 7, value(0x30, 3)), attr(1, 1, 0x20, AttributeResult::Error { status: 0x86 })]);
        let (_, b) = discover(&refused, &sensor, 1, None).unwrap();
        assert_eq!((b.voltage, b.percentage), (false, true));
        // Mains with a battery backup: Standby.
        let backup = log(&[attr(1, 0, 7, value(0x30, 0x81)), attr(1, 1, 0x21, value(0x20, 200))]);
        let (_, b) = discover(&backup, &sensor, 1, None).unwrap();
        assert_eq!((b.status, b.voltage, b.percentage), (SourceStatus::Standby, false, true));
        // Mains alone: no battery, whatever the server holds.
        let mains = log(&[attr(1, 0, 7, value(0x30, 1)), attr(1, 1, 0x21, value(0x20, 200))]);
        assert_eq!(discover(&mains, &sensor, 1, None), None);
        // Nothing said: no battery.
        assert_eq!(discover(&log(&[]), &sensor, 1, None), None);
        // A level of another type is no evidence.
        assert_eq!(discover(&log(&[attr(1, 1, 0x21, value(0x21, 1))]), &sensor, 1, None), None);
        // No Power Configuration server: no battery.
        let bare = [Described { id: 1, profile: 0x104, servers: &[0, 0x402] }];
        assert_eq!(discover(&basic, &bare, 1, None), None);
        // An unfinished interview: no battery.
        let mut unfinished = basic;
        unfinished.finished = false;
        assert_eq!(discover(&unfinished, &sensor, 1, None), None);
    }
    #[test]
    fn discovery_finds_the_server_on_another_endpoint_and_takes_received_levels() {
        // An IKEA VALLHORN: occupancy on 2, light on 3, power on 1.
        let eps = [
            Described { id: 1, profile: 0x104, servers: &[0, 1, 3] },
            Described { id: 2, profile: 0x104, servers: &[0, 3, 0x406] },
            Described { id: 3, profile: 0x104, servers: &[0, 3, 0x400] },
        ];
        let report = log(&[attr(2, 0, 7, value(0x30, 3)), attr(1, 1, 0x21, value(0x20, 0))]);
        let (server, b) = discover(&report, &eps, 2, None).unwrap();
        assert_eq!((server, b.percentage, b.voltage), (1, true, false));
        // A motion sensor whose interview holds nothing of its battery,
        // after it reported its voltage to the bridge.
        let sensor = [Described { id: 1, profile: 0x104, servers: &[0, 1, 0x500] }];
        let seen = Levels { endpoint: 1, attributes: BTreeSet::from([0x20]) };
        let (_, b) = discover(&log(&[]), &sensor, 1, Some(&seen)).unwrap();
        assert_eq!((b.status, b.voltage, b.percentage), (SourceStatus::Unspecified, true, false));
        // Levels from an endpoint that is not the server say nothing.
        let elsewhere = Levels { endpoint: 2, attributes: BTreeSet::from([0x20]) };
        assert_eq!(discover(&log(&[]), &sensor, 1, Some(&elsewhere)), None);
        // Conflicting Basic answers say nothing of the role.
        let conflict = log(&[attr(1, 0, 7, value(0x30, 3)), attr(2, 0, 7, value(0x30, 1)), attr(1, 1, 0x21, value(0x20, 9))]);
        let (_, b) = discover(&conflict, &eps, 2, None).unwrap();
        assert_eq!(b.status, SourceStatus::Unspecified);
    }
    #[test]
    fn received_levels_are_kept_once_and_survive_a_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(load_seen(dir.path())?.is_empty());
        let levels = Levels { endpoint: 1, attributes: BTreeSet::from([0x21]) };
        assert!(record_seen(dir.path(), 0x0c4314fffea6203d, &levels)?);
        assert!(!record_seen(dir.path(), 0x0c4314fffea6203d, &levels)?);
        let more = Levels { endpoint: 1, attributes: BTreeSet::from([0x20]) };
        assert!(record_seen(dir.path(), 0x0c4314fffea6203d, &more)?);
        assert_eq!(
            load_seen(dir.path())?[&0x0c4314fffea6203d].attributes,
            BTreeSet::from([0x20, 0x21])
        );
        let text = std::fs::read_to_string(dir.path().join(SEEN))?;
        assert!(text.contains("\"0c4314fffea6203d\""));
        std::fs::write(dir.path().join(SEEN), r#"{"0c4314fffea6203d":{"endpoint":1,"attributes":[62]}}"#)?;
        assert!(load_seen(dir.path()).is_err());
        Ok(())
    }
    #[test]
    fn levels_come_from_typed_standard_reports() {
        assert_eq!(levels_in(&[0x18, 1, 0x0a, 0x20, 0, 0x20, 30, 0x21, 0, 0x20, 99]), BTreeSet::from([0x20, 0x21]));
        assert!(levels_in(&[0x18, 1, 0x0a, 0x21, 0, 0x21, 99, 0]).is_empty());
        // Manufacturer-specific: not the standard attribute.
        assert!(levels_in(&[0x1c, 0x5f, 0x11, 1, 0x0a, 0x21, 0, 0x20, 99]).is_empty());
    }
    #[test]
    fn reports_keep_wire_units_unknowns_and_source_one_alarm_separate() {
        let b = Battery {
            cell: PrimaryCell::Cr2,
            quantity: 1,
            voltage: true,
            percentage: true,
            status: SourceStatus::Active,
        };
        let frame = [
            0x18, 1, 0x0a, 0x20, 0, 0x20, 30, 0x21, 0, 0x20, 99, 0x3e, 0, 0x1b, 0, 4, 0, 0,
        ];
        assert_eq!(
            reports(7, b, &frame),
            vec![
                ((7, 0x2f, 11), Some(3000)),
                ((7, 0x2f, 12), Some(99)),
                ((7, 0x2f, 14), Some(0)),
                ((7, 0x2f, 15), Some(0))
            ]
        );
        assert_eq!(
            reports(7, b, &[0x18, 1, 0x0a, 0x21, 0, 0x20, 255]),
            vec![((7, 0x2f, 12), None)]
        );
        assert!(reports(7, b, &[0x18, 1, 0x0a, 0x21, 0, 0x20, 201]).is_empty());
        assert!(reports(7, b, &[0x18, 1, 0x0a, 0x21, 0, 0x21, 99, 0]).is_empty());
        for (bits, charge, replacement) in [(1, 2, 1), (2, 1, 0), (8, 1, 0), (9, 2, 1)] {
            assert_eq!(
                reports(7, b, &[0x18, 1, 0x0a, 0x3e, 0, 0x1b, bits, 0, 0, 0]),
                vec![
                    ((7, 0x2f, 14), Some(charge)),
                    ((7, 0x2f, 15), Some(replacement))
                ]
            );
        }
    }
}
