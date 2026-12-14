pub mod abort;
pub mod commit;
pub mod config_migrate;
pub mod exec;
pub mod fetch;
pub mod init;
pub mod merge;
pub mod push;
pub mod rename;
pub mod resume;
pub mod status;
pub mod switch;

use crate::concurrency::parallel_map;
use crate::config::LoadedConfig;
use crate::ports::{BranchChoice, CoreEvent, EventSink, RepoInitialSnap};
use crate::report::{
    ExecutionReport, Issue, OverallStatus, RawCommandOutput, RepoAction, RepoReport, RepoSnap,
    SummaryCounts, WorkspaceSummary,
};
use crate::topology::{RepoFilter, SelectedRepo, active_profile_name};
use git_wrapper::{GitError, GitInvocation, GitOutput, GitRepo, GitRunner, WorktreeStatus};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static RUN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

/// Lightweight zero-cost adapter allowing any `&R` (`R: GitRunner + ?Sized`) to be passed
/// by value into `GitRepo::open` without requiring `R: Clone`.
#[derive(Clone, Copy)]
pub(crate) struct RunnerRef<'a, R: GitRunner + ?Sized>(pub(crate) &'a R);

impl<R: GitRunner + ?Sized> GitRunner for RunnerRef<'_, R> {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
        self.0.run(invocation)
    }
}

/// Generates a compact UTC timestamp + sequence run ID (`YYYYMMDD-HHMMSS-xxxx`)
/// using only the Rust standard library.
pub fn generate_run_id() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    let seq = RUN_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mix = (dur.subsec_nanos() as u64)
        ^ ((std::process::id() as u64).wrapping_mul(2654435761))
        ^ seq.wrapping_mul(0x9e37);
    let suffix = (mix & 0xffff) as u16;

    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{suffix:04x}")
}

fn normalize_repo_filter_list(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .flat_map(|raw| raw.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub(crate) fn workspace_summary(loaded: &LoadedConfig, filter: &RepoFilter) -> WorkspaceSummary {
    WorkspaceSummary {
        root: loaded.workspace_root.clone(),
        config_source: loaded.source.display_relative(&loaded.workspace_root),
        profile: active_profile_name(loaded, filter),
        repos: normalize_repo_filter_list(&filter.repos),
        exclude: normalize_repo_filter_list(&filter.exclude),
        push_hint_repos: None,
    }
}

/// Computes `WorkspaceSummary::push_hint_repos` so the suggested `mgit push` command never expands
/// beyond the exact set of repositories actually waiting to be pushed from this run.
///
/// - Returns `Some(vec![])` when there are no repositories waiting to be pushed (suppresses hint).
/// - Returns `None` when the default flags derived from `ws_summary` already select the exact
///   `unpushed_repos` set (preserving concise `--profile` / `--exclude` / unfiltered hints).
/// - Returns `Some(unpushed_repos)` otherwise so the formatter emits an exact `--repos ...` flag.
pub(crate) fn compute_push_hint_repos(
    loaded: &LoadedConfig,
    ws_summary: &WorkspaceSummary,
    unpushed_repos: &[String],
) -> Option<Vec<String>> {
    if unpushed_repos.is_empty() {
        return Some(Vec::new());
    }
    let sim_filter = RepoFilter {
        profile: (!ws_summary.profile.is_empty() && ws_summary.profile != "default")
            .then(|| ws_summary.profile.clone()),
        repos: ws_summary.repos.clone(),
        exclude: ws_summary.exclude.clone(),
    };
    let matches_exactly = crate::topology::select_repos(loaded, &sim_filter)
        .map(|selected| {
            let selected_names: std::collections::HashSet<&str> =
                selected.iter().map(|r| r.config.name.as_str()).collect();
            let target_names: std::collections::HashSet<&str> =
                unpushed_repos.iter().map(String::as_str).collect();
            selected_names == target_names
        })
        .unwrap_or(false);
    if matches_exactly {
        None
    } else {
        Some(unpushed_repos.to_vec())
    }
}

pub(crate) fn raw_from_git_output(label: &str, out: &GitOutput) -> RawCommandOutput {
    RawCommandOutput {
        label: label.to_string(),
        command: out.command_display.clone(),
        exit_code: out.exit_code,
        stdout: out.stdout.clone(),
        stderr: out.stderr.clone(),
    }
}

pub(crate) fn raw_from_git_error(label: &str, err: &GitError) -> Option<RawCommandOutput> {
    match err {
        GitError::CommandFailed {
            cmd,
            exit_code,
            stdout,
            stderr,
        } => Some(RawCommandOutput {
            label: label.to_string(),
            command: cmd.clone(),
            exit_code: *exit_code,
            stdout: stdout.clone(),
            stderr: stderr.clone(),
        }),
        GitError::AuthFailed { cmd, stderr } | GitError::NetworkError { cmd, stderr } => {
            Some(RawCommandOutput {
                label: label.to_string(),
                command: cmd.clone(),
                exit_code: Some(1),
                stdout: String::new(),
                stderr: stderr.clone(),
            })
        }
        GitError::RefUpdateConflict {
            reference, stderr, ..
        } => Some(RawCommandOutput {
            label: label.to_string(),
            command: format!("git update-ref {reference}"),
            exit_code: Some(1),
            stdout: String::new(),
            stderr: stderr.clone(),
        }),
        _ => None,
    }
}

pub(crate) fn finish_report(
    command: &str,
    run_id: String,
    workspace: WorkspaceSummary,
    repos: Vec<RepoReport>,
    issues: Vec<Issue>,
    outcome: (OverallStatus, u8),
    sink: &dyn EventSink,
) -> ExecutionReport {
    let (status, exit_code) = outcome;
    let summary = SummaryCounts::from_repos(&repos);
    let report = ExecutionReport {
        command: command.to_string(),
        run_id,
        status,
        exit_code,
        workspace,
        summary,
        repos,
        issues,
        checkpoint: None,
    };
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    report
}

pub(crate) fn derive_overall_status(repos: &[RepoReport], dry_run: bool) -> (OverallStatus, u8) {
    if git_wrapper::is_interrupted() {
        return (OverallStatus::Failed, 130);
    }
    if repos.iter().any(|r| r.action == RepoAction::Failed) {
        return (OverallStatus::Failed, 1);
    }
    if repos.iter().any(|r| {
        matches!(
            r.action,
            RepoAction::ConflictPredicted | RepoAction::PausedConflict
        )
    }) {
        return (OverallStatus::PausedForIntervention, 2);
    }
    if repos.iter().any(|r| r.action == RepoAction::Blocked) {
        return (OverallStatus::Blocked, 3);
    }
    if dry_run {
        (OverallStatus::Planned, 0)
    } else {
        (OverallStatus::Succeeded, 0)
    }
}

/// Collects local branches across selected repositories, returning prioritized `BranchChoice`
/// entries ordered by: MRU `used_branches`, `protected` branches, descending coverage, then name.
pub(crate) fn collect_branch_choices<R: GitRunner + ?Sized>(
    selected: &[SelectedRepo],
    loaded: &LoadedConfig,
    runner: &R,
) -> Vec<BranchChoice> {
    let per_repo = parallel_map(selected, loaded.config.policies.concurrency, |repo| {
        GitRepo::open(&repo.abs_path, RunnerRef(runner))
            .and_then(|r| r.list_local_branches())
            .unwrap_or_default()
    });

    let total_repos = selected.len();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for branches in per_repo {
        for branch in branches {
            *counts.entry(branch).or_insert(0) += 1;
        }
    }

    let mru_rank: HashMap<&str, usize> = loaded
        .config
        .state
        .used_branches
        .iter()
        .enumerate()
        .map(|(i, b)| (b.as_str(), i))
        .collect();
    let protected_rank: HashMap<&str, usize> = loaded
        .config
        .workspace
        .protected
        .iter()
        .enumerate()
        .map(|(i, b)| (b.as_str(), i))
        .collect();

    let mut choices: Vec<BranchChoice> = counts
        .into_iter()
        .map(|(name, coverage)| BranchChoice {
            name,
            coverage,
            total_repos,
        })
        .collect();

    fn choice_sort_key(
        c: &BranchChoice,
        mru: Option<usize>,
        prot: Option<usize>,
    ) -> (u8, usize, usize, std::cmp::Reverse<usize>, &str) {
        let group = if mru.is_some() {
            0u8
        } else if prot.is_some() {
            1u8
        } else {
            2u8
        };
        (
            group,
            mru.unwrap_or(usize::MAX),
            prot.unwrap_or(usize::MAX),
            std::cmp::Reverse(c.coverage),
            c.name.as_str(),
        )
    }

    choices.sort_by(|a, b| {
        let a_mru = mru_rank.get(a.name.as_str()).copied();
        let b_mru = mru_rank.get(b.name.as_str()).copied();
        let a_prot = protected_rank.get(a.name.as_str()).copied();
        let b_prot = protected_rank.get(b.name.as_str()).copied();
        choice_sort_key(a, a_mru, a_prot).cmp(&choice_sort_key(b, b_mru, b_prot))
    });

    choices
}

/// Queries `git_repo.status()` and filters out `mgit`'s own runtime artifacts under
/// `<workspace_root>/.mgit/{lock, history.jsonl, runs/**, *.tmp.*}` so a root-level repository
/// (`path = "."`) is never falsely marked dirty by the active lockfile or checkpoint files,
/// while preserving all user files (including `.mgit/config.toml`).
pub(crate) fn repo_status_clean_mgit<R: GitRunner>(
    git_repo: &GitRepo<R>,
    workspace_root: &Path,
) -> Result<WorktreeStatus, GitError> {
    let mut st = git_repo.status()?;
    let mgit_dir = workspace_root.join(".mgit");
    let rel_mgit = mgit_dir
        .strip_prefix(git_repo.toplevel())
        .ok()
        .map(std::path::Path::to_path_buf)
        .or_else(|| {
            let c_ws = std::fs::canonicalize(workspace_root).ok()?;
            let c_top = std::fs::canonicalize(git_repo.toplevel()).ok()?;
            c_ws.join(".mgit")
                .strip_prefix(&c_top)
                .ok()
                .map(std::path::Path::to_path_buf)
        });

    if let Some(rel) = rel_mgit {
        let prefix = format!(
            "{}/",
            rel.to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
        );
        let is_runtime = |path: &str| -> bool {
            let normalized = path.replace('\\', "/");
            let Some(inner) = normalized.strip_prefix(&prefix) else {
                return false;
            };
            inner == "lock"
                || inner == "history.jsonl"
                || inner == "pending_renames.json"
                || inner == "runs"
                || inner.starts_with("runs/")
                || inner.contains(".tmp.")
        };
        st.staged_files.retain(|p| !is_runtime(p));
        st.unstaged_files.retain(|p| !is_runtime(p));
        st.untracked_files.retain(|p| !is_runtime(p));
        st.unmerged_files.retain(|p| !is_runtime(p));
        st.dirty_files.retain(|p| !is_runtime(p));
    }

    Ok(st)
}

/// Inspects current branch & dirty state across selected repositories in parallel and emits
/// `CoreEvent::WorkspaceReady` ONLY when the sink actively renders Frame 0 (TTY Top-Board).
pub(crate) fn emit_workspace_ready<R: GitRunner + ?Sized>(
    selected: &[SelectedRepo],
    workspace_root: &Path,
    concurrency: usize,
    runner: &R,
    sink: &dyn EventSink,
) {
    if !sink.wants_workspace_ready() {
        return;
    }
    let repos = parallel_map(selected, concurrency, |repo| {
        let snap = GitRepo::open(&repo.abs_path, RunnerRef(runner))
            .and_then(|r| repo_status_clean_mgit(&r, workspace_root))
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st));
        RepoInitialSnap {
            name: repo.config.name.clone(),
            snap,
        }
    });
    sink.emit(CoreEvent::WorkspaceReady { repos });
}

/// Inspects current branch & dirty state from `(name, abs_path)` pairs (used by checkpoint-driven
/// commands such as `resume` and `abort`) and emits `CoreEvent::WorkspaceReady` when requested.
pub(crate) fn emit_workspace_ready_from_paths<R: GitRunner + ?Sized>(
    entries: &[(String, std::path::PathBuf)],
    workspace_root: &Path,
    concurrency: usize,
    runner: &R,
    sink: &dyn EventSink,
) {
    if !sink.wants_workspace_ready() {
        return;
    }
    let repos = parallel_map(entries, concurrency, |(name, path)| {
        let snap = GitRepo::open(path, RunnerRef(runner))
            .and_then(|r| repo_status_clean_mgit(&r, workspace_root))
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st));
        RepoInitialSnap {
            name: name.clone(),
            snap,
        }
    });
    sink.emit(CoreEvent::WorkspaceReady { repos });
}
