//! Bridge-owned Lighting services for lamps and outlets whose interview did
//! not establish them. Matter requires the OnOff Lighting feature
//! (GlobalSceneControl, OnTime, OffWaitTime, StartUpOnOff and the three
//! Lighting commands) on every light and plug-in unit, and the Level
//! StartUpCurrentLevel attribute on every dimmable one. Only the parts the
//! interview lacks are emulated, and the physical parts stay owned by the
//! device.
//!
//! The emulation follows the Matter OnOff server (connectedhomeip
//! on-off-server.cpp) but never claims more than the bridge does:
//! * OnOff and CurrentLevel stay the lamp's observed values. The bridge only
//!   sends ordinary On, Off, MoveToLevel and colour commands.
//! * Timers count on the bridge. When OnTime runs out the bridge sends Off;
//!   until the lamp confirms it, OnOff keeps showing the lamp's real state.
//! * StartUpOnOff and StartUpCurrentLevel are applied when the lamp announces
//!   itself after a power cycle. While the bridge is not running nothing
//!   applies them, and the lamp's own power-on behaviour shows until the bridge
//!   corrects it.
//! * Settings, the global scene and running timers are kept in a state file so
//!   a bridge restart does not forget them. A timer that ran out while the
//!   bridge was stopped sends its Off once the lamp is seen on again.
use crate::observed::Observation;
use anyhow::{Context, Result};
use matter_frontend::{ColorCommand, LevelAction, LevelCommand, LightingCommand, PowerCommand};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const FILE: &str = "lighting-emulation.json";
const TICK: Duration = Duration::from_millis(100);
/// How long after an announcement the lamp is left to settle before the bridge
/// reads it and applies power-on settings.
pub const POWER_UP_SETTLE: Duration = Duration::from_secs(3);
/// Bridge-owned values are published again well within freshness.
pub const REPUBLISH: Duration = Duration::from_secs(20 * 60);
/// A timer value that never counts, as in the Matter OnOff server.
const FROZEN: u16 = u16::MAX;

/// Which Lighting parts the bridge owns for one endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    /// GlobalSceneControl, OnTime, OffWaitTime, OffWithEffect,
    /// OnWithRecallGlobalScene and OnWithTimedOff.
    pub timers: bool,
    /// StartUpOnOff.
    pub startup: bool,
    /// Level StartUpCurrentLevel.
    pub startup_level: bool,
    /// Color Control StartUpColorTemperatureMireds.
    pub startup_temperature: bool,
}

/// One ordinary device command the emulation asks the backend to send.
#[derive(Clone, Copy, Debug)]
pub enum Action {
    Power(PowerCommand),
    Level(u8),
    Color(ColorCommand),
}
impl Action {
    pub fn operation(self) -> matter_frontend::Operation {
        use matter_frontend::Operation;
        match self {
            Self::Power(op) => Operation::Power(op),
            Self::Level(level) => Operation::Level(LevelCommand::Action {
                action: LevelAction::To {
                    level,
                    transition: Some(0),
                },
                with_on_off: false,
                // Execute even while off, so a scene is restored before On.
                mask: 1,
                overrides: 1,
            }),
            Self::Color(command) => Operation::Color(command),
        }
    }
}

/// Settings captured by OffWithEffect and restored by OnWithRecallGlobalScene.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scene {
    #[serde(default)]
    pub level: Option<u8>,
    #[serde(default)]
    pub mireds: Option<u16>,
    #[serde(default)]
    pub xy: Option<(u16, u16)>,
}
impl Scene {
    fn capture(values: &impl Fn(u32, u32) -> Option<i64>) -> Self {
        let level = values(8, 0)
            .and_then(|v| u8::try_from(v).ok())
            .filter(|v| (1..=254).contains(v));
        let mode = values(0x300, 8);
        let mireds = values(0x300, 7)
            .filter(|_| mode == Some(2))
            .and_then(|v| u16::try_from(v).ok());
        let xy = match (mode, values(0x300, 3), values(0x300, 4)) {
            (Some(1), Some(x), Some(y)) => u16::try_from(x).ok().zip(u16::try_from(y).ok()),
            _ => None,
        };
        Self { level, mireds, xy }
    }
    fn actions(self) -> Vec<Action> {
        let mut out = Vec::new();
        if let Some(level) = self.level {
            out.push(Action::Level(level));
        }
        if let Some(mireds) = self.mireds {
            out.push(Action::Color(ColorCommand::To {
                mireds,
                time: 0,
                mask: 1,
                overrides: 1,
            }));
        } else if let Some((x, y)) = self.xy {
            out.push(Action::Color(ColorCommand::XyTo {
                x,
                y,
                time: 0,
                mask: 1,
                overrides: 1,
            }));
        }
        out
    }
}

/// A running timer as stored: the wall-clock time it reaches zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTimers {
    pub on_time: u16,
    pub off_wait_time: u16,
    /// Present while the timer counts: when the counting value reaches zero.
    #[serde(default)]
    pub zero_unix_ms: Option<u64>,
    /// Whether the lamp was on (OnTime counting) or off (OffWaitTime counting).
    #[serde(default)]
    pub counting_on: bool,
}

/// Everything about one endpoint that must survive a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    pub global_scene_control: bool,
    /// Matter StartUpOnOff: 0 off, 1 on, 2 toggle; None is null (previous).
    #[serde(default)]
    pub startup_on_off: Option<u8>,
    /// Matter StartUpCurrentLevel: 0 minimum, 1..=254; None is null (previous).
    #[serde(default)]
    pub startup_level: Option<u8>,
    /// Matter StartUpColorTemperatureMireds; None is null (previous).
    #[serde(default)]
    pub startup_mireds: Option<u16>,
    #[serde(default)]
    pub scene: Option<Scene>,
    #[serde(default)]
    pub timers: SavedTimers,
}
impl Default for Saved {
    fn default() -> Self {
        Self {
            global_scene_control: true,
            startup_on_off: None,
            startup_level: None,
            startup_mireds: None,
            scene: None,
            timers: SavedTimers::default(),
        }
    }
}

/// The emulated state of one endpoint.
pub struct Light {
    pub parts: Parts,
    pub dimmable: bool,
    saved: Saved,
    /// The lamp's last observed OnOff and when it was observed.
    on: Option<(bool, Instant)>,
    level: Option<u8>,
    mireds: Option<u16>,
    /// Timer values as of `at`; counting only while `active`.
    on_time: u16,
    off_wait_time: u16,
    at: Instant,
    active: bool,
    /// A timer ran out while the bridge was stopped: Off is owed once the lamp
    /// is seen on.
    owed_off: bool,
    /// A command decision waiting for its device actions to finish.
    pending: Option<Pending>,
    dirty: bool,
}

#[derive(Clone, Copy, Debug)]
enum Pending {
    TimedOn { on_time: u16, off_wait_time: u16 },
    Recall,
}

/// What a Matter Lighting command needs from the device.
#[derive(Debug, Default)]
pub struct Plan {
    pub actions: Vec<Action>,
}

fn ticks(d: Duration) -> u64 {
    (d.as_millis() / TICK.as_millis()) as u64
}

impl Light {
    pub fn new(parts: Parts, dimmable: bool, saved: Saved, now: Instant, unix_ms: u64) -> Self {
        let t = saved.timers;
        let mut light = Self {
            parts,
            dimmable,
            on: None,
            level: None,
            mireds: None,
            on_time: t.on_time,
            off_wait_time: t.off_wait_time,
            at: now,
            active: false,
            owed_off: false,
            pending: None,
            dirty: false,
            saved,
        };
        if let Some(zero) = t.zero_unix_ms {
            let left = zero.saturating_sub(unix_ms) / TICK.as_millis() as u64;
            let left = u16::try_from(left).unwrap_or(FROZEN - 1);
            if t.counting_on {
                light.on_time = left;
                // Ran out while stopped: the Off was never sent.
                light.owed_off = left == 0;
                light.active = left > 0;
            } else {
                light.off_wait_time = left;
                light.active = left > 0;
            }
        }
        light
    }

    #[cfg(test)]
    pub fn saved(&self) -> &Saved {
        &self.saved
    }

    /// When the lamp's OnOff was last observed.
    pub fn seen(&self) -> Option<Instant> {
        self.on.map(|(_, at)| at)
    }

    fn is_on(&self) -> Option<bool> {
        self.on.map(|(on, _)| on)
    }

    /// Current timer values, counted down to `now`.
    pub fn timers(&self, now: Instant) -> (u16, u16) {
        let elapsed = ticks(now.saturating_duration_since(self.at));
        let count = |v: u16| {
            if v == FROZEN {
                v
            } else {
                u16::try_from(u64::from(v).saturating_sub(elapsed)).unwrap_or(0)
            }
        };
        match (self.active, self.is_on()) {
            (true, Some(true)) => (count(self.on_time), self.off_wait_time),
            (true, Some(false)) => (self.on_time, count(self.off_wait_time)),
            _ => (self.on_time, self.off_wait_time),
        }
    }

    fn settle(&mut self, now: Instant) {
        (self.on_time, self.off_wait_time) = self.timers(now);
        self.at = now;
    }

    /// When the running timer next needs the bridge.
    pub fn due(&self) -> Option<Instant> {
        if !self.parts.timers || !self.active {
            return None;
        }
        let left = match self.is_on()? {
            true => self.on_time,
            false => self.off_wait_time,
        };
        (left != FROZEN).then(|| self.at + TICK * u32::from(left))
    }

    /// The lamp reported OnOff (or a command confirmed it).
    pub fn observe_on_off(&mut self, on: bool, received: Instant) -> Option<Action> {
        if self.on.is_some_and(|(_, at)| at >= received) {
            return None;
        }
        let before = self.is_on();
        if self.parts.timers {
            self.settle(received);
            match (before, on) {
                (Some(false), true) => {
                    if self.on_time == 0 {
                        self.off_wait_time = 0;
                        self.active = false;
                    }
                    self.saved.global_scene_control = true;
                    self.dirty = true;
                }
                (Some(true), false) => {
                    self.on_time = 0;
                    self.dirty = true;
                }
                _ => (),
            }
        }
        self.on = Some((on, received));
        if self.owed_off {
            self.owed_off = false;
            self.dirty = true;
            if on {
                return Some(Action::Power(PowerCommand::Off));
            }
        }
        None
    }

    pub fn observe_level(&mut self, level: u8) {
        if (1..=254).contains(&level) {
            self.level = Some(level);
        }
    }

    /// The lamp's colour temperature while it is in colour temperature mode.
    pub fn observe_mireds(&mut self, mireds: u16) {
        if (1..=0xfeff).contains(&mireds) {
            self.mireds = Some(mireds);
        }
    }

    /// Run the timer to `now`. Returns Off when OnTime has run out.
    pub fn tick(&mut self, now: Instant) -> Option<Action> {
        if !self.parts.timers || !self.active || self.due().is_none_or(|d| d > now) {
            return None;
        }
        self.settle(now);
        self.dirty = true;
        match self.is_on()? {
            true => {
                self.off_wait_time = 0;
                Some(Action::Power(PowerCommand::Off))
            }
            false => {
                self.active = false;
                None
            }
        }
    }

    /// Decide a Matter Lighting command. Attribute writes are complete when this
    /// returns; commands finish in `finish` after their actions.
    pub fn begin(
        &mut self,
        command: LightingCommand,
        now: Instant,
        values: impl Fn(u32, u32) -> Option<i64>,
    ) -> Result<Plan> {
        let on = self.is_on();
        let mut plan = Plan::default();
        match command {
            LightingCommand::Startup(value) => {
                anyhow::ensure!(self.parts.startup, "StartUpOnOff is the lamp's own");
                anyhow::ensure!(value.is_none_or(|v| v <= 2), "invalid StartUpOnOff");
                self.saved.startup_on_off = value;
                self.dirty = true;
                return Ok(plan);
            }
            _ => anyhow::ensure!(self.parts.timers, "Lighting commands are the lamp's own"),
        }
        self.settle(now);
        match command {
            LightingCommand::OnTime(value) => {
                self.on_time = value;
                self.dirty = true;
            }
            LightingCommand::OffWaitTime(value) => {
                self.off_wait_time = value;
                self.dirty = true;
            }
            LightingCommand::OffWithEffect { .. } => {
                if self.saved.global_scene_control {
                    self.saved.scene = Some(Scene::capture(&values));
                    self.saved.global_scene_control = false;
                    self.dirty = true;
                }
                // The lamp's own Off transition stands in for the effect.
                plan.actions.push(Action::Power(PowerCommand::Off));
            }
            LightingCommand::RecallGlobalScene => {
                if !self.saved.global_scene_control {
                    if let Some(scene) = self.saved.scene {
                        plan.actions.extend(scene.actions());
                    }
                    plan.actions.push(Action::Power(PowerCommand::On));
                    self.pending = Some(Pending::Recall);
                }
            }
            LightingCommand::TimedOff {
                control,
                on_time,
                off_wait_time,
            } => {
                anyhow::ensure!(on.is_some(), "lamp state unknown");
                if control & 1 != 0 && on == Some(false) {
                    return Ok(plan);
                }
                if self.off_wait_time > 0 && on == Some(false) {
                    self.off_wait_time = self.off_wait_time.min(off_wait_time);
                    self.dirty = true;
                } else {
                    self.pending = Some(Pending::TimedOn {
                        on_time: self.on_time.max(on_time),
                        off_wait_time,
                    });
                    plan.actions.push(Action::Power(PowerCommand::On));
                }
            }
            LightingCommand::Startup(_) => unreachable!(),
        }
        Ok(plan)
    }

    /// The command's device actions finished. `ok` is false when one failed;
    /// the lamp's observed state then stays what it reports.
    pub fn finish(&mut self, now: Instant, ok: bool) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        if !ok {
            return;
        }
        self.settle(now);
        match pending {
            Pending::TimedOn {
                on_time,
                off_wait_time,
            } => {
                self.on_time = on_time;
                self.off_wait_time = off_wait_time;
                self.active = on_time != FROZEN && off_wait_time != FROZEN;
                self.saved.global_scene_control = true;
            }
            Pending::Recall => self.saved.global_scene_control = true,
        }
        self.dirty = true;
    }

    /// `limits` is the light's supported colour temperature range.
    pub fn set_startup_mireds(&mut self, value: Option<u16>, limits: (u16, u16)) -> Result<()> {
        anyhow::ensure!(
            self.parts.startup_temperature,
            "StartUpColorTemperatureMireds is the lamp's own"
        );
        anyhow::ensure!(
            value.is_none_or(|v| (limits.0..=limits.1).contains(&v)),
            "invalid StartUpColorTemperatureMireds"
        );
        self.saved.startup_mireds = value;
        self.dirty = true;
        Ok(())
    }

    pub fn set_startup_level(&mut self, value: Option<u8>) -> Result<()> {
        anyhow::ensure!(
            self.parts.startup_level,
            "StartUpCurrentLevel is the lamp's own"
        );
        anyhow::ensure!(
            value.is_none_or(|v| v <= 254),
            "invalid StartUpCurrentLevel"
        );
        self.saved.startup_level = value;
        self.dirty = true;
        Ok(())
    }

    /// The lamp announced itself after joining or a power cycle. Returns the
    /// state it should be in, from the state the bridge saw before.
    pub fn power_up(&mut self, now: Instant) -> PowerUp {
        let previous = self.is_on();
        let previous_level = self.level;
        let previous_mireds = self.mireds;
        if self.parts.timers {
            // A rebooted lamp's own timers would be zero.
            self.on_time = 0;
            self.off_wait_time = 0;
            self.at = now;
            self.active = false;
            self.owed_off = false;
            self.dirty = true;
        }
        let on = if self.parts.startup {
            match (self.saved.startup_on_off, previous) {
                (Some(0), _) => Some(false),
                (Some(1), _) => Some(true),
                (Some(2), Some(was)) => Some(!was),
                (None, was) => was,
                _ => None,
            }
        } else {
            None
        };
        let level = if self.parts.startup_level && self.dimmable {
            match self.saved.startup_level {
                Some(0) => Some(1),
                Some(v) => Some(v),
                None => previous_level,
            }
        } else {
            None
        };
        let mireds = if self.parts.startup_temperature {
            self.saved.startup_mireds.or(previous_mireds)
        } else {
            None
        };
        PowerUp { on, level, mireds }
    }

    /// Bridge-owned attribute values to publish as observations.
    pub fn observations(&self, now: Instant) -> Vec<Observation> {
        let mut out = Vec::new();
        if self.parts.timers {
            let (on_time, off_wait) = self.timers(now);
            out.push(Observation::known(
                6,
                0x4000,
                i64::from(self.saved.global_scene_control),
                now,
            ));
            out.push(Observation::known(6, 0x4001, on_time, now));
            out.push(Observation::known(6, 0x4002, off_wait, now));
        }
        if self.parts.startup_temperature {
            out.push(Observation::known(
                0x300,
                0x4010,
                self.saved.startup_mireds.unwrap_or(u16::MAX),
                now,
            ));
        }
        out
    }

    /// Matter StartUpOnOff as the ZCL value read by the frontend (255 = null).
    pub fn startup_on_off(&self) -> Option<i64> {
        self.parts
            .startup
            .then(|| i64::from(self.saved.startup_on_off.unwrap_or(255)))
    }
    /// Matter StartUpCurrentLevel as the ZCL value (255 = null).
    pub fn startup_level(&self) -> Option<i64> {
        self.parts
            .startup_level
            .then(|| i64::from(self.saved.startup_level.unwrap_or(255)))
    }

    fn snapshot(&self, now: Instant, unix_ms: u64) -> Saved {
        let mut saved = self.saved.clone();
        let (on_time, off_wait_time) = self.timers(now);
        let counting_on = self.is_on() == Some(true);
        let left = if counting_on { on_time } else { off_wait_time };
        saved.timers = SavedTimers {
            on_time,
            off_wait_time,
            zero_unix_ms: (self.active && left != FROZEN && self.is_on().is_some())
                .then(|| unix_ms + u64::from(left) * TICK.as_millis() as u64),
            counting_on,
        };
        if self.owed_off {
            saved.timers = SavedTimers {
                on_time: 0,
                off_wait_time,
                zero_unix_ms: Some(unix_ms),
                counting_on: true,
            };
        }
        saved
    }
}

/// The state a lamp should be in after a power cycle; None leaves it alone.
#[derive(Debug, PartialEq, Eq)]
pub struct PowerUp {
    pub on: Option<bool>,
    pub level: Option<u8>,
    pub mireds: Option<u16>,
}
impl PowerUp {
    /// The commands that bring the lamp from what it shows now to the target.
    pub fn actions(
        &self,
        now_on: Option<bool>,
        now_level: Option<u8>,
        now_mireds: Option<u16>,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        let target_on = self.on.or(now_on);
        if let (Some(level), Some(true)) = (self.level, target_on)
            && now_level != Some(level)
        {
            out.push(Action::Level(level));
        }
        if let (Some(mireds), Some(true)) = (self.mireds, target_on)
            && now_mireds != Some(mireds)
        {
            out.push(Action::Color(ColorCommand::To {
                mireds,
                time: 0,
                mask: 1,
                overrides: 1,
            }));
        }
        match (self.on, now_on) {
            (Some(true), Some(false) | None) => out.push(Action::Power(PowerCommand::On)),
            (Some(false), Some(true) | None) => out.push(Action::Power(PowerCommand::Off)),
            _ => (),
        }
        out
    }
}

/// All emulated endpoints and their state file.
pub struct Emulation {
    pub lights: BTreeMap<u16, Light>,
    keys: BTreeMap<u16, String>,
    path: PathBuf,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    endpoints: BTreeMap<String, Saved>,
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Emulation {
    /// The state key of one physical function. `part` tells apart the outlets
    /// that share a Zigbee endpoint, as the sockets of a Tuya double socket do.
    pub fn key((ieee, zep): (u64, u8), part: Option<&str>) -> String {
        match part {
            Some(part) => format!("{ieee:016x}-{zep:02x}-{part}"),
            None => format!("{ieee:016x}-{zep:02x}"),
        }
    }

    /// `endpoints` maps each Matter endpoint to its key, parts and dimmability.
    /// State is keyed by the physical device, so a renumbered endpoint keeps it.
    pub fn load(
        dir: &Path,
        endpoints: impl IntoIterator<Item = (u16, String, Parts, bool)>,
    ) -> Result<Self> {
        let path = dir.join(FILE);
        let file: File = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let (now, unix) = (Instant::now(), unix_ms());
        let mut lights = BTreeMap::new();
        let mut keys = BTreeMap::new();
        for (ep, key, parts, dimmable) in endpoints {
            let saved = file.endpoints.get(&key).cloned().unwrap_or_default();
            lights.insert(ep, Light::new(parts, dimmable, saved, now, unix));
            keys.insert(ep, key);
        }
        Ok(Self { lights, keys, path })
    }

    pub fn contains(&self, ep: u16) -> bool {
        self.lights.contains_key(&ep)
    }

    /// Write the state file if anything changed. Settings and timers change
    /// only on controller commands and lamp OnOff changes, never per report.
    pub fn save_if_dirty(&mut self) -> Result<()> {
        if !self.lights.values().any(|l| l.dirty) {
            return Ok(());
        }
        let (now, unix) = (Instant::now(), unix_ms());
        let mut file = match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => File::default(),
        };
        file.version = 1;
        for (ep, light) in &self.lights {
            file.endpoints
                .insert(self.keys[ep].clone(), light.snapshot(now, unix));
        }
        write_synced(&self.path, &serde_json::to_vec_pretty(&file)?)?;
        for light in self.lights.values_mut() {
            light.dirty = false;
        }
        Ok(())
    }
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("state path has no directory")?;
    let mut staged = path.as_os_str().to_owned();
    staged.push(".tmp");
    let staged = PathBuf::from(staged);
    {
        let mut file = std::fs::File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&staged)
            .with_context(|| format!("writing {}", staged.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&staged, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Identify TriggerEffect for a lamp without it, as timed Identify: the lamp's
/// own identify indication for roughly the effect's length. FinishEffect lets
/// the current indication end on its own; StopEffect ends it now.
pub fn identify_seconds(effect: u8) -> Option<u16> {
    match effect {
        0 => Some(1),    // Blink
        1 => Some(15),   // Breathe: 15 one-second cycles
        2 => Some(2),    // Okay
        0x0b => Some(8), // ChannelChange
        0xfe => None,    // FinishEffect
        0xff => Some(0), // StopEffect
        _ => None,
    }
}

/// Send one emulation action with the ordinary device paths and return what
/// the device confirmed.
#[allow(clippy::too_many_arguments)]
pub async fn execute(
    action: Action,
    ep: u16,
    routes: &crate::sources::Routes,
    radio: &mut ember_coordinator::ash::Ezsp<'_>,
    directory: &mut ember_coordinator::device_reports::Directory,
    seq: &mut u8,
    until: Instant,
    other: &mut impl FnMut(&ember_coordinator::device_reports::Report) -> Result<()>,
    mutation: &mut crate::controls::Mutation,
) -> Result<Vec<Observation>> {
    // An outlet may be switched by its own means instead of On/Off.
    if let Action::Power(op) = action {
        if let Some(tuya) = routes.tuya.power(ep) {
            return tuya.power(radio, directory, op, seq, until, other, mutation).await;
        }
        if let Some(&output) = routes.binary_outputs.get(&ep) {
            return crate::binary_output::execute(
                radio, directory, output, op, seq, until, other, mutation,
            )
            .await;
        }
    }
    let peer = routes.power[&ep];
    match action {
        Action::Power(op) => {
            crate::controls::execute(radio, directory, peer, op, seq, until, other, mutation)
                .await
                .map(|v| vec![Observation::known(6, 0, i32::from(v.value), v.received)])
        }
        Action::Level(_) => {
            let matter_frontend::Operation::Level(op) = action.operation() else {
                unreachable!()
            };
            crate::dimming::execute(
                radio,
                directory,
                peer,
                routes.level_quirks.get(&ep).copied(),
                op,
                seq,
                until,
                other,
                mutation,
            )
            .await
        }
        Action::Color(op) => {
            let limits = routes.kinds[&ep]
                .color()
                .ok_or_else(|| anyhow::anyhow!("endpoint has no colour control"))?;
            crate::color::execute(
                radio, directory, peer, limits, op, seq, until, other, mutation,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Parts = Parts {
        timers: true,
        startup: true,
        startup_level: true,
        startup_temperature: false,
    };

    fn light(now: Instant) -> Light {
        Light::new(ALL, true, Saved::default(), now, 1_000_000)
    }
    fn is_off(a: Option<Action>) -> bool {
        matches!(a, Some(Action::Power(PowerCommand::Off)))
    }
    fn power(plan: &Plan) -> Vec<bool> {
        plan.actions
            .iter()
            .filter_map(|a| match a {
                Action::Power(PowerCommand::On) => Some(true),
                Action::Power(PowerCommand::Off) => Some(false),
                _ => None,
            })
            .collect()
    }
    const NONE: fn(u32, u32) -> Option<i64> = |_, _| None;

    #[test]
    fn timed_off_turns_on_counts_down_and_sends_off_only_when_on_time_runs_out() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(false, t0);
        let cmd = LightingCommand::TimedOff {
            control: 0,
            on_time: 50,
            off_wait_time: 30,
        };
        let plan = l.begin(cmd, t0, NONE).unwrap();
        assert_eq!(power(&plan), [true]);
        // The lamp confirms On before the command finishes.
        let t1 = t0 + Duration::from_millis(200);
        assert!(l.observe_on_off(true, t1).is_none());
        l.finish(t1, true);
        assert_eq!(l.timers(t1), (50, 30));
        assert_eq!(l.timers(t1 + Duration::from_secs(2)), (30, 30));
        assert_eq!(l.due(), Some(t1 + Duration::from_secs(5)));
        assert!(l.tick(t1 + Duration::from_secs(4)).is_none());
        assert!(is_off(l.tick(t1 + Duration::from_secs(5))));
        // OffWaitTime is cleared when OnTime runs out, as in the Matter server.
        assert_eq!(l.timers(t1 + Duration::from_secs(5)), (0, 0));
        // OnOff stays the lamp's: still on until it reports Off.
        assert_eq!(l.is_on(), Some(true));
        l.observe_on_off(false, t1 + Duration::from_secs(6));
        assert_eq!(l.is_on(), Some(false));
    }

    #[test]
    fn a_failed_on_leaves_no_timer_running() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(false, t0);
        let cmd = LightingCommand::TimedOff {
            control: 0,
            on_time: 50,
            off_wait_time: 30,
        };
        l.begin(cmd, t0, NONE).unwrap();
        l.finish(t0, false);
        assert_eq!(l.due(), None);
        assert_eq!(l.timers(t0), (0, 0));
    }

    #[test]
    fn off_wait_guards_against_timed_on_but_not_against_on() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(true, t0);
        l.begin(
            LightingCommand::TimedOff {
                control: 0,
                on_time: 10,
                off_wait_time: 100,
            },
            t0,
            NONE,
        )
        .unwrap();
        l.finish(t0, true);
        // Turned off by a wall switch or another controller: OnTime clears, the
        // guard counts.
        let t1 = t0 + Duration::from_millis(500);
        l.observe_on_off(false, t1);
        assert_eq!(l.timers(t1), (0, 100));
        assert_eq!(l.timers(t1 + Duration::from_secs(4)), (0, 60));
        // During the guard, OnWithTimedOff only shortens the guard.
        let t2 = t1 + Duration::from_secs(4);
        let plan = l
            .begin(
                LightingCommand::TimedOff {
                    control: 0,
                    on_time: 10,
                    off_wait_time: 20,
                },
                t2,
                NONE,
            )
            .unwrap();
        assert!(plan.actions.is_empty());
        assert_eq!(l.timers(t2), (0, 20));
        // A plain On ends the guard (OnTime is zero) and leaves no timer.
        l.observe_on_off(true, t2 + Duration::from_secs(1));
        assert_eq!(l.timers(t2 + Duration::from_secs(1)), (0, 0));
        assert_eq!(l.due(), None);
        // AcceptOnlyWhenOn while off is discarded.
        l.observe_on_off(false, t2 + Duration::from_secs(2));
        let plan = l
            .begin(
                LightingCommand::TimedOff {
                    control: 1,
                    on_time: 10,
                    off_wait_time: 0,
                },
                t2 + Duration::from_secs(2),
                NONE,
            )
            .unwrap();
        assert!(plan.actions.is_empty());
    }

    #[test]
    fn timed_on_while_on_keeps_the_longer_on_time() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(true, t0);
        let timed = |on_time| LightingCommand::TimedOff {
            control: 0,
            on_time,
            off_wait_time: 0,
        };
        l.begin(timed(100), t0, NONE).unwrap();
        l.finish(t0, true);
        let t1 = t0 + Duration::from_secs(3);
        l.begin(timed(20), t1, NONE).unwrap();
        l.finish(t1, true);
        assert_eq!(l.timers(t1).0, 70);
        l.begin(timed(200), t1, NONE).unwrap();
        l.finish(t1, true);
        assert_eq!(l.timers(t1).0, 200);
    }

    #[test]
    fn global_scene_is_stored_by_off_with_effect_and_recalled_once() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(true, t0);
        let values = |cl, attr| match (cl, attr) {
            (8, 0) => Some(120),
            (0x300, 8) => Some(2),
            (0x300, 7) => Some(370),
            _ => None,
        };
        let plan = l
            .begin(
                LightingCommand::OffWithEffect {
                    effect: 0,
                    variant: 0,
                },
                t0,
                values,
            )
            .unwrap();
        assert_eq!(power(&plan), [false]);
        assert!(!l.saved().global_scene_control);
        assert_eq!(
            l.saved().scene,
            Some(Scene {
                level: Some(120),
                mireds: Some(370),
                xy: None
            })
        );
        l.observe_on_off(false, t0 + Duration::from_millis(100));
        // A second OffWithEffect does not overwrite the stored scene.
        l.begin(
            LightingCommand::OffWithEffect {
                effect: 0,
                variant: 0,
            },
            t0,
            |_, _| Some(1),
        )
        .unwrap();
        assert_eq!(l.saved().scene.unwrap().level, Some(120));
        let plan = l
            .begin(LightingCommand::RecallGlobalScene, t0, NONE)
            .unwrap();
        assert!(matches!(
            plan.actions[..],
            [
                Action::Level(120),
                Action::Color(ColorCommand::To { mireds: 370, .. }),
                Action::Power(PowerCommand::On)
            ]
        ));
        l.finish(t0, true);
        assert!(l.saved().global_scene_control);
        // With GlobalSceneControl set, the recall is discarded.
        let plan = l
            .begin(LightingCommand::RecallGlobalScene, t0, NONE)
            .unwrap();
        assert!(plan.actions.is_empty());
    }

    #[test]
    fn power_up_follows_startup_settings_from_the_state_before_the_announcement() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(false, t0);
        l.observe_level(80);
        // Null restores the previous state: an off lamp that comes on by itself
        // is turned off again; one that stayed off is left alone.
        let up = l.power_up(t0);
        assert_eq!(
            up,
            PowerUp {
                on: Some(false),
                level: Some(80),
                mireds: None
            }
        );
        assert!(matches!(
            up.actions(Some(true), Some(254), None)[..],
            [Action::Power(PowerCommand::Off)]
        ));
        assert!(up.actions(Some(false), Some(254), None).is_empty());
        // On at a fixed level.
        l.begin(LightingCommand::Startup(Some(1)), t0, NONE)
            .unwrap();
        l.set_startup_level(Some(200)).unwrap();
        let up = l.power_up(t0);
        assert!(matches!(
            up.actions(Some(true), Some(254), None)[..],
            [Action::Level(200)]
        ));
        assert!(matches!(
            up.actions(Some(false), Some(254), None)[..],
            [Action::Level(200), Action::Power(PowerCommand::On)]
        ));
        // Toggle from the previous state; minimum level is 1.
        l.begin(LightingCommand::Startup(Some(2)), t0, NONE)
            .unwrap();
        l.set_startup_level(Some(0)).unwrap();
        assert_eq!(
            l.power_up(t0),
            PowerUp {
                on: Some(true),
                level: Some(1),
                mireds: None
            }
        );
        assert!(
            l.begin(LightingCommand::Startup(Some(3)), t0, NONE)
                .is_err()
        );
        // An unknown previous state never makes the bridge guess.
        let mut fresh = light(t0);
        assert_eq!(
            fresh.power_up(t0),
            PowerUp {
                on: None,
                level: None,
                mireds: None
            }
        );
    }

    #[test]
    fn parts_the_lamp_owns_are_refused_and_left_alone() {
        let t0 = Instant::now();
        let parts = Parts {
            timers: true,
            startup: false,
            startup_level: false,
            startup_temperature: false,
        };
        let mut l = Light::new(parts, true, Saved::default(), t0, 0);
        assert!(
            l.begin(LightingCommand::Startup(Some(1)), t0, NONE)
                .is_err()
        );
        assert!(l.set_startup_level(Some(1)).is_err());
        assert_eq!(l.startup_on_off(), None);
        l.observe_on_off(true, t0);
        assert_eq!(
            l.power_up(t0),
            PowerUp {
                on: None,
                level: None,
                mireds: None
            }
        );
        let parts = Parts {
            timers: false,
            startup: true,
            startup_level: false,
            startup_temperature: false,
        };
        let mut l = Light::new(parts, true, Saved::default(), t0, 0);
        assert!(
            l.begin(LightingCommand::RecallGlobalScene, t0, NONE)
                .is_err()
        );
        assert!(l.observations(t0).is_empty());
        assert_eq!(l.startup_on_off(), Some(255));
    }

    #[test]
    fn state_survives_a_restart_and_an_expired_timer_still_turns_the_lamp_off() {
        let dir = std::env::temp_dir().join(format!("zmr-emulation-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(FILE));
        let key = || Emulation::key((0x1122334455667788, 1), None);
        let mut em = Emulation::load(&dir, [(4, key(), ALL, true)]).unwrap();
        let t0 = Instant::now();
        {
            let l = em.lights.get_mut(&4).unwrap();
            l.observe_on_off(true, t0);
            l.begin(LightingCommand::Startup(Some(0)), t0, NONE)
                .unwrap();
            l.set_startup_level(Some(42)).unwrap();
            l.begin(
                LightingCommand::TimedOff {
                    control: 0,
                    on_time: 600,
                    off_wait_time: 50,
                },
                t0,
                NONE,
            )
            .unwrap();
            l.finish(t0, true);
        }
        em.save_if_dirty().unwrap();
        let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(text.contains("1122334455667788-01"), "{text}");
        // Restart with the timer still running: it keeps counting once the lamp
        // is seen on, and the settings are back.
        let em2 = Emulation::load(&dir, [(4, key(), ALL, true)]).unwrap();
        let l = &em2.lights[&4];
        assert_eq!(l.startup_on_off(), Some(0));
        assert_eq!(l.startup_level(), Some(42));
        let (on_time, off_wait) = l.timers(Instant::now());
        assert!(
            (590..=600).contains(&on_time) && off_wait == 50,
            "{on_time}"
        );
        // A timer that ran out while the bridge was stopped.
        let mut file: File = serde_json::from_str(&text).unwrap();
        let saved = file.endpoints.get_mut("1122334455667788-01").unwrap();
        saved.timers.zero_unix_ms = Some(1);
        std::fs::write(dir.join(FILE), serde_json::to_vec(&file).unwrap()).unwrap();
        let mut em3 = Emulation::load(&dir, [(4, key(), ALL, true)]).unwrap();
        let l = em3.lights.get_mut(&4).unwrap();
        assert!(is_off(l.observe_on_off(true, Instant::now())));
        // Owed only once, and not when the lamp is already off.
        assert!(
            l.observe_on_off(true, Instant::now() + Duration::from_secs(1))
                .is_none()
        );
        let mut em4 = Emulation::load(&dir, [(4, key(), ALL, true)]).unwrap();
        let l = em4.lights.get_mut(&4).unwrap();
        assert!(l.observe_on_off(false, Instant::now()).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn observations_show_counting_timers_and_global_scene_control() {
        let t0 = Instant::now();
        let mut l = light(t0);
        l.observe_on_off(true, t0);
        l.begin(LightingCommand::OnTime(30), t0, NONE).unwrap();
        // A written OnTime does not count until a timed command starts the timer.
        assert_eq!(l.due(), None);
        let values: Vec<_> = l
            .observations(t0 + Duration::from_secs(1))
            .into_iter()
            .map(|o| (o.attr, o.value))
            .collect();
        assert_eq!(
            values,
            [(0x4000, Some(1)), (0x4001, Some(30)), (0x4002, Some(0))]
        );
    }

    #[test]
    fn identify_effects_map_to_timed_identify() {
        assert_eq!(identify_seconds(0), Some(1));
        assert_eq!(identify_seconds(1), Some(15));
        assert_eq!(identify_seconds(0xff), Some(0));
        assert_eq!(identify_seconds(0xfe), None);
        assert_eq!(identify_seconds(3), None);
    }

    #[test]
    fn startup_colour_temperature_is_applied_only_to_a_lit_lamp_and_published() {
        let t0 = Instant::now();
        let parts = Parts {
            timers: false,
            startup: false,
            startup_level: false,
            startup_temperature: true,
        };
        let mut l = Light::new(parts, true, Saved::default(), t0, 0);
        // Null: the previous colour temperature.
        l.observe_mireds(250);
        let up = l.power_up(t0);
        assert_eq!(up.mireds, Some(250));
        assert!(matches!(
            up.actions(Some(true), None, Some(153))[..],
            [Action::Color(ColorCommand::To { mireds: 250, .. })]
        ));
        assert!(up.actions(Some(true), None, Some(250)).is_empty());
        assert!(up.actions(Some(false), None, Some(153)).is_empty());
        let null: Vec<_> = l
            .observations(t0)
            .iter()
            .map(|o| (o.cluster, o.attr, o.value))
            .collect();
        assert_eq!(null, [(0x300, 0x4010, Some(0xffff))]);
        // A fixed value within the light's range.
        assert!(l.set_startup_mireds(Some(500), (153, 370)).is_err());
        l.set_startup_mireds(Some(370), (153, 370)).unwrap();
        assert_eq!(l.power_up(t0).mireds, Some(370));
        assert_eq!(l.observations(t0)[0].value, Some(370));
        // A lamp that has its own setting keeps it.
        let mut own = light(t0);
        assert!(own.set_startup_mireds(Some(200), (153, 370)).is_err());
        own.observe_mireds(200);
        assert_eq!(own.power_up(t0).mireds, None);
    }
}
