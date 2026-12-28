//! Validated inventory changes under the coordinator's actual lock: offline,
//! or inside the running bridge, which then serves the change live.
//!
//! Reserve endpoint identities durably before atomically replacing the manifest.
//! If replacement fails, unused reservations remain safe tombstones; the old
//! manifest remains authoritative. Nothing opens the radio or a frontend here.
use crate::{identity, sources::Source};
use anyhow::{Context, Result, ensure};
use ember_coordinator::store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    version: u8,
    #[serde(default)]
    remove: Vec<u16>,
    #[serde(default)]
    add: Vec<Addition>,
    #[serde(default)]
    rename: Vec<Rename>,
    #[serde(default)]
    change: Vec<Change>,
}

impl Plan {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }
    /// Endpoints whose sources this plan replaces or retires: what is known
    /// about them is stale.
    pub fn replaced(&self) -> BTreeSet<u16> {
        self.remove
            .iter()
            .copied()
            .chain(self.change.iter().map(|c| c.endpoint))
            .collect()
    }
    /// Endpoints whose sources this plan replaces, by ID.
    pub fn changed(&self) -> BTreeSet<u16> {
        self.change.iter().map(|c| c.endpoint).collect()
    }
}

/// The devices that must finish what they were told before a plan can take
/// the endpoints in `replaced` from them. `busy` devices have a command or a
/// read in flight; `waiting` are the endpoints of commands queued behind one.
/// A plan that takes nothing away, such as adding a device, waits for none.
pub fn unfinished(
    replaced: &BTreeSet<u16>,
    peers: &BTreeMap<u16, u64>,
    busy: &BTreeSet<u64>,
    waiting: impl IntoIterator<Item = u16>,
) -> BTreeSet<u64> {
    let losing: BTreeSet<u64> = replaced.iter().filter_map(|ep| peers.get(ep).copied()).collect();
    let queued: BTreeSet<u64> = waiting.into_iter().filter_map(|ep| peers.get(&ep).copied()).collect();
    losing.into_iter().filter(|ieee| busy.contains(ieee) || queued.contains(ieee)).collect()
}

/// A new name for an active endpoint.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    endpoint: u16,
    name: String,
}

/// New source definitions for an active endpoint, which keeps its ID. The
/// identity ledger still binds the ID to its physical device.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    endpoint: u16,
    sources: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Addition {
    name: String,
    sources: Vec<Value>,
}

#[derive(Serialize)]
struct Endpoint {
    matter_endpoint: u16,
    name: Option<String>,
    sources: Vec<Value>,
}

#[derive(Serialize)]
pub struct Summary {
    status: &'static str,
    endpoints: Vec<Endpoint>,
    removed: Vec<u16>,
    pub added: Vec<u16>,
    renamed: Vec<u16>,
    changed: Vec<u16>,
    reserved_endpoints: BTreeSet<u16>,
    next_free_endpoint: Option<u16>,
}

fn regular(path: &Path, private: bool) -> Result<Vec<u8>> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "inventory input must be a regular file");
    ensure!(
        !private || metadata.permissions().mode() & 0o077 == 0,
        "instance manifest must be private"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn canonical_sources(manifest: &mut Value) -> Result<()> {
    let object = manifest
        .as_object_mut()
        .context("manifest must be an object")?;
    let legacy = match (object.remove("sensor_ieee"), object.remove("endpoint")) {
        (Some(Value::String(ieee)), Some(endpoint)) if endpoint.is_u64() => {
            Some(json!({"ieee":ieee,"endpoint":endpoint,"matter_endpoint":2,"kind":"temperature"}))
        }
        (None | Some(Value::Null), None | Some(Value::Null)) => None,
        _ => anyhow::bail!("incomplete legacy sensor configuration"),
    };
    let sources = object
        .entry("sources")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("sources must be an array")?;
    if let Some(source) = legacy {
        sources.push(source);
    }
    object.entry("endpoint_labels").or_insert_with(|| json!({}));
    Ok(())
}

fn endpoints(manifest: &Value) -> Result<BTreeMap<u16, Endpoint>> {
    let labels = manifest["endpoint_labels"]
        .as_object()
        .context("invalid endpoint labels")?;
    let mut endpoints: BTreeMap<u16, Endpoint> = BTreeMap::new();
    for source in manifest["sources"]
        .as_array()
        .context("invalid source list")?
    {
        let id = u16::try_from(
            source["matter_endpoint"]
                .as_u64()
                .context("invalid endpoint")?,
        )?;
        endpoints
            .entry(id)
            .or_insert_with(|| Endpoint {
                matter_endpoint: id,
                name: labels
                    .get(&id.to_string())
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                sources: Vec::new(),
            })
            .sources
            .push(source.clone());
    }
    Ok(endpoints)
}

fn next_free(reserved: &BTreeSet<u16>) -> Option<u16> {
    (2..=0xfffe).find(|id| !reserved.contains(id))
}

fn valid_name(name: &str) -> Result<()> {
    ensure!(
        !name.trim().is_empty() && name.len() <= 32,
        "endpoint name requires 1-32 UTF-8 bytes"
    );
    Ok(())
}

/// Give source definitions their endpoint ID, after checking what the
/// operator may supply.
fn assign(sources: &[Value], id: u16) -> Result<Vec<Value>> {
    ensure!(
        !sources.is_empty(),
        "an endpoint requires source definitions"
    );
    sources
        .iter()
        .map(|source| {
            let mut source = source
                .as_object()
                .context("source definition must be an object")?
                .clone();
            ensure!(
                !source.contains_key("matter_endpoint"),
                "endpoint IDs come from the plan and the identity ledger, not from source definitions"
            );
            ensure!(
                source.get("interview").and_then(Value::as_str).is_some(),
                "new source definitions require completed interview evidence"
            );
            source.insert("matter_endpoint".into(), json!(id));
            Ok(Value::Object(source))
        })
        .collect()
}

fn propose(manifest: &mut Value, reserved: &BTreeSet<u16>, plan: &Plan) -> Result<Vec<u16>> {
    ensure!(plan.version == 1, "unsupported inventory plan version");
    ensure!(
        !plan.add.is_empty()
            || !plan.remove.is_empty()
            || !plan.rename.is_empty()
            || !plan.change.is_empty(),
        "inventory plan is empty"
    );
    let active = endpoints(manifest)?;
    let remove: BTreeSet<_> = plan.remove.iter().copied().collect();
    ensure!(
        remove.len() == plan.remove.len(),
        "duplicate endpoint removal"
    );
    ensure!(
        remove.iter().all(|id| active.contains_key(id)),
        "removal requires an active endpoint"
    );
    let renamed: BTreeMap<u16, &str> = plan
        .rename
        .iter()
        .map(|r| (r.endpoint, r.name.as_str()))
        .collect();
    ensure!(renamed.len() == plan.rename.len(), "duplicate endpoint rename");
    let changed: BTreeMap<u16, &[Value]> = plan
        .change
        .iter()
        .map(|c| (c.endpoint, c.sources.as_slice()))
        .collect();
    ensure!(changed.len() == plan.change.len(), "duplicate endpoint change");
    ensure!(
        renamed
            .keys()
            .chain(changed.keys())
            .all(|id| active.contains_key(id) && !remove.contains(id)),
        "rename and change require an active endpoint that stays"
    );
    let mut occupied = reserved.clone();
    occupied.extend(active.keys());
    let mut names: BTreeSet<_> = active
        .values()
        .filter(|endpoint| !remove.contains(&endpoint.matter_endpoint))
        .filter(|endpoint| !renamed.contains_key(&endpoint.matter_endpoint))
        .filter_map(|endpoint| endpoint.name.clone())
        .collect();
    let labels = manifest["endpoint_labels"].as_object_mut().unwrap();
    for (&id, &name) in &renamed {
        valid_name(name)?;
        ensure!(names.insert(name.to_owned()), "endpoint name is already active");
        labels.insert(id.to_string(), json!(name));
    }
    for (&id, sources) in &changed {
        let sources = assign(sources, id)?;
        let list = manifest["sources"].as_array_mut().unwrap();
        list.retain(|source| source["matter_endpoint"].as_u64() != Some(u64::from(id)));
        list.extend(sources);
    }
    let mut added = Vec::new();
    for addition in &plan.add {
        valid_name(&addition.name)?;
        ensure!(
            names.insert(addition.name.clone()),
            "endpoint name is already active"
        );
        let id = next_free(&occupied).context("Matter endpoint namespace exhausted")?;
        occupied.insert(id);
        added.push(id);
        let sources = assign(&addition.sources, id)?;
        manifest["sources"]
            .as_array_mut()
            .unwrap()
            .extend(sources);
        manifest["endpoint_labels"]
            .as_object_mut()
            .unwrap()
            .insert(id.to_string(), json!(addition.name));
    }
    manifest["sources"]
        .as_array_mut()
        .unwrap()
        .retain(|source| !remove.contains(&(source["matter_endpoint"].as_u64().unwrap() as u16)));
    for id in remove {
        manifest["endpoint_labels"]
            .as_object_mut()
            .unwrap()
            .remove(&id.to_string());
    }
    Ok(added)
}

fn reviewed(dir: &Path, source: &Source) -> Result<()> {
    use ember_coordinator::{
        catalogue_evidence,
        interview_log::{InterviewReport, Observation},
    };
    let name = source
        .interview
        .as_ref()
        .context("missing source interview")?;
    ensure!(
        Path::new(name).file_name() == Some(name.as_ref()),
        "invalid source interview filename"
    );
    let report = InterviewReport::open(&dir.join(name))?;
    let ieee = u64::from_str_radix(&source.ieee, 16)?;
    ensure!(
        report.finished
            && report.entries.iter().any(|row| matches!(
        &row.observation, Observation::Target { ieee:target, .. }
        if u64::from_str_radix(target, 16).ok() == Some(ieee))),
        "source requires its own completed interview"
    );
    let evidence = catalogue_evidence::evidence(&report)?;
    let endpoint = evidence
        .endpoints
        .iter()
        .find(|endpoint| endpoint.id == source.endpoint)
        .context("source endpoint absent from interview")?;
    // Detailed profiles are checked by Routes::new through the common validator.
    // Plain measurement sources also need evidence of their actual server.
    if source.tuya.is_none()
        && matter_frontend::Kind::measurement(source.kind.cluster()) == Some(source.kind)
    {
        ensure!(
            endpoint.profile == Some(0x104)
                && endpoint
                    .servers
                    .as_ref()
                    .is_some_and(|servers| servers.contains(&(source.kind.cluster() as u16))),
            "measurement server absent from interview"
        );
    }
    Ok(())
}

pub fn run(
    dir: &Path,
    plan: Option<&Plan>,
    commit: bool,
    validate: &impl Fn(&Path, &[u8]) -> Result<(String, Vec<Source>)>,
) -> Result<Summary> {
    let original = regular(&dir.join("bench.json"), true)?;
    let (instance, current) = validate(dir, &original)?;
    let mut manifest: Value = serde_json::from_slice(&original)?;
    canonical_sources(&mut manifest)?;
    let mut reserved = identity::reserved(dir)?;
    reserved.extend(current.iter().map(|source| source.matter_endpoint));
    let added = match plan {
        Some(plan) => propose(&mut manifest, &reserved, plan)?,
        None => Vec::new(),
    };
    if let Some(plan) = plan {
        let encoded = serde_json::to_vec_pretty(&manifest)?;
        let (candidate_instance, sources) = validate(dir, &encoded)?;
        ensure!(
            candidate_instance == instance,
            "inventory cannot change instance identity"
        );
        ensure!(
            !sources.is_empty(),
            "at least one bridged endpoint is required"
        );
        let changed = plan.changed();
        if !changed.is_empty() {
            // Controllers do not all follow a new device type under an old
            // ID: such a change is a removal and an addition.
            let (before, after) = (
                crate::sources::Routes::new(&current, dir)?,
                crate::sources::Routes::new(&sources, dir)?,
            );
            for &ep in &changed {
                ensure!(
                    matter_frontend::same_shape(
                        ep,
                        (before.kinds[&ep], &before.features),
                        (after.kinds[&ep], &after.features),
                    )?,
                    "endpoint {ep} would become another device type or change its Matter clusters; remove it and add a new endpoint in the same plan"
                );
            }
        }
        for source in sources.iter().filter(|source| {
            added.contains(&source.matter_endpoint) || changed.contains(&source.matter_endpoint)
        }) {
            reviewed(dir, source)?;
        }
        if commit {
            // Prepare and sync the new manifest before reserving anything. The
            // only visible switch is an atomic rename after durable reservation.
            let mut pending = tempfile::NamedTempFile::new_in(dir)?;
            pending.write_all(&encoded)?;
            pending.write_all(b"\n")?;
            pending.as_file().sync_all()?;
            // An uncooperative editor cannot silently replace the reviewed base.
            ensure!(
                regular(&dir.join("bench.json"), true)? == original,
                "manifest changed during inventory validation"
            );
            // Include current mappings even when the initial ledger was absent;
            // removal must reserve an old identity, not forget it.
            identity::reconcile(dir, &instance, &current, true, false)?;
            identity::reconcile(dir, &instance, &sources, true, false)?;
            pending
                .persist(dir.join("bench.json"))
                .context("installing inventory manifest; any new reservations remain protected")?;
            File::open(dir)?.sync_all().context(
                "inventory rename completed but directory sync failed; verify before restarting",
            )?;
            reserved.extend(added.iter().copied());
        }
        let mut proposed = reserved.clone();
        proposed.extend(added.iter().copied());
        return Ok(Summary {
            status: if commit { "applied" } else { "preview_only" },
            endpoints: endpoints(&manifest)?.into_values().collect(),
            removed: plan.remove.clone(),
            added,
            renamed: plan.rename.iter().map(|r| r.endpoint).collect(),
            changed: plan.change.iter().map(|c| c.endpoint).collect(),
            next_free_endpoint: next_free(&proposed),
            reserved_endpoints: reserved,
        });
    }
    Ok(Summary {
        status: "inventory",
        endpoints: endpoints(&manifest)?.into_values().collect(),
        removed: Vec::new(),
        added,
        renamed: Vec::new(),
        changed: Vec::new(),
        next_free_endpoint: next_free(&reserved),
        reserved_endpoints: reserved,
    })
}

/// The manifest as it is now, to put back if a live change is refused.
pub fn manifest(dir: &Path) -> Result<Vec<u8>> {
    regular(&dir.join("bench.json"), true)
}

/// Put back the manifest a refused live change replaced. Reservations made
/// for it stay: an unused reserved ID is a safe tombstone.
pub fn restore(dir: &Path, original: &[u8]) -> Result<()> {
    let mut pending = tempfile::NamedTempFile::new_in(dir)?;
    pending.write_all(original)?;
    pending.as_file().sync_all()?;
    pending.persist(dir.join("bench.json"))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Return false for another CLI mode. Output deliberately excludes instance
/// setup codes, network keys, service configuration and fabric storage.
pub fn cli(
    args: &[OsString],
    validate: impl Fn(&Path, &[u8]) -> Result<(String, Vec<Source>)>,
) -> Result<bool> {
    let Some(flag) = args.first() else {
        return Ok(false);
    };
    if !["--inventory", "--inventory-preview", "--inventory-apply"]
        .iter()
        .any(|&value| flag == value)
    {
        return Ok(false);
    }
    let (dir, plan, commit) = match args {
        [_, dir] if flag == "--inventory" => (dir, None, false),
        [_, plan, dir] if flag != "--inventory" => (dir, Some(plan), flag == "--inventory-apply"),
        _ => anyhow::bail!(
            "usage: zigbee-matter --inventory STATE_DIR | --inventory-preview PLAN_JSON STATE_DIR | --inventory-apply PLAN_JSON STATE_DIR"
        ),
    };
    let dir = Path::new(dir).canonicalize()?;
    ensure!(
        dir.is_dir() && dir.metadata()?.permissions().mode() & 0o077 == 0,
        "state directory must be private"
    );
    let bytes = plan
        .map(|path| regular(Path::new(path), false))
        .transpose()?;
    // A running bridge owns the directory: it answers, and serves an applied
    // change straight away.
    let kind = match (&bytes, commit) {
        (None, _) => crate::pairing::Inventory::List,
        (Some(_), false) => crate::pairing::Inventory::Preview,
        (Some(_), true) => crate::pairing::Inventory::Apply,
    };
    if crate::pairing::inventory_cli(&dir, kind, bytes.as_deref().unwrap_or_default())? {
        return Ok(true);
    }
    let plan: Option<Plan> = bytes.as_deref().map(Plan::parse).transpose()?;
    let summary = if commit {
        let _store = Store::open(&dir)?;
        run(&dir, plan.as_ref(), true, &validate)?
    } else {
        Store::inspect(&dir, || run(&dir, plan.as_ref(), false, &validate))?
    };
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn setup() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        let manifest = json!({
            "port":"/dev/does-not-exist", "baud":115200, "hardware_flow":false,
            "channel":20, "pan":1234, "extended_pan":[1,2,3,4,5,6,7,8],
            "instance_id":"0123456789abcdef0123456789abcdef", "matter_port":5540,
            "passcode":20202021, "discriminator":1234, "freshness_seconds":30,
            "sources":[{"ieee":"1122334455660001","endpoint":1,"matter_endpoint":2,"kind":"temperature"}],
            "endpoint_labels":{"2":"Existing temperature"}
        });
        let path = dir.path().join("bench.json");
        fs::write(&path, serde_json::to_vec_pretty(&manifest)?)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        drop(Store::open(dir.path())?);
        interview(
            dir.path(),
            "sensor.jsonl",
            "1122334455660002",
            &[0x402, 0x405],
        )?;
        Ok(dir)
    }

    fn interview(dir: &Path, name: &str, ieee: &str, servers: &[u16]) -> Result<()> {
        let rows = [
            json!({"unix_ms":0,"event":"target","ieee":ieee,"short":123,"identity_source":"device_reply"}),
            json!({"unix_ms":0,"event":"active_endpoints","sequence":1,"endpoints":[1]}),
            json!({"unix_ms":0,"event":"simple_descriptor","sequence":2,"endpoint":1,
                "descriptor":{"profile":260,"device":0,"version":1,"servers":servers,"clients":[]}}),
            json!({"unix_ms":0,"event":"finished"}),
        ];
        let bytes = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        fs::write(dir.join(name), bytes)?;
        Ok(())
    }

    fn plan(remove: Vec<u16>) -> Plan {
        Plan {
            version: 1,
            remove,
            rename: Vec::new(),
            change: Vec::new(),
            add: vec![Addition {
                name: "New climate sensor".into(),
                sources: vec![
                    json!({"ieee":"1122334455660002","endpoint":1,"kind":"temperature","interview":"sensor.jsonl"}),
                    json!({"ieee":"1122334455660002","endpoint":1,"kind":"humidity","interview":"sensor.jsonl"}),
                ],
            }],
        }
    }

    fn files(dir: &Path) -> Result<BTreeMap<OsString, Vec<u8>>> {
        fs::read_dir(dir)?
            .map(|entry| {
                let entry = entry?;
                Ok((entry.file_name(), fs::read(entry.path())?))
            })
            .collect()
    }

    #[test]
    fn only_a_device_losing_an_endpoint_finishes_its_commands_first() {
        let wait = |plan: Value, busy: &[u64], waiting: &[u16]| {
            let plan = Plan::parse(&serde_json::to_vec(&plan).unwrap()).unwrap();
            // Endpoints 2 and 3 are one device, 4 another.
            let peers = BTreeMap::from([(2, 0xa), (3, 0xa), (4, 0xb)]);
            unfinished(&plan.replaced(), &peers, &busy.iter().copied().collect(), waiting.iter().copied())
        };
        let everything = (&[0xa, 0xb][..], &[2, 3, 4][..]);
        let add = json!({"version":1,"add":[{"name":"New","sources":[]}]});
        assert!(wait(add, everything.0, everything.1).is_empty());
        let rename = json!({"version":1,"rename":[{"endpoint":2,"name":"New"}]});
        assert!(wait(rename, everything.0, everything.1).is_empty());
        let remove = json!({"version":1,"remove":[2]});
        assert!(wait(remove.clone(), &[], &[]).is_empty());
        assert!(wait(remove.clone(), &[0xb], &[4]).is_empty(), "another device's commands");
        assert_eq!(wait(remove.clone(), &[0xa], &[]), BTreeSet::from([0xa]));
        assert_eq!(wait(remove, &[], &[3]), BTreeSet::from([0xa]), "queued, not yet sent");
        let change = json!({"version":1,"change":[{"endpoint":4,"sources":[]}]});
        assert_eq!(wait(change, everything.0, &[]), BTreeSet::from([0xb]));
    }

    #[test]
    fn preview_is_read_only_and_apply_preserves_tombstones_and_composed_endpoints() -> Result<()> {
        let dir = setup()?;
        let old = regular(&dir.path().join("bench.json"), true)?;
        let (instance, sources) = crate::validate_manifest(dir.path(), &old)?;
        // Model an earlier reserved endpoint that no longer appears in sources.
        let retired: Source = serde_json::from_value(
            json!({"ieee":"1122334455660003","endpoint":1,"matter_endpoint":3,"kind":"temperature"}),
        )?;
        {
            let _lock = Store::open(dir.path())?;
            identity::reconcile(dir.path(), &instance, &sources, true, false)?;
            identity::reconcile(dir.path(), &instance, &[retired], true, false)?;
        }
        let before = files(dir.path())?;
        let preview = Store::inspect(dir.path(), || {
            run(
                dir.path(),
                Some(&plan(vec![2])),
                false,
                &crate::validate_manifest,
            )
        })?;
        assert_eq!(preview.added, vec![4]);
        assert_eq!(preview.reserved_endpoints, BTreeSet::from([2, 3]));
        assert_eq!(preview.endpoints.len(), 1);
        assert_eq!(preview.endpoints[0].sources.len(), 2);
        assert_eq!(files(dir.path())?, before);
        let _lock = Store::open(dir.path())?;
        let applied = run(
            dir.path(),
            Some(&plan(vec![2])),
            true,
            &crate::validate_manifest,
        )?;
        assert_eq!(applied.added, vec![4]);
        assert_eq!(applied.reserved_endpoints, BTreeSet::from([2, 3, 4]));
        assert_eq!(applied.next_free_endpoint, Some(5));
        let manifest = regular(&dir.path().join("bench.json"), true)?;
        crate::validate_manifest(dir.path(), &manifest)?;
        let output = serde_json::to_string(&applied)?;
        for secret_field in [
            "passcode",
            "discriminator",
            "extended_pan",
            "instance_id",
            "port",
        ] {
            assert!(!output.contains(&format!("\"{secret_field}\"")));
        }
        assert_eq!(
            dir.path()
                .join("bench.json")
                .metadata()?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        Ok(())
    }

    #[test]
    fn an_adopted_instance_without_sources_gets_its_first_endpoint() -> Result<()> {
        let dir = setup()?;
        let path = dir.path().join("bench.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path)?)?;
        manifest["sources"] = json!([]);
        manifest
            .as_object_mut()
            .expect("object")
            .remove("endpoint_labels");
        fs::write(&path, serde_json::to_vec_pretty(&manifest)?)?;
        let _lock = Store::open(dir.path())?;
        let applied = run(
            dir.path(),
            Some(&plan(vec![])),
            true,
            &crate::validate_manifest,
        )?;
        assert_eq!(applied.added, vec![2]);
        // Removing the only endpoint again would leave nothing to bridge.
        let empty = Plan {
            version: 1,
            remove: vec![2],
            add: vec![],
            rename: vec![],
            change: vec![],
        };
        let before = files(dir.path())?;
        assert!(run(dir.path(), Some(&empty), true, &crate::validate_manifest).is_err());
        assert_eq!(files(dir.path())?, before);
        Ok(())
    }

    #[test]
    fn rename_and_change_keep_the_endpoint_id_and_its_device() -> Result<()> {
        let dir = setup()?;
        interview(dir.path(), "existing.jsonl", "1122334455660001", &[0x402, 0x405])?;
        let _lock = Store::open(dir.path())?;
        let edit = |plan: Value| -> Result<Summary> {
            run(
                dir.path(),
                Some(&Plan::parse(&serde_json::to_vec(&plan)?)?),
                true,
                &crate::validate_manifest,
            )
        };
        let renamed = edit(json!({"version":1,"rename":[{"endpoint":2,"name":"Hall temperature"}]}))?;
        assert_eq!(renamed.renamed, vec![2]);
        let manifest: Value = serde_json::from_slice(&regular(&dir.path().join("bench.json"), true)?)?;
        assert_eq!(manifest["endpoint_labels"]["2"], "Hall temperature");
        // Another device cannot take over endpoint 2: the ledger binds it.
        let before = files(dir.path())?;
        assert!(
            edit(json!({"version":1,"change":[{"endpoint":2,"sources":[
                {"ieee":"1122334455660002","endpoint":1,"kind":"humidity","interview":"sensor.jsonl"}]}]}))
            .is_err()
        );
        assert_eq!(files(dir.path())?, before);
        // An unknown endpoint, or one the same plan removes, cannot be renamed.
        assert!(edit(json!({"version":1,"rename":[{"endpoint":9,"name":"Nowhere"}]})).is_err());
        assert!(
            edit(json!({"version":1,"remove":[2],"rename":[{"endpoint":2,"name":"Gone"}]})).is_err()
        );
        // Another device type is a removal and an addition, not a change.
        assert!(
            edit(json!({"version":1,"change":[{"endpoint":2,"sources":[
                {"ieee":"1122334455660001","endpoint":1,"kind":"humidity","interview":"existing.jsonl"}]}]}))
            .is_err()
        );
        assert_eq!(files(dir.path())?, before);
        let changed = edit(json!({"version":1,"change":[{"endpoint":2,"sources":[
            {"ieee":"1122334455660001","endpoint":1,"kind":"temperature","interview":"existing.jsonl"}]}]}))?;
        assert_eq!(changed.changed, vec![2]);
        let manifest: Value = serde_json::from_slice(&regular(&dir.path().join("bench.json"), true)?)?;
        assert_eq!(
            manifest["sources"],
            json!([{"ieee":"1122334455660001","endpoint":1,"kind":"temperature","interview":"existing.jsonl","matter_endpoint":2}])
        );
        assert_eq!(manifest["endpoint_labels"]["2"], "Hall temperature");
        Ok(())
    }

    #[test]
    fn invalid_evidence_or_unknown_fields_cannot_mutate_or_allocate() -> Result<()> {
        let dir = setup()?;
        let before = files(dir.path())?;
        for change in [
            json!({"kind":"illuminance"}),
            json!({"ieee":"1122334455660099"}),
            json!({"endpoint":2}),
            json!({"interview":"../sensor.jsonl"}),
            json!({"matter_endpoint":90}),
            json!({"unexpected":true}),
        ] {
            let mut proposed = plan(vec![]);
            proposed.add[0].sources[0]
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            let _lock = Store::open(dir.path())?;
            assert!(run(dir.path(), Some(&proposed), true, &crate::validate_manifest).is_err());
            assert_eq!(files(dir.path())?, before);
        }
        Ok(())
    }

    #[test]
    fn live_store_owner_excludes_all_inventory_modes() -> Result<()> {
        let dir = setup()?;
        let plan_file = dir.path().join("plan.json");
        fs::write(&plan_file, br#"{"version":1,"remove":[2]}"#)?;
        let _live = Store::open(dir.path())?;
        let before = files(dir.path())?;
        for flag in ["--inventory", "--inventory-preview", "--inventory-apply"] {
            let mut args = vec![OsString::from(flag)];
            if flag != "--inventory" {
                args.push(plan_file.as_os_str().into());
            }
            args.push(dir.path().as_os_str().into());
            assert!(cli(&args, crate::validate_manifest).is_err());
            assert_eq!(files(dir.path())?, before);
        }
        Ok(())
    }

    #[test]
    fn interrupted_manifest_switch_leaves_reserved_ids_unavailable() -> Result<()> {
        let dir = setup()?;
        let original = regular(&dir.path().join("bench.json"), true)?;
        let (instance, current) = crate::validate_manifest(dir.path(), &original)?;
        let mut candidate: Value = serde_json::from_slice(&original)?;
        canonical_sources(&mut candidate)?;
        assert_eq!(
            propose(&mut candidate, &BTreeSet::from([2]), &plan(vec![]))?,
            vec![3]
        );
        let (_, next) = crate::validate_manifest(dir.path(), &serde_json::to_vec(&candidate)?)?;
        {
            let _lock = Store::open(dir.path())?;
            identity::reconcile(dir.path(), &instance, &current, true, false)?;
            identity::reconcile(dir.path(), &instance, &next, true, false)?;
            // Power loss here leaves the original manifest and a durable reserve.
        }
        assert_eq!(regular(&dir.path().join("bench.json"), true)?, original);
        let preview = Store::inspect(dir.path(), || {
            run(
                dir.path(),
                Some(&plan(vec![])),
                false,
                &crate::validate_manifest,
            )
        })?;
        assert_eq!(preview.added, vec![4]);
        assert!(preview.reserved_endpoints.contains(&3));
        Ok(())
    }

    #[test]
    fn allocator_rejects_exhaustion_duplicate_removal_and_input_symlinks() -> Result<()> {
        let dir = setup()?;
        let mut manifest: Value =
            serde_json::from_slice(&regular(&dir.path().join("bench.json"), true)?)?;
        canonical_sources(&mut manifest)?;
        assert!(
            propose(
                &mut manifest.clone(),
                &(2..=0xfffe).collect(),
                &plan(vec![])
            )
            .is_err()
        );
        assert!(propose(&mut manifest.clone(), &BTreeSet::new(), &plan(vec![2, 2])).is_err());
        assert!(propose(&mut manifest, &BTreeSet::new(), &plan(vec![99])).is_err());
        std::os::unix::fs::symlink(
            dir.path().join("bench.json"),
            dir.path().join("linked.json"),
        )?;
        assert!(regular(&dir.path().join("linked.json"), true).is_err());
        Ok(())
    }
}
