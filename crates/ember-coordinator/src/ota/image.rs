//! Zigbee Cluster Library R8 §§11.4–11.5. All integers are little endian.
use crate::store::open_regular;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read,
    path::{Component, Path},
};

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    images: Vec<Entry>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    file: String,
    source: String,
    sha256: String,
    /// The indexes that listed the image, for the record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    listed_by: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Key {
    pub manufacturer: u16,
    pub image_type: u16,
    pub version: u32,
}

pub(super) struct Image {
    pub bytes: Vec<u8>,
    pub key: Key,
    pub hardware: Option<(u16, u16)>,
    pub destination: Option<u64>,
    pub digest: String,
}

impl Image {
    pub fn parse(bytes: Vec<u8>, digest: String) -> Result<Self> {
        ensure!(bytes.len() >= 56, "truncated OTA header");
        let word = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
        let long = |i: usize| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
        ensure!(
            long(0) == 0x0beef11e && word(4) == 0x0100,
            "unsupported OTA file header"
        );
        ensure!(
            usize::try_from(long(52))? == bytes.len(),
            "OTA total length differs from file length"
        );
        let flags = word(8);
        ensure!(flags & !7 == 0, "unknown OTA header flags");
        let header_length = 56
            + usize::from(flags & 1 != 0)
            + 8 * usize::from(flags & 2 != 0)
            + 4 * usize::from(flags & 4 != 0);
        ensure!(
            usize::from(word(6)) == header_length && bytes.len() >= header_length,
            "invalid OTA header length"
        );
        let key = Key {
            manufacturer: word(10),
            image_type: word(12),
            version: long(14),
        };
        ensure!(
            key.manufacturer != u16::MAX && key.image_type <= 0xffbf && key.version != u32::MAX,
            "expected a manufacturer firmware image"
        );
        let dest_start = 56 + usize::from(flags & 1 != 0);
        let destination = (flags & 2 != 0)
            .then(|| u64::from_le_bytes(bytes[dest_start..dest_start + 8].try_into().unwrap()));
        let hardware = (flags & 4 != 0).then(|| (word(header_length - 4), word(header_length - 2)));
        ensure!(
            hardware.is_none_or(|(min, max)| min <= max),
            "reversed OTA hardware range"
        );
        let mut elements = &bytes[header_length..];
        let mut firmware = false;
        while !elements.is_empty() {
            // Telink's packer leaves up to a block's padding after the last
            // element, too short for another. The device checks the content.
            let Some((h, tail)) = elements.split_first_chunk::<6>() else {
                break;
            };
            let id = u16::from_le_bytes([h[0], h[1]]);
            let size = usize::try_from(u32::from_le_bytes(h[2..6].try_into().unwrap()))?;
            // 0x0000 is the upgrade image. Telink devices, SONOFF's among them,
            // carry theirs in the manufacturer's own range instead.
            if (id == 0 || id >= 0xf000) && size != 0 {
                firmware = true;
            }
            elements = tail.get(size..).context("truncated OTA subelement data")?;
        }
        ensure!(firmware, "no firmware upgrade subelement");
        Ok(Self {
            bytes,
            key,
            destination,
            hardware,
            digest,
        })
    }
}

fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = open_regular(path, File::options().read(true))?;
    ensure!(
        file.metadata()?.len() <= limit as u64,
        "file exceeds catalogue memory budget"
    );
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "file exceeds catalogue memory budget");
    Ok(bytes)
}

fn manifest(path: &Path) -> Result<Manifest> {
    Ok(serde_json::from_slice(&read(path, 4 * 1024 * 1024)?)?)
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut hex, byte| {
        write!(&mut hex, "{byte:02x}").expect("writing to String");
        hex
    })
}

/// The OTA file inside `bytes`, which some publishers wrap or pad: from its
/// magic number, as long as its own header says.
pub(super) fn unwrap(bytes: &[u8]) -> Result<&[u8]> {
    let start = bytes
        .windows(4)
        .position(|w| w == 0x0beef11e_u32.to_le_bytes())
        .context("not a Zigbee OTA file")?;
    let file = &bytes[start..];
    let length = file.get(52..56).context("truncated OTA header")?;
    let length = usize::try_from(u32::from_le_bytes(length.try_into().unwrap()))?;
    file.get(..length).context("the OTA file is shorter than its header says")
}

/// Add an image to the catalogue at `path`, creating it if needed. The same
/// image under the same ID is left as it is; another one is refused.
pub(super) fn add(path: &Path, id: &str, bytes: &[u8], source: &str, listed_by: Vec<String>) -> Result<Image> {
    let dir = path.parent().context("catalogue directory")?;
    let digest = sha256(bytes);
    let image = Image::parse(bytes.to_vec(), digest.clone())?;
    let mut all = match path.try_exists()? {
        true => manifest(path)?,
        false => Manifest::default(),
    };
    if let Some(old) = all.images.iter().find(|e| e.id == id) {
        ensure!(old.sha256.eq_ignore_ascii_case(&digest), "{id} is already here with other content (sha256 {})", old.sha256);
        return Ok(image);
    }
    let entry = Entry { id: id.to_owned(), file: id.to_owned(), source: source.to_owned(), sha256: digest, listed_by };
    entry.check()?;
    ensure!(dir.join(id) != path, "the image has the catalogue's own name");
    all.images.push(entry);
    let save = |name: &Path, bytes: &[u8]| -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(tmp.as_file_mut(), bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(name)?;
        Ok(())
    };
    // The image first: the catalogue never names a file that is not there.
    save(&dir.join(id), bytes)?;
    save(path, &serde_json::to_vec_pretty(&all)?)?;
    File::open(dir)?.sync_all()?;
    Ok(image)
}

/// One image of the catalogue at `path`.
pub(super) fn one(path: &Path, id: &str) -> Result<Image> {
    let entry = manifest(path)?.images.into_iter().find(|e| e.id == id);
    entry.with_context(|| format!("no image {id} in {}", path.display()))?.open(path, 128 * 1024 * 1024)
}

/// Loaded bytes are pinned in memory. A replaced on-disk image cannot affect
/// a download already in progress.
pub(super) fn load(path: &Path) -> Result<BTreeMap<String, Image>> {
    let entries = manifest(path)?;
    let mut images = BTreeMap::new();
    let mut budget = 128 * 1024 * 1024;
    for e in entries.images {
        ensure!(
            !e.id.is_empty() && !images.contains_key(&e.id),
            "empty or duplicate catalogue ID"
        );
        let image = e.open(path, budget)?;
        budget -= image.bytes.len();
        images.insert(e.id, image);
    }
    Ok(images)
}

impl Entry {
    fn check(&self) -> Result<()> {
        ensure!(
            self.source.starts_with("file:/")
                || self
                    .source
                    .strip_prefix("https://")
                    .and_then(|rest| rest.split('/').next())
                    .is_some_and(|host| !host.is_empty() && !host.contains('@')),
            "expected publisher HTTPS URL"
        );
        ensure!(
            matches!(
                (
                    Path::new(&self.file).components().next(),
                    Path::new(&self.file).components().count()
                ),
                (Some(Component::Normal(_)), 1)
            ),
            "image file must be a local catalogue basename"
        );
        ensure!(
            self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid catalogue SHA-256"
        );
        Ok(())
    }
    fn open(&self, catalogue: &Path, budget: usize) -> Result<Image> {
        self.check()?;
        let dir = catalogue.parent().context("manifest directory")?;
        let bytes = read(&dir.join(&self.file), budget).with_context(|| format!("read image {}", self.id))?;
        let digest = sha256(&bytes);
        ensure!(digest.eq_ignore_ascii_case(&self.sha256), "checksum mismatch for {}", self.id);
        Image::parse(bytes, digest)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A file of `elements`, then `rest`.
    pub(crate) fn file(elements: &[(u16, &[u8])], rest: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, data) in elements {
            body.extend(id.to_le_bytes());
            body.extend((data.len() as u32).to_le_bytes());
            body.extend(*data);
        }
        body.extend(rest);
        let mut out = 0x0beef11e_u32.to_le_bytes().to_vec();
        for word in [0x100_u16, 56, 0, 4742, 11] {
            out.extend(word.to_le_bytes());
        }
        out.extend(0x2103_u32.to_le_bytes());
        out.extend(2_u16.to_le_bytes());
        out.extend([0; 32]);
        out.extend((56 + body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    #[test]
    fn a_telink_image_is_read_and_one_without_firmware_is_not() {
        let parse = |bytes| Image::parse(bytes, String::new());
        // As SONOFF's S60 file: the manufacturer's element and two spare bytes.
        let image = parse(file(&[(0xf000, &[1; 40])], &[0, 0])).unwrap();
        assert_eq!((image.key.manufacturer, image.key.image_type, image.key.version), (4742, 11, 0x2103));
        assert!(parse(file(&[(0, &[1; 40]), (0xffbf, &[2; 8])], &[])).is_ok());
        assert!(parse(file(&[(2, &[1; 40])], &[])).is_err(), "a certificate is not firmware");
        let mut cut = file(&[(0, &[1; 40])], &[]);
        cut.truncate(80);
        cut[52..56].copy_from_slice(&80_u32.to_le_bytes());
        assert!(parse(cut).is_err(), "the element runs past the end");
    }

    #[test]
    fn a_wrapped_file_is_unwrapped_and_kept_with_its_origin() {
        let bytes = file(&[(0, &[7; 40])], &[]);
        let wrapped = [b"signed".as_slice(), &bytes, b"tail"].concat();
        assert_eq!(unwrap(&wrapped).unwrap(), bytes);
        assert!(unwrap(&wrapped[..80]).is_err() && unwrap(b"<html>").is_err());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalogue.json");
        let url = "https://example.invalid/a.ota";
        add(&path, "a.ota", &bytes, url, vec!["Example".into()]).unwrap();
        add(&path, "a.ota", &bytes, url, vec![]).unwrap();
        assert_eq!(one(&path, "a.ota").unwrap().bytes, bytes);
        assert_eq!(load(&path).unwrap().len(), 1);
        assert!(add(&path, "a.ota", &file(&[(0, &[8; 40])], &[]), url, vec![]).is_err(), "other content");
        assert!(add(&path, "../b.ota", &bytes, url, vec![]).is_err() && add(&path, "b", &bytes, "http://x/", vec![]).is_err());
        std::fs::write(dir.path().join("a.ota"), b"changed").unwrap();
        assert!(one(&path, "a.ota").is_err());
    }
}
