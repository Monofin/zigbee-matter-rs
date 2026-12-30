//! Firmware updates on the running bridge: its own image library, approvals
//! made while it serves, and what a device says of itself and of a transfer.
use super::{Image, Query, Server, UNTIL_WITHDRAWN, image, now};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedSender;
use zigbee_zcl::{Direction, Frame, FrameType, Header, cluster::{Command, Ota}};

/// The Zigbee cluster and the command a device is asked with.
pub const CLUSTER: u16 = zigbee_services::ota::CLUSTER;

/// What a device's OTA client says it is and runs, in its own query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub manufacturer: u16,
    pub image_type: u16,
    pub version: u32,
    pub hardware: Option<u16>,
}

/// News of one device, as it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// It asked for its next image; `offered` is the size of the one it got.
    Asked { identity: Identity, offered: Option<u32> },
    /// It has asked for this much of the image, in per cent.
    Progress(u8),
    /// It checked the whole image, accepted it and may now restart with it.
    Accepted { version: u32 },
    /// It ended the transfer with this ZCL status; the approval is withdrawn.
    Refused { status: u8 },
    /// An operator withdrew the approval, or replaced it.
    Withdrawn,
}

pub type Watcher = UnboundedSender<Event>;

/// The catalogue of the bridge's own image library in a state directory.
pub fn library(state: &Path) -> PathBuf {
    state.join("firmware/catalogue.json")
}

/// What an image's own header says it is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    pub manufacturer: u16,
    pub image_type: u16,
    pub version: u32,
    pub hardware: Option<(u16, u16)>,
    pub size: usize,
    pub sha256: String,
}

impl Facts {
    fn of(image: &Image) -> Self {
        Self {
            manufacturer: image.key.manufacturer,
            image_type: image.key.image_type,
            version: image.key.version,
            hardware: image.hardware,
            size: image.bytes.len(),
            sha256: image.digest.clone(),
        }
    }
}

/// What the library image `id` is for.
pub fn facts(state: &Path, id: &str) -> Result<Facts> {
    image::one(&library(state), id).map(|image| Facts::of(&image))
}

/// The Zigbee OTA file in a downloaded one, and what it is for.
pub fn read(download: &[u8]) -> Result<(&[u8], Facts)> {
    let file = image::unwrap(download)?;
    Ok((file, Facts::of(&Image::parse(file.to_vec(), image::sha256(file))?)))
}

/// Keep an image `read` returned in the library under `id`.
pub fn keep(state: &Path, id: &str, file: &[u8], source: &str, listed_by: Vec<String>) -> Result<()> {
    let path = library(state);
    let dir = path.parent().expect("a file name");
    if !dir.try_exists()? {
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(dir)?;
    }
    image::add(&path, id, file, source, listed_by).map(drop)
}

/// Image Notify to one device: it answers with its Query Next Image Request
/// (ZCL R8 11.13.3). The sender fills in the sequence number.
pub fn notify() -> Result<Vec<u8>> {
    let command = Command::Ota(Ota::ImageNotify {
        payload_type: 0,
        query_jitter: 100,
        manufacturer_id: None,
        image_type: None,
        new_file_version: None,
    });
    let mut wire = Vec::new();
    Frame {
        header: Header {
            frame_type: FrameType::ClusterSpecific,
            manufacturer: None,
            direction: Direction::ServerToClient,
            // A device that does not know the command is to say so.
            disable_default_response: false,
            sequence: 0,
            command_id: command.key().command,
        },
        payload: &command.encode()?,
    }
    .encode_into(&mut wire);
    Ok(wire)
}

impl Server {
    /// Follow what `ieee` does until the receiver is dropped.
    pub fn watch(&mut self, ieee: u64, watcher: Watcher) {
        self.watchers.entry(ieee).or_default().push(watcher);
    }
    pub(crate) fn watched(&self, ieee: u64) -> bool {
        self.watchers.get(&ieee).is_some_and(|all| all.iter().any(|w| !w.is_closed()))
    }
    fn tell(&mut self, ieee: u64, event: Event) {
        if let Some(all) = self.watchers.get_mut(&ieee) {
            all.retain(|w| w.send(event.clone()).is_ok());
            if all.is_empty() {
                self.watchers.remove(&ieee);
            }
        }
    }

    /// Approve one library image for one device until it has taken it or the
    /// approval is withdrawn. The device's own query decides whether it fits.
    pub fn approve_from_library(&mut self, ieee: u64, id: &str) -> Result<Facts> {
        let state = self.directory.clone().context("the firmware server keeps no state")?;
        ensure!(!self.is_transferring(ieee), "the device is taking an image now; cancel that first");
        if !self.images.contains_key(id) {
            self.images.insert(id.to_owned(), image::one(&library(&state), id)?);
        }
        self.approve(ieee, id, now()?, UNTIL_WITHDRAWN)?;
        Ok(Facts::of(&self.images[id]))
    }

    /// Withdraw the approval of `ieee`. A transfer ends at its next block.
    pub fn withdraw(&mut self, ieee: u64) -> Result<bool> {
        let removed = self.cancel(ieee)?;
        if removed {
            eprintln!("Firmware: the approval for {ieee:016x} is withdrawn");
            self.tell(ieee, Event::Withdrawn);
        }
        Ok(removed)
    }

    /// Every approval not used up yet: device, image and progress.
    pub fn approvals(&self) -> impl Iterator<Item = (u64, &str, Option<u8>)> {
        self.schedules
            .iter()
            .filter(|(_, s)| s.completed_endpoint.is_none())
            .map(|(&ieee, s)| (ieee, s.id.as_str(), self.offered.get(&ieee).map(|_| self.percent.get(&ieee).copied().unwrap_or(0))))
    }

    pub(super) fn queried(&mut self, ieee: u64, query: Query, offered: Option<u32>) {
        let identity = Identity {
            manufacturer: query.key.manufacturer,
            image_type: query.key.image_type,
            version: query.key.version,
            hardware: query.hardware,
        };
        if let Some(size) = offered {
            eprintln!("Firmware: {ieee:016x} runs {:#010x} and is offered {size} bytes", identity.version);
        }
        self.tell(ieee, Event::Asked { identity, offered });
    }

    /// `done` of `total` bytes have been asked for.
    pub(super) fn sent(&mut self, ieee: u64, done: usize, total: usize) {
        let percent = u8::try_from(done * 100 / total).unwrap_or(100);
        let last = self.percent.insert(ieee, percent);
        if last.map(|p| p / 5) != Some(percent / 5) {
            self.tell(ieee, Event::Progress(percent));
        }
    }

    pub(super) fn finished(&mut self, ieee: u64, status: u8, version: u32) {
        if status == 0 {
            eprintln!("Firmware: {ieee:016x} accepted version {version:#010x} and may restart with it");
            self.tell(ieee, Event::Accepted { version });
        } else {
            eprintln!("Firmware: {ieee:016x} refused version {version:#010x} with ZCL status {status:#04x}; its approval is withdrawn");
            self.tell(ieee, Event::Refused { status });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{image::tests::file, *};
    use crate::ota::service_tests::*;

    const PLUG: u64 = 0xa4c1380000000001;

    #[test]
    fn a_device_is_followed_from_its_query_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = file(&[(0xf000, &[5; 640])], &[0, 0]);
        let (inner, facts) = read(&bytes).unwrap();
        assert_eq!((facts.manufacturer, facts.image_type, facts.version, facts.hardware), (4742, 11, 0x2103, None));
        keep(dir.path(), "plug.ota", inner, "https://example.invalid/plug.ota", vec![]).unwrap();

        let mut server = Server::default();
        server.persist_in(dir.path()).unwrap();
        let (tx, mut news) = tokio::sync::mpsc::unbounded_channel();
        server.watch(PLUG, tx);
        assert_eq!(query(&mut server, PLUG, 11, 0x1002), None, "nothing is approved");
        let identity = Identity { manufacturer: 4742, image_type: 11, version: 0x1002, hardware: Some(16) };
        assert_eq!(news.try_recv(), Ok(Event::Asked { identity, offered: None }));

        assert!(server.approve_from_library(PLUG, "other.ota").is_err());
        assert_eq!(server.approve_from_library(PLUG, "plug.ota").unwrap(), facts);
        assert_eq!(query(&mut server, PLUG, 12, 0x1002), None, "another product");
        assert_eq!(query(&mut server, PLUG, 11, 0x1002), Some(bytes.len() as u32));
        assert_eq!(server.approvals().collect::<Vec<_>>(), [(PLUG, "plug.ota", Some(0))]);
        assert!(server.withdraw(PLUG).unwrap() && !server.withdraw(PLUG).unwrap());
        assert_eq!(block(&mut server, PLUG, 0), None);
        server.approve_from_library(PLUG, "plug.ota").unwrap();

        // The approval outlives a restart, and with it the image.
        let mut server = Server::default();
        server.persist_in(dir.path()).unwrap();
        let (tx, mut news) = tokio::sync::mpsc::unbounded_channel();
        server.watch(PLUG, tx);
        assert_eq!(query(&mut server, PLUG, 11, 0x1002), Some(bytes.len() as u32));
        assert!(server.approve_from_library(PLUG, "plug.ota").is_err(), "it is taking the image");
        let mut got = Vec::new();
        while got.len() < bytes.len() {
            got.extend(block(&mut server, PLUG, got.len() as u32).unwrap());
        }
        assert_eq!(got, bytes);
        end(&mut server, PLUG, 0);
        let all: Vec<_> = std::iter::from_fn(|| news.try_recv().ok()).collect();
        assert!(matches!(all[0], Event::Asked { offered: Some(_), .. }));
        assert_eq!(all[all.len() - 2..], [Event::Progress(100), Event::Accepted { version: 0x2103 }]);
        assert!(all.len() < 25, "a line for every five per cent: {all:?}");
        assert_eq!(server.approvals().count(), 0);
        assert_eq!(query(&mut server, PLUG, 11, 0x1002), None, "one approval, one update");
    }

    #[test]
    fn a_refused_image_loses_its_approval() {
        let dir = tempfile::tempdir().unwrap();
        keep(dir.path(), "plug.ota", &file(&[(0, &[5; 64])], &[]), "https://example.invalid/plug.ota", vec![]).unwrap();
        let mut server = Server::default();
        server.persist_in(dir.path()).unwrap();
        server.approve_from_library(PLUG, "plug.ota").unwrap();
        let (tx, mut news) = tokio::sync::mpsc::unbounded_channel();
        server.watch(PLUG, tx);
        query(&mut server, PLUG, 11, 0x1002).unwrap();
        end(&mut server, PLUG, 0x96);
        assert_eq!(std::iter::from_fn(|| news.try_recv().ok()).last(), Some(Event::Refused { status: 0x96 }));
        assert_eq!(query(&mut server, PLUG, 11, 0x1002), None);
        // An operator who has gone is forgotten; the transfer does not mind.
        drop(news);
        query(&mut server, PLUG, 11, 0x1002);
        assert!(!server.watched(PLUG));
        // A library image that has gone withdraws its approval at the start.
        server.approve_from_library(PLUG, "plug.ota").unwrap();
        std::fs::remove_file(dir.path().join("firmware/plug.ota")).unwrap();
        let mut server = Server::default();
        server.persist_in(dir.path()).unwrap();
        assert!(!server.scheduled(PLUG));
    }

    #[test]
    fn the_nudge_is_a_unicast_image_notify() {
        // Cluster-specific, server to client, default response wanted; jitter only.
        assert_eq!(notify().unwrap(), [0x09, 0, 0, 0, 100]);
    }
}
