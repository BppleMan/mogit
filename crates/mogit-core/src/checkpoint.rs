use crate::CoreError;
use crate::config::{
    FlowStep, LoadedConfig, MergeStrategy, MissingBranchPolicy, PushNoopPolicy, RejectedPushPolicy,
    RestorePolicy,
};
use crate::fs_util::write_atomic;
pub(crate) use crate::remote_url::redact_url_credentials;
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus, PushStatus,
    SummaryCounts,
};
use crate::topology::RepoFilter;
pub(crate) use crate::workspace_paths::checkpoint_relative_path;
use crate::workspace_paths::{history_path, latest_run_path, run_checkpoint_path, runs_dir};
use mogit_git::{DiffStat, Oid};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlannedRepoAction {
    MergeNoWorktree,
    MergeWorktree,
    MaterializeConflict,
    Skip,
    Block,
    Fail,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoExecutionStage {
    #[default]
    NotStarted,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoCheckpointState {
    Pending,
    Merged,
    PausedConflict,
    Skipped,
    Blocked,
    Failed,
    Aborted,
}

/// Frozen remote target reference state captured at `deploy --prepare` time.
///
/// Serializes and deserializes transparently into the flat `prepared_remote_oid` and
/// `prepared_remote_known` fields on [`RepoCheckpoint`] for 100% on-disk JSON compatibility.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PreparedRemoteWire", into = "PreparedRemoteWire")]
pub enum PreparedRemoteState {
    #[default]
    Unknown,
    Absent,
    At(Oid),
}

impl PreparedRemoteState {
    pub fn from_snapshot(known: bool, oid: Option<Oid>) -> Self {
        match (known, oid) {
            (_, Some(oid)) => Self::At(oid),
            (true, None) => Self::Absent,
            (false, None) => Self::Unknown,
        }
    }

    /// Checks whether `live_remote_oid` still matches the frozen `--prepare` remote state.
    /// Returns `Err((expected_display, actual_display))` when the remote ref moved or appeared/disappeared.
    pub fn verify_matches_live(
        &self,
        live_remote_oid: Option<&Oid>,
    ) -> Result<(), (String, String)> {
        match self {
            Self::Unknown => Ok(()),
            Self::Absent => match live_remote_oid {
                None => Ok(()),
                Some(actual) => Err(("(absent)".to_string(), actual.short().to_string())),
            },
            Self::At(expected) => match live_remote_oid {
                Some(actual) if actual == expected => Ok(()),
                Some(actual) => Err((expected.short().to_string(), actual.short().to_string())),
                None => Err((expected.short().to_string(), "(absent)".to_string())),
            },
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PreparedRemoteWire {
    #[serde(default)]
    prepared_remote_oid: Option<Oid>,
    #[serde(default)]
    prepared_remote_known: bool,
}

impl From<PreparedRemoteWire> for PreparedRemoteState {
    fn from(wire: PreparedRemoteWire) -> Self {
        Self::from_snapshot(wire.prepared_remote_known, wire.prepared_remote_oid)
    }
}

impl From<PreparedRemoteState> for PreparedRemoteWire {
    fn from(state: PreparedRemoteState) -> Self {
        match state {
            PreparedRemoteState::Unknown => Self {
                prepared_remote_oid: None,
                prepared_remote_known: false,
            },
            PreparedRemoteState::Absent => Self {
                prepared_remote_oid: None,
                prepared_remote_known: true,
            },
            PreparedRemoteState::At(oid) => Self {
                prepared_remote_oid: Some(oid),
                prepared_remote_known: true,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCheckpoint {
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub rel_path: Option<PathBuf>,
    pub remote: String,
    pub push_tier: u32,
    #[serde(default)]
    pub target_branch: Option<String>,
    pub source_ref: Option<String>,
    #[serde(default)]
    pub source_oid: Option<Oid>,
    #[serde(default)]
    pub ahead_of_remote: bool,
    /// An explicit push of an already synchronized target. Never widen older checkpoints.
    #[serde(default)]
    pub noop_push: bool,
    #[serde(default)]
    pub remote_target_oid: Option<Oid>,
    #[serde(default)]
    pub ahead_commits: usize,
    pub initial_branch: Option<String>,
    pub initial_oid: Option<Oid>,
    pub initial_dirty: bool,
    pub prev_target_oid: Option<Oid>,
    pub new_target_oid: Option<Oid>,
    #[serde(default)]
    pub validated_push_oid: Option<Oid>,
    #[serde(default)]
    pub push_target_id: Option<String>,
    #[serde(default)]
    pub push_candidate: bool,
    #[serde(flatten)]
    pub prepared_remote: PreparedRemoteState,
    #[serde(default)]
    pub rollback_target_oid: Option<Oid>,
    #[serde(default)]
    pub confirmed_push_oid: Option<Oid>,
    #[serde(default)]
    pub push_declined: bool,
    pub merge_mode: Option<MergeMode>,
    pub planned_action: PlannedRepoAction,
    pub state: RepoCheckpointState,
    #[serde(default)]
    pub execution_stage: RepoExecutionStage,
    pub switched_worktree: bool,
    pub push_status: PushStatus,
    pub rebased_on_push_retry: bool,
    #[serde(default)]
    pub paused_in_rebase: bool,
    #[serde(default)]
    pub rebase_onto_oid: Option<Oid>,
    pub merge_parents_count: Option<usize>,
    pub diff_stat: Option<DiffStat>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub conflict_files: Vec<String>,
    #[serde(default)]
    pub original_conflict_files: Vec<String>,
    pub skip_reason: Option<IssueCode>,
    #[serde(default)]
    pub issues: Vec<Issue>,
}

impl RepoCheckpoint {
    /// Returns this repository's persisted target branch, falling back to the workspace-level
    /// checkpoint `target` for backward compatibility with older checkpoint files.
    pub fn effective_target<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.target_branch
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
    }

    /// Preferred source commit specifier (`source_oid` when pinned, else `source_ref`).
    pub fn source_spec(&self) -> Option<&str> {
        self.source_oid
            .as_ref()
            .map(Oid::as_str)
            .or(self.source_ref.as_deref())
    }

    /// Returns `true` if this repository belongs to the release run's push candidate set
    /// (`Merged`, or `Skipped(AlreadyMerged)` ahead of remote or explicitly included by policy) and was not declined.
    pub fn is_release_push_candidate(&self) -> bool {
        !self.push_declined
            && (self.state == RepoCheckpointState::Merged
                || (self.state == RepoCheckpointState::Skipped
                    && self.skip_reason == Some(IssueCode::AlreadyMerged)
                    && (self.ahead_of_remote || self.noop_push)))
    }

    /// Returns `true` if this repository still requires pushing when `push_intent` is active.
    pub fn needs_release_push(&self, push_intent: bool) -> bool {
        push_intent
            && self.is_release_push_candidate()
            && !matches!(
                self.push_status,
                PushStatus::Pushed
                    | PushStatus::RebasedAndPushed
                    | PushStatus::SkippedNoRemote
                    | PushStatus::SkippedUpToDate
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointState {
    pub run_id: String,
    pub command: String,
    pub created_at_epoch_secs: u64,
    #[serde(default)]
    pub workspace_root: Option<PathBuf>,
    pub status: OverallStatus,
    pub resumable: bool,
    #[serde(default)]
    pub zero_mutation: bool,
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub prepare_mode: bool,
    #[serde(default)]
    pub awaiting_external_check: bool,
    pub push_intent: bool,
    #[serde(default)]
    pub push_confirmed: bool,
    #[serde(default)]
    pub set_upstream: bool,
    #[serde(default)]
    pub no_fetch: bool,
    #[serde(default)]
    pub missing_branch: Option<MissingBranchPolicy>,
    pub restore_policy: RestorePolicy,
    pub merge_strategy: MergeStrategy,
    pub no_worktree_merge: bool,
    pub rejected_push: RejectedPushPolicy,
    pub push_noop: PushNoopPolicy,
    pub tier_delay_secs: u64,
    pub concurrency: usize,
    #[serde(default)]
    pub filter_profile: Option<String>,
    #[serde(default)]
    pub filter_repos: Vec<String>,
    #[serde(default)]
    pub filter_exclude: Vec<String>,
    #[serde(default)]
    pub remaining_steps: Vec<FlowStep>,
    #[serde(default)]
    pub repos: Vec<RepoCheckpoint>,
}

impl CheckpointState {
    pub fn effective_push_intent(&self) -> bool {
        self.push_intent && !self.local_only
    }

    pub fn needs_prepare_barrier(&self) -> bool {
        self.prepare_mode && !self.awaiting_external_check
    }

    pub fn is_awaiting_prepare_approval(&self) -> bool {
        self.prepare_mode && self.awaiting_external_check
    }

    pub fn is_legacy_push_command(&self) -> bool {
        self.command == "push"
    }

    pub fn saved_filter(&self) -> RepoFilter {
        RepoFilter {
            profile: self.filter_profile.clone(),
            repos: self.filter_repos.clone(),
            exclude: self.filter_exclude.clone(),
        }
    }

    pub fn has_incomplete_repos(&self) -> bool {
        let effective_push = self.effective_push_intent();
        self.repos.iter().any(|c| {
            matches!(
                c.state,
                RepoCheckpointState::PausedConflict
                    | RepoCheckpointState::Pending
                    | RepoCheckpointState::Failed
            ) || c.needs_release_push(effective_push)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub run_id: String,
    pub timestamp_epoch_secs: u64,
    pub command: String,
    pub status: OverallStatus,
    pub exit_code: u8,
    pub summary: SummaryCounts,
    pub checkpoint: Option<CheckpointMeta>,
}

pub(crate) fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Formats a copyable `mogit [...global-filter...] deploy <--resume|--abort> [--run-id <id>]`
/// hint honoring the strict prefix global option grammar.
pub(crate) fn format_deploy_recovery_cmd(
    filter: &RepoFilter,
    action_flag: &str,
    run_id: Option<&str>,
) -> String {
    let mut cmd = String::from("mogit");
    if let Some(profile) = filter
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "default")
    {
        cmd.push_str(" --profile ");
        cmd.push_str(profile);
    }
    let repos: Vec<&str> = filter
        .repos
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !repos.is_empty() {
        cmd.push_str(" --repos ");
        cmd.push_str(&repos.join(","));
    }
    let exclude: Vec<&str> = filter
        .exclude
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !exclude.is_empty() {
        cmd.push_str(" --exclude ");
        cmd.push_str(&exclude.join(","));
    }
    cmd.push_str(" deploy ");
    cmd.push_str(action_flag);
    if let Some(id) = run_id.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.push_str(" --run-id ");
        cmd.push_str(id);
    }
    cmd
}

/// Resolves a checkpoint repository's path relative to the current workspace root so copying a
/// workspace directory (even if a repository entry is later removed from `.mogit/config.toml`)
/// never causes `abort`/`resume` to touch repositories in the original workspace directory.
pub(crate) fn resolve_checkpoint_repo_path(
    loaded: &LoadedConfig,
    cp_workspace_root: Option<&Path>,
    repo_cp: &RepoCheckpoint,
) -> PathBuf {
    if let Some(cfg) = loaded.config.repos.iter().find(|r| r.name == repo_cp.name) {
        if cfg.path.is_relative() {
            return loaded.workspace_root.join(&cfg.path);
        }
        if let Some(old_root) = cp_workspace_root
            && let Ok(rel) = cfg.path.strip_prefix(old_root)
        {
            return loaded.workspace_root.join(rel);
        }
        return cfg.path.clone();
    }
    if let Some(rel) = repo_cp.rel_path.as_deref()
        && rel.is_relative()
    {
        return loaded.workspace_root.join(rel);
    }
    if let Some(old_root) = cp_workspace_root
        && let Ok(rel) = repo_cp.path.strip_prefix(old_root)
    {
        return loaded.workspace_root.join(rel);
    }
    if !repo_cp.path.starts_with(&loaded.workspace_root) {
        let leaf = repo_cp
            .path
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new(&repo_cp.name));
        return loaded.workspace_root.join(leaf);
    }
    repo_cp.path.clone()
}

fn validate_run_id(run_id: &str) -> Result<(), CoreError> {
    if run_id.is_empty()
        || run_id.contains('/')
        || run_id.contains('\\')
        || run_id.contains("..")
        || run_id == "latest"
    {
        return Err(CoreError::InvalidArguments {
            detail: format!("invalid run_id `{run_id}`"),
        });
    }
    Ok(())
}

/// Atomically persists `state` to `<workspace_root>/.mogit/runs/<run_id>.json`
/// and `<workspace_root>/.mogit/runs/latest.json`.
pub fn save_checkpoint(
    workspace_root: &Path,
    state: &CheckpointState,
) -> Result<PathBuf, CoreError> {
    save_checkpoint_with_latest(workspace_root, state, true)
}

/// Atomically persists `state` to `<workspace_root>/.mogit/runs/<run_id>.json`, optionally
/// updating `<workspace_root>/.mogit/runs/latest.json` when `update_latest` is `true`.
pub(crate) fn save_checkpoint_with_latest(
    workspace_root: &Path,
    state: &CheckpointState,
    update_latest: bool,
) -> Result<PathBuf, CoreError> {
    validate_run_id(&state.run_id)?;

    fs::create_dir_all(runs_dir(workspace_root))?;

    let run_path = run_checkpoint_path(workspace_root, &state.run_id);
    let latest_path = latest_run_path(workspace_root);

    let serialized = serde_json::to_vec_pretty(state).map_err(|err| CoreError::StateParse {
        path: run_path.clone(),
        detail: err.to_string(),
    })?;

    write_atomic(&run_path, &serialized)?;
    if update_latest {
        write_atomic(&latest_path, &serialized)?;
    }

    Ok(run_path)
}

/// Loads a checkpoint from `.mogit/runs/<run_id>.json` or `.mogit/runs/latest.json`.
/// Never creates `.mogit/` if missing.
pub fn load_checkpoint(
    workspace_root: &Path,
    run_id: Option<&str>,
) -> Result<CheckpointState, CoreError> {
    let (path, missing_label) = match run_id {
        Some(id) => {
            validate_run_id(id)?;
            (run_checkpoint_path(workspace_root, id), id.to_string())
        }
        None => (latest_run_path(workspace_root), "latest".to_string()),
    };

    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(CoreError::RunNotFound {
                run_id: missing_label,
            });
        }
        Err(err) => return Err(CoreError::Io(err)),
    };

    serde_json::from_str(&raw).map_err(|err| CoreError::StateParse {
        path,
        detail: err.to_string(),
    })
}

/// Loads `.mogit/runs/latest.json` if it exists, returning `Ok(None)` when absent.
/// Never creates `.mogit/` if missing.
pub(crate) fn load_latest_checkpoint_if_exists(
    workspace_root: &Path,
) -> Result<Option<CheckpointState>, CoreError> {
    match load_checkpoint(workspace_root, None) {
        Ok(state) => Ok(Some(state)),
        Err(CoreError::RunNotFound { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Returns `Some(run_id)` if `.mogit/runs/latest.json` exists and has `resumable == true`.
/// Never creates `.mogit/` if missing.
pub fn has_active_resumable_run(workspace_root: &Path) -> Result<Option<String>, CoreError> {
    let Some(latest) = load_latest_checkpoint_if_exists(workspace_root)? else {
        return Ok(None);
    };
    if latest.resumable {
        Ok(Some(latest.run_id))
    } else {
        Ok(None)
    }
}

/// Appends a single JSON summary line to `<workspace_root>/.mogit/history.jsonl`.
pub(crate) fn append_history(
    workspace_root: &Path,
    report: &ExecutionReport,
) -> Result<(), CoreError> {
    let history_path = history_path(workspace_root);
    if let Some(parent) = history_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let entry = HistoryEntry {
        run_id: report.run_id.clone(),
        timestamp_epoch_secs: current_epoch_secs(),
        command: report.command.clone(),
        status: report.status,
        exit_code: report.exit_code,
        summary: report.summary,
        checkpoint: report.checkpoint.clone(),
    };

    let mut line = serde_json::to_string(&entry).map_err(|err| CoreError::StateParse {
        path: history_path.clone(),
        detail: err.to_string(),
    })?;
    line.push('\n');

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&history_path)?;
    file.write_all(line.as_bytes())?;
    file.flush()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::WorkspaceSummary;
    use tempfile::TempDir;

    fn oid(hex: &str) -> Oid {
        Oid::parse(hex).expect("valid oid")
    }

    fn sample_checkpoint(run_id: &str, resumable: bool) -> CheckpointState {
        CheckpointState {
            run_id: run_id.to_string(),
            command: "deploy".to_string(),
            created_at_epoch_secs: 1_700_000_000,
            workspace_root: Some(PathBuf::from("/ws")),
            status: if resumable {
                OverallStatus::PausedForIntervention
            } else {
                OverallStatus::Succeeded
            },
            resumable,
            zero_mutation: false,
            source: "master".to_string(),
            target: "prod".to_string(),
            local_only: false,
            prepare_mode: false,
            awaiting_external_check: false,
            push_intent: true,
            push_confirmed: true,
            set_upstream: false,
            no_fetch: false,
            missing_branch: None,
            restore_policy: RestorePolicy::Original,
            merge_strategy: MergeStrategy::NoFf,
            no_worktree_merge: true,
            rejected_push: RejectedPushPolicy::RebaseMergesOnce,
            push_noop: PushNoopPolicy::OnlyIfAhead,
            tier_delay_secs: 0,
            concurrency: 4,
            filter_profile: None,
            filter_repos: Vec::new(),
            filter_exclude: Vec::new(),
            remaining_steps: Vec::new(),
            repos: vec![RepoCheckpoint {
                name: "core".to_string(),
                path: PathBuf::from("/ws/core"),
                rel_path: Some(PathBuf::from("core")),
                remote: "origin".to_string(),
                push_tier: 0,
                target_branch: Some("prod".to_string()),
                source_ref: Some("refs/heads/master".to_string()),
                source_oid: Some(oid("1111111111111111111111111111111111111111")),
                ahead_of_remote: false,
                noop_push: false,
                remote_target_oid: None,
                ahead_commits: 0,
                initial_branch: Some("feature/x".to_string()),
                initial_oid: Some(oid("1111111111111111111111111111111111111111")),
                initial_dirty: true,
                prev_target_oid: Some(oid("2222222222222222222222222222222222222222")),
                new_target_oid: None,
                validated_push_oid: None,
                push_target_id: None,
                push_candidate: false,
                prepared_remote: PreparedRemoteState::Unknown,
                rollback_target_oid: None,
                confirmed_push_oid: None,
                push_declined: false,
                merge_mode: Some(MergeMode::NoWorktree),
                planned_action: PlannedRepoAction::MergeNoWorktree,
                state: RepoCheckpointState::Pending,
                execution_stage: RepoExecutionStage::NotStarted,
                switched_worktree: false,
                push_status: PushStatus::NotRequested,
                rebased_on_push_retry: false,
                paused_in_rebase: false,
                rebase_onto_oid: None,
                merge_parents_count: None,
                diff_stat: None,
                changed_files: Vec::new(),
                conflict_files: Vec::new(),
                original_conflict_files: Vec::new(),
                skip_reason: None,
                issues: Vec::new(),
            }],
        }
    }

    #[test]
    fn has_active_resumable_run_never_creates_dot_mogit() {
        let dir = TempDir::new().expect("tempdir");
        let active = has_active_resumable_run(dir.path()).expect("check");
        assert!(active.is_none());
        assert!(!dir.path().join(".mogit").exists());

        let err = load_checkpoint(dir.path(), None).expect_err("missing latest");
        assert!(matches!(err, CoreError::RunNotFound { .. }));
        assert!(!dir.path().join(".mogit").exists());
    }

    #[test]
    fn save_load_and_resumable_roundtrip() {
        let dir = TempDir::new().expect("tempdir");
        let cp = sample_checkpoint("20261210-120000-abcd", true);

        let saved_path = save_checkpoint(dir.path(), &cp).expect("save");
        assert!(saved_path.is_file());
        assert!(dir.path().join(".mogit/runs/latest.json").is_file());

        let loaded_by_id =
            load_checkpoint(dir.path(), Some("20261210-120000-abcd")).expect("by id");
        let loaded_latest = load_checkpoint(dir.path(), None).expect("latest");
        assert_eq!(loaded_by_id, cp);
        assert_eq!(loaded_latest, cp);

        assert_eq!(
            has_active_resumable_run(dir.path()).expect("active"),
            Some("20261210-120000-abcd".to_string())
        );

        let completed = sample_checkpoint("20261210-120000-abcd", false);
        save_checkpoint(dir.path(), &completed).expect("save completed");
        assert_eq!(has_active_resumable_run(dir.path()).expect("cleared"), None);
    }

    #[test]
    fn prepared_remote_state_preserves_flat_json_wire_and_legacy_missing_fields() {
        let mut cp = sample_checkpoint("20261210-120000-prep", true);
        let remote_oid = oid("3333333333333333333333333333333333333333");
        cp.repos[0].prepared_remote = PreparedRemoteState::At(remote_oid.clone());

        let mut json_val = serde_json::to_value(&cp).expect("to_value");
        assert_eq!(
            json_val["repos"][0]["prepared_remote_oid"],
            serde_json::Value::String(remote_oid.to_string())
        );
        assert_eq!(
            json_val["repos"][0]["prepared_remote_known"],
            serde_json::Value::Bool(true)
        );
        let roundtrip: CheckpointState =
            serde_json::from_value(json_val.clone()).expect("from_value");
        assert_eq!(
            roundtrip.repos[0].prepared_remote,
            PreparedRemoteState::At(remote_oid)
        );

        // Absent wire representation (`known = true, oid = null`).
        json_val["repos"][0]["prepared_remote_oid"] = serde_json::Value::Null;
        json_val["repos"][0]["prepared_remote_known"] = serde_json::Value::Bool(true);
        let absent: CheckpointState = serde_json::from_value(json_val.clone()).expect("absent");
        assert_eq!(absent.repos[0].prepared_remote, PreparedRemoteState::Absent);

        // Legacy pre-Stage-3 checkpoint lacking both fields deserializes to `Unknown`.
        let repo_obj = json_val["repos"][0].as_object_mut().expect("repo obj");
        repo_obj.remove("prepared_remote_oid");
        repo_obj.remove("prepared_remote_known");
        let legacy: CheckpointState = serde_json::from_value(json_val).expect("legacy");
        assert_eq!(
            legacy.repos[0].prepared_remote,
            PreparedRemoteState::Unknown
        );
    }

    #[test]
    fn append_history_writes_valid_jsonl_lines() {
        let dir = TempDir::new().expect("tempdir");
        let report = ExecutionReport {
            command: "deploy".to_string(),
            run_id: "20261210-120000-1234".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: dir.path().to_path_buf(),
                config_source: ".mogit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts {
                total: 2,
                succeeded: 2,
                skipped: 0,
                conflicted: 0,
                failed: 0,
            },
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: Some(CheckpointMeta {
                path: checkpoint_relative_path("20261210-120000-1234"),
                resumable: false,
            }),
        };

        append_history(dir.path(), &report).expect("append 1");
        append_history(dir.path(), &report).expect("append 2");

        let raw =
            fs::read_to_string(dir.path().join(".mogit/history.jsonl")).expect("read history");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let parsed: HistoryEntry = serde_json::from_str(line).expect("parse history entry");
            assert_eq!(parsed.run_id, "20261210-120000-1234");
            assert_eq!(parsed.status, OverallStatus::Succeeded);
        }
    }

    #[test]
    fn format_deploy_recovery_cmd_places_global_filters_in_prefix() {
        let bare = RepoFilter::default();
        assert_eq!(
            format_deploy_recovery_cmd(&bare, "--resume", Some("20261215-120000-0001")),
            "mogit deploy --resume --run-id 20261215-120000-0001"
        );
        let filtered = RepoFilter {
            profile: Some("backend".to_string()),
            repos: vec!["core, api".to_string()],
            exclude: vec!["legacy".to_string()],
        };
        assert_eq!(
            format_deploy_recovery_cmd(&filtered, "--abort", Some("20261215-120000-0001")),
            "mogit --profile backend --repos core,api --exclude legacy deploy --abort --run-id 20261215-120000-0001"
        );
    }
}
