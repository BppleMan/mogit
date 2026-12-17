use mogit_git::{DiffStat, InProgressOp, MergePreview, RefRelation, WorktreeStatus};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverallStatus {
    Succeeded,
    Planned,
    PausedForIntervention,
    Blocked,
    Failed,
    Aborted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub root: PathBuf,
    pub config_source: String,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_hint_repos: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryCounts {
    pub total: usize,
    pub succeeded: usize,
    pub skipped: usize,
    pub conflicted: usize,
    pub failed: usize,
}

impl SummaryCounts {
    pub fn from_repos(repos: &[RepoReport]) -> Self {
        let mut counts = Self {
            total: repos.len(),
            ..Default::default()
        };
        for repo in repos {
            match repo.action {
                RepoAction::Ok
                | RepoAction::Merged
                | RepoAction::Switched
                | RepoAction::Fetched
                | RepoAction::Committed
                | RepoAction::Pushed
                | RepoAction::Renamed
                | RepoAction::Executed
                | RepoAction::Aborted
                | RepoAction::Planned => counts.succeeded += 1,
                RepoAction::Skipped | RepoAction::AbortedSkippedAlreadyPushed => {
                    counts.skipped += 1
                }
                RepoAction::ConflictPredicted | RepoAction::PausedConflict => {
                    counts.conflicted += 1
                }
                RepoAction::Blocked | RepoAction::Failed => counts.failed += 1,
            }
        }
        counts
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSnap {
    pub branch: Option<String>,
    pub oid: Option<String>,
    pub dirty: bool,
    pub detached: bool,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub in_progress: Option<InProgressOp>,
    #[serde(default)]
    pub dirty_files: Vec<String>,
}

impl RepoSnap {
    pub fn from_worktree_status(status: &WorktreeStatus) -> Self {
        Self {
            branch: status.branch.clone(),
            oid: status.head_oid.as_ref().map(ToString::to_string),
            dirty: status.is_dirty(),
            detached: status.detached,
            upstream: status.upstream.clone(),
            ahead: status.ahead,
            behind: status.behind,
            in_progress: status.in_progress,
            dirty_files: status.dirty_files.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMode {
    NoWorktree,
    Worktree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoAction {
    Ok,
    Merged,
    Skipped,
    ConflictPredicted,
    PausedConflict,
    Blocked,
    Failed,
    Switched,
    Fetched,
    Committed,
    Pushed,
    Renamed,
    Executed,
    Aborted,
    AbortedSkippedAlreadyPushed,
    Planned,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushStatus {
    #[default]
    NotRequested,
    SkippedUpToDate,
    SkippedNotMerged,
    SkippedNoRemote,
    Pushed,
    RebasedAndPushed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueCode {
    MissingSourceBranch,
    AlreadyMerged,
    UnrelatedHistories,
    NoTreeChange,
    DirtyWorktree,
    DirtyWorktreeCannotMaterialize,
    TargetDivergedFromRemote,
    ConflictPredicted,
    MergeConflict,
    RebaseConflict,
    ProtectedBranchBlocked,
    DiffCheckFailed,
    NonFastForward,
    AlreadyPushedCannotAutoRollback,
    ActiveOperationInProgress,
    CommandFailed,
    ConfigError,
    InvalidArguments,
    WorkspaceLocked,
    NonInteractiveRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub code: IssueCode,
    pub severity: IssueSeverity,
    pub message: String,
    #[serde(default)]
    pub files: Vec<String>,
}

impl Issue {
    pub fn info(code: IssueCode, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: IssueSeverity::Info,
            message: message.into(),
            files: Vec::new(),
        }
    }

    pub fn warning(code: IssueCode, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: IssueSeverity::Warning,
            message: message.into(),
            files: Vec::new(),
        }
    }

    pub fn error(code: IssueCode, message: impl Into<String>) -> Self {
        Self {
            code,
            severity: IssueSeverity::Error,
            message: message.into(),
            files: Vec::new(),
        }
    }

    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.files = files;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCommandOutput {
    pub label: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareInfo {
    pub target_ref: String,
    pub relation: RefRelation,
    pub preview: Option<MergePreview>,
}

/// Typed internal UI presentation classification (`#[serde(skip)]`, excluded from JSON wire output).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoBoardHint {
    ReadyToPush { ahead_commits: usize },
    NotStarted,
    Waiting,
    AlreadyPushed,
    PlannedMerge,
    PlannedPush,
}

/// Internal display metadata attached to [`RepoReport`] so `mogit-tui` renders board rows and
/// run summaries without scraping natural-language strings (`#[serde(skip)]`, zero JSON impact).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoDisplayMeta {
    pub target_branch: Option<String>,
    pub missing_source_branch: Option<String>,
    pub board_hint: Option<RepoBoardHint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoReport {
    pub name: String,
    pub path: PathBuf,
    pub included: bool,
    pub push_tier: u32,
    pub before: Option<RepoSnap>,
    pub after: Option<RepoSnap>,
    pub merge_mode: Option<MergeMode>,
    pub action: RepoAction,
    pub push_status: PushStatus,
    pub prev_target_oid: Option<String>,
    pub new_target_oid: Option<String>,
    pub merge_parents_count: Option<usize>,
    pub diff_stat: Option<DiffStat>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub conflict_files: Vec<String>,
    pub compare: Option<CompareInfo>,
    pub detail: Option<String>,
    #[serde(default)]
    pub issues: Vec<Issue>,
    #[serde(default)]
    pub raw_outputs: Vec<RawCommandOutput>,
    #[serde(skip)]
    pub display_meta: RepoDisplayMeta,
}

impl RepoReport {
    pub fn new(name: impl Into<String>, path: PathBuf, push_tier: u32, action: RepoAction) -> Self {
        Self {
            name: name.into(),
            path,
            included: true,
            push_tier,
            before: None,
            after: None,
            merge_mode: None,
            action,
            push_status: PushStatus::NotRequested,
            prev_target_oid: None,
            new_target_oid: None,
            merge_parents_count: None,
            diff_stat: None,
            changed_files: Vec::new(),
            conflict_files: Vec::new(),
            compare: None,
            detail: None,
            issues: Vec::new(),
            raw_outputs: Vec::new(),
            display_meta: RepoDisplayMeta::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub path: PathBuf,
    pub resumable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReport {
    pub command: String,
    pub run_id: String,
    pub status: OverallStatus,
    pub exit_code: u8,
    pub workspace: WorkspaceSummary,
    pub summary: SummaryCounts,
    pub repos: Vec<RepoReport>,
    #[serde(default)]
    pub issues: Vec<Issue>,
    pub checkpoint: Option<CheckpointMeta>,
}
