use std::path::{Path, PathBuf};

pub const DOT_MOGIT_DIR: &str = ".mogit";
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const LEGACY_ROOT_CONFIG_FILE_NAME: &str = "config.toml";
pub const LOCK_FILE_NAME: &str = "lock";
pub const MIGRATE_LOCK_FILE_NAME: &str = "migrate.lock";
pub const HISTORY_FILE_NAME: &str = "history.jsonl";
pub const PENDING_RENAMES_FILE_NAME: &str = "pending_renames.json";
pub const RUNS_DIR_NAME: &str = "runs";
pub const LATEST_RUN_FILE_NAME: &str = "latest.json";
pub const ATOMIC_TMP_INFIX: &str = ".tmp.";

pub fn mogit_dir(workspace_root: &Path) -> PathBuf {
    workspace_root.join(DOT_MOGIT_DIR)
}

pub fn config_path(workspace_root: &Path) -> PathBuf {
    mogit_dir(workspace_root).join(CONFIG_FILE_NAME)
}

pub fn legacy_root_config_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(LEGACY_ROOT_CONFIG_FILE_NAME)
}

pub fn lock_path(workspace_root: &Path) -> PathBuf {
    mogit_dir(workspace_root).join(LOCK_FILE_NAME)
}

pub fn migrate_lock_path(workspace_root: &Path) -> PathBuf {
    mogit_dir(workspace_root).join(MIGRATE_LOCK_FILE_NAME)
}

pub fn history_path(workspace_root: &Path) -> PathBuf {
    mogit_dir(workspace_root).join(HISTORY_FILE_NAME)
}

pub fn pending_renames_path(workspace_root: &Path) -> PathBuf {
    mogit_dir(workspace_root).join(PENDING_RENAMES_FILE_NAME)
}

pub fn runs_dir(workspace_root: &Path) -> PathBuf {
    mogit_dir(workspace_root).join(RUNS_DIR_NAME)
}

pub fn latest_run_path(workspace_root: &Path) -> PathBuf {
    runs_dir(workspace_root).join(LATEST_RUN_FILE_NAME)
}

pub fn run_checkpoint_path(workspace_root: &Path, run_id: &str) -> PathBuf {
    runs_dir(workspace_root).join(format!("{run_id}.json"))
}

pub fn checkpoint_relative_path(run_id: &str) -> PathBuf {
    PathBuf::from(DOT_MOGIT_DIR)
        .join(RUNS_DIR_NAME)
        .join(format!("{run_id}.json"))
}

/// Returns `true` when `inner` (a forward-slash-normalized path relative to `<workspace_root>/.mogit/`)
/// is a runtime metadata file or atomic write scratch file that must not pollute root-repository
/// (`path = "."`) dirty worktree checks, while preserving user-managed files like `config.toml`.
pub fn is_runtime_metadata_rel_path(inner: &str) -> bool {
    inner == LOCK_FILE_NAME
        || inner == MIGRATE_LOCK_FILE_NAME
        || inner == HISTORY_FILE_NAME
        || inner == PENDING_RENAMES_FILE_NAME
        || inner == RUNS_DIR_NAME
        || inner
            .strip_prefix(RUNS_DIR_NAME)
            .is_some_and(|rest| rest.starts_with('/'))
        || inner.contains(ATOMIC_TMP_INFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_metadata_filter_matches_all_runtime_files_and_preserves_config() {
        for runtime in [
            "lock",
            "migrate.lock",
            "history.jsonl",
            "pending_renames.json",
            "runs",
            "runs/latest.json",
            "runs/20261216-120000-0001.json",
            "config.toml.tmp.1234.0",
            "runs/latest.json.tmp.1234.1",
        ] {
            assert!(
                is_runtime_metadata_rel_path(runtime),
                "expected `{runtime}` to be classified as runtime metadata"
            );
        }

        assert!(!is_runtime_metadata_rel_path("config.toml"));
        assert!(!is_runtime_metadata_rel_path("custom-notes.md"));
        assert!(!is_runtime_metadata_rel_path("runs_backup/file.json"));
    }
}
