use crate::CoreError;
use crate::workspace_paths::ATOMIC_TMP_INFIX;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `bytes` to `path` via a sibling `<filename>.tmp.<pid>.<seq>` file
/// (`write_all` + `sync_all` + `rename`), creating parent directories if needed and
/// removing the temporary file if `rename` fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("atomic");
    let tmp_name = format!("{file_name}{ATOMIC_TMP_INFIX}{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::write_atomic;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn write_atomic_creates_parents_overwrites_cleanly_and_leaves_no_tmp_files() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("nested").join("state.json");

        write_atomic(&target, b"{\"v\":1}\n").expect("first write");
        assert_eq!(fs::read_to_string(&target).expect("read v1"), "{\"v\":1}\n");

        write_atomic(&target, b"{\"v\":2}\n").expect("overwrite");
        assert_eq!(fs::read_to_string(&target).expect("read v2"), "{\"v\":2}\n");

        let entries: Vec<String> = fs::read_dir(target.parent().expect("parent"))
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json"]);
    }
}
