use crate::CoreError;
use crate::config::{
    FlowStep, LoadedConfig, MergeStrategy, MissingBranchPolicy, PushNoopPolicy, RejectedPushPolicy,
    RestorePolicy,
};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus, PushStatus,
    SummaryCounts,
};
use git_wrapper::DiffStat;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static CHECKPOINT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
    pub source_oid: Option<String>,
    #[serde(default)]
    pub ahead_of_remote: bool,
    #[serde(default)]
    pub remote_target_oid: Option<String>,
    #[serde(default)]
    pub ahead_commits: usize,
    pub initial_branch: Option<String>,
    pub initial_oid: Option<String>,
    pub initial_dirty: bool,
    pub prev_target_oid: Option<String>,
    pub new_target_oid: Option<String>,
    #[serde(default)]
    pub validated_push_oid: Option<String>,
    #[serde(default)]
    pub rollback_target_oid: Option<String>,
    #[serde(default)]
    pub confirmed_push_oid: Option<String>,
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
    pub rebase_onto_oid: Option<String>,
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

pub fn checkpoint_relative_path(run_id: &str) -> PathBuf {
    PathBuf::from(".mgit")
        .join("runs")
        .join(format!("{run_id}.json"))
}

/// Resolves a checkpoint repository's path relative to the current workspace root so copying a
/// workspace directory (even if a repository entry is later removed from `.mgit/config.toml`)
/// never causes `abort`/`resume` to touch repositories in the original workspace directory.
pub fn resolve_checkpoint_repo_path(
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

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let seq = CHECKPOINT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("checkpoint.json");
    let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err));
    }

    Ok(())
}

/// Atomically persists `state` to `<workspace_root>/.mgit/runs/<run_id>.json`
/// and `<workspace_root>/.mgit/runs/latest.json`.
pub fn save_checkpoint(
    workspace_root: &Path,
    state: &CheckpointState,
) -> Result<PathBuf, CoreError> {
    save_checkpoint_with_latest(workspace_root, state, true)
}

/// Atomically persists `state` to `<workspace_root>/.mgit/runs/<run_id>.json`, optionally
/// updating `<workspace_root>/.mgit/runs/latest.json` when `update_latest` is `true`.
pub fn save_checkpoint_with_latest(
    workspace_root: &Path,
    state: &CheckpointState,
    update_latest: bool,
) -> Result<PathBuf, CoreError> {
    validate_run_id(&state.run_id)?;

    let runs_dir = workspace_root.join(".mgit").join("runs");
    fs::create_dir_all(&runs_dir)?;

    let run_path = runs_dir.join(format!("{}.json", state.run_id));
    let latest_path = runs_dir.join("latest.json");

    let serialized = serde_json::to_vec_pretty(state).map_err(|err| CoreError::ConfigParse {
        path: run_path.clone(),
        detail: err.to_string(),
    })?;

    write_bytes_atomic(&run_path, &serialized)?;
    if update_latest {
        write_bytes_atomic(&latest_path, &serialized)?;
    }

    Ok(run_path)
}

/// Loads a checkpoint from `.mgit/runs/<run_id>.json` or `.mgit/runs/latest.json`.
/// Never creates `.mgit/` if missing.
pub fn load_checkpoint(
    workspace_root: &Path,
    run_id: Option<&str>,
) -> Result<CheckpointState, CoreError> {
    let runs_dir = workspace_root.join(".mgit").join("runs");
    let (path, missing_label) = match run_id {
        Some(id) => {
            validate_run_id(id)?;
            (runs_dir.join(format!("{id}.json")), id.to_string())
        }
        None => (runs_dir.join("latest.json"), "latest".to_string()),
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

    serde_json::from_str(&raw).map_err(|err| CoreError::ConfigParse {
        path,
        detail: err.to_string(),
    })
}

/// Loads `.mgit/runs/latest.json` if it exists, returning `Ok(None)` when absent.
/// Never creates `.mgit/` if missing.
pub fn load_latest_checkpoint_if_exists(
    workspace_root: &Path,
) -> Result<Option<CheckpointState>, CoreError> {
    match load_checkpoint(workspace_root, None) {
        Ok(state) => Ok(Some(state)),
        Err(CoreError::RunNotFound { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Returns `Some(run_id)` if `.mgit/runs/latest.json` exists and has `resumable == true`.
/// Never creates `.mgit/` if missing.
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

/// Appends a single JSON summary line to `<workspace_root>/.mgit/history.jsonl`.
pub fn append_history(workspace_root: &Path, report: &ExecutionReport) -> Result<(), CoreError> {
    let mgit_dir = workspace_root.join(".mgit");
    fs::create_dir_all(&mgit_dir)?;
    let history_path = mgit_dir.join("history.jsonl");

    let entry = HistoryEntry {
        run_id: report.run_id.clone(),
        timestamp_epoch_secs: current_epoch_secs(),
        command: report.command.clone(),
        status: report.status,
        exit_code: report.exit_code,
        summary: report.summary,
        checkpoint: report.checkpoint.clone(),
    };

    let mut line = serde_json::to_string(&entry).map_err(|err| CoreError::ConfigParse {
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

    fn sample_checkpoint(run_id: &str, resumable: bool) -> CheckpointState {
        CheckpointState {
            run_id: run_id.to_string(),
            command: "merge".to_string(),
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
                source_oid: Some("1111111111111111111111111111111111111111".to_string()),
                ahead_of_remote: false,
                remote_target_oid: None,
                ahead_commits: 0,
                initial_branch: Some("feature/x".to_string()),
                initial_oid: Some("1111111111111111111111111111111111111111".to_string()),
                initial_dirty: true,
                prev_target_oid: Some("2222222222222222222222222222222222222222".to_string()),
                new_target_oid: None,
                validated_push_oid: None,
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
    fn has_active_resumable_run_never_creates_dot_mgit() {
        let dir = TempDir::new().expect("tempdir");
        let active = has_active_resumable_run(dir.path()).expect("check");
        assert!(active.is_none());
        assert!(!dir.path().join(".mgit").exists());

        let err = load_checkpoint(dir.path(), None).expect_err("missing latest");
        assert!(matches!(err, CoreError::RunNotFound { .. }));
        assert!(!dir.path().join(".mgit").exists());
    }

    #[test]
    fn save_load_and_resumable_roundtrip() {
        let dir = TempDir::new().expect("tempdir");
        let cp = sample_checkpoint("20261210-120000-abcd", true);

        let saved_path = save_checkpoint(dir.path(), &cp).expect("save");
        assert!(saved_path.is_file());
        assert!(dir.path().join(".mgit/runs/latest.json").is_file());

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
    fn append_history_writes_valid_jsonl_lines() {
        let dir = TempDir::new().expect("tempdir");
        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: "20261210-120000-1234".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: dir.path().to_path_buf(),
                config_source: ".mgit/config.toml".to_string(),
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

        let raw = fs::read_to_string(dir.path().join(".mgit/history.jsonl")).expect("read history");
        let lines: Vec<&str> = raw.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let parsed: HistoryEntry = serde_json::from_str(line).expect("parse history entry");
            assert_eq!(parsed.run_id, "20261210-120000-1234");
            assert_eq!(parsed.status, OverallStatus::Succeeded);
        }
    }
}
