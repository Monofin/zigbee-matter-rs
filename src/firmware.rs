//! `zigbee-matter --firmware`: find, download and install device firmware.
//!
//! The command does the looking up and downloading; the running bridge never
//! goes to the Internet. It asks the device what it is and runs, serves it the
//! one image an operator approved for it, and says how that goes. The device
//! has the last word: it checks the whole image before it uses it.
use crate::controls::{Handed, Link};
use crate::pipeline::Pipelined;
use anyhow::{Context, Result, bail, ensure};
use ember_coordinator::ota::{
    Server,
    live::{self, Event, Identity},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use sha3::Digest as _;
use std::path::Path;

/// One index of firmware images.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    name: String,
    /// An `https://` address, or the path of a local index file.
    url: String,
    format: Format,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Format {
    /// The Zigbee2MQTT collection's `index.json`, which others publish too.
    Zigbee2mqtt,
    /// IKEA's list for its DIRIGERA hub, under IKEA's own certificate.
    Ikea,
}

/// The collections looked at unless the manifest's `firmware_sources` says otherwise.
fn default_sources() -> Vec<Source> {
    [
        ("Zigbee2MQTT", "https://raw.githubusercontent.com/Koenkk/zigbee-OTA/master/index.json", Format::Zigbee2mqtt),
        ("ZHA", "https://raw.githubusercontent.com/zigpy/zigpy-ota/release/files/stable/z2m_v1_ota.json", Format::Zigbee2mqtt),
        ("IKEA", "https://fw.ota.homesmart.ikea.com/check/update/prod", Format::Ikea),
    ]
    .map(|(name, url, format)| Source { name: name.into(), url: url.into(), format })
    .into()
}

/// The root of IKEA's own certificates, which no public list carries. It is
/// the one `fw.ota.homesmart.ikea.com` presents and zigpy ships.
const IKEA_ROOT: &str = include_str!("ikea-root.pem");
const IKEA: u16 = 4476;

const MAX_INDEX: u64 = 32 << 20;
/// As the bridge's budget for images.
const MAX_IMAGE: u64 = 128 << 20;

pub fn check(sources: &[Source]) -> Result<()> {
    for s in sources {
        ensure!(!s.name.is_empty() && sources.iter().filter(|o| o.name == s.name).count() == 1, "firmware sources need names of their own");
        ensure!(s.url.starts_with("https://") || Path::new(&s.url).is_absolute(), "firmware source {}: expected an https:// address or an absolute path", s.name);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Digest {
    Sha512(String),
    Sha3(String),
}

impl Digest {
    fn verify(&self, bytes: &[u8]) -> Result<()> {
        let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let (name, listed, found) = match self {
            Digest::Sha512(d) => ("SHA-512", d, hex(&sha2::Sha512::digest(bytes))),
            Digest::Sha3(d) => ("SHA3-256", d, hex(&sha3::Sha3_256::digest(bytes))),
        };
        ensure!(listed.eq_ignore_ascii_case(&found), "the file's {name} is {found}, and the index says {listed}");
        Ok(())
    }
}

/// An image as an index lists it.
#[derive(Clone, Debug)]
struct Listing {
    source: String,
    url: String,
    manufacturer: u16,
    image_type: u16,
    version: u32,
    digest: Digest,
    model: Option<String>,
    makers: Vec<String>,
    /// Running versions, and hardware versions, it is meant for.
    versions: (Option<u32>, Option<u32>),
    hardware: (Option<u16>, Option<u16>),
    notes: Option<String>,
}

/// The device, as the bridge describes it.
#[derive(Debug, Deserialize, Serialize)]
struct Device {
    ieee: String,
    maker: String,
    model: String,
    manufacturer: u16,
    image_type: u16,
    version: u32,
    hardware: Option<u16>,
}

impl Listing {
    /// Why the image is not an update for `d`, if it is not.
    fn misfit(&self, d: &Device) -> Option<String> {
        let within = |v: u32, (min, max): (Option<u32>, Option<u32>)| min.is_none_or(|m| v >= m) && max.is_none_or(|m| v <= m);
        let hardware = (self.hardware.0.map(u32::from), self.hardware.1.map(u32::from));
        if self.model.as_ref().is_some_and(|m| *m != d.model) {
            Some(format!("for model {}", self.model.as_deref().unwrap_or_default()))
        } else if !self.makers.is_empty() && !self.makers.contains(&d.maker) {
            Some(format!("for {}", self.makers.join(", ")))
        } else if hardware != (None, None) && !d.hardware.is_some_and(|h| within(h.into(), hardware)) {
            Some(format!("for hardware {} to {}", bound(hardware.0), bound(hardware.1)))
        } else if !within(d.version, self.versions) {
            Some(format!("for devices running {} to {}", bound(self.versions.0), bound(self.versions.1)))
        } else if self.version <= d.version {
            Some("not newer".into())
        } else {
            None
        }
    }
}

fn bound(v: Option<u32>) -> String {
    v.map_or("any".into(), |v| v.to_string())
}

/// The images `text`, an index of `source`, lists for this kind of device.
fn listings(source: &Source, text: &[u8], d: &Device) -> Result<Vec<Listing>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        url: String,
        manufacturer_code: u16,
        image_type: u16,
        file_version: u32,
        sha512: String,
        model_id: Option<String>,
        #[serde(default)]
        manufacturer_name: Vec<String>,
        min_file_version: Option<u32>,
        max_file_version: Option<u32>,
        hardware_version_min: Option<u16>,
        hardware_version_max: Option<u16>,
        release_notes: Option<String>,
    }
    #[derive(Deserialize)]
    struct IkeaRow {
        fw_image_type: u16,
        fw_binary_url: String,
        fw_sha3_256: String,
    }
    // One row in another shape is no reason to miss the rest: a row that
    // names this device's image type and cannot be read is said to be there.
    let rows: Vec<Json> = serde_json::from_slice(text).context("not a firmware index")?;
    let mut out = Vec::new();
    for row in rows {
        match source.format {
            Format::Zigbee2mqtt => {
                if row["manufacturerCode"] != json!(d.manufacturer) || row["imageType"] != json!(d.image_type) {
                    continue;
                }
                let r: Row = match serde_json::from_value(row) {
                    Ok(r) => r,
                    Err(e) => {
                        println!("  {}: an image for this device is listed in a way this version does not read: {e}", source.name);
                        continue;
                    }
                };
                out.push(Listing {
                    source: source.name.clone(),
                    url: r.url,
                    manufacturer: r.manufacturer_code,
                    image_type: r.image_type,
                    version: r.file_version,
                    digest: Digest::Sha512(r.sha512),
                    model: r.model_id,
                    makers: r.manufacturer_name,
                    versions: (r.min_file_version, r.max_file_version),
                    hardware: (r.hardware_version_min, r.hardware_version_max),
                    notes: r.release_notes,
                });
            }
            Format::Ikea => {
                if d.manufacturer != IKEA || row["fw_image_type"] != json!(d.image_type) {
                    continue;
                }
                let Ok(r) = serde_json::from_value::<IkeaRow>(row) else { continue };
                // The version is only in the file name: `..._v604241925_...`.
                let version = r.fw_binary_url.split('_').find_map(|w| w.strip_prefix('v')?.parse().ok());
                let Some(version) = version else {
                    println!("  {}: {} does not say its version", source.name, r.fw_binary_url);
                    continue;
                };
                out.push(Listing {
                    source: source.name.clone(),
                    url: r.fw_binary_url,
                    manufacturer: IKEA,
                    image_type: r.fw_image_type,
                    version,
                    digest: Digest::Sha3(r.fw_sha3_256),
                    model: None,
                    makers: vec![],
                    versions: (None, None),
                    hardware: (None, None),
                    notes: None,
                });
            }
        }
    }
    Ok(out)
}

/// The contents of `url`: a file for a path, otherwise a download over HTTPS.
fn get(url: &str, format: Format, limit: u64) -> Result<Vec<u8>> {
    if Path::new(url).is_absolute() {
        ensure!(std::fs::metadata(url)?.len() <= limit, "{url} is too large");
        return Ok(std::fs::read(url)?);
    }
    use ureq::tls::{Certificate, RootCerts, TlsConfig};
    // Deprecated for lacking post-quantum key exchange, which guards secrets
    // recorded today. These are public files, each checked by its digest.
    #[expect(deprecated)]
    let crypto = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = TlsConfig::builder().unversioned_rustls_crypto_provider(crypto);
    if format == Format::Ikea {
        tls = tls.root_certs(RootCerts::new_with_certs(&[Certificate::from_pem(IKEA_ROOT.as_bytes())?]));
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().https_only(true).tls_config(tls.build()).build().into();
    // Some indexes list addresses with bare spaces.
    let mut response = agent.get(url.replace(' ', "%20")).call()?;
    Ok(response.body_mut().with_config().limit(limit).read_to_vec()?)
}

/// `check`: what the device runs, and every image listed for it.
fn look_up(dir: &Path, device: &str) -> Result<(Device, Vec<Listing>)> {
    let d = identify(dir, device)?;
    println!(
        "{} {} ({}) runs version {:#010x}; manufacturer code {}, image type {}, hardware {}",
        d.maker, d.model, d.ieee, d.version, d.manufacturer, d.image_type,
        d.hardware.map_or("not given".into(), |h| h.to_string())
    );
    #[derive(Deserialize)]
    struct Settings {
        firmware_sources: Option<Vec<Source>>,
    }
    let settings: Settings = serde_json::from_slice(&crate::read_manifest(dir)?)?;
    let sources = settings.firmware_sources.unwrap_or_else(default_sources);
    check(&sources)?;
    let mut fitting = Vec::new();
    let mut read = 0;
    for source in &sources {
        let found = match get(&source.url, source.format, MAX_INDEX).and_then(|text| listings(source, &text, &d)) {
            Ok(found) => found,
            Err(e) => {
                println!("  {}: could not be read: {e:#}", source.name);
                continue;
            }
        };
        read += 1;
        if found.is_empty() {
            println!("  {}: nothing for this device", source.name);
        }
        for l in found {
            let why = l.misfit(&d);
            println!("  {}: version {:#010x}, {}\n    {}", l.source, l.version, why.as_deref().unwrap_or("an update"), l.url);
            if why.is_none() {
                if let Some(notes) = &l.notes {
                    notes.lines().filter(|n| !n.trim().is_empty()).for_each(|n| println!("    | {n}"));
                }
                fitting.push(l);
            }
        }
    }
    ensure!(read > 0, "no firmware source could be read");
    Ok((d, fitting))
}

/// Ask the running bridge to ask the device.
fn identify(dir: &Path, device: &str) -> Result<Device> {
    let mut found = None;
    crate::pairing::firmware(dir, &json!({"op": "identify", "device": device}), |line| {
        match line.strip_prefix("DEVICE ") {
            Some(json) => {
                found = Some(serde_json::from_str(json));
                false
            }
            None => {
                println!("{line}");
                true
            }
        }
    })?;
    Ok(found.context("the bridge ended the request without an answer")??)
}

/// Download `l`, and return its OTA file once everything the index and the
/// file say of it agrees.
fn download(l: &Listing, format: Format, d: &Device) -> Result<(Vec<u8>, live::Facts)> {
    let bytes = get(&l.url, format, MAX_IMAGE)?;
    l.digest.verify(&bytes)?;
    let (file, facts) = live::read(&bytes)?;
    ensure!(
        (facts.manufacturer, facts.image_type, facts.version) == (l.manufacturer, l.image_type, l.version),
        "the file is for manufacturer code {}, image type {}, version {:#010x}, and the index says otherwise",
        facts.manufacturer, facts.image_type, facts.version
    );
    suits(&facts, d)?;
    Ok((file.to_vec(), facts))
}

/// The same comparison the bridge makes when the device asks.
fn suits(facts: &live::Facts, d: &Device) -> Result<()> {
    ensure!((facts.manufacturer, facts.image_type) == (d.manufacturer, d.image_type), "the image is for another product");
    ensure!(facts.version > d.version, "the image, version {:#010x}, is not newer than what the device runs, {:#010x}", facts.version, d.version);
    if let Some((min, max)) = facts.hardware {
        ensure!(d.hardware.is_some_and(|h| (min..=max).contains(&h)), "the image is for hardware {min} to {max}");
    }
    Ok(())
}

/// A file name of its own for the image at `url`.
fn image_id(url: &str) -> String {
    let name = url.rsplit('/').next().unwrap_or_default();
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    name.trim_start_matches('.').to_owned()
}

fn fetch(dir: &Path, device: &str, only: Option<&str>) -> Result<()> {
    let (d, mut found) = look_up(dir, device)?;
    if let Some(only) = only {
        found.retain(|l| l.source.eq_ignore_ascii_case(only));
    }
    let Some(newest) = found.iter().map(|l| l.version).max() else {
        println!("No update found.");
        return Ok(());
    };
    found.retain(|l| l.version == newest);
    let mut got: Vec<(Listing, Vec<u8>, live::Facts)> = Vec::new();
    let mut listed_by: Vec<String> = Vec::new();
    for l in found {
        // Only IKEA's list carries SHA3 digests, and only its server needs its root.
        let format = if matches!(l.digest, Digest::Sha3(_)) { Format::Ikea } else { Format::Zigbee2mqtt };
        match download(&l, format, &d) {
            Ok((file, facts)) => {
                println!("  {}: downloaded; checksum and contents agree with the index; sha256 {}", l.source, facts.sha256);
                if !listed_by.contains(&l.source) {
                    listed_by.push(l.source.clone());
                }
                got.push((l, file, facts));
            }
            Err(e) => println!("  {}: not used: {e:#}", l.source),
        }
    }
    let Some((first, file, facts)) = got.first() else { bail!("no source gave a usable image") };
    if got.iter().any(|(_, _, f)| f.sha256 != facts.sha256) {
        bail!("the sources have different files for version {newest:#010x}. Name the one to trust: --firmware fetch {device} SOURCE STATE_DIR");
    }
    let id = image_id(&first.url);
    let origin = if first.url.starts_with('/') { format!("file:{}", first.url) } else { first.url.clone() };
    live::keep(dir, &id, file, &origin, listed_by.clone())?;
    println!("READY {id}, version {newest:#010x}, {} bytes, the same file from {}", facts.size, listed_by.join(" and "));
    println!("Nothing has been sent. To install it: --firmware update {device} {id} STATE_DIR");
    Ok(())
}

fn update(dir: &Path, device: &str, image: &str) -> Result<()> {
    let facts = live::facts(dir, image)?;
    let d = identify(dir, device)?;
    suits(&facts, &d)?;
    println!("{} {} ({}) runs {:#010x}; sending {:#010x}. The update goes on if you stop watching.", d.maker, d.model, d.ieee, d.version, facts.version);
    let mut done = false;
    crate::pairing::firmware(dir, &json!({"op": "approve", "device": d.ieee, "image": image}), |line| {
        println!("{line}");
        done = line.starts_with("DONE");
        !done
    })?;
    ensure!(done, "the bridge stopped before the update ended; see --firmware status");
    Ok(())
}

pub fn cli(args: &[std::ffi::OsString]) -> Result<bool> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let print = |dir: &str, request: Json| {
        crate::pairing::firmware(Path::new(dir), &request, |line| {
            println!("{line}");
            true
        })
    };
    match args.as_slice() {
        ["--firmware", "check", device, dir] => {
            if look_up(Path::new(dir), device)?.1.is_empty() {
                println!("No update found.");
            }
        }
        ["--firmware", "fetch", device, dir] => fetch(Path::new(dir), device, None)?,
        ["--firmware", "fetch", device, source, dir] => fetch(Path::new(dir), device, Some(source))?,
        ["--firmware", "update", device, image, dir] => update(Path::new(dir), device, image)?,
        ["--firmware", "cancel", device, dir] => print(dir, json!({"op": "cancel", "device": device}))?,
        ["--firmware", "status", dir] => print(dir, json!({"op": "status"}))?,
        _ => return Ok(false),
    }
    Ok(true)
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum Ask {
    /// Have the device say what it is and runs.
    Identify { device: String },
    /// Let the device have one library image, and follow it.
    Approve { device: String, image: String },
    Cancel { device: String },
    Status,
}

/// Answer a request on the running bridge. Only the operator's own approval
/// ever makes the bridge offer an image.
pub fn answer(server: Option<&mut Server>, peers: &crate::parameters::Peers, request: crate::pairing::Request, receiver_on: &dyn Fn(u64) -> Option<bool>) {
    if let Err(e) = answer_or_fail(server, peers, &request, receiver_on) {
        request.say(format!("FAILED {e:#}"));
    }
}

fn answer_or_fail(server: Option<&mut Server>, peers: &crate::parameters::Peers, request: &crate::pairing::Request, receiver_on: &dyn Fn(u64) -> Option<bool>) -> Result<()> {
    let server = server.context("the bridge's protocol services are not running")?;
    let (device, image) = match serde_json::from_slice(&request.2).context("malformed request")? {
        Ask::Status => {
            let mut none = true;
            for (ieee, image, percent) in server.approvals() {
                none = false;
                request.say(format!("{ieee:016x} may have {image}: {}", percent.map_or("not asked for it yet".into(), |p| format!("{p}% sent"))));
            }
            if none {
                request.say("No update is approved");
            }
            return Ok(());
        }
        Ask::Cancel { device } => {
            let ieee = peers.find(&device)?.0;
            ensure!(server.withdraw(ieee)?, "no update is approved for {ieee:016x}");
            request.say("CANCELLED the device keeps the firmware it runs");
            return Ok(());
        }
        Ask::Identify { device } => (device, None),
        Ask::Approve { device, image } => (device, Some(image)),
    };
    let (ieee, peer) = peers.find(&device)?;
    let endpoint = peer.updates.context("the device has no Zigbee OTA client, so it takes no updates this way")?;
    if let Some(image) = &image {
        server.approve_from_library(ieee, image)?;
        eprintln!("Firmware: {ieee:016x} may have {image}");
    }
    let (watcher, mut news) = tokio::sync::mpsc::unbounded_channel();
    server.watch(ieee, watcher);
    let (maker, model) = (peer.manufacturer.clone(), peer.model.clone());
    let to = request.replier();
    let following = image.is_some();
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                event = news.recv() => event,
                // The operator stopped watching. An approved update goes on.
                _ = to.closed() => None,
            };
            let Some(event) = event else { return };
            let (line, last) = match event {
                Event::Asked { identity, .. } if !following => {
                    let Identity { manufacturer, image_type, version, hardware } = identity;
                    let device = Device { ieee: format!("{ieee:016x}"), maker: maker.clone(), model: model.clone(), manufacturer, image_type, version, hardware };
                    (format!("DEVICE {}", json!(device)), true)
                }
                Event::Asked { offered: Some(size), .. } => (format!("SENDING {size} bytes; the device asks for them piece by piece"), false),
                Event::Asked { identity, offered: None } => (format!("WAITING the device asked about image type {}, which this image is not", identity.image_type), false),
                Event::Progress(percent) if following => (format!("PROGRESS {percent}%"), false),
                Event::Accepted { version } if following => {
                    (format!("DONE the device checked and accepted version {version:#010x}. It restarts with it now; --firmware check says what it runs after that"), true)
                }
                Event::Refused { status } if following => {
                    (format!("FAILED the device refused the image: {}. The approval is withdrawn", refusal(status)), true)
                }
                Event::Withdrawn if following => ("FAILED the approval was withdrawn".into(), true),
                _ => continue,
            };
            if to.send(line).is_err() || last {
                return;
            }
        }
    });
    if receiver_on(ieee).or(peer.listening) == Some(false) {
        request.say("WAITING the device sleeps; it will ask by itself, which can take many hours");
        return Ok(());
    }
    let to = request.replier();
    crate::pipeline::start_task(async move {
        if let Err(e) = nudge(ieee, endpoint, &to).await {
            let _ = to.send(if following {
                format!("WAITING the device could not be told ({e:#}); it takes the update when it next asks by itself")
            } else {
                format!("FAILED {e:#}")
            });
        }
    });
    Ok(())
}

/// Tell the device to ask for its next image now.
async fn nudge(ieee: u64, endpoint: u8, to: &tokio::sync::mpsc::UnboundedSender<String>) -> Result<()> {
    let member = Pipelined.resolve(ieee, None).await?;
    let mut frame = live::notify()?;
    if let Handed::Answered(reply) = Pipelined.hand_over(&member, (ieee, endpoint), live::CLUSTER, &mut frame, 0x0b, None, &mut || {}).await?
        && let Some(&status) = reply.value.get(1).filter(|&&status| status != 0)
    {
        let _ = to.send(format!("WAITING the device does not take that request (ZCL status {status:#04x}); it will ask by itself"));
    }
    Ok(())
}

fn refusal(status: u8) -> String {
    match status {
        0x95 => "it stopped the transfer (ABORT)".into(),
        0x96 => "it found the image invalid (INVALID_IMAGE)".into(),
        0x99 => "it needs another image as well (REQUIRE_MORE_IMAGE)".into(),
        other => format!("ZCL status {other:#04x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plug() -> Device {
        Device {
            ieee: "a4c1380000000001".into(),
            maker: "SONOFF".into(),
            model: "S60ZBTPG".into(),
            manufacturer: 4742,
            image_type: 11,
            version: 0x1002,
            hardware: Some(16),
        }
    }

    fn index(rows: Json, d: &Device) -> Vec<(u32, Option<String>)> {
        let source = &default_sources()[0];
        listings(source, rows.to_string().as_bytes(), d).unwrap().iter().map(|l| (l.version, l.misfit(d))).collect()
    }

    #[test]
    fn an_index_row_fits_by_product_model_hardware_and_version() {
        let row = |extra: Json| {
            let mut row = json!({"fileName": "a.ota", "fileVersion": 0x2103, "fileSize": 1, "url": "https://example.invalid/a.ota",
                "imageType": 11, "manufacturerCode": 4742, "sha512": "00", "otaHeaderString": ""});
            row.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            row
        };
        let fits = |extra: Json| index(json!([row(extra)]), &plug())[0].1.is_none();
        assert!(fits(json!({})));
        assert!(fits(json!({"modelId": "S60ZBTPG", "manufacturerName": ["SONOFF"]})));
        assert!(!fits(json!({"modelId": "S60ZBTPF"})));
        assert!(!fits(json!({"manufacturerName": ["Other"]})));
        assert!(fits(json!({"hardwareVersionMin": 16, "hardwareVersionMax": 16})));
        assert!(!fits(json!({"hardwareVersionMin": 17})));
        assert!(!fits(json!({"minFileVersion": 0x2000})) && !fits(json!({"maxFileVersion": 0x1001})));
        assert!(!fits(json!({"fileVersion": 0x1002})), "the version it runs");
        assert!(index(json!([row(json!({"imageType": 12})), row(json!({"manufacturerCode": 1}))]), &plug()).is_empty());
        // A row this version cannot read does not hide the others.
        assert_eq!(index(json!([row(json!({"sha512": 5})), row(json!({}))]), &plug()).len(), 1);
        let unknown = Device { hardware: None, ..plug() };
        assert!(index(json!([row(json!({"hardwareVersionMin": 1}))]), &unknown)[0].1.is_some());
    }

    #[test]
    fn ikea_lists_the_version_in_the_file_name() {
        let d = Device { maker: "IKEA of Sweden".into(), model: "E1745".into(), manufacturer: IKEA, image_type: 4552, version: 0x20022623, hardware: None, ..plug() };
        let rows = json!([
            {"fw_type": 3, "fw_binary_url": "https://example.invalid/hub_v2.975.4_x.raucb", "fw_sha3_256": "00"},
            {"fw_type": 2, "fw_image_type": 4552, "fw_sha3_256": "00", "fw_binary_url": "https://example.invalid/tradfri-motion-sensor2_release_prod_v604241925_8afa.ota"}]);
        let found = listings(&default_sources()[2], rows.to_string().as_bytes(), &d).unwrap();
        assert_eq!(found.iter().map(|l| (l.version, l.misfit(&d))).collect::<Vec<_>>(), [(0x24040005, None)]);
        assert!(listings(&default_sources()[2], rows.to_string().as_bytes(), &plug()).unwrap().is_empty());
    }

    #[test]
    fn a_checksum_is_checked_and_sources_are_reached_safely() {
        let sha512 = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
        let sha3 = "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532";
        for digest in [Digest::Sha512(sha512.to_uppercase()), Digest::Sha3(sha3.into())] {
            assert!(digest.verify(b"abc").is_ok() && digest.verify(b"abd").is_err());
        }
        assert!(check(&default_sources()).is_ok());
        let source = |name: &str, url: &str| Source { name: name.into(), url: url.into(), format: Format::Zigbee2mqtt };
        assert!(check(&[source("a", "http://example.invalid/")]).is_err());
        assert!(check(&[source("a", "/state/own.json"), source("a", "https://example.invalid/")]).is_err());
        assert_eq!(image_id("https://example.invalid/x/ota v1.0.1(Rev.3).bin"), "ota_v1.0.1_Rev.3_.bin");
        assert_eq!(image_id("https://example.invalid/../.."), "");
    }
}
