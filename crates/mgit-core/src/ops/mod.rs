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
use crate::ports::{BranchChoice, CoreEvent, EventSink};
use crate::report::{
    ExecutionReport, Issue, OverallStatus, RawCommandOutput, RepoAction, RepoReport, SummaryCounts,
    WorkspaceSummary,
};
use crate::topology::{RepoFilter, SelectedRepo, active_profile_name};
use git_wrapper::{GitError, GitInvocation, GitOutput, GitRepo, GitRunner};
use std::collections::{BTreeMap, HashMap};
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

pub(crate) fn workspace_summary(loaded: &LoadedConfig, filter: &RepoFilter) -> WorkspaceSummary {
    WorkspaceSummary {
        root: loaded.workspace_root.clone(),
        config_source: loaded.source.display_relative(&loaded.workspace_root),
        profile: active_profile_name(loaded, filter),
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
