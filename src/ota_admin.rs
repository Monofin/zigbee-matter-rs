//! Offline approvals use the same exclusive directory lock as the radio owner.
use anyhow::{Context, Result, ensure};
use ember_coordinator::{ota::Server, store::Store};
use std::{ffi::OsString, os::unix::fs::PermissionsExt, path::Path, time::Duration};

pub(crate) fn load(dir: &Path, name: Option<&str>) -> Result<Option<Server>> {
    name.map(|name| {
        ensure!(
            Path::new(name).file_name() == Some(name.as_ref()),
            "OTA catalogue must be a local filename"
        );
        Server::load(&dir.join(name))
    })
    .transpose()
}

pub(crate) fn cli(args: &[OsString]) -> Result<bool> {
    let Some(flag) = args.first() else {
        return Ok(false);
    };
    if flag != "--ota-schedule" && flag != "--ota-cancel" {
        return Ok(false);
    }
    let (address, dir, approval) = match args {
        [_, ieee, image, seconds, dir] if flag == "--ota-schedule" => {
            let image = image.to_str().context("invalid image ID")?;
            let seconds = seconds.to_str().context("invalid expiry")?.parse()?;
            (ieee, dir, Some((image, Duration::from_secs(seconds))))
        }
        [_, ieee, dir] if flag == "--ota-cancel" => (ieee, dir, None),
        _ => anyhow::bail!(super::USAGE),
    };
    let address = address.to_str().context("invalid IEEE address")?;
    ensure!(
        address.len() == 16 && address.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected a 16-digit IEEE address"
    );
    let ieee = u64::from_str_radix(address, 16)?;
    let dir = Path::new(dir).canonicalize()?;
    ensure!(
        dir.metadata()?.permissions().mode() & 0o077 == 0,
        "state directory must be private"
    );
    let _owner = Store::open(&dir)?;
    let config: super::Settings = serde_json::from_slice(&super::read_manifest(&dir)?)?;
    let mut server =
        load(&dir, config.ota_catalogue.as_deref())?.context("no OTA catalogue configured")?;
    server.persist_in(&dir)?;
    if let Some((image, ttl)) = approval {
        server.schedule(ieee, image, ttl)?;
        println!("Image approved for the next compatible query");
    } else {
        println!("Approval removed: {}", server.cancel(ieee)?);
    }
    Ok(true)
}
