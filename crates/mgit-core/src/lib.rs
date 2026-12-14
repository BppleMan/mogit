pub mod checkpoint;
pub mod concurrency;
pub mod config;
pub mod lock;
pub mod ops;
pub mod ports;
pub mod report;
pub mod topology;

pub use checkpoint::{
    CheckpointState, HistoryEntry, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState,
    append_history, checkpoint_relative_path, has_active_resumable_run, load_checkpoint,
    load_latest_checkpoint_if_exists, resolve_checkpoint_repo_path, save_checkpoint,
};
pub use concurrency::parallel_map;
pub use config::{
    CONFIG_V5_VERSION, ConfigSource, ConfigV0, ConfigV1, ConfigV2, ConfigV3, ConfigV4, ConfigV5,
    DirtyWorktreePolicy, FlowConfig, FlowStep, LoadedConfig, MAX_USED_BRANCHES, MergeEditorPolicy,
    MergeStrategy, MigrationResult, MissingBranchPolicy, NoTreeChangePolicy, PoliciesConfig,
    ProfileConfig, PushNoopPolicy, RejectedPushPolicy, RepoConfig, RestorePolicy, StateConfig,
    WorkspaceConfig, discover_config, load_workspace_config, migrate_legacy_config,
    save_state_if_v5, save_v5_atomic,
};
pub use lock::WorkspaceLock;
pub use ops::abort::{AbortOptions, run_abort};
pub use ops::commit::{CommitOptions, run_commit};
pub use ops::config_migrate::{ConfigMigrateOptions, run_config_migrate};
pub use ops::exec::{ExecOptions, run_exec};
pub use ops::fetch::{FetchOptions, run_fetch};
pub use ops::generate_run_id;
pub use ops::init::{InitOptions, run_init};
pub use ops::merge::{MergeRunOptions, run_merge};
pub use ops::push::{PushRunOptions, run_push};
pub use ops::rename::{RenameOptions, common_prefix, run_rename};
pub use ops::resume::{ResumeOptions, run_resume};
pub use ops::status::{StatusOptions, run_status};
pub use ops::switch::{SwitchOptions, run_switch};
pub use ports::{
    BranchChoice, CoreEvent, EventSink, InteractionError, InteractionProvider,
    NonInteractiveProvider, NoopEventSink, RepoInitialSnap,
};
pub use report::{
    CheckpointMeta, CompareInfo, ExecutionReport, Issue, IssueCode, IssueSeverity, MergeMode,
    OverallStatus, PushStatus, RawCommandOutput, RepoAction, RepoReport, RepoSnap, SummaryCounts,
    WorkspaceSummary,
};
pub use topology::{RepoFilter, SelectedRepo, active_profile_name, select_repos};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("workspace config not found starting from {}", start_dir.display())]
    ConfigNotFound { start_dir: PathBuf },
    #[error("failed to parse workspace config {}: {detail}", path.display())]
    ConfigParse { path: PathBuf, detail: String },
    #[error("failed to migrate workspace config: {detail}")]
    ConfigMigration { detail: String },
    #[error("workspace is locked at {}", lock_path.display())]
    WorkspaceLocked { lock_path: PathBuf },
    #[error("last run `{run_id}` is paused; run `mgit resume` (or `mgit abort`)")]
    RunPaused { run_id: String },
    #[error("invalid arguments: {detail}")]
    InvalidArguments { detail: String },
    #[error("checkpoint run not found: {run_id}")]
    RunNotFound { run_id: String },
    #[error(transparent)]
    Interaction(#[from] InteractionError),
    #[error(transparent)]
    Git(#[from] git_wrapper::GitError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentList<T> {
    capacity: usize,
    items: Vec<T>,
}

impl<T> RecentList<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            items: Vec::new(),
        }
    }

    /// Builds a deduplicated `RecentList` from an MRU-ordered iterator (index 0 = most recent),
    /// preserving first-seen MRU precedence and capping at `capacity`.
    pub fn from_mru<I>(capacity: usize, items: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: PartialEq,
    {
        let mut recent = Self::new(capacity);
        let collected: Vec<T> = items.into_iter().collect();
        for item in collected.into_iter().rev() {
            recent.push(item);
        }
        recent
    }

    pub fn push(&mut self, item: T)
    where
        T: PartialEq,
    {
        if self.capacity == 0 {
            return;
        }
        self.items.retain(|existing| existing != &item);
        self.items.insert(0, item);
        self.items.truncate(self.capacity);
    }

    pub fn as_slice(&self) -> &[T] {
        &self.items
    }

    pub fn into_vec(self) -> Vec<T> {
        self.items
    }
}

#[cfg(test)]
mod tests {
    use super::RecentList;

    #[test]
    fn recent_list_deduplicates_promotes_and_caps_capacity() {
        let mut recent = RecentList::new(3);
        recent.push("a");
        recent.push("b");
        recent.push("c");
        assert_eq!(recent.as_slice(), &["c", "b", "a"]);

        recent.push("a");
        assert_eq!(recent.as_slice(), &["a", "c", "b"]);

        recent.push("d");
        assert_eq!(recent.as_slice(), &["d", "a", "c"]);
        assert_eq!(recent.into_vec(), vec!["d", "a", "c"]);
    }

    #[test]
    fn recent_list_from_mru_preserves_first_seen_order_and_caps() {
        let recent = RecentList::from_mru(3, ["first", "second", "first", "third", "fourth"]);
        assert_eq!(recent.as_slice(), &["first", "second", "third"]);
    }
}
