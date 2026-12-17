use crate::CoreError;
use crate::workspace_paths::{lock_path, migrate_lock_path};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Exclusive advisory workspace lock backed by `<workspace_root>/.mogit/lock`
/// using Rust stdlib `File::try_lock()`.
#[derive(Debug)]
pub struct WorkspaceLock {
    lock_path: PathBuf,
    file: File,
}

/// Blocking exclusive lock backed by `<workspace_root>/.mogit/migrate.lock` used strictly to
/// serialize concurrent open-time V0–V4 -> `.mogit/config.toml` migrations in the OS kernel
/// without contending with read-only `.mogit/lock` probes.
#[derive(Debug)]
pub(crate) struct MigrateLock {
    file: File,
}

impl MigrateLock {
    pub(crate) fn acquire_blocking(workspace_root: &Path) -> Result<Self, CoreError> {
        let lock_path = migrate_lock_path(workspace_root);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        file.lock()?;
        Ok(Self { file })
    }
}

impl Drop for MigrateLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl WorkspaceLock {
    /// Creates `.mogit/` if needed and acquires an exclusive non-blocking lock on `.mogit/lock`.
    pub fn acquire(workspace_root: &Path) -> Result<Self, CoreError> {
        let lock_path = lock_path(workspace_root);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;

        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
                let _ = writeln!(file, "pid={}", std::process::id());
                let _ = file.flush();
                Ok(Self { lock_path, file })
            }
            Err(TryLockError::WouldBlock) => Err(CoreError::WorkspaceLocked { lock_path }),
            Err(TryLockError::Error(err)) => Err(CoreError::Io(err)),
        }
    }

    /// Checks whether an existing `.mogit/lock` is currently held exclusively by an active writer
    /// without creating `.mogit/` or `.mogit/lock` if absent.
    ///
    /// Uses `File::try_lock_shared` (`LOCK_SH | LOCK_NB`) so concurrent read-only probes never
    /// contend with each other while immediately detecting any exclusive writer (`LOCK_EX`).
    pub fn check_unlocked_if_exists(workspace_root: &Path) -> Result<(), CoreError> {
        let lock_path = lock_path(workspace_root);
        if !lock_path.exists() {
            return Ok(());
        }

        let file = match OpenOptions::new().read(true).open(&lock_path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(CoreError::Io(err)),
        };

        match file.try_lock_shared() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(())
            }
            Err(TryLockError::WouldBlock) => Err(CoreError::WorkspaceLocked { lock_path }),
            Err(TryLockError::Error(err)) => Err(CoreError::Io(err)),
        }
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::{MigrateLock, WorkspaceLock};
    use crate::CoreError;
    use tempfile::TempDir;

    #[test]
    fn check_unlocked_does_not_create_dot_mogit_dir() {
        let dir = TempDir::new().expect("tempdir");
        WorkspaceLock::check_unlocked_if_exists(dir.path()).expect("unlocked");
        assert!(!dir.path().join(".mogit").exists());
    }

    #[test]
    fn exclusive_lock_blocks_contending_acquire_and_check_until_dropped() {
        let dir = TempDir::new().expect("tempdir");
        let lock = WorkspaceLock::acquire(dir.path()).expect("acquire lock");
        assert!(lock.lock_path().is_file());

        let err = WorkspaceLock::acquire(dir.path()).expect_err("second acquire must fail");
        assert!(matches!(err, CoreError::WorkspaceLocked { .. }));

        let check_err = WorkspaceLock::check_unlocked_if_exists(dir.path())
            .expect_err("check_unlocked must detect active lock");
        assert!(matches!(check_err, CoreError::WorkspaceLocked { .. }));

        drop(lock);

        WorkspaceLock::check_unlocked_if_exists(dir.path()).expect("unlocked after drop");
        let _reacquired = WorkspaceLock::acquire(dir.path()).expect("reacquire after drop");
    }

    #[test]
    fn migrate_lock_serializes_threads_without_blocking_workspace_lock_probe() {
        let dir = TempDir::new().expect("tempdir");
        let mig = MigrateLock::acquire_blocking(dir.path()).expect("acquire migrate lock");
        // While MigrateLock is held, `.mogit/lock` is NOT held, so concurrent readers that already
        // see `.mogit/config.toml` never spuriously fail `check_unlocked_if_exists` with exit 5!
        WorkspaceLock::check_unlocked_if_exists(dir.path())
            .expect("check_unlocked unaffected by migrate.lock");
        drop(mig);
    }
}
