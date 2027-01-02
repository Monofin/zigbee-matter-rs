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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum IndicatorPresentation {
    OnOffLight,
    ModeSelect,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Physical {
    ieee: u64,
    endpoint: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<crate::meter::Phase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tuya_component: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    indicator_presentation: Option<IndicatorPresentation>,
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
        matches!(ledger.version, 1 | 2 | 3 | 4),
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
    ensure!(
        ledger.version >= 4
            || ledger
                .endpoints
                .values()
                .all(|p| p.indicator_presentation.is_none()),
        "indicator presentation requires ledger version 4"
    );
    ensure!(
        ledger.version < 4
            || ledger
                .endpoints
                .values()
                .all(|p| p.indicator_presentation.is_some()
                    == (p.tuya_component.as_deref() == Some("backlight_mode"))),
        "saved indicator presentation is missing or inconsistent; restore the endpoint identity ledger before changing its mapping"
    );
    Ok(Some(ledger))
}

pub(crate) fn reserved(dir: &Path) -> Result<std::collections::BTreeSet<u16>> {
    Ok(read(dir)?
        .map(|ledger| ledger.endpoints.into_keys().collect())
        .unwrap_or_default())
}

fn merge(old: Option<Ledger>, instance: &str, sources: &[Source]) -> Result<Ledger> {
    let mut ledger = old.unwrap_or_else(|| Ledger {
        version: 1,
        instance: instance.to_owned(),
        endpoints: BTreeMap::new(),
    });
    // Before version 4, a recorded backlight component was exposed only as
    // OnOffLight. Preserve that historical surface instead of silently changing
    // its commissioned clusters to a setting at the same endpoint ID.
    if ledger.version < 4 {
        for physical in ledger.endpoints.values_mut() {
            if physical.tuya_component.as_deref() == Some("backlight_mode") {
                physical.indicator_presentation = Some(IndicatorPresentation::OnOffLight);
            }
        }
    }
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
            indicator_presentation: source
                .tuya
                .as_ref()
                .filter(|binding| binding.property == "backlight_mode")
                .map(|_| {
                    if source.kind == matter_frontend::Kind::ModeSelect {
                        IndicatorPresentation::ModeSelect
                    } else {
                        IndicatorPresentation::OnOffLight
                    }
                }),
        };
        if let Some(previous) = ledger.endpoints.get(&source.matter_endpoint) {
            ensure!(
                previous.indicator_presentation == physical.indicator_presentation,
                "Matter endpoint {} has a saved indicator-light presentation; allocate a fresh endpoint ID for mode_select, reassign its automations, then retire the old tile. The old ID remains reserved",
                source.matter_endpoint
            );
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
        ledger.version = ledger.version.max(3);
    }
    if ledger
        .endpoints
        .values()
        .any(|p| p.indicator_presentation.is_some())
    {
        ledger.version = 4;
    }
    Ok(ledger)
}

/// Whether a Matter node has run here: Weft's files in `fabrics/weft`, or the
/// `k_` files of the stack before it. Either needs an explicit adoption of the
/// mapping, also after an interrupted or otherwise incomplete commissioning. The
/// ledger is written before the node first starts, so a new instance has neither.
fn has_fabric_storage(dir: &Path) -> Result<bool> {
    let fabrics = dir.join("fabrics");
    for (path, prefix) in [(fabrics.join("weft"), ""), (fabrics, "k_")] {
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            if entry?.file_name().to_string_lossy().starts_with(prefix) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Every active endpoint in a previously commissioned backup must already have
/// a durable identity. A normal configuration check may instead preview additions.
pub(crate) fn verify_backup(dir: &Path, instance: &str, sources: &[Source]) -> Result<()> {
    let saved =
        read(dir)?.context("commissioned backup is missing its endpoint identity ledger")?;
    ensure!(
        sources
            .iter()
            .all(|source| saved.endpoints.contains_key(&source.matter_endpoint)),
        "commissioned backup is missing an active endpoint identity"
    );
    merge(Some(saved), instance, sources)?;
    Ok(())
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
            motion_hold_seconds: None,
            button: None,
            emulate_lighting: false,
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
    fn legacy_indicator_ids_cannot_silently_change_their_commissioned_clusters() -> Result<()> {
        let old: Ledger = serde_json::from_value(serde_json::json!({
            "version": 2, "instance": "instance", "endpoints": {
                "143": {"ieee": 1, "endpoint": 1, "tuya_component": "backlight_mode"}
            }
        }))?;
        let mut indicator = source(143, "0000000000000001");
        indicator.kind = matter_frontend::Kind::ModeSelect;
        indicator.tuya = Some(crate::tuya::Binding {
            property: "backlight_mode".into(),
            radar_hold_time_default: None,
        });
        assert!(
            merge(Some(old), "instance", &[indicator])
                .unwrap_err()
                .to_string()
                .contains("fresh endpoint ID")
        );
        let old: Ledger = serde_json::from_value(serde_json::json!({
            "version": 3, "instance": "instance", "endpoints": {
                "143": {"ieee": 1, "endpoint": 1, "tuya_component": "backlight_mode"}
            }
        }))?;
        let mut indicator = source(144, "0000000000000001");
        indicator.kind = matter_frontend::Kind::ModeSelect;
        indicator.tuya = Some(crate::tuya::Binding {
            property: "backlight_mode".into(),
            radar_hold_time_default: None,
        });
        let migrated = merge(Some(old), "instance", &[indicator])?;
        assert_eq!(migrated.version, 4);
        assert_eq!(
            migrated.endpoints[&143].indicator_presentation,
            Some(IndicatorPresentation::OnOffLight)
        );
        assert_eq!(
            migrated.endpoints[&144].indicator_presentation,
            Some(IndicatorPresentation::ModeSelect)
        );
        let reloaded: Ledger = serde_json::from_slice(&serde_json::to_vec(&migrated)?)?;
        assert_eq!(reloaded, migrated);
        Ok(())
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
        for file in ["k_0001", "weft/state.tlv", "weft/factory.tlv"] {
            fabrics_need_adoption(file)?;
        }
        Ok(())
    }
    fn fabrics_need_adoption(file: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        // An empty store is a new instance's.
        fs::create_dir_all(dir.path().join("fabrics/weft"))?;
        assert!(!has_fabric_storage(dir.path())?);
        fs::write(dir.path().join("fabrics").join(file), b"synthetic")?;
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
