//! Allocations outlive interviews, membership changes, and process restarts.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Zone {
    pub ieee: u64,
    pub endpoint: u8,
    pub kind: u16,
    pub id: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    pub cie: u64,
    pub extended_pan: [u8; 8],
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u8,
    scope: Scope,
    zones: Vec<Zone>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reservations: Vec<Reservation>,
}
/// Imported ID, reserved until an interview establishes the detector's type.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Reservation {
    ieee: u64,
    endpoint: u8,
    id: u8,
}

struct FileState {
    root: PathBuf,
    snapshot: Option<Snapshot>,
    writable: bool,
}
/// Clones share one writer and retain the original directory lock.
#[derive(Clone)]
pub struct EnrollmentStore {
    state: Arc<Mutex<FileState>>,
    _lease: crate::store::StoreLease,
}
/// Verify the committed allocation file in a quiescent backup, without reclaiming
/// staging files or inferring membership from reserved zone numbers.
pub fn verify_backup(root: &std::path::Path, extended_pan: [u8; 8]) -> Result<()> {
    let file =
        crate::store::open_regular(&root.join("ias-zones.json"), File::options().read(true))?;
    let snapshot: Snapshot = serde_json::from_reader(file)?;
    validate(&snapshot)?;
    ensure!(
        snapshot.scope.extended_pan == extended_pan,
        "IAS backup belongs to another network"
    );
    Ok(())
}

impl EnrollmentStore {
    pub(crate) fn open(root: PathBuf, lease: crate::store::StoreLease) -> Result<Self> {
        let snapshot = match crate::store::open_regular(
            &root.join("ias-zones.json"),
            File::options().read(true),
        ) {
            Ok(file) => {
                let s: Snapshot = serde_json::from_reader(file)?;
                validate(&s)?;
                Some(s)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // A completed snapshot was validated above; only staging files are reclaimable.
        for entry in std::fs::read_dir(&root)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("ias-zones.pending.")
            {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(Self {
            state: Arc::new(Mutex::new(FileState {
                root,
                snapshot,
                writable: true,
            })),
            _lease: lease,
        })
    }
    pub(crate) fn bind(&self, scope: Scope) -> Result<()> {
        self._lease.check()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("IAS store poisoned"))?;
        ensure!(state.writable, "IAS durability uncertain; reopen store");
        ensure!(
            scope.cie != 0
                && scope.cie != u64::MAX
                && scope.extended_pan != [0; 8]
                && scope.extended_pan != [255; 8],
            "invalid IAS scope"
        );
        if let Some(old) = &state.snapshot {
            ensure!(
                old.scope == scope,
                "IAS ledger belongs to another coordinator or network"
            );
        } else {
            commit(
                &mut state,
                Snapshot {
                    version: 1,
                    scope,
                    zones: vec![],
                    reservations: vec![],
                },
            )?;
        }
        Ok(())
    }
    pub(crate) fn reserve(
        &self,
        ieee: u64,
        endpoint: u8,
        kind: u16,
        preferred: Option<u8>,
    ) -> Result<Zone> {
        self._lease.check()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("IAS store poisoned"))?;
        ensure!(state.writable, "IAS durability uncertain; reopen store");
        let mut next = state
            .snapshot
            .clone()
            .ok_or_else(|| anyhow::anyhow!("IAS store unbound"))?;
        ensure!(
            ieee != 0 && ieee != u64::MAX && (1..=240).contains(&endpoint),
            "invalid IAS identity"
        );
        if let Some(zone) = next
            .zones
            .iter()
            .find(|z| z.ieee == ieee && z.endpoint == endpoint)
        {
            ensure!(
                zone.kind == kind && preferred.is_none_or(|id| id == zone.id),
                "IAS zone type or ID changed; review its allocation"
            );
            return Ok(*zone);
        }
        let existing = next
            .reservations
            .iter()
            .position(|r| (r.ieee, r.endpoint) == (ieee, endpoint));
        let reserved = existing.map(|index| next.reservations.remove(index).id);
        ensure!(
            reserved.is_none() || preferred.is_none() || reserved == preferred,
            "IAS detector disagrees with imported allocation"
        );
        let free = |id: u8| {
            id != 255
                && !next.zones.iter().any(|z| z.id == id)
                && !next.reservations.iter().any(|r| r.id == id)
        };
        let requested = reserved.or(preferred);
        ensure!(
            requested.is_none_or(free),
            "IAS existing ID conflicts with another zone"
        );
        let id = requested
            .or_else(|| (0..=254).find(|&id| free(id)))
            .ok_or_else(|| anyhow::anyhow!("IAS zone table full"))?;
        let zone = Zone {
            ieee,
            endpoint,
            kind,
            id,
        };
        next.zones.push(zone);
        commit(&mut state, next)?;
        Ok(zone)
    }
    /// Read a stopped Rust MQTT bridge's IAS database through redb's read-only API.
    /// Its schema records IDs and profiles but no ZoneType. Keep the IDs occupied
    /// without granting enrollment or inferring a detector type or current membership.
    pub fn import_reservations(
        &self,
        path: &std::path::Path,
        extended_pan: [u8; 8],
    ) -> Result<usize> {
        use redb::{ReadOnlyDatabase, ReadableDatabase, ReadableTable, TableDefinition};
        let owner: TableDefinition<u8, u64> = TableDefinition::new("cie_v1");
        let rows: TableDefinition<(u64, u8), (u16, u8, bool)> = TableDefinition::new("zones_v1");
        let departed: TableDefinition<u64, ()> = TableDefinition::new("departed_v1");
        let source = ReadOnlyDatabase::open(path)?;
        let read = source.begin_read()?;
        let owners = read.open_table(owner)?;
        let cie = owners
            .get(0)?
            .ok_or_else(|| anyhow::anyhow!("IAS source has no coordinator identity"))?
            .value();
        let scope = Scope { cie, extended_pan };
        self._lease.check()?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("IAS store poisoned"))?;
        ensure!(state.writable, "IAS durability uncertain; reopen store");
        let mut next = state.snapshot.clone().unwrap_or_else(|| Snapshot {
            version: 1,
            scope,
            zones: vec![],
            reservations: vec![],
        });
        ensure!(
            next.scope == scope,
            "IAS import belongs to another coordinator or network"
        );
        let left = read.open_table(departed)?;
        let mut added = 0;
        for row in read.open_table(rows)?.iter()? {
            let (peer, value) = row?;
            let (ieee, endpoint) = peer.value();
            let (profile, id, confirmed) = value.value();
            ensure!(
                ieee != 0
                    && ieee != u64::MAX
                    && (1..=240).contains(&endpoint)
                    && matches!(profile, 0x0104 | 0xc05e)
                    && left.get(ieee)?.is_none(),
                "invalid IAS source membership"
            );
            if id == 255 {
                ensure!(!confirmed, "unassigned IAS zone is confirmed");
                continue;
            }
            let previous = next
                .zones
                .iter()
                .map(|z| (z.ieee, z.endpoint, z.id))
                .chain(next.reservations.iter().map(|r| (r.ieee, r.endpoint, r.id)))
                .find(|&(i, e, _)| (i, e) == (ieee, endpoint));
            if let Some((_, _, old)) = previous {
                ensure!(old == id, "conflicting IAS allocation");
            } else {
                next.reservations.push(Reservation { ieee, endpoint, id });
                added += 1;
            }
        }
        validate(&next)?;
        if added != 0 || state.snapshot.is_none() {
            commit(&mut state, next)?;
        }
        Ok(added)
    }
    pub(crate) fn find(&self, ieee: u64, endpoint: u8) -> Result<Option<Zone>> {
        self._lease.check()?;
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("IAS store poisoned"))?;
        ensure!(state.writable, "IAS durability uncertain; reopen store");
        Ok(state
            .snapshot
            .as_ref()
            .and_then(|s| {
                s.zones
                    .iter()
                    .find(|z| z.ieee == ieee && z.endpoint == endpoint)
            })
            .copied())
    }
}
fn validate(s: &Snapshot) -> Result<()> {
    ensure!(
        s.version == 1
            && s.scope.cie != 0
            && s.scope.cie != u64::MAX
            && s.scope.extended_pan != [0; 8]
            && s.scope.extended_pan != [255; 8],
        "invalid IAS ledger"
    );
    let mut ids = std::collections::BTreeSet::new();
    let mut peers = std::collections::BTreeSet::new();
    for (ieee, endpoint, id) in s
        .zones
        .iter()
        .map(|z| (z.ieee, z.endpoint, z.id))
        .chain(s.reservations.iter().map(|r| (r.ieee, r.endpoint, r.id)))
    {
        ensure!(
            ieee != 0
                && ieee != u64::MAX
                && (1..=240).contains(&endpoint)
                && id != 255
                && ids.insert(id)
                && peers.insert((ieee, endpoint)),
            "invalid or duplicate IAS allocation"
        );
    }
    Ok(())
}
fn commit(state: &mut FileState, next: Snapshot) -> Result<()> {
    ensure!(state.writable, "IAS durability uncertain; reopen store");
    validate(&next)?;
    let mut tmp = tempfile::Builder::new()
        .prefix("ias-zones.pending.")
        .tempfile_in(&state.root)?;
    serde_json::to_writer(&mut tmp, &next)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(state.root.join("ias-zones.json"))?;
    state.writable = false;
    File::open(&state.root)?.sync_all()?;
    state.snapshot = Some(next);
    state.writable = true;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_preserves_ids_without_promoting_imported_rows_to_verified_zones() -> Result<()> {
        use redb::{Database, TableDefinition};
        let temp = tempfile::tempdir()?;
        let from = temp.path().join("source.redb");
        let owner: TableDefinition<u8, u64> = TableDefinition::new("cie_v1");
        let rows: TableDefinition<(u64, u8), (u16, u8, bool)> = TableDefinition::new("zones_v1");
        let departed: TableDefinition<u64, ()> = TableDefinition::new("departed_v1");
        {
            let db = Database::create(&from)?;
            let write = db.begin_write()?;
            write.open_table(owner)?.insert(0, 7)?;
            write.open_table(rows)?.insert((101, 1), (0x104, 0, true))?;
            write
                .open_table(rows)?
                .insert((102, 1), (0x104, 255, false))?;
            write.open_table(departed)?.insert(104, ())?;
            write.commit()?;
        }
        let to = temp.path().join("target");
        let scope = Scope {
            cie: 7,
            extended_pan: [1; 8],
        };
        {
            let ledger = crate::store::Store::open(&to)?.ias()?;
            assert_eq!(ledger.import_reservations(&from, scope.extended_pan)?, 1);
            assert_eq!(ledger.import_reservations(&from, scope.extended_pan)?, 0);
            assert!(ledger.find(101, 1)?.is_none());
            assert_eq!(ledger.reserve(103, 1, 0x15, None)?.id, 1);
            assert!(ledger.reserve(101, 1, 0x0d, Some(3)).is_err());
        }
        let ledger = crate::store::Store::open(&to)?.ias()?;
        assert!(ledger.bind(Scope { cie: 8, ..scope }).is_err());
        ledger.bind(scope)?;
        assert_eq!(ledger.reserve(101, 1, 0x0d, None)?.id, 0);
        assert!(ledger.import_reservations(&from, [2; 8]).is_err());
        assert_eq!(ledger.import_reservations(&from, scope.extended_pan)?, 0);
        Ok(())
    }
    #[test]
    fn allocations_are_unique_durable_scoped_and_bounded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = crate::store::Store::open(dir.path())?;
        let db = store.ias()?;
        let scope = Scope {
            cie: 1,
            extended_pan: [2; 8],
        };
        db.bind(scope)?;
        for n in 1..=255 {
            let z = db.reserve(n, 1, 0x15, None)?;
            assert_eq!(z.id, n as u8 - 1);
            assert_eq!(db.reserve(n, 1, 0x15, None)?, z);
        }
        assert!(db.reserve(256, 1, 0x15, None).is_err());
        assert!(db.reserve(1, 1, 0x2a, None).is_err());
        assert!(db.bind(Scope { cie: 2, ..scope }).is_err());
        drop(store);
        assert!(crate::store::Store::open(dir.path()).is_err()); // session retains lock
        drop(db);
        let mut store = crate::store::Store::open(dir.path())?;
        let db = store.ias()?;
        db.bind(scope)?;
        assert_eq!(db.find(255, 1)?.unwrap().id, 254);
        Ok(())
    }
    #[test]
    fn existing_enrollment_can_be_adopted_without_reassigning_its_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = crate::store::Store::open(dir.path())?;
        let db = store.ias()?;
        db.bind(Scope {
            cie: 1,
            extended_pan: [2; 8],
        })?;
        assert_eq!(db.reserve(1, 1, 0x15, Some(17))?.id, 17);
        assert_eq!(db.reserve(2, 1, 0x15, None)?.id, 0);
        assert!(db.reserve(3, 1, 0x15, Some(17)).is_err());
        assert!(db.reserve(1, 1, 0x15, Some(18)).is_err());
        Ok(())
    }
    #[test]
    fn corruption_never_creates_an_empty_table() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("ias-zones.json"), "{")?;
        let mut store = crate::store::Store::open(dir.path())?;
        assert!(store.ias().is_err());
        Ok(())
    }
}
