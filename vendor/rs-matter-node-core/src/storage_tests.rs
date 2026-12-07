// SPDX-License-Identifier: Apache-2.0
//! The opt-in bridge policy rejects corrupt active settings, while absence and
//! unrelated keys keep their upstream behavior. No filesystem or radio needed.
use crate::persist::{
    KvBlobStore, KvBlobStoreAccess, MemKvBlobStore, SharedKvBlobStore, BASIC_INFO_KEY, LKG_UTC_KEY,
    TRUSTED_TIME_SOURCE_KEY,
};
use crate::utils::{cell::RefCell, sync::blocking::Mutex};
use crate::{
    basic_info::BasicInfoSettings,
    error::{Error, ErrorCode},
    rtc::Rtc,
};

struct Unreadable {
    memory: MemKvBlobStore,
    key: Option<u16>,
}

impl KvBlobStore for Unreadable {
    fn load<'a>(&mut self, key: u16, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, Error> {
        if self.key == Some(key) {
            return Err(ErrorCode::Failure.into());
        }
        self.memory.load(key, buf)
    }
    fn store(&mut self, key: u16, data: &[u8], buf: &mut [u8]) -> Result<(), Error> {
        self.memory.store(key, data, buf)
    }
    fn remove(&mut self, key: u16, buf: &mut [u8]) -> Result<(), Error> {
        self.memory.remove(key, buf)
    }
}

fn load(key: u16, access: &impl KvBlobStoreAccess) -> Result<(), Error> {
    if key == BASIC_INFO_KEY {
        BasicInfoSettings::new().load_persist(access)
    } else {
        Rtc::new().load_persist(access)
    }
}

#[test]
fn active_settings_load_errors_follow_the_opt_in_policy() {
    for key in [BASIC_INFO_KEY, LKG_UTC_KEY, TRUSTED_TIME_SOURCE_KEY] {
        for io_failure in [false, true] {
            let mut memory = MemKvBlobStore::default();
            if !io_failure {
                memory.store(key, &[0xff], &mut []).unwrap();
            }
            let store = Unreadable {
                memory,
                key: io_failure.then_some(key),
            };
            let buffer = Mutex::new(RefCell::new([0; 8192]));
            let access = SharedKvBlobStore::new(store, &buffer);
            assert_eq!(
                load(key, &access).is_err(),
                cfg!(feature = "strict-fabric-storage"),
                "key {key}, I/O failure {io_failure}"
            );
        }
    }
}

#[test]
fn absent_settings_and_unreadable_unrelated_keys_remain_valid() {
    let buffer = Mutex::new(RefCell::new([0; 8192]));
    let access = SharedKvBlobStore::new(
        Unreadable {
            memory: MemKvBlobStore::default(),
            key: Some(0xffff),
        },
        &buffer,
    );
    for key in [BASIC_INFO_KEY, LKG_UTC_KEY, TRUSTED_TIME_SOURCE_KEY] {
        load(key, &access).unwrap();
    }
}
