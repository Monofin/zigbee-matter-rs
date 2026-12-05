//! Durable per-key Matter storage. The lock lives as long as the store.
//! Compatible filenames retain existing commissioned fabric identities.
use rs_matter::{
    error::{Error, ErrorCode},
    persist::KvBlobStore,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub(crate) struct FabricStore {
    root: PathBuf,
    _lock: File,
}

fn regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular Matter storage file",
        ));
    }
    Ok(file)
}

impl FabricStore {
    pub fn open(root: &Path) -> io::Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => File::open(root.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        let lock = regular(
            &root.join("store.lock"),
            OpenOptions::new().read(true).write(true).create(true),
        )?;
        lock.try_lock().map_err(io::Error::other)?;
        Ok(Self {
            root: root.to_owned(),
            _lock: lock,
        })
    }

    fn key(&self, key: u16) -> PathBuf {
        self.root.join(format!("k_{key:04x}"))
    }

    fn sync_directory(&self) -> io::Result<()> {
        File::open(&self.root)?.sync_all()
    }
}

impl KvBlobStore for FabricStore {
    fn load<'a>(&mut self, key: u16, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>, Error> {
        let mut file = match regular(&self.key(key), OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut len = 0;
        while len < buf.len() {
            match file.read(&mut buf[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let mut extra = [0];
        if file.read(&mut extra)? != 0 {
            return Err(ErrorCode::BufferTooSmall.into());
        }
        Ok(Some(&buf[..len]))
    }

    fn store(&mut self, key: u16, data: &[u8], _: &mut [u8]) -> Result<(), Error> {
        let path = self.key(key);
        let pending = path.with_extension("pending");
        let mut file = regular(
            &pending,
            OpenOptions::new().write(true).create(true).truncate(true),
        )?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(pending, path)?;
        self.sync_directory()?;
        Ok(())
    }

    fn remove(&mut self, key: u16, _: &mut [u8]) -> Result<(), Error> {
        match fs::remove_file(self.key(key)) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        self.sync_directory()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_replacement_preserves_commissioned_value_and_errors_are_visible()
    -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "matter-store-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut store = FabricStore::open(&dir)?;
        assert!(FabricStore::open(&dir).is_err());
        store.store(1, b"old complete", &mut [])?;
        fs::write(dir.join("k_0001.pending"), b"interrupted")?;
        drop(store);
        let mut store = FabricStore::open(&dir)?;
        let mut buf = [0; 32];
        assert_eq!(store.load(1, &mut buf)?, Some(b"old complete".as_slice()));
        assert!(store.load(1, &mut [0; 2]).is_err());
        store.store(1, b"new", &mut [])?;
        assert_eq!(store.load(1, &mut buf)?, Some(b"new".as_slice()));
        fs::create_dir(dir.join("k_0002"))?;
        assert!(store.load(2, &mut buf).is_err());
        assert!(store.remove(2, &mut []).is_err());
        std::os::unix::fs::symlink(dir.join("k_0001"), dir.join("k_0003"))?;
        assert!(store.load(3, &mut buf).is_err());
        store.remove(1, &mut [])?;
        assert!(store.load(1, &mut buf)?.is_none());
        assert!(store.load(4, &mut buf)?.is_none());
        assert_eq!(fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
        drop(store);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
