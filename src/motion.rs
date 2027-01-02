//! Translate reviewed motion sources. Deadlines belong to this radio session;
//! an inferred clear retains the timestamp of the radio observation that set it.
use anyhow::Result;
use ember_coordinator::interview_log::InterviewReport;
use matter_frontend::{Sample, Samples};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use zigbee_devices::{
    Endpoint, ias,
    input::{Input, Inputs},
};
use zigbee_zcl::Frame;

pub enum Decoder {
    Ias { pulse: bool },
    Profile { input: Input, cluster: u16 },
}

impl Decoder {
    pub fn resolve(
        report: &InterviewReport,
        ep: &Endpoint<'_>,
        device_type: u16,
        maker: &str,
        model: &str,
    ) -> Result<Option<Self>> {
        let mut profile = Inputs::builtin()?.resolve(maker, model, ep, device_type);
        // Matter has no vibration sensor. A reviewed IAS vibration profile is
        // presented as physical-contact occupancy that clears after its timeout.
        if let Some(input) =
            profile.take_if(|p| p.publishes("vibration") && p.handles(ias::CLUSTER))
        {
            return Ok(Some(Self::Profile {
                input,
                cluster: ias::CLUSTER,
            }));
        }
        let input = profile.filter(|p| p.publishes("occupancy"));
        // These TS0202_1 fingerprints select ias_occupancy_alarm_1_with_timeout
        // in zigbee-herdsman-converters. Other TS0202 variants report restores.
        let pulse = model == "TS0202"
            && matches!(
                maker,
                "_TYZB01_jytabjkb"
                    | "_TZ3000_lltemgsf"
                    | "_TYZB01_5nr7ncpl"
                    | "_TZ3000_mg4dy6z6"
                    | "_TZ3000_bsvqrxru"
            )
            && ep.id == 1
            && ep.profile == 0x0104
            && ep.servers.contains(&ias::CLUSTER);
        if pulse || input.as_ref().is_some_and(|p| p.handles(ias::CLUSTER)) {
            if crate::detectors::type_code(report, ep, ias::CLUSTER)?
                .is_some_and(|code| code != 0x000d)
            {
                return Ok(None);
            }
            return Ok(Some(Self::Ias { pulse }));
        }
        Ok(input.and_then(|input| {
            // A reviewed standard-motion profile (such as IKEA VALLHORN) names
            // the occupancy server, so the interview need not carry its type.
            [6, 0xfcc0, 0x0406]
                .into_iter()
                .find(|&cluster| input.handles(cluster))
                .map(|cluster| Self::Profile { input, cluster })
        }))
    }

    pub fn vibration(&self) -> bool {
        matches!(self, Self::Profile { input, .. } if input.publishes("vibration"))
    }

    pub fn technology(&self) -> matter_frontend::Technology {
        if self.vibration() {
            matter_frontend::Technology::PhysicalContact
        } else {
            matter_frontend::Technology::Pir
        }
    }

    pub fn cluster(&self) -> u16 {
        match self {
            Self::Ias { .. } => ias::CLUSTER,
            Self::Profile { cluster, .. } => *cluster,
        }
    }
}

pub struct Peer {
    endpoint: u16,
    decoder: Decoder,
    hold: Duration,
    last_frame: Option<Instant>,
    observation: Option<Instant>,
    deadline: Option<Instant>,
    retired: Option<Instant>,
}

impl Peer {
    pub fn new(endpoint: u16, mut decoder: Decoder, hold_seconds: Option<u16>) -> Result<Self> {
        anyhow::ensure!(
            hold_seconds.is_none()
                || matches!(&decoder, Decoder::Ias { pulse: true })
                || decoder.vibration(),
            "motion_hold_seconds requires a reviewed pulse-only IAS profile"
        );
        anyhow::ensure!(hold_seconds != Some(0), "motion hold must be positive");
        if let (Some(seconds), Decoder::Profile { input, .. }) = (hold_seconds, &mut decoder) {
            input.set_vibration_timeout(seconds.into());
        }
        Ok(Self {
            endpoint,
            decoder,
            hold: Duration::from_secs(u64::from(hold_seconds.unwrap_or(90))),
            last_frame: None,
            observation: None,
            deadline: None,
            retired: None,
        })
    }

    fn report(&mut self, body: &[u8], at: Instant) -> Option<bool> {
        if self.last_frame.is_some_and(|last| last >= at)
            || self.retired.is_some_and(|retired| at < retired)
        {
            return None;
        }
        let frame = Frame::decode(body).ok()?;
        let (occupied, deadline) = match &mut self.decoder {
            Decoder::Ias { pulse } => {
                let status = ias::observe(frame, None).status?;
                let occupied = status & 1 != 0;
                let hold = *pulse && occupied && status & 0x20 == 0;
                (occupied, hold.then(|| at + self.hold))
            }
            Decoder::Profile { input, cluster } => {
                let effects = input.handle(*cluster, frame, at).ok()?;
                self.last_frame = Some(at);
                let value = effects
                    .iter()
                    .find(|(name, _)| matches!(*name, "occupancy" | "vibration"))?
                    .1
                    .as_bool()?;
                (value, input.deadline())
            }
        };
        self.last_frame = Some(at);
        self.observation = Some(at);
        self.deadline = deadline;
        Some(occupied)
    }

    fn reset(&mut self, at: Instant) {
        self.last_frame = None;
        self.observation = None;
        self.deadline = None;
        self.retired = Some(self.retired.map_or(at, |previous| previous.max(at)));
        if let Decoder::Profile { input, .. } = &mut self.decoder {
            input.reset();
        }
    }
}

/// Light level that a reviewed motion profile reports outside a standard
/// Illuminance Measurement server, such as the Aqara P1 in its Lumi cluster.
/// It has its own profile state, so it never disturbs the occupancy decoder.
pub struct Lux {
    endpoint: u16,
    input: Input,
    cluster: u16,
    last_frame: Option<Instant>,
}

impl Lux {
    pub fn new(endpoint: u16, input: Input, cluster: u16) -> Self {
        Self {
            endpoint,
            input,
            cluster,
            last_frame: None,
        }
    }

    fn report(&mut self, body: &[u8], at: Instant) -> Option<i32> {
        if self.last_frame.is_some_and(|last| last >= at) {
            return None;
        }
        let frame = Frame::decode(body).ok()?;
        let effects = self.input.handle(self.cluster, frame, at).ok()?;
        let lux = effects
            .iter()
            .find(|(name, _)| *name == "illuminance")?
            .1
            .as_f64()?;
        self.last_frame = Some(at);
        matter_illuminance(lux)
    }
}

/// Matter MeasuredValue is 10000 x log10(lux) + 1; 0 means too dark to measure.
fn matter_illuminance(lux: f64) -> Option<i32> {
    if !lux.is_finite() || lux < 0.0 {
        return None;
    }
    if lux == 0.0 {
        return Some(0);
    }
    Some((10000.0 * lux.log10() + 1.0).round().clamp(1.0, 65534.0) as i32)
}

#[derive(Default)]
pub struct Motion {
    peers: RefCell<BTreeMap<(u64, u8), Peer>>,
    lux: RefCell<BTreeMap<(u64, u8), Lux>>,
    changed: Notify,
}

impl Motion {
    pub fn add(&mut self, device: (u64, u8), peer: Peer) -> Result<()> {
        anyhow::ensure!(
            !self.peers.get_mut().contains_key(&device),
            "duplicate motion source"
        );
        self.peers.get_mut().insert(device, peer);
        Ok(())
    }

    /// Whether this device's state is its zone's alarm bit or its occupancy
    /// as it stands, with no hold or vendor message behind it.
    pub fn state_is_plain(&self, device: (u64, u8)) -> bool {
        self.peers
            .borrow()
            .get(&device)
            .is_none_or(|peer| matches!(peer.decoder, Decoder::Ias { pulse: false }))
    }

    pub fn add_lux(&mut self, device: (u64, u8), lux: Lux) -> Result<()> {
        anyhow::ensure!(
            !self.lux.get_mut().contains_key(&device),
            "duplicate light level source"
        );
        self.lux.get_mut().insert(device, lux);
        Ok(())
    }

    /// A live inventory change rebuilt these routes. Sources of endpoints that
    /// `keep` keep their state from `old`, so a hold timer still runs out.
    pub fn carry(&mut self, old: Motion, keep: impl Fn(u16) -> bool) {
        for (device, peer) in old.peers.into_inner() {
            if keep(peer.endpoint)
                && let Some(new) = self.peers.get_mut().get_mut(&device)
                && new.endpoint == peer.endpoint
            {
                *new = peer;
            }
        }
        for (device, lux) in old.lux.into_inner() {
            if keep(lux.endpoint)
                && let Some(new) = self.lux.get_mut().get_mut(&device)
                && new.endpoint == lux.endpoint
            {
                *new = lux;
            }
        }
        self.changed.notify_one();
    }

    pub fn lux(&self, report: &ember_coordinator::device_reports::Report) -> Option<(u16, i32)> {
        if report.profile != 0x0104 || !matches!(report.destination, 1 | 0xff) {
            return None;
        }
        let mut peers = self.lux.borrow_mut();
        let peer = peers.get_mut(&(report.ieee, report.endpoint))?;
        if peer.cluster != report.cluster {
            return None;
        }
        Some((peer.endpoint, peer.report(&report.body, report.received)?))
    }

    pub fn report(
        &self,
        report: &ember_coordinator::device_reports::Report,
    ) -> Option<(u16, bool)> {
        let mut peers = self.peers.borrow_mut();
        if report.profile != 0x0104 || !matches!(report.destination, 1 | 0xff) {
            return None;
        }
        let peer = peers.get_mut(&(report.ieee, report.endpoint))?;
        if peer.decoder.cluster() != report.cluster {
            return None;
        }
        let previous = peer.deadline;
        let value = peer.report(&report.body, report.received)?;
        if previous != peer.deadline {
            self.changed.notify_one();
        }
        Some((peer.endpoint, value))
    }

    pub fn reset(&self, ieee: u64, at: Instant) {
        for (_, peer) in self
            .peers
            .borrow_mut()
            .range_mut((ieee, 0)..=(ieee, u8::MAX))
        {
            peer.reset(at);
        }
        for (_, lux) in self.lux.borrow_mut().range_mut((ieee, 0)..=(ieee, u8::MAX)) {
            lux.last_frame = None;
            lux.input.reset();
        }
        self.changed.notify_one();
    }

    pub async fn wait_due(&self) {
        loop {
            let next = self
                .peers
                .borrow()
                .values()
                .filter_map(|peer| peer.deadline)
                .min();
            if let Some(at) = next {
                tokio::select! {
                    _ = tokio::time::sleep_until(at.into()) => return,
                    _ = self.changed.notified() => {}
                }
            } else {
                self.changed.notified().await;
            }
        }
    }

    pub fn expire(&self, samples: &mut Samples, now: Instant) -> bool {
        let mut changed = false;
        for peer in self.peers.borrow_mut().values_mut() {
            if !peer.deadline.is_some_and(|at| at <= now) {
                continue;
            }
            peer.deadline = None;
            if let Decoder::Profile { input, .. } = &mut peer.decoder {
                input.expire(now);
            }
            let path = (peer.endpoint, 0x0406, 0);
            if let Some(&sample) = samples.get(&path)
                && Some(sample.received) == peer.observation
                && sample.value == Some(1)
            {
                samples.insert(
                    path,
                    Sample {
                        value: Some(0),
                        ..sample
                    },
                );
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_coordinator::device_reports::Report;

    fn status(bits: u8) -> Vec<u8> {
        vec![0x19, 1, 0, bits, 0, 0, 1, 0, 0]
    }
    fn packet(at: Instant, bits: u8) -> Report {
        Report {
            received: at,
            ieee: 1,
            profile: 0x104,
            destination: 1,
            endpoint: 1,
            cluster: ias::CLUSTER,
            body: status(bits),
        }
    }
    fn lux_report(endpoint: u8, cluster: u16, body: Vec<u8>, at: Instant) -> Report {
        Report {
            received: at,
            ieee: 7,
            profile: 0x104,
            destination: 1,
            endpoint,
            cluster,
            body,
        }
    }

    #[test]
    fn profile_light_level_becomes_matter_illuminance() -> Result<()> {
        let inputs = Inputs::builtin()?;
        let lumi = inputs
            .resolve(
                "LUMI",
                "lumi.motion.ac02",
                &Endpoint {
                    id: 1,
                    profile: 0x0104,
                    servers: &[0, 1, 3, 0xfcc0],
                    clients: &[],
                },
                263,
            )
            .unwrap();
        let vallhorn = inputs
            .resolve(
                "IKEA of Sweden",
                "VALLHORN Wireless Motion Sensor",
                &Endpoint {
                    id: 3,
                    profile: 0x0104,
                    servers: &[0, 3, 0x0406],
                    clients: &[],
                },
                263,
            )
            .unwrap();
        let mut motion = Motion::default();
        motion.add_lux((7, 1), Lux::new(61, lumi, 0xfcc0))?;
        motion.add_lux((7, 3), Lux::new(62, vallhorn, 0x0400))?;
        let start = Instant::now();
        // Aqara P1 motion report carrying 120 lx (65536 + 120).
        let p1 = vec![0x1c, 0x5f, 0x11, 1, 0x0a, 0x12, 0x01, 0x23, 0x78, 0, 1, 0];
        assert_eq!(
            motion.lux(&lux_report(1, 0xfcc0, p1.clone(), start)),
            Some((61, 20793))
        );
        // A replayed or older frame changes nothing.
        assert_eq!(motion.lux(&lux_report(1, 0xfcc0, p1, start)), None);
        // VALLHORN reports a standard MeasuredValue of 10 lx on endpoint 3.
        let measured = vec![0x18, 1, 0x0a, 0, 0, 0x21, 0x11, 0x27];
        assert_eq!(
            motion.lux(&lux_report(3, 0x0400, measured.clone(), start)),
            Some((62, 10001))
        );
        // Other clusters and endpoints are not light level.
        assert_eq!(
            motion.lux(&lux_report(3, 0x0406, measured.clone(), start)),
            None
        );
        assert_eq!(motion.lux(&lux_report(2, 0x0400, measured, start)), None);
        assert_eq!(matter_illuminance(0.0), Some(0));
        assert_eq!(matter_illuminance(-1.0), None);
        assert_eq!(matter_illuminance(1e12), Some(65534));
        Ok(())
    }

    #[test]
    fn reviewed_vibration_is_physical_contact_occupancy_that_times_out() -> Result<()> {
        let report = InterviewReport {
            finished: true,
            entries: Vec::new(),
        };
        let ep = Endpoint {
            id: 1,
            profile: 0x0104,
            servers: &[0, 1, ias::CLUSTER],
            clients: &[],
        };
        let decoder =
            Decoder::resolve(&report, &ep, 0x0402, "_TZ3000_lqpt3mvr", "TS0210")?.unwrap();
        assert!(decoder.vibration());
        assert_eq!(
            decoder.technology(),
            matter_frontend::Technology::PhysicalContact
        );
        assert_eq!(decoder.cluster(), ias::CLUSTER);
        let mut motion = Motion::default();
        motion.add((1, 1), Peer::new(8, decoder, Some(10))?)?;
        let start = Instant::now();
        assert_eq!(motion.report(&packet(start, 1)), Some((8, true)));
        let path = (8, 0x406, 0);
        let mut samples = Samples::new();
        samples.insert(
            path,
            Sample {
                received: start,
                value: Some(1),
            },
        );
        assert!(!motion.expire(&mut samples, start + Duration::from_secs(9)));
        assert!(motion.expire(&mut samples, start + Duration::from_secs(10)));
        assert_eq!(samples[&path].value, Some(0));
        Ok(())
    }

    #[test]
    fn reviewed_standard_motion_needs_no_interviewed_sensor_type() -> Result<()> {
        let report = InterviewReport {
            finished: true,
            entries: Vec::new(),
        };
        let ep = Endpoint {
            id: 2,
            profile: 0x0104,
            servers: &[0, 3, 0x0406],
            clients: &[3],
        };
        let maker = "IKEA of Sweden";
        let model = "VALLHORN Wireless Motion Sensor";
        let decoder = Decoder::resolve(&report, &ep, 0x0107, maker, model)?.unwrap();
        assert_eq!(decoder.cluster(), 0x0406);
        assert!(Decoder::resolve(&report, &ep, 0x0107, maker, "other")?.is_none());
        let mut peer = Peer::new(8, decoder, None)?;
        let now = Instant::now();
        let occupancy = |bits: u8| vec![0x18, 1, 0x0a, 0, 0, 0x18, bits];
        assert_eq!(peer.report(&occupancy(1), now), Some(true));
        assert_eq!(
            peer.report(&occupancy(0), now + Duration::from_secs(1)),
            Some(false)
        );
        Ok(())
    }

    #[test]
    fn pulse_expiry_retains_radio_age_and_reset_cancels_pending_work() -> Result<()> {
        let mut sources = Motion::default();
        sources.add((1, 1), Peer::new(8, Decoder::Ias { pulse: true }, Some(2))?)?;
        let start = Instant::now();
        let second = start + Duration::from_secs(1);
        assert_eq!(sources.report(&packet(start, 1)), Some((8, true)));
        assert_eq!(sources.report(&packet(second, 1)), Some((8, true)));
        assert_eq!(sources.report(&packet(start, 0)), None);
        let path = (8, 0x406, 0);
        let mut samples = Samples::new();
        samples.insert(
            path,
            Sample {
                received: second,
                value: Some(1),
            },
        );
        assert!(!sources.expire(&mut samples, start + Duration::from_secs(2)));
        assert!(sources.expire(&mut samples, second + Duration::from_secs(2)));
        assert_eq!(
            (samples[&path].received, samples[&path].value),
            (second, Some(0))
        );
        assert!(!sources.expire(&mut samples, second + Duration::from_secs(4)));
        sources.report(&packet(second + Duration::from_secs(5), 1));
        sources.reset(1, second + Duration::from_secs(6));
        assert!(!sources.expire(&mut samples, second + Duration::from_secs(10)));
        Ok(())
    }
    #[test]
    fn restore_capability_and_explicit_clears_override_the_fallback() -> Result<()> {
        let mut peer = Peer::new(8, Decoder::Ias { pulse: true }, None)?;
        let now = Instant::now();
        assert_eq!(peer.report(&status(1), now), Some(true));
        assert_eq!(peer.deadline, Some(now + Duration::from_secs(90)));
        assert_eq!(
            peer.report(&status(0x21), now + Duration::from_secs(1)),
            Some(true)
        );
        assert_eq!(peer.deadline, None);
        assert_eq!(
            peer.report(&status(1), now + Duration::from_secs(2)),
            Some(true)
        );
        assert_eq!(
            peer.report(&status(4), now + Duration::from_secs(3)),
            Some(false)
        );
        assert_eq!(peer.deadline, None);
        assert!(Peer::new(8, Decoder::Ias { pulse: false }, Some(60)).is_err());
        Ok(())
    }
    #[test]
    fn retired_and_foreign_inputs_cannot_rearm_a_motion_timer() -> Result<()> {
        let mut motion = Motion::default();
        motion.add((1, 1), Peer::new(8, Decoder::Ias { pulse: true }, Some(2))?)?;
        let first = Instant::now();
        let retired = first + Duration::from_secs(1);
        assert_eq!(motion.report(&packet(first, 1)), Some((8, true)));
        // A failed duplicate registration must not replace the original peer.
        assert!(
            motion
                .add(
                    (1, 1),
                    Peer::new(9, Decoder::Ias { pulse: true }, Some(20))?
                )
                .is_err()
        );
        motion.reset(1, retired);
        assert_eq!(motion.report(&packet(first, 1)), None);
        assert!(motion.peers.borrow()[&(1, 1)].deadline.is_none());
        let mut wrong = packet(retired, 1);
        wrong.profile = 0xc05e;
        assert_eq!(motion.report(&wrong), None);
        wrong.profile = 0x104;
        wrong.destination = 2;
        assert_eq!(motion.report(&wrong), None);
        assert_eq!(motion.report(&packet(retired, 1)), Some((8, true)));
        assert_eq!(
            motion.peers.borrow()[&(1, 1)].deadline,
            Some(retired + Duration::from_secs(2))
        );
        Ok(())
    }
}
