//! Controller-assigned names survive restart and are common to all fabrics.
//! Sixteen endpoint slots share one private key, so the full u16 endpoint space
//! fits in the vendor key range. An absent override differs from an empty label.
use rs_matter::{
    error::{Error, ErrorCode},
    persist::{KvBlobStore, VENDOR_KEYS_START},
};
use std::collections::{BTreeMap, BTreeSet};

const BASE: u16 = VENDOR_KEYS_START + 0x100;
const SLOTS: u16 = 16;
const MAX_BYTES: usize = 32;
const EMPTY: u8 = 0xff;

pub(crate) struct Labels<'a> {
    defaults: &'a BTreeMap<u16, String>,
    overrides: BTreeMap<u16, String>,
}

impl<'a> Labels<'a> {
    pub fn load(
        defaults: &'a BTreeMap<u16, String>,
        endpoints: impl Iterator<Item = u16>,
        store: &mut impl KvBlobStore,
    ) -> Result<Self, Error> {
        let mut overrides = BTreeMap::new();
        let mut buf = [0; SLOTS as usize * (1 + MAX_BYTES)];
        for group in endpoints.map(|ep| ep / SLOTS).collect::<BTreeSet<_>>() {
            if let Some(mut data) = store.load(BASE + group, &mut buf)? {
                for offset in 0..SLOTS {
                    let (&size, rest) = data.split_first().ok_or(ErrorCode::InvalidData)?;
                    data = rest;
                    if size != EMPTY {
                        let size = usize::from(size);
                        if size > MAX_BYTES {
                            return Err(ErrorCode::InvalidData.into());
                        }
                        let (label, rest) =
                            data.split_at_checked(size).ok_or(ErrorCode::InvalidData)?;
                        let label =
                            std::str::from_utf8(label).map_err(|_| ErrorCode::InvalidData)?;
                        overrides.insert(group * SLOTS + offset, label.to_owned());
                        data = rest;
                    }
                }
                if !data.is_empty() {
                    return Err(ErrorCode::InvalidData.into());
                }
            }
        }
        Ok(Self {
            defaults,
            overrides,
        })
    }

    pub fn get(&self, ep: u16) -> &str {
        self.overrides
            .get(&ep)
            .or_else(|| self.defaults.get(&ep))
            .map_or("", String::as_str)
    }

    pub fn set(
        &mut self,
        ep: u16,
        value: &str,
        store: &mut dyn KvBlobStore,
        scratch: &mut [u8],
    ) -> Result<(), Error> {
        if value.len() > MAX_BYTES {
            return Err(ErrorCode::ConstraintError.into());
        }
        if self.overrides.get(&ep).is_some_and(|v| v == value) {
            return Ok(());
        }
        let group = ep / SLOTS;
        let mut encoded = Vec::with_capacity(SLOTS as usize * (1 + MAX_BYTES));
        for offset in 0..SLOTS {
            let id = group * SLOTS + offset;
            let current = if id == ep {
                Some(value)
            } else {
                self.overrides.get(&id).map(String::as_str)
            };
            if let Some(label) = current {
                encoded.push(label.len() as u8);
                encoded.extend(label.as_bytes());
            } else {
                encoded.push(EMPTY);
            }
        }
        store.store(BASE + group, &encoded, scratch)?;
        self.overrides.insert(ep, value.to_owned());
        Ok(())
    }
}
