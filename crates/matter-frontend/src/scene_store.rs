//! Independent, bounded scene tables with recoverable migration and fabric cleanup.
//!
//! Each partition identifies its endpoint. Open addressing allocates vendor keys
//! without assuming that every possible endpoint ID fits the vendor key range.
//! Empty partitions retain their identity; a removed/re-added endpoint cannot
//! accidentally inherit another endpoint's scenes. No allocator index is needed.
use super::{CurrentScene, SCENES_KEY, SceneEntry, ScenesStateInner};
use rs_matter::{
    cert::CertRef,
    error::{Error, ErrorCode},
    persist::{KvBlobStoreAccess, Persist, VENDOR_KEYS_START},
    tlv::{FromTLV, TLV, TLVElement, TLVTag, TLVWrite, TlvError, TlvErrorCode, ToTLV},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU8,
};

// +2 is fan state; +3 is the unowned legacy epoch file, retained for recovery.
// +0x100 .. +0x10ff holds NodeLabel pages.
const OWNERS_KEY: u16 = VENDOR_KEYS_START + 4;
const TABLES_START: u16 = VENDOR_KEYS_START + 0x1100;
const TABLE_KEYS: u32 = u16::MAX as u32 + 1 - TABLES_START as u32;
const EPOCH_BYTES: usize = 256 * 8;
const META_MAGIC: &[u8; 4] = b"SCN3";
const META_HEADER: usize = 4 + 16 + EPOCH_BYTES;
const OWNER_BYTES: usize = 65 + 8 + 8;

/// Stable across operational key/NOC rotation, but distinct for another root,
/// fabric or node. These are public identity fields, never private keys.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Owner([u8; OWNER_BYTES]);
type Owners = BTreeMap<NonZeroU8, Owner>;

fn durable_owners(
    kv: impl KvBlobStoreAccess,
    indices: impl IntoIterator<Item = NonZeroU8>,
) -> Result<Owners, Error> {
    let mut owners = Owners::new();
    let mut persistence = Persist::strict(kv);
    for index in indices {
        let owner = persistence.load(
            rs_matter::persist::FABRIC_KEYS_START + u16::from(index.get()),
            |data| {
                let fabric = rs_matter_node_core::fabric::Fabric::from_tlv(&TLVElement::new(data))?;
                if fabric.fab_idx() != index {
                    return Err(ErrorCode::InvalidData.into());
                }
                let mut bytes = [0; OWNER_BYTES];
                let root = CertRef::new(TLVElement::new(fabric.root_ca()));
                let public_key = root.pubkey()?;
                if public_key.len() != 65 || public_key[0] != 4 {
                    return Err(ErrorCode::InvalidData.into());
                }
                bytes[..65].copy_from_slice(public_key);
                bytes[65..73].copy_from_slice(&fabric.fabric_id().to_le_bytes());
                bytes[73..].copy_from_slice(&fabric.node_id().to_le_bytes());
                Ok(Owner(bytes))
            },
        )?;
        if let Some(owner) = owner {
            owners.insert(index, owner);
        }
    }
    if owners.len() > rs_matter_node_core::fabric::MAX_FABRICS {
        return Err(ErrorCode::ResourceExhausted.into());
    }
    Ok(owners)
}

#[derive(Clone)]
struct Ownership {
    incarnation: [u8; 16],
    epochs: [u64; 256],
    owners: Owners,
}
impl Default for Ownership {
    fn default() -> Self {
        Self {
            incarnation: rand::random(),
            epochs: [0; 256],
            owners: Owners::new(),
        }
    }
}
impl Ownership {
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let header = META_HEADER;
        if bytes.get(..4) != Some(META_MAGIC.as_slice()) || bytes.len() < header + 2 {
            return Err(ErrorCode::InvalidData.into());
        }
        let count = usize::from(u16::from_le_bytes(
            bytes[header..header + 2].try_into().unwrap(),
        ));
        if bytes.len() != header + 2 + count * (1 + OWNER_BYTES) {
            return Err(ErrorCode::InvalidData.into());
        }
        let incarnation = bytes[4..20].try_into().unwrap();
        let epochs = decode_epochs(&bytes[20..header])?;
        let mut owners = Owners::new();
        for row in bytes[header + 2..].chunks_exact(1 + OWNER_BYTES) {
            let fabric = NonZeroU8::new(row[0])
                .filter(|index| index.get() < 255)
                .ok_or(ErrorCode::InvalidData)?;
            let owner = Owner(row[1..].try_into().unwrap());
            if owner.0[0] != 4 || owners.insert(fabric, owner).is_some() {
                return Err(ErrorCode::InvalidData.into());
            }
        }
        Ok(Self {
            incarnation,
            epochs,
            owners,
        })
    }
    fn store(&self, kv: impl KvBlobStoreAccess) -> Result<(), Error> {
        Persist::strict(kv).store(OWNERS_KEY, |output| {
            let len = META_HEADER + 2 + self.owners.len() * (1 + OWNER_BYTES);
            let bytes = output.get_mut(..len).ok_or(ErrorCode::NoSpace)?;
            bytes[..4].copy_from_slice(META_MAGIC);
            bytes[4..20].copy_from_slice(&self.incarnation);
            for (slot, value) in bytes[20..META_HEADER].chunks_exact_mut(8).zip(self.epochs) {
                slot.copy_from_slice(&value.to_le_bytes());
            }
            bytes[META_HEADER..META_HEADER + 2]
                .copy_from_slice(&(self.owners.len() as u16).to_le_bytes());
            for (slot, (fabric, owner)) in bytes[META_HEADER + 2..]
                .chunks_exact_mut(1 + OWNER_BYTES)
                .zip(&self.owners)
            {
                slot[0] = fabric.get();
                slot[1..].copy_from_slice(&owner.0);
            }
            Ok(Some(len))
        })
    }
    fn reconciled(&self, current: Owners) -> Result<Self, Error> {
        let mut next = self.clone();
        for index in 1..255u8 {
            let fabric = NonZeroU8::new(index).unwrap();
            if self.owners.get(&fabric) != current.get(&fabric) {
                next.epochs[usize::from(index)] = next.epochs[usize::from(index)]
                    .checked_add(1)
                    .ok_or(ErrorCode::ResourceExhausted)?;
            }
        }
        next.owners = current;
        Ok(next)
    }
}

pub(super) struct SceneStore<const N: usize, const M: usize> {
    pub tables: BTreeMap<u16, ScenesStateInner<N, M>>,
    keys: BTreeMap<u16, u16>,
    configured: BTreeSet<u16>,
    ownership: Ownership,
}

impl<const N: usize, const M: usize> SceneStore<N, M> {
    pub fn new(endpoints: impl IntoIterator<Item = u16>) -> Self {
        Self {
            tables: BTreeMap::new(),
            keys: BTreeMap::new(),
            configured: endpoints.into_iter().collect(),
            ownership: Ownership::default(),
        }
    }

    pub fn load(&mut self, kv: impl KvBlobStoreAccess) -> Result<(), Error> {
        let current = durable_owners(&kv, (1..255u8).map(|index| NonZeroU8::new(index).unwrap()))?;
        let mut persistence = Persist::strict(&kv);
        let stored = persistence.load(OWNERS_KEY, Ownership::decode)?;
        let mut ownership = stored.clone().unwrap_or_default();
        // This commit closes the deletion-before-lifecycle crash window. Missing
        // credentials revoke all endpoint partitions, including retired ones,
        // before another controller can commission into the vacated index.
        if stored.is_none() || ownership.owners != current {
            ownership = ownership.reconciled(current)?;
            ownership.store(&kv)?;
        }
        let mut legacy_found = persistence.load(SCENES_KEY, |_| Ok(()))?.is_some();
        let endpoints = self.configured.clone();
        let mut tables = BTreeMap::new();
        let mut keys = BTreeMap::new();
        for endpoint in endpoints {
            let mut found = None;
            for key in candidate_keys(endpoint) {
                let occupied = persistence.load_tlv::<Partition<N, M>>(key)?;
                match occupied {
                    Some(mut partition)
                        if partition.owners.is_some()
                            && partition.incarnation.is_some()
                            && partition.endpoint == endpoint =>
                    {
                        partition.retain_authority(&ownership);
                        found = Some((key, partition.inner));
                        break;
                    }
                    Some(partition) => {
                        // Never attach an unowned legacy table to whoever now
                        // occupies that local fabric index. Keep its blob intact.
                        legacy_found |=
                            partition.owners.is_none() || partition.incarnation.is_none();
                    }
                    None => {
                        let inner = ScenesStateInner::new();
                        // Commit this complete partition before publishing it. If
                        // startup is interrupted, it wins over the legacy copy.
                        persistence.store_tlv(
                            key,
                            PartitionRef {
                                endpoint,
                                inner: &inner,
                                ownership: &ownership,
                            },
                        )?;
                        found = Some((key, inner));
                        break;
                    }
                }
            }
            let (key, mut inner) = found.ok_or(ErrorCode::ResourceExhausted)?;
            for current in &mut inner.current_per_fabric {
                current.valid = false;
            }
            inner.bump_info_dataver();
            tables.insert(endpoint, inner);
            keys.insert(endpoint, key);
        }
        if legacy_found {
            eprintln!(
                "Legacy scene data has no verified fabric owner and was retained privately, not activated. See docs/SCENE-STORAGE.md before recovery."
            );
        }
        self.ownership = ownership;
        self.tables = tables;
        self.keys = keys;
        Ok(())
    }

    pub fn save(
        &mut self,
        kv: impl KvBlobStoreAccess,
        endpoint: u16,
        inner: &ScenesStateInner<N, M>,
    ) -> Result<(), Error> {
        let key = self
            .keys
            .get(&endpoint)
            .copied()
            .ok_or(ErrorCode::InvalidState)?;
        if inner.table.iter().any(|row| row.endpoint_id != endpoint)
            || inner
                .current_per_fabric
                .iter()
                .any(|row| row.endpoint_id != endpoint)
        {
            return Err(ErrorCode::InvalidState.into());
        }
        // Only currently tracked owners and this mutation's owners can affect
        // this table. Avoid rescanning every possible credential slot per write.
        let indices = self
            .ownership
            .owners
            .keys()
            .copied()
            .chain(inner.table.iter().map(|row| row.fab_idx))
            .chain(inner.current_per_fabric.iter().map(|row| row.fab_idx))
            .collect::<BTreeSet<_>>();
        let current = durable_owners(&kv, indices)?;
        if self.ownership.owners != current {
            let lost: BTreeSet<_> = self
                .ownership
                .owners
                .iter()
                .filter(|(fabric, owner)| current.get(fabric) != Some(*owner))
                .map(|(fabric, _)| *fabric)
                .collect();
            let next = self.ownership.reconciled(current)?;
            next.store(&kv)?;
            self.ownership = next;
            if !lost.is_empty() {
                for table in self.tables.values_mut() {
                    table.table.retain(|row| !lost.contains(&row.fab_idx));
                    table
                        .current_per_fabric
                        .retain(|row| !lost.contains(&row.fab_idx));
                    table.bump_info_dataver();
                }
                // The caller staged against a previous owner. It must retry
                // against reconciled state, never relabel those rows as new.
                return Err(ErrorCode::InvalidState.into());
            }
        }
        if inner
            .table
            .iter()
            .map(|row| row.fab_idx)
            .chain(inner.current_per_fabric.iter().map(|row| row.fab_idx))
            .any(|fabric| !self.ownership.owners.contains_key(&fabric))
        {
            return Err(ErrorCode::InvalidState.into());
        }
        Persist::strict(kv).store_tlv(
            key,
            PartitionRef {
                endpoint,
                inner,
                ownership: &self.ownership,
            },
        )
    }

    /// Commit revocation before pruning any partition. A retired endpoint's old
    /// table is filtered against this generation if it is later configured again.
    /// Thus a reused FabricIndex cannot recover scenes from the removed fabric.
    pub fn remove_fabric(
        &mut self,
        kv: impl KvBlobStoreAccess,
        fabric: Option<NonZeroU8>,
    ) -> Result<(), Error> {
        let mut next = self.ownership.clone();
        for (index, epoch) in next.epochs.iter_mut().enumerate() {
            if fabric.is_none_or(|fabric| usize::from(fabric.get()) == index) {
                *epoch = epoch.checked_add(1).ok_or(ErrorCode::ResourceExhausted)?;
            }
        }
        next.owners
            .retain(|index, _| fabric.is_some_and(|fabric| fabric != *index));
        next.store(kv)?;
        self.ownership = next;
        for inner in self.tables.values_mut() {
            inner
                .table
                .retain(|row| fabric.is_some_and(|fabric| row.fab_idx != fabric));
            inner
                .current_per_fabric
                .retain(|row| fabric.is_some_and(|fabric| row.fab_idx != fabric));
            inner.bump_info_dataver();
        }
        Ok(())
    }
}

fn decode_epochs(bytes: &[u8]) -> Result<[u64; 256], Error> {
    if bytes.len() != EPOCH_BYTES {
        return Err(ErrorCode::InvalidData.into());
    }
    Ok(std::array::from_fn(|index| {
        u64::from_le_bytes(bytes[index * 8..index * 8 + 8].try_into().unwrap())
    }))
}

fn candidate_keys(endpoint: u16) -> impl Iterator<Item = u16> {
    (0..TABLE_KEYS).map(move |offset| {
        (u32::from(TABLES_START) + (u32::from(endpoint) + offset) % TABLE_KEYS) as u16
    })
}

struct PartitionRef<'a, const N: usize, const M: usize> {
    endpoint: u16,
    inner: &'a ScenesStateInner<N, M>,
    ownership: &'a Ownership,
}
impl<const N: usize, const M: usize> ToTLV for PartitionRef<'_, N, M> {
    fn to_tlv<W: TLVWrite>(&self, tag: &TLVTag, mut writer: W) -> Result<(), TlvError> {
        writer.start_struct(tag)?;
        self.endpoint.to_tlv(&TLVTag::Context(0), &mut writer)?;
        self.inner.to_tlv(&TLVTag::Context(1), &mut writer)?;
        writer.start_array(&TLVTag::Context(2))?;
        let fabrics: BTreeSet<_> = self
            .inner
            .table
            .iter()
            .map(|row| row.fab_idx)
            .chain(self.inner.current_per_fabric.iter().map(|row| row.fab_idx))
            .collect();
        for fabric in fabrics {
            writer.start_struct(&TLVTag::Anonymous)?;
            fabric.to_tlv(&TLVTag::Context(0), &mut writer)?;
            self.ownership.epochs[usize::from(fabric.get())]
                .to_tlv(&TLVTag::Context(1), &mut writer)?;
            writer.end_container()?;
        }
        writer.end_container()?;
        writer.start_array(&TLVTag::Context(3))?;
        for fabric in self
            .inner
            .table
            .iter()
            .map(|row| row.fab_idx)
            .chain(self.inner.current_per_fabric.iter().map(|row| row.fab_idx))
            .collect::<BTreeSet<_>>()
        {
            let owner = self
                .ownership
                .owners
                .get(&fabric)
                .ok_or(TlvErrorCode::InvalidValue)?;
            writer.start_struct(&TLVTag::Anonymous)?;
            fabric.to_tlv(&TLVTag::Context(0), &mut writer)?;
            writer.str(&TLVTag::Context(1), &owner.0)?;
            writer.end_container()?;
        }
        writer.end_container()?;
        writer.str(&TLVTag::Context(4), &self.ownership.incarnation)?;
        writer.end_container()
    }
    fn tlv_iter(&self, _tag: TLVTag) -> impl Iterator<Item = Result<TLV<'_>, TlvError>> {
        core::iter::empty()
    }
}

struct Partition<const N: usize, const M: usize> {
    endpoint: u16,
    inner: ScenesStateInner<N, M>,
    epochs: BTreeMap<NonZeroU8, u64>,
    owners: Option<Owners>,
    incarnation: Option<[u8; 16]>,
}
impl<const N: usize, const M: usize> Partition<N, M> {
    fn retain_authority(&mut self, current: &Ownership) {
        let keep = |fabric: NonZeroU8| {
            self.incarnation == Some(current.incarnation)
                && self.epochs.get(&fabric).copied()
                    == Some(current.epochs[usize::from(fabric.get())])
                && current.owners.get(&fabric).is_some_and(|owner| {
                    self.owners.as_ref().and_then(|owners| owners.get(&fabric)) == Some(owner)
                })
        };
        self.inner
            .table
            .retain(|row: &SceneEntry<M>| keep(row.fab_idx));
        self.inner
            .current_per_fabric
            .retain(|row: &CurrentScene| keep(row.fab_idx));
    }
}
impl<'a, const N: usize, const M: usize> FromTLV<'a> for Partition<N, M> {
    fn from_tlv(element: &TLVElement<'a>) -> Result<Self, TlvError> {
        let fields = element.structure()?;
        let endpoint = u16::from_tlv(&fields.ctx(0)?)?;
        let inner = ScenesStateInner::<N, M>::from_tlv(&fields.ctx(1)?)?;
        if inner.table.iter().any(|row| row.endpoint_id != endpoint)
            || inner
                .current_per_fabric
                .iter()
                .any(|row| row.endpoint_id != endpoint)
        {
            return Err(TlvErrorCode::InvalidValue.into());
        }
        let mut epochs = BTreeMap::new();
        for row in fields.ctx(2)?.array()?.iter() {
            let row = row?.structure()?;
            let fabric = NonZeroU8::from_tlv(&row.ctx(0)?)?;
            if epochs
                .insert(fabric, u64::from_tlv(&row.ctx(1)?)?)
                .is_some()
            {
                return Err(TlvErrorCode::InvalidValue.into());
            }
        }
        let stored_owners = fields.find_ctx(3)?;
        let owners = if stored_owners.is_empty() {
            None
        } else {
            let mut owners = Owners::new();
            for row in stored_owners.array()?.iter() {
                let row = row?.structure()?;
                let fabric = NonZeroU8::from_tlv(&row.ctx(0)?)?;
                let owner = Owner(
                    row.ctx(1)?
                        .str()?
                        .try_into()
                        .map_err(|_| TlvErrorCode::InvalidValue)?,
                );
                if owner.0[0] != 4 || owners.insert(fabric, owner).is_some() {
                    return Err(TlvErrorCode::InvalidValue.into());
                }
            }
            Some(owners)
        };
        let stored_incarnation = fields.find_ctx(4)?;
        let incarnation = if stored_incarnation.is_empty() {
            None
        } else {
            Some(
                stored_incarnation
                    .str()?
                    .try_into()
                    .map_err(|_| TlvErrorCode::InvalidValue)?,
            )
        };
        Ok(Self {
            endpoint,
            inner,
            epochs,
            owners,
            incarnation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::MAX_EXT_FIELDS_LEN;
    use super::*;
    use rs_matter::{
        cert::{
            MAX_CERT_TLV_AND_ASN1_LEN,
            r#gen::{CertGenerator, CertType, IssuerDN, SubjectDN, Validity},
        },
        crypto::{
            CanonPkcPublicKey, CanonPkcSecretKey, Crypto, PublicKey, SecretKey, SigningSecretKey,
            default_crypto,
        },
        dm::devices::test::DAC_PRIVKEY,
        persist::{FABRIC_KEYS_START, KV_BUF_SIZE, KvBlobStore, MemKvBlobStore, SharedKvBlobStore},
        utils::{cell::RefCell, storage::Vec, sync::blocking::Mutex},
    };
    use rs_matter_node_core::fabric::{FabricPersist, Fabrics};
    use std::{cell::Cell, rc::Rc};

    /// Fresh real credentials keep the persistence path under test identical to
    /// serving code without storing any fixture private keys in the repository.
    struct Authority {
        key: CanonPkcSecretKey,
        certificate: std::vec::Vec<u8>,
    }
    impl Authority {
        fn new() -> Self {
            let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
            let root = crypto.generate_secret_key().unwrap();
            let mut key = CanonPkcSecretKey::new();
            root.write_canon(&mut key).unwrap();
            let mut public = CanonPkcPublicKey::new();
            root.pub_key().unwrap().write_canon(&mut public).unwrap();
            let mut buffer = [0; MAX_CERT_TLV_AND_ASN1_LEN];
            let len = CertGenerator::new(&mut buffer)
                .generate(
                    &crypto,
                    CertType::Rcac,
                    &[1],
                    Validity {
                        not_before: 0,
                        not_after: 0,
                    },
                    SubjectDN {
                        node_id: None,
                        fabric_id: None,
                        cat_ids: &[],
                        ca_id: Some(1),
                    },
                    IssuerDN {
                        ca_id: None,
                        fabric_id: None,
                        is_rcac: false,
                    },
                    public.reference(),
                    None,
                    &root,
                )
                .unwrap();
            Self {
                key,
                certificate: buffer[..len].to_vec(),
            }
        }
        fn add(&self, fabrics: &mut Fabrics, fabric: u64, node: u64) {
            let crypto = default_crypto(rand::rng(), DAC_PRIVKEY);
            let root = crypto.secret_key(self.key.reference()).unwrap();
            let mut root_public = CanonPkcPublicKey::new();
            root.pub_key()
                .unwrap()
                .write_canon(&mut root_public)
                .unwrap();
            let secret = crypto.generate_secret_key().unwrap();
            let mut key = CanonPkcSecretKey::new();
            secret.write_canon(&mut key).unwrap();
            let mut public = CanonPkcPublicKey::new();
            secret.pub_key().unwrap().write_canon(&mut public).unwrap();
            let mut buffer = [0; MAX_CERT_TLV_AND_ASN1_LEN];
            let len = CertGenerator::new(&mut buffer)
                .generate(
                    &crypto,
                    CertType::Noc,
                    &[2],
                    Validity {
                        not_before: 0,
                        not_after: 0,
                    },
                    SubjectDN {
                        node_id: Some(node),
                        fabric_id: Some(fabric),
                        cat_ids: &[],
                        ca_id: None,
                    },
                    IssuerDN {
                        ca_id: Some(1),
                        fabric_id: None,
                        is_rcac: true,
                    },
                    public.reference(),
                    Some(root_public.reference()),
                    &root,
                )
                .unwrap();
            fabrics
                .add(
                    &crypto,
                    key.reference(),
                    &self.certificate,
                    &buffer[..len],
                    &[],
                    None,
                    0xFFF1,
                    1,
                )
                .unwrap();
        }
        fn save(&self, access: impl KvBlobStoreAccess, count: u64) {
            let mut fabrics = Fabrics::new();
            for index in 1..=count {
                self.add(&mut fabrics, index, index + 100);
            }
            let mut persist = FabricPersist::new(access);
            for fabric in fabrics.iter() {
                persist.store(fabric).unwrap();
            }
            persist.run().unwrap();
        }
    }
    fn seed(access: impl KvBlobStoreAccess) -> Authority {
        let authority = Authority::new();
        authority.save(access, 3);
        authority
    }

    fn row(endpoint: u16, fabric: u8, scene: u8) -> SceneEntry {
        SceneEntry {
            fab_idx: NonZeroU8::new(fabric).unwrap(),
            endpoint_id: endpoint,
            group_id: 1,
            scene_id: scene,
            transition_time: 0,
            extension_fields: Vec::new(),
            data: Vec::new(),
        }
    }

    #[derive(Clone)]
    struct FailKey {
        memory: MemKvBlobStore,
        fail: Rc<Cell<Option<u16>>>,
        after: Rc<Cell<bool>>,
    }
    impl KvBlobStore for FailKey {
        fn load<'a>(&mut self, key: u16, buffer: &'a mut [u8]) -> Result<Option<&'a [u8]>, Error> {
            self.memory.load(key, buffer)
        }
        fn store(&mut self, key: u16, data: &[u8], buffer: &mut [u8]) -> Result<(), Error> {
            if self.fail.get() == Some(key) && !self.after.get() {
                return Err(ErrorCode::Failure.into());
            }
            self.memory.store(key, data, buffer)?;
            if self.fail.get() == Some(key) {
                return Err(ErrorCode::Failure.into());
            }
            Ok(())
        }
        fn remove(&mut self, key: u16, buffer: &mut [u8]) -> Result<(), Error> {
            self.memory.remove(key, buffer)
        }
    }

    #[test]
    fn endpoint_tables_are_independent_and_fit_the_actual_storage_buffer() {
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory.clone(), &buffer);
        Authority::new().save(&access, 5);
        let mut store = SceneStore::<128, { MAX_EXT_FIELDS_LEN }>::new([60_000, 65_534]);
        store.load(&access).unwrap();
        for endpoint in [60_000, 65_534] {
            let table = store.tables.get_mut(&endpoint).unwrap();
            for index in 0..128 {
                let mut entry = row(endpoint, index % 5 + 1, index);
                entry
                    .extension_fields
                    .extend_from_slice(&[0; MAX_EXT_FIELDS_LEN])
                    .unwrap();
                entry.data.extend_from_slice(&[0; 16]).unwrap();
                entry.group_id = 0xff00;
                entry.transition_time = 60_000_000;
                table.table.push(entry).unwrap();
            }
            for fabric in 1..=5 {
                table
                    .current_per_fabric
                    .push(CurrentScene {
                        fab_idx: NonZeroU8::new(fabric).unwrap(),
                        endpoint_id: endpoint,
                        group_id: 0xff00,
                        scene_id: 127,
                        valid: true,
                    })
                    .unwrap();
            }
            store
                .save(&access, endpoint, &store.tables[&endpoint].clone())
                .unwrap();
        }
        let mut restored = SceneStore::<128, { MAX_EXT_FIELDS_LEN }>::new([60_000, 65_534]);
        restored.load(&access).unwrap();
        assert_eq!(restored.tables[&60_000].table.len(), 128);
        assert_eq!(restored.tables[&65_534].table.len(), 128);
        assert_ne!(restored.keys[&60_000], restored.keys[&65_534]);
    }

    #[test]
    fn colliding_endpoint_keys_preserve_both_identities_across_restart() {
        let first = 2;
        let second = (TABLE_KEYS + u32::from(first)) as u16;
        assert_eq!(candidate_keys(first).next(), candidate_keys(second).next());
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        seed(&access);
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([first, second]);
        store.load(&access).unwrap();
        for endpoint in [first, second] {
            store
                .tables
                .get_mut(&endpoint)
                .unwrap()
                .table
                .push(row(endpoint, 1, 7))
                .unwrap();
            store
                .save(&access, endpoint, &store.tables[&endpoint].clone())
                .unwrap();
        }
        let old_keys = store.keys.clone();
        let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([second, first]);
        restored.load(&access).unwrap();
        assert_eq!(restored.keys, old_keys);
        assert_eq!(restored.tables[&second].table[0].endpoint_id, second);
    }

    #[test]
    fn removal_revokes_retired_endpoint_records_before_a_fabric_index_is_reused() {
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        seed(&access);
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        store.load(&access).unwrap();
        for endpoint in [20, 170] {
            for fabric in [1, 2] {
                store
                    .tables
                    .get_mut(&endpoint)
                    .unwrap()
                    .table
                    .push(row(endpoint, fabric, 7))
                    .unwrap();
            }
            store
                .save(&access, endpoint, &store.tables[&endpoint].clone())
                .unwrap();
        }
        // Endpoint170 is absent from the active configuration at removal.
        let mut active = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        active.load(&access).unwrap();
        active.remove_fabric(&access, NonZeroU8::new(1)).unwrap();
        let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([170]);
        restored.load(&access).unwrap();
        assert_eq!(restored.tables[&170].table.len(), 1);
        assert_eq!(restored.tables[&170].table[0].fab_idx.get(), 2);
        restored
            .tables
            .get_mut(&170)
            .unwrap()
            .table
            .push(row(170, 1, 8))
            .unwrap();
        restored
            .save(&access, 170, &restored.tables[&170].clone())
            .unwrap();
        let mut again = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        again.load(&access).unwrap();
        assert!(
            !again.tables[&20]
                .table
                .iter()
                .any(|row| row.fab_idx.get() == 1)
        );
        assert!(
            again.tables[&170]
                .table
                .iter()
                .any(|row| row.fab_idx.get() == 1 && row.scene_id == 8)
        );
        again.remove_fabric(&access, None).unwrap();
        let mut reset = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        reset.load(&access).unwrap();
        assert!(reset.tables.values().all(|table| table.table.is_empty()));
    }

    #[test]
    fn interrupted_legacy_quarantine_preserves_unproved_original_without_activating_it() {
        let memory = MemKvBlobStore::default();
        let fail = Rc::new(Cell::new(None));
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(
            FailKey {
                memory: memory.clone(),
                fail: fail.clone(),
                after: Rc::new(Cell::new(false)),
            },
            &buffer,
        );
        seed(&access);
        let mut legacy = ScenesStateInner::<8, { MAX_EXT_FIELDS_LEN }>::new();
        legacy.table.push(row(20, 1, 7)).unwrap();
        legacy.table.push(row(170, 2, 8)).unwrap();
        Persist::strict(&access)
            .store_tlv(SCENES_KEY, &legacy)
            .unwrap();
        fail.set(candidate_keys(170).next());
        let mut partial = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        assert!(partial.load(&access).is_err());
        assert!(
            Persist::strict(&access)
                .load(SCENES_KEY, |_| Ok(()))
                .unwrap()
                .is_some()
        );
        assert!(
            Persist::strict(&access)
                .load(candidate_keys(20).next().unwrap(), |_| Ok(()))
                .unwrap()
                .is_some()
        );
        fail.set(None);
        let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        restored.load(&access).unwrap();
        assert!(restored.tables[&20].table.is_empty());
        assert!(restored.tables[&170].table.is_empty());
        assert!(
            Persist::strict(&access)
                .load(SCENES_KEY, |_| Ok(()))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn failed_revocation_does_not_discard_live_state() {
        let memory = MemKvBlobStore::default();
        let fail = Rc::new(Cell::new(None));
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(
            FailKey {
                memory,
                fail: fail.clone(),
                after: Rc::new(Cell::new(false)),
            },
            &buffer,
        );
        seed(&access);
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        store.load(&access).unwrap();
        store
            .tables
            .get_mut(&20)
            .unwrap()
            .table
            .push(row(20, 1, 7))
            .unwrap();
        store.save(&access, 20, &store.tables[&20].clone()).unwrap();
        fail.set(Some(OWNERS_KEY));
        assert!(store.remove_fabric(&access, NonZeroU8::new(1)).is_err());
        assert_eq!(store.tables[&20].table.len(), 1);
        assert_eq!(store.ownership.epochs[1], 1);
    }

    fn save_scene<const N: usize>(
        store: &mut SceneStore<N, { MAX_EXT_FIELDS_LEN }>,
        access: impl KvBlobStoreAccess,
        endpoint: u16,
    ) {
        store
            .tables
            .get_mut(&endpoint)
            .unwrap()
            .table
            .push(row(endpoint, 1, 7))
            .unwrap();
        store
            .save(access, endpoint, &store.tables[&endpoint].clone())
            .unwrap();
    }

    #[test]
    fn crash_after_credential_deletion_before_notification_revokes_retired_partitions() {
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        let authority = seed(&access);
        let mut before = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        before.load(&access).unwrap();
        for endpoint in [20, 170] {
            save_scene(&mut before, &access, endpoint);
        }
        // The exact upstream transaction seam: credential deletion committed,
        // but notify_fabric_removed / SceneStore::remove_fabric never ran.
        FabricPersist::new(&access)
            .remove(NonZeroU8::new(1).unwrap())
            .unwrap();
        drop(before);
        // The retired endpoint is not loaded during recovery. Its generation
        // must nevertheless be revoked before the vacated slot can be reused.
        let mut recovery = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        recovery.load(&access).unwrap();
        assert!(recovery.tables[&20].table.is_empty());
        authority.save(&access, 3); // Even exactly the same root/fabric/node.
        let mut reused = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        reused.load(&access).unwrap();
        assert!(reused.tables.values().all(|table| table.table.is_empty()));
        save_scene(&mut reused, &access, 20);
        let mut again = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20, 170]);
        again.load(&access).unwrap();
        assert_eq!(again.tables[&20].table.len(), 1);
        assert!(again.tables[&170].table.is_empty());
    }

    #[test]
    fn a_different_durable_owner_never_inherits_or_relabels_existing_rows() {
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        seed(&access);
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        store.load(&access).unwrap();
        save_scene(&mut store, &access, 20);
        let staged = store.tables[&20].clone();
        // Model a missing lifecycle notification without a restart too.
        Authority::new().save(&access, 3);
        assert!(store.save(&access, 20, &staged).is_err());
        assert!(store.tables[&20].table.is_empty());
        let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        restored.load(&access).unwrap();
        assert!(restored.tables[&20].table.is_empty());
    }

    #[test]
    fn operational_key_and_noc_rotation_preserves_the_same_fabric_owner() {
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        let authority = seed(&access);
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        store.load(&access).unwrap();
        save_scene(&mut store, &access, 20);
        let old = store.ownership.clone();
        // New operational keys and newly signed NOCs under the same root,
        // FabricIDs and NodeIDs. This must not be treated as another owner.
        authority.save(&access, 3);
        let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        restored.load(&access).unwrap();
        assert_eq!(restored.ownership.owners, old.owners);
        assert_eq!(restored.ownership.epochs, old.epochs);
        assert_eq!(restored.tables[&20].table.len(), 1);
    }

    #[test]
    fn failed_startup_reconciliation_cannot_publish_old_owner_state() {
        for fail_after_commit in [false, true] {
            let fail = Rc::new(Cell::new(None));
            let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
            let access = SharedKvBlobStore::new(
                FailKey {
                    memory: MemKvBlobStore::default(),
                    fail: fail.clone(),
                    after: Rc::new(Cell::new(fail_after_commit)),
                },
                &buffer,
            );
            let authority = seed(&access);
            let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
            store.load(&access).unwrap();
            save_scene(&mut store, &access, 20);
            FabricPersist::new(&access)
                .remove(NonZeroU8::new(1).unwrap())
                .unwrap();
            fail.set(Some(OWNERS_KEY));
            let mut failed = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
            assert!(failed.load(&access).is_err());
            assert!(failed.tables.is_empty());
            fail.set(None);
            failed.load(&access).unwrap();
            authority.save(&access, 3);
            let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
            restored.load(&access).unwrap();
            assert!(restored.tables[&20].table.is_empty());
        }
    }

    #[test]
    fn corrupt_ownership_metadata_or_credentials_fail_closed() {
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        seed(&access);
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        store.load(&access).unwrap();
        save_scene(&mut store, &access, 20);
        Persist::strict(&access)
            .store(OWNERS_KEY, |bytes| {
                bytes[0] = 0xff;
                Ok(Some(1))
            })
            .unwrap();
        assert!(
            SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20])
                .load(&access)
                .is_err()
        );
        Persist::strict(&access).remove(OWNERS_KEY).unwrap();
        let mut reinitialized = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        reinitialized.load(&access).unwrap();
        assert!(reinitialized.tables[&20].table.is_empty());
        Persist::strict(&access)
            .store(FABRIC_KEYS_START + 1, |bytes| {
                bytes[0] = 0xff;
                Ok(Some(1))
            })
            .unwrap();
        assert!(
            SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20])
                .load(&access)
                .is_err()
        );
    }

    #[test]
    fn unowned_endpoint_partition_is_preserved_at_its_original_key() {
        struct Unowned<'a>(&'a ScenesStateInner<8>);
        impl ToTLV for Unowned<'_> {
            fn to_tlv<W: TLVWrite>(&self, tag: &TLVTag, mut writer: W) -> Result<(), TlvError> {
                writer.start_struct(tag)?;
                20u16.to_tlv(&TLVTag::Context(0), &mut writer)?;
                self.0.to_tlv(&TLVTag::Context(1), &mut writer)?;
                writer.start_array(&TLVTag::Context(2))?;
                writer.start_struct(&TLVTag::Anonymous)?;
                1u8.to_tlv(&TLVTag::Context(0), &mut writer)?;
                0u64.to_tlv(&TLVTag::Context(1), &mut writer)?;
                writer.end_container()?;
                writer.end_container()?;
                writer.end_container()
            }
            fn tlv_iter(&self, _tag: TLVTag) -> impl Iterator<Item = Result<TLV<'_>, TlvError>> {
                core::iter::empty()
            }
        }
        let memory = MemKvBlobStore::default();
        let buffer = Mutex::new(RefCell::new([0; KV_BUF_SIZE]));
        let access = SharedKvBlobStore::new(memory, &buffer);
        seed(&access);
        let mut legacy = ScenesStateInner::<8>::new();
        legacy.table.push(row(20, 1, 7)).unwrap();
        let key = candidate_keys(20).next().unwrap();
        Persist::strict(&access)
            .store_tlv(key, Unowned(&legacy))
            .unwrap();
        let original = Persist::strict(&access)
            .load(key, |bytes| Ok(bytes.to_vec()))
            .unwrap();
        let mut store = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        store.load(&access).unwrap();
        assert_ne!(store.keys[&20], key);
        assert!(store.tables[&20].table.is_empty());
        save_scene(&mut store, &access, 20);
        assert_eq!(
            Persist::strict(&access)
                .load(key, |bytes| Ok(bytes.to_vec()))
                .unwrap(),
            original
        );
        let mut restored = SceneStore::<8, { MAX_EXT_FIELDS_LEN }>::new([20]);
        restored.load(&access).unwrap();
        assert_eq!(restored.tables[&20].table.len(), 1);
        assert_eq!(restored.keys, store.keys);
    }
}
