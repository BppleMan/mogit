#![forbid(unsafe_code)]

pub(crate) mod checkpoint;
pub(crate) mod concurrency;
pub(crate) mod config;
pub(crate) mod fs_util;
pub(crate) mod lock;
pub(crate) mod ops;
pub(crate) mod ports;
pub(crate) mod remote_url;
pub(crate) mod report;
pub(crate) mod topology;
pub(crate) mod workspace_paths;

pub use checkpoint::{
    CheckpointState, PlannedRepoAction, PreparedRemoteState, RepoCheckpoint, RepoCheckpointState,
    RepoExecutionStage, has_active_resumable_run, load_checkpoint, save_checkpoint,
};
pub use config::{
    ConfigSource, ConfigV5, DirtyWorktreePolicy, FlowConfig, FlowStep, LoadedConfig,
    MergeEditorPolicy, MergeStrategy, MissingBranchPolicy, NoTreeChangePolicy, PoliciesConfig,
    ProfileConfig, PushNoopPolicy, RejectedPushPolicy, RepoConfig, RestorePolicy, StateConfig,
    WorkspaceConfig, load_workspace_config, load_workspace_config_with_mode,
};
pub use lock::WorkspaceLock;
pub use ops::deploy::{
    AbortOptions, DeployExecutionMode, DeployOptions, ResumeOptions, run_abort, run_deploy,
    run_resume,
};
pub use ops::exec::{ExecOptions, run_exec};
pub use ops::generate_run_id;
pub use ops::passthrough::{
    InspectedGitCommand, PassthroughOptions, PreRepoObservation, PreparedPassthrough,
    ValidatedPassthroughRepo, build_passthrough_invocation, capture_pre_observation,
    complete_single_repo_passthrough, derive_passthrough_overall, execute_prepared_passthrough,
    finalize_repo_passthrough, inspect_git_argv, prepare_passthrough,
};
pub use ops::rename::{RenameOptions, common_prefix, run_rename};
pub use ops::setup::{SetupOptions, run_setup};
pub use ports::{
    BranchChoice, BranchPromptRole, CoreEvent, EventSink, InteractionError, InteractionProvider,
    NonInteractiveProvider, NoopEventSink, RepoInitialSnap,
};
pub use remote_url::redact_url_credentials;
pub use report::{
    CheckpointMeta, CompareInfo, ExecutionReport, Issue, IssueCode, IssueSeverity, MergeMode,
    OverallStatus, PushStatus, RawCommandOutput, RepoAction, RepoBoardHint, RepoDisplayMeta,
    RepoReport, RepoSnap, SummaryCounts, WorkspaceSummary,
};
pub use topology::{RepoFilter, SelectedRepo, select_repos};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error(
        "workspace config not found starting from {}; run 'mogit setup --scan' to initialize .mogit/config.toml",
        start_dir.display()
    )]
    ConfigNotFound { start_dir: PathBuf },
    #[error("failed to parse workspace config {}: {detail}", path.display())]
    ConfigParse { path: PathBuf, detail: String },
    #[error("failed to migrate workspace config: {detail}")]
    ConfigMigration { detail: String },
    #[error("invalid workspace repository: {detail}")]
    InvalidWorkspaceRepo { detail: String },
    #[error("failed to parse runtime state {}: {detail}", path.display())]
    StateParse { path: PathBuf, detail: String },
    #[error("workspace is locked at {}", lock_path.display())]
    WorkspaceLocked { lock_path: PathBuf },
    #[error(
        "last run `{run_id}` is paused; run `mogit deploy --resume --run-id {run_id}` (or `mogit deploy --abort --run-id {run_id}`)"
    )]
    RunPaused { run_id: String },
    #[error("invalid arguments: {detail}")]
    InvalidArguments { detail: String },
    #[error("checkpoint run not found: {run_id}")]
    RunNotFound { run_id: String },
    #[error(transparent)]
    Interaction(#[from] InteractionError),
    #[error(transparent)]
    Git(#[from] mogit_git::GitError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecentList<T> {
    capacity: usize,
    items: Vec<T>,
}

impl<T> RecentList<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            items: Vec::new(),
        }
    }

    /// Builds a deduplicated `RecentList` from an MRU-ordered iterator (index 0 = most recent),
    /// preserving first-seen MRU precedence and capping at `capacity`.
    pub(crate) fn from_mru<I>(capacity: usize, items: I) -> Self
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

    pub(crate) fn push(&mut self, item: T)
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

    #[cfg(test)]
    pub(crate) fn as_slice(&self) -> &[T] {
        &self.items
    }

    pub(crate) fn into_vec(self) -> Vec<T> {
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
