use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
};

// Open first and check the returned handle. A pathname check before open
// would race replacement and a blocking FIFO open could wait for a peer.
pub(crate) fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular file",
        ));
    }
    Ok(file)
}

// Sync the parent of each new directory before creating its children.
fn create_state_directory(path: &Path) -> io::Result<()> {
    if path.try_exists()? {
        return Ok(());
    }
    let parent = path.parent().ok_or(io::ErrorKind::NotFound)?;
    create_state_directory(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(e) => return Err(e),
    }
    File::open(parent)?.sync_all()
}

/// Only the process that acquired this lock may release it. A forked child
/// shares the underlying open file description until it closes the file or execs.
struct StoreLock {
    file: File,
    owner: u32,
}

impl StoreLock {
    fn acquired(file: File) -> Self {
        Self {
            file,
            owner: std::process::id(),
        }
    }

    fn owned_here(&self) -> bool {
        self.owner == std::process::id()
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        if self.owned_here() {
            // Closing alone leaves flock held if an unrelated child still has
            // its inherited descriptor. A forked copy must only close its fd.
            while let Err(error) = self.file.unlock() {
                if error.kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct StoreLease(std::sync::Arc<StoreLock>);
impl StoreLease {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(self.0.owned_here(), "store acquired by another process");
        Ok(())
    }
}

/// All writes finish synchronously under the directory lock. There is no
/// background writer that can outlive the process holding the store.
pub struct Store {
    root: PathBuf,
    lock: std::sync::Arc<StoreLock>,
    ias: Option<crate::ias::EnrollmentStore>,
}
impl Store {
    /// Hold a shared lock across an offline read of the state directory.
    /// Inspection cannot create a state directory or perform crash recovery.
    pub fn inspect<T>(root: &Path, read: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock = open_regular(&root.join("bridge.lock"), File::options().read(true))?;
        lock.try_lock_shared().context("staged state is in use")?;
        let _guard = StoreLock::acquired(lock);
        read()
    }

    pub fn open(root: &Path) -> Result<Self> {
        let root = std::path::absolute(root)?;
        create_state_directory(&root)?;
        let root = fs::canonicalize(root)?;
        let lock = open_regular(
            &root.join("bridge.lock"),
            File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true),
        )
        .context("opening bridge.lock")?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => anyhow::bail!("another bridge owns this directory"),
            Err(TryLockError::Error(err)) => return Err(err).context("locking bridge.lock"),
        }
        let lock = StoreLock::acquired(lock);
        Ok(Self {
            root,
            lock: std::sync::Arc::new(lock),
            ias: None,
        })
    }
    /// The enrollment writer shares this lock and cannot outlive its authority.
    pub fn ias(&mut self) -> Result<crate::ias::EnrollmentStore> {
        if self.ias.is_none() {
            self.ias = Some(crate::ias::EnrollmentStore::open(
                self.root.clone(),
                StoreLease(self.lock.clone()),
            )?);
        }
        Ok(self.ias.as_ref().expect("initialized").clone())
    }
    pub fn begin_interview(&self) -> Result<crate::interview_log::InterviewLog> {
        ensure!(
            self.lock.owned_here(),
            "store was acquired by another process"
        );
        crate::interview_log::InterviewLog::create(&self.root)
    }
    /// Begin interviews later, after the store has moved into the session.
    /// The factory shares this lock and cannot outlive its authority.
    pub fn interviews(&self) -> Interviews {
        Interviews {
            root: self.root.clone(),
            lease: StoreLease(self.lock.clone()),
        }
    }
}

pub struct Interviews {
    root: PathBuf,
    lease: StoreLease,
}
impl Interviews {
    pub fn begin(&self) -> Result<crate::interview_log::InterviewLog> {
        self.lease.check()?;
        crate::interview_log::InterviewLog::create(&self.root)
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn dropping_an_inherited_copy_cannot_unlock_its_owner() -> Result<()> {
        let temp = tempfile::NamedTempFile::new()?;
        let file = temp.reopen()?;
        file.try_lock()?;
        let owner = StoreLock::acquired(file);
        // dup and fork refer to the same open file description. Make only the
        // copied guard foreign to this process without running Rust after fork.
        let copy = StoreLock {
            file: owner.file.try_clone()?,
            owner: owner.owner.wrapping_add(1),
        };
        drop(copy);
        let contender = temp.reopen()?;
        assert!(matches!(
            contender.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        drop(owner);
        contender.try_lock()?;
        Ok(())
    }
}
