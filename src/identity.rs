//! Preserve every allocated endpoint, including removed ones, across restarts.
use crate::sources::Source;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Physical {
    ieee: u64,
    endpoint: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<crate::meter::Phase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tuya_component: Option<String>,
}
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    instance: String,
    endpoints: BTreeMap<u16, Physical>,
}

fn read(dir: &Path) -> Result<Option<Ledger>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("endpoint-identities.json"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("opening endpoint identities"),
    };
    ensure!(
        file.metadata()?.is_file(),
        "endpoint identities must be a regular file"
    );
    let ledger: Ledger = serde_json::from_reader(file)?;
    ensure!(
        matches!(ledger.version, 1 | 2 | 3),
        "unsupported endpoint identity version"
    );
    ensure!(
        ledger.version >= 2
            || ledger
                .endpoints
                .values()
                .all(|p| p.tuya_component.is_none()),
        "channel identity requires ledger version 2"
    );
    ensure!(
        ledger.version >= 3 || ledger.endpoints.values().all(|p| p.phase.is_none()),
        "phase identity requires ledger version 3"
    );
    Ok(Some(ledger))
}

fn merge(old: Option<Ledger>, instance: &str, sources: &[Source]) -> Result<Ledger> {
    let mut ledger = old.unwrap_or_else(|| Ledger {
        version: 1,
        instance: instance.to_owned(),
        endpoints: BTreeMap::new(),
    });
    ensure!(
        ledger.instance == instance,
        "instance identity differs from the saved endpoint ledger"
    );
    for source in sources {
        let physical = Physical {
            ieee: u64::from_str_radix(&source.ieee, 16)?,
            endpoint: source.endpoint,
            phase: source.phase.secondary(),
            tuya_component: source
                .tuya
                .as_ref()
                .and_then(|b| b.component())
                .map(str::to_owned),
        };
        if let Some(previous) = ledger.endpoints.get(&source.matter_endpoint) {
            ensure!(
                previous == &physical,
                "Matter endpoint {} belongs to another physical device; restore its mapping or allocate a new endpoint",
                source.matter_endpoint
            );
        } else {
            ledger.endpoints.insert(source.matter_endpoint, physical);
        }
    }
    if ledger
        .endpoints
        .values()
        .any(|p| p.tuya_component.is_some())
    {
        ledger.version = ledger.version.max(2);
    }
    if ledger.endpoints.values().any(|p| p.phase.is_some()) {
        ledger.version = 3;
    }
    Ok(ledger)
}

fn has_fabric_storage(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir.join("fabrics")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        // Any persisted stack key needs an explicit legacy mapping adoption.
        // This also catches an interrupted or otherwise incomplete commissioning.
        if entry?.file_name().to_string_lossy().starts_with("k_") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check is read-only. The caller holds the bridge store lock before committing.
pub fn reconcile(
    dir: &Path,
    instance: &str,
    sources: &[Source],
    commit: bool,
    adopt: bool,
) -> Result<()> {
    let old = read(dir)?;
    ensure!(
        old.is_some() || adopt || !has_fabric_storage(dir)?,
        "existing Matter state has no endpoint ledger; verify the original manifest and run --adopt-identity once"
    );
    let previous = old.as_ref().map(serde_json::to_vec).transpose()?;
    let ledger = merge(old, instance, sources)?;
    let encoded = serde_json::to_vec(&ledger)?;
    if !commit || previous.as_deref() == Some(encoded.as_slice()) {
        return Ok(());
    }
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(&encoded)?;
    pending.as_file().sync_all()?;
    pending.persist(dir.join("endpoint-identities.json"))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source(ep: u16, ieee: &str) -> Source {
        Source {
            phase: crate::meter::Phase::A,
            tuya: None,
            ieee: ieee.into(),
            endpoint: 1,
            matter_endpoint: ep,
            kind: matter_frontend::Kind::Temperature,
            interview: None,
            identify: None,
            battery: None,
        }
    }
    #[test]
    fn electrical_phases_cannot_be_reassigned_to_existing_accessories() {
        let instance = "0123456789abcdef0123456789abcdef";
        let mut phase = source(200, "1122334455660001");
        phase.phase = crate::meter::Phase::B;
        let ledger = merge(None, instance, &[phase]).unwrap();
        assert_eq!(ledger.version, 3);
        let mut changed = source(200, "1122334455660001");
        changed.phase = crate::meter::Phase::C;
        assert!(merge(Some(ledger), instance, &[changed]).is_err());
    }
    #[test]
    fn removed_endpoints_remain_reserved_and_instances_cannot_be_relabelled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let one = source(2, "1122334455660001");
        reconcile(dir.path(), "instance", &[one], true, false)?;
        let original = fs::read(dir.path().join("endpoint-identities.json"))?;
        reconcile(dir.path(), "instance", &[], true, false)?;
        assert_eq!(
            fs::read(dir.path().join("endpoint-identities.json"))?,
            original
        );
        assert!(
            reconcile(
                dir.path(),
                "instance",
                &[source(2, "1122334455660002")],
                true,
                false
            )
            .is_err()
        );
        assert!(reconcile(dir.path(), "another-instance", &[], true, false).is_err());
        reconcile(
            dir.path(),
            "instance",
            &[source(3, "1122334455660002")],
            false,
            false,
        )?;
        assert_eq!(
            fs::read(dir.path().join("endpoint-identities.json"))?,
            original
        );
        reconcile(
            dir.path(),
            "instance",
            &[source(3, "1122334455660002")],
            true,
            false,
        )?;
        assert_eq!(read(dir.path())?.unwrap().endpoints.len(), 2);
        Ok(())
    }
    #[test]
    fn legacy_fabrics_need_explicit_adoption_and_corruption_cannot_reset_the_ledger() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        fs::create_dir(dir.path().join("fabrics"))?;
        fs::write(dir.path().join("fabrics/k_0001"), b"synthetic")?;
        assert!(
            reconcile(
                dir.path(),
                "instance",
                &[source(2, "1122334455660001")],
                true,
                false
            )
            .is_err()
        );
        reconcile(
            dir.path(),
            "instance",
            &[source(2, "1122334455660001")],
            true,
            true,
        )?;
        fs::write(dir.path().join("endpoint-identities.json"), b"{")?;
        assert!(
            reconcile(
                dir.path(),
                "instance",
                &[source(2, "1122334455660002")],
                true,
                true
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn swapping_a_tuya_socket_channel_cannot_reuse_its_matter_identity() {
        let mut left = source(2, "1122334455660001");
        left.tuya = Some(crate::tuya::Binding {
            property: "state_left".into(),
            radar_hold_time_default: None,
        });
        let old = merge(None, "example", &[left]).unwrap();
        let mut right = source(2, "1122334455660001");
        right.tuya = Some(crate::tuya::Binding {
            property: "state_right".into(),
            radar_hold_time_default: None,
        });
        assert!(merge(Some(old), "example", &[right]).is_err());
    }
}
