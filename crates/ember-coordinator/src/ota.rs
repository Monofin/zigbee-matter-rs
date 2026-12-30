//! Zigbee R8 OTA upgrade server for administrator-selected publisher images.
//! A catalogue entry is eligible only after a client reports its own identity
//! and running version. A local schedule separately authorizes one IEEE address.
//!
//! Configure a trusted local JSON manifest with an `images` array. Each
//! entry has `id`, `file` (a basename alongside the manifest), `source`
//! (the publisher HTTPS URL) and `sha256` (the expected full-file digest).
//! The administrator obtains that digest from a trusted source. The server
//! checks integrity; the client retains its normal image/signature validation.
//! The in-memory catalogue accepts 128 MiB of unmodified file contents.
//!
//! When persistence is enabled, unexpired schedules are bound to the image
//! digest. Queries and transfers restart with fresh peer evidence. A client
//! success consumes the schedule and leaves a receipt for duplicate Upgrade
//! End requests. Only a later device version report establishes installation.
mod image;
pub mod live;
use crate::store::open_regular;
use anyhow::{Context, Result, ensure};
use image::{Image, Key};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) const NO_IMAGE: u8 = 0x98;
pub(crate) const MALFORMED: u8 = 0x80;

/// The expiry of an approval that lasts until it is used or withdrawn.
const UNTIL_WITHDRAWN: u64 = u64::MAX;

#[derive(Clone, Copy)]
struct Query {
    endpoint: u8,
    key: Key,
    hardware: Option<u16>,
}

impl Query {
    fn matches(self, ieee: u64, image: &Image) -> bool {
        image.key.version > self.key.version && self.same_product(ieee, image)
    }
    fn same_product(self, ieee: u64, image: &Image) -> bool {
        image.key.manufacturer == self.key.manufacturer
            && image.key.image_type == self.key.image_type
            && image.destination.is_none_or(|dest| dest == ieee)
            && image
                .hardware
                .is_none_or(|(min, max)| self.hardware.is_some_and(|hw| (min..=max).contains(&hw)))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    id: String,
    digest: String,
    created: u64,
    expires: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed_endpoint: Option<u8>,
}
impl Schedule {
    fn active(&self, now: u64) -> bool {
        (self.created..self.expires).contains(&now)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    schedules: BTreeMap<u64, Schedule>,
}

#[derive(Default)]
pub struct Server {
    images: BTreeMap<String, Image>,
    schedules: BTreeMap<u64, Schedule>,
    offered: BTreeMap<u64, u8>,
    directory: Option<PathBuf>,
    uncertain: bool,
    /// The operators following devices, and how far each transfer has come.
    watchers: BTreeMap<u64, Vec<live::Watcher>>,
    percent: BTreeMap<u64, u8>,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

impl Server {
    /// Trust comes from the local manifest, including its independently
    /// obtained publisher digest. Loading never downloads or modifies an image.
    pub fn load(manifest: &Path) -> Result<Self> {
        Ok(Self {
            images: image::load(manifest)?,
            ..Self::default()
        })
    }

    pub fn images(&self) -> impl Iterator<Item = &str> {
        self.images.keys().map(String::as_str)
    }

    /// Call once at startup under exclusive ownership of this state directory.
    /// In-flight transfers require a new compatible query after process restart.
    pub fn persist_in(&mut self, directory: &Path) -> Result<()> {
        ensure!(
            self.directory.is_none() && self.schedules.is_empty(),
            "OTA persistence requires a fresh server"
        );
        let path = directory.join("ota-schedules.json");
        let mut saved = match open_regular(&path, File::options().read(true)) {
            Ok(file) => {
                let snapshot: Snapshot = serde_json::from_reader(io::BufReader::new(file))?;
                ensure!(snapshot.version == 1, "unsupported OTA state version");
                snapshot.schedules
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e.into()),
        };
        let time = now()?;
        let before = saved.len();
        // Images approved on a running bridge come from its own library. One
        // that cannot be read loses its approval; the bridge starts all the same.
        for (ieee, s) in &saved {
            if s.active(time) && !self.images.contains_key(&s.id) {
                match image::one(&live::library(directory), &s.id) {
                    Ok(image) => {
                        self.images.insert(s.id.clone(), image);
                    }
                    Err(e) => eprintln!("Firmware: the approval of {} for {ieee:016x} is withdrawn: {e:#}", s.id),
                }
            }
        }
        saved.retain(|_, s| {
            s.active(time) && self.images.get(&s.id).is_some_and(|i| i.digest == s.digest)
        });
        self.directory = Some(directory.to_owned());
        // Flush removed authorizations so reintroducing an old catalogue cannot
        // resurrect a schedule rejected on an intervening restart.
        if saved.len() != before {
            self.commit(saved)
        } else {
            self.schedules = saved;
            Ok(())
        }
    }

    fn commit(&mut self, next: BTreeMap<u64, Schedule>) -> Result<()> {
        ensure!(
            !self.uncertain,
            "OTA authorization durability uncertain; reopen state"
        );
        if let Some(dir) = &self.directory {
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            let snapshot = Snapshot {
                version: 1,
                schedules: next,
            };
            serde_json::to_writer(tmp.as_file_mut(), &snapshot)?;
            tmp.as_file().sync_all()?;
            tmp.persist(dir.join("ota-schedules.json"))?;
            if let Err(error) = File::open(dir).and_then(|f| f.sync_all()) {
                self.schedules.clear();
                self.offered.clear();
                self.uncertain = true;
                return Err(error).context("syncing OTA authorization directory");
            }
            self.schedules = snapshot.schedules;
        } else {
            self.schedules = next;
        }
        Ok(())
    }

    pub fn scheduled(&self, ieee: u64) -> bool {
        self.schedules.contains_key(&ieee)
    }

    pub(crate) fn is_transferring(&self, ieee: u64) -> bool {
        self.offered.contains_key(&ieee)
    }

    /// Approve exactly one image. Its complete compatibility is checked against
    /// a fresh query from the device before any block is returned.
    pub fn schedule(&mut self, ieee: u64, id: &str, ttl: Duration) -> Result<()> {
        ensure!(ieee != 0 && ieee != u64::MAX, "invalid OTA destination");
        let image = self.images.get(id).context("unknown OTA image")?;
        ensure!(
            image.destination.is_none_or(|dest| dest == ieee),
            "image is bound to a different device"
        );
        let created = now()?;
        ensure!(ttl.as_secs() > 0, "schedule must last at least one second");
        let expires = created
            .checked_add(ttl.as_secs())
            .context("OTA schedule expiry out of range")?;
        self.approve(ieee, id, created, expires)
    }

    fn approve(&mut self, ieee: u64, id: &str, created: u64, expires: u64) -> Result<()> {
        let image = self.images.get(id).context("unknown OTA image")?;
        let mut next = self.schedules.clone();
        next.retain(|_, s| s.active(created));
        next.insert(
            ieee,
            Schedule {
                id: id.to_owned(),
                digest: image.digest.clone(),
                created,
                expires,
                completed_endpoint: None,
            },
        );
        self.commit(next)?;
        self.retire_transfer(ieee);
        Ok(())
    }

    pub fn cancel(&mut self, ieee: u64) -> Result<bool> {
        let mut next = self.schedules.clone();
        let removed = next.remove(&ieee).is_some();
        if removed {
            self.commit(next)?;
        }
        self.retire_transfer(ieee);
        Ok(removed)
    }
    pub(crate) fn retire_transfer(&mut self, ieee: u64) {
        self.offered.remove(&ieee);
        self.percent.remove(&ieee);
    }

    fn authorized(&self, ieee: u64, time: u64) -> Option<&Image> {
        let schedule = self.schedules.get(&ieee)?;
        schedule
            .active(time)
            .then(|| self.images.get(&schedule.id))
            .flatten()
    }

    fn query(&mut self, ieee: u64, query: Query, time: u64) -> Option<(Key, u32)> {
        self.retire_transfer(ieee);
        if self.schedules.get(&ieee)?.completed_endpoint.is_some() {
            return None;
        }
        let image = self
            .authorized(ieee, time)
            .filter(|image| query.matches(ieee, image))?;
        let result = (image.key, image.bytes.len() as u32);
        self.offered.insert(ieee, query.endpoint);
        Some(result)
    }

    fn offered_image(&self, ieee: u64, endpoint: u8, key: Key, time: u64) -> Option<&Image> {
        if self.offered.get(&ieee) != Some(&endpoint) {
            return None;
        }
        self.authorized(ieee, time).filter(|image| image.key == key)
    }
}

mod service;
use zigbee_services::ota::Response;

#[cfg(test)]
mod service_tests {
    use super::*;
    use zigbee_zcl::cluster::Ota;

    const MANUFACTURER: u16 = 4742;

    /// The size offered for a query from a device of hardware 16.
    pub fn query(server: &mut Server, ieee: u64, image_type: u16, version: u32) -> Option<u32> {
        let request = Ota::QueryNextImageRequest {
            field_control: 1,
            manufacturer_id: MANUFACTURER,
            image_type,
            current_file_version: version,
            hardware_version: Some(16),
        };
        match server.respond(ieee, 1, request).unwrap() {
            Response::Ota(Ota::QueryNextImageResponse { image_size, .. }) => image_size,
            _ => panic!("not an answer to a query"),
        }
    }
    pub fn block(server: &mut Server, ieee: u64, offset: u32) -> Option<Vec<u8>> {
        let request = Ota::ImageBlockRequest {
            field_control: 0,
            manufacturer_id: MANUFACTURER,
            image_type: 11,
            file_version: 0x2103,
            file_offset: offset,
            max_data_size: 48,
            request_node_address: None,
            minimum_block_period: None,
        };
        match server.respond(ieee, 1, request).unwrap() {
            Response::Ota(Ota::ImageBlockResponse { image_data, .. }) => image_data.map(|d| d.0),
            _ => panic!("not a block"),
        }
    }
    pub fn end(server: &mut Server, ieee: u64, status: u8) {
        let request = Ota::UpgradeEndRequest {
            status,
            manufacturer_id: MANUFACTURER,
            image_type: 11,
            file_version: 0x2103,
        };
        server.respond(ieee, 1, request).unwrap();
    }
}
