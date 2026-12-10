use crate::CoreError;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Exclusive advisory workspace lock backed by `<workspace_root>/.mgit/lock`
/// using Rust stdlib `File::try_lock()`.
#[derive(Debug)]
pub struct WorkspaceLock {
    lock_path: PathBuf,
    file: File,
}

impl WorkspaceLock {
    /// Creates `.mgit/` if needed and acquires an exclusive non-blocking lock on `.mgit/lock`.
    pub fn acquire(workspace_root: &Path) -> Result<Self, CoreError> {
        let mgit_dir = workspace_root.join(".mgit");
        fs::create_dir_all(&mgit_dir)?;
        let lock_path = mgit_dir.join("lock");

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

    /// Checks whether an existing `.mgit/lock` is currently held by another active process
    /// without creating `.mgit/` or `.mgit/lock` if absent.
    pub fn check_unlocked_if_exists(workspace_root: &Path) -> Result<(), CoreError> {
        let lock_path = workspace_root.join(".mgit").join("lock");
        if !lock_path.exists() {
            return Ok(());
        }

        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(CoreError::Io(err)),
        };

        match file.try_lock() {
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
    use super::WorkspaceLock;
    use crate::CoreError;
    use tempfile::TempDir;

    #[test]
    fn check_unlocked_does_not_create_dot_mgit_dir() {
        let dir = TempDir::new().expect("tempdir");
        WorkspaceLock::check_unlocked_if_exists(dir.path()).expect("unlocked");
        assert!(!dir.path().join(".mgit").exists());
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
}
