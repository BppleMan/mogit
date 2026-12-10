use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, append_history,
    checkpoint_relative_path, current_epoch_secs, has_active_resumable_run,
    load_latest_checkpoint_if_exists, save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{
    MergeStrategy, PushNoopPolicy, RejectedPushPolicy, RestorePolicy, load_workspace_config,
};
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, derive_overall_status, finish_report, generate_run_id, raw_from_git_output,
    workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RawCommandOutput,
    RepoAction, RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitError, GitRepo, GitRunner, PushOpts, RefRelation};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct PushRunOptions {
    pub filter: RepoFilter,
    pub branch: Option<String>,
    pub set_upstream: bool,
    pub push_noop: Option<PushNoopPolicy>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TieredPushParams {
    pub merge_strategy: MergeStrategy,
    pub rejected_push: RejectedPushPolicy,
    pub tier_delay_secs: u64,
    pub concurrency: usize,
    pub set_upstream: bool,
    pub dry_run: bool,
    pub require_remote: bool,
}

#[derive(Debug, Default)]
pub(crate) struct TieredPushOutcome {
    pub paused_for_conflict: bool,
    pub had_failure: bool,
    pub raw_outputs_by_index: BTreeMap<usize, Vec<RawCommandOutput>>,
}

struct SinglePushResult {
    index: usize,
    checkpoint: RepoCheckpoint,
    raw_outputs: Vec<RawCommandOutput>,
    pushed_this_step: bool,
    paused_conflict: bool,
    failed: bool,
}

/// Shared ordered-tier push engine used by `merge`, `resume`, and standalone `push`.
///
/// Groups `eligible_indices` by `push_tier` ascending, pushes repos within each tier
/// concurrently via `parallel_map`, handles `RejectedPushPolicy::RebaseMergesOnce`,
/// and halts higher tiers if a lower tier hits conflict or failure.
pub(crate) fn execute_tiered_push<R: GitRunner + ?Sized>(
    repos: &mut [RepoCheckpoint],
    target_branches: &[String],
    eligible_indices: &[usize],
    params: TieredPushParams,
    runner: &R,
    sink: &dyn EventSink,
) -> TieredPushOutcome {
    let mut tiers: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for &idx in eligible_indices {
        tiers.entry(repos[idx].push_tier).or_default().push(idx);
    }

    let mut outcome = TieredPushOutcome::default();
    let tier_list: Vec<(u32, Vec<usize>)> = tiers.into_iter().collect();

    for (tier_pos, (_tier, indices)) in tier_list.iter().enumerate() {
        let items: Vec<(usize, RepoCheckpoint, String)> = indices
            .iter()
            .map(|&idx| (idx, repos[idx].clone(), target_branches[idx].clone()))
            .collect();

        let results = parallel_map(&items, params.concurrency, |(idx, repo_cp, branch)| {
            push_single_repo(*idx, repo_cp.clone(), branch, params, runner, sink)
        });

        let mut tier_pushed_any = false;
        for res in results {
            if res.pushed_this_step {
                tier_pushed_any = true;
            }
            if res.paused_conflict {
                outcome.paused_for_conflict = true;
            }
            if res.failed {
                outcome.had_failure = true;
            }
            if !res.raw_outputs.is_empty() {
                outcome
                    .raw_outputs_by_index
                    .entry(res.index)
                    .or_default()
                    .extend(res.raw_outputs);
            }
            repos[res.index] = res.checkpoint;
        }

        if outcome.paused_for_conflict || outcome.had_failure {
            break;
        }

        if params.tier_delay_secs > 0 && tier_pushed_any && tier_pos + 1 < tier_list.len() {
            std::thread::sleep(Duration::from_secs(params.tier_delay_secs));
        }
    }

    outcome
}

fn push_single_repo<R: GitRunner + ?Sized>(
    index: usize,
    mut repo_cp: RepoCheckpoint,
    branch: &str,
    params: TieredPushParams,
    runner: &R,
    sink: &dyn EventSink,
) -> SinglePushResult {
    let mut raw_outputs = Vec::new();
    let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
        Ok(r) => r,
        Err(err) => {
            repo_cp.push_status = PushStatus::Failed;
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return SinglePushResult {
                index,
                checkpoint: repo_cp,
                raw_outputs,
                pushed_this_step: false,
                paused_conflict: false,
                failed: true,
            };
        }
    };

    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo_cp.remote))
        .unwrap_or(false);
    if !has_remote {
        if params.require_remote {
            repo_cp.push_status = PushStatus::Failed;
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.push(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "remote `{}` is not configured in `{}`",
                    repo_cp.remote, repo_cp.name
                ),
            ));
            return SinglePushResult {
                index,
                checkpoint: repo_cp,
                raw_outputs,
                pushed_this_step: false,
                paused_conflict: false,
                failed: true,
            };
        }
        repo_cp.push_status = PushStatus::NotRequested;
        return SinglePushResult {
            index,
            checkpoint: repo_cp,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: false,
        };
    }

    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let push_opts = PushOpts {
        remote: repo_cp.remote.clone(),
        refspec,
        set_upstream: params.set_upstream,
        dry_run: params.dry_run,
        force_with_lease: false,
    };

    sink.emit(CoreEvent::RepoProgress {
        repo: repo_cp.name.clone(),
        phase: format!("pushing {branch} -> {}", repo_cp.remote),
    });

    match git_repo.push(push_opts.clone()) {
        Ok(out) => {
            raw_outputs.push(raw_from_git_output("push", &out));
            if !params.dry_run {
                repo_cp.push_status = PushStatus::Pushed;
            }
            SinglePushResult {
                index,
                checkpoint: repo_cp,
                raw_outputs,
                pushed_this_step: !params.dry_run,
                paused_conflict: false,
                failed: false,
            }
        }
        Err(GitError::NonFastForward { .. })
            if !params.dry_run && params.rejected_push == RejectedPushPolicy::RebaseMergesOnce =>
        {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("rebasing {branch} onto {}/{branch}", repo_cp.remote),
            });

            if let Err(err) = git_repo.fetch_remote(&repo_cp.remote, true) {
                repo_cp.push_status = PushStatus::Failed;
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(Issue::error(
                    IssueCode::CommandFailed,
                    format!("fetch before push retry failed: {err}"),
                ));
                return SinglePushResult {
                    index,
                    checkpoint: repo_cp,
                    raw_outputs,
                    pushed_this_step: false,
                    paused_conflict: false,
                    failed: true,
                };
            }

            let status = match git_repo.status() {
                Ok(st) => st,
                Err(err) => {
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                    };
                }
            };

            if status.is_dirty() {
                repo_cp.push_status = PushStatus::Failed;
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(
                    Issue::error(
                        IssueCode::DirtyWorktree,
                        format!(
                            "cannot run rebase-merges push retry in `{}` because working tree is dirty",
                            repo_cp.name
                        ),
                    )
                    .with_files(status.dirty_files),
                );
                return SinglePushResult {
                    index,
                    checkpoint: repo_cp,
                    raw_outputs,
                    pushed_this_step: false,
                    paused_conflict: false,
                    failed: true,
                };
            }

            if status.branch.as_deref() != Some(branch) {
                if let Err(err) = git_repo.switch(branch) {
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("failed to switch to `{branch}` for rebase push retry: {err}"),
                    ));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                    };
                }
                repo_cp.switched_worktree = true;
            }

            let onto = format!("refs/remotes/{}/{branch}", repo_cp.remote);
            let had_two_parent_merge = repo_cp.merge_parents_count == Some(2);

            match git_repo.rebase(&onto, true) {
                Ok(rebase_out) => {
                    raw_outputs.push(raw_from_git_output("rebase-merges", &rebase_out));
                }
                Err(GitError::RebaseConflict { files, .. }) => {
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.conflict_files = files.clone();
                    repo_cp.issues.push(
                        Issue::error(
                            IssueCode::RebaseConflict,
                            format!(
                                "rebase conflict while retrying push of `{branch}` onto `{}/{branch}`",
                                repo_cp.remote
                            ),
                        )
                        .with_files(files),
                    );
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: true,
                        failed: false,
                    };
                }
                Err(err) => {
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("rebase --rebase-merges failed: {err}"),
                    ));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                    };
                }
            }

            let new_oid = match git_repo.resolve_commit("HEAD") {
                Ok(oid) => oid,
                Err(err) => {
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                    };
                }
            };

            let parents = match git_repo.commit_parents(new_oid.as_str()) {
                Ok(p) => p,
                Err(err) => {
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                    };
                }
            };

            if params.merge_strategy == MergeStrategy::NoFf
                && had_two_parent_merge
                && parents.len() != 2
            {
                repo_cp.push_status = PushStatus::Failed;
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(Issue::error(
                    IssueCode::CommandFailed,
                    format!(
                        "expected 2-parent merge commit after rebase --rebase-merges, found {} parent(s)",
                        parents.len()
                    ),
                ));
                return SinglePushResult {
                    index,
                    checkpoint: repo_cp,
                    raw_outputs,
                    pushed_this_step: false,
                    paused_conflict: false,
                    failed: true,
                };
            }

            repo_cp.new_target_oid = Some(new_oid.to_string());
            repo_cp.merge_parents_count = Some(parents.len());
            repo_cp.rebased_on_push_retry = true;

            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("retrying push {branch} -> {}", repo_cp.remote),
            });

            match git_repo.push(push_opts) {
                Ok(retry_out) => {
                    raw_outputs.push(raw_from_git_output("push-retry", &retry_out));
                    repo_cp.push_status = PushStatus::RebasedAndPushed;
                    SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: true,
                        paused_conflict: false,
                        failed: false,
                    }
                }
                Err(err) => {
                    let code = match err {
                        GitError::NonFastForward { .. } => IssueCode::NonFastForward,
                        _ => IssueCode::CommandFailed,
                    };
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        code,
                        format!("push retry failed after rebase: {err}"),
                    ));
                    SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                    }
                }
            }
        }
        Err(err) => {
            let code = match err {
                GitError::NonFastForward { .. } => IssueCode::NonFastForward,
                _ => IssueCode::CommandFailed,
            };
            repo_cp.push_status = PushStatus::Failed;
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.push(Issue::error(code, err.to_string()));
            SinglePushResult {
                index,
                checkpoint: repo_cp,
                raw_outputs,
                pushed_this_step: false,
                paused_conflict: false,
                failed: true,
            }
        }
    }
}

/// Restores any repositories whose worktree was switched during merge/push/resume
/// according to `restore_policy`. Never touches repositories with `switched_worktree == false`.
pub(crate) fn restore_switched_worktrees<R: GitRunner + ?Sized>(
    repos: &mut [RepoCheckpoint],
    source: &str,
    restore_policy: RestorePolicy,
    runner: &R,
    sink: &dyn EventSink,
) {
    if restore_policy == RestorePolicy::None {
        return;
    }

    for repo_cp in repos.iter_mut() {
        if !repo_cp.switched_worktree || repo_cp.state == RepoCheckpointState::PausedConflict {
            continue;
        }
        let restore_target = match restore_policy {
            RestorePolicy::Original => repo_cp.initial_branch.as_deref(),
            RestorePolicy::Source => {
                if source.is_empty() {
                    None
                } else {
                    Some(source)
                }
            }
            RestorePolicy::None => None,
        };
        let Some(branch) = restore_target else {
            continue;
        };

        let Ok(git_repo) = GitRepo::open(&repo_cp.path, RunnerRef(runner)) else {
            continue;
        };
        if git_repo.symbolic_head_branch().ok().flatten().as_deref() == Some(branch) {
            continue;
        }
        sink.emit(CoreEvent::RepoProgress {
            repo: repo_cp.name.clone(),
            phase: format!("restoring {branch}"),
        });
        if let Err(err) = git_repo.switch(branch) {
            repo_cp.issues.push(Issue::warning(
                IssueCode::CommandFailed,
                format!("failed to restore worktree to `{branch}`: {err}"),
            ));
        }
    }
}

/// Standalone multi-repo `push` honoring ascending `push_tier` order, `only_if_ahead` default,
/// `--set-upstream`, `--dry-run`, `tier_delay_secs`, and `rebase_merges_once` recovery.
pub fn run_push<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &PushRunOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    if has_active_resumable_run(&loaded.workspace_root)?.is_some() {
        return Err(CoreError::WorkspaceLocked {
            lock_path: loaded.workspace_root.join(".mgit").join("lock"),
        });
    }

    // Resolve default target branch when `--branch` is omitted:
    // 1. Recent completed `merge --no-push` checkpoint's `target` (Scenario #10 seamless flow)
    // 2. `state.last_target` if set
    // 3. Per-repo current branch
    let default_branch: Option<String> = if let Some(b) = &opts.branch {
        let trimmed = b.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidArguments {
                detail: "push branch name must not be empty".to_string(),
            });
        }
        Some(trimmed.to_string())
    } else {
        let from_latest = load_latest_checkpoint_if_exists(&loaded.workspace_root)?
            .filter(|cp| {
                !cp.push_intent
                    && cp.status == OverallStatus::Succeeded
                    && !cp.target.is_empty()
                    && (cp.command == "merge" || cp.command == "deploy" || cp.command == "resume")
            })
            .map(|cp| cp.target);
        from_latest.or_else(|| {
            loaded
                .config
                .state
                .last_target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        })
    };

    let push_noop = opts.push_noop.unwrap_or(loaded.config.policies.push_noop);
    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

    sink.emit(CoreEvent::RunStarted {
        command: "push".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    struct InspectItem {
        before: Option<RepoSnap>,
        branch: String,
        checkpoint: RepoCheckpoint,
        eligible: bool,
        detail: Option<String>,
    }

    let inspected = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                let cp = RepoCheckpoint {
                    name: repo.config.name.clone(),
                    path: repo.abs_path.clone(),
                    remote: repo.remote.clone(),
                    push_tier: repo.effective_push_tier,
                    source_ref: None,
                    initial_branch: None,
                    initial_oid: None,
                    initial_dirty: false,
                    prev_target_oid: None,
                    new_target_oid: None,
                    merge_mode: None,
                    planned_action: PlannedRepoAction::Fail,
                    state: RepoCheckpointState::Failed,
                    switched_worktree: false,
                    push_status: PushStatus::Failed,
                    rebased_on_push_retry: false,
                    merge_parents_count: None,
                    diff_stat: None,
                    changed_files: Vec::new(),
                    conflict_files: Vec::new(),
                    skip_reason: None,
                    issues: vec![Issue::error(IssueCode::CommandFailed, err.to_string())],
                };
                return InspectItem {
                    before: None,
                    branch: default_branch.clone().unwrap_or_default(),
                    checkpoint: cp,
                    eligible: false,
                    detail: None,
                };
            }
        };

        let status = match git_repo.status() {
            Ok(st) => st,
            Err(err) => {
                let cp = RepoCheckpoint {
                    name: repo.config.name.clone(),
                    path: repo.abs_path.clone(),
                    remote: repo.remote.clone(),
                    push_tier: repo.effective_push_tier,
                    source_ref: None,
                    initial_branch: None,
                    initial_oid: None,
                    initial_dirty: false,
                    prev_target_oid: None,
                    new_target_oid: None,
                    merge_mode: None,
                    planned_action: PlannedRepoAction::Fail,
                    state: RepoCheckpointState::Failed,
                    switched_worktree: false,
                    push_status: PushStatus::Failed,
                    rebased_on_push_retry: false,
                    merge_parents_count: None,
                    diff_stat: None,
                    changed_files: Vec::new(),
                    conflict_files: Vec::new(),
                    skip_reason: None,
                    issues: vec![Issue::error(IssueCode::CommandFailed, err.to_string())],
                };
                return InspectItem {
                    before: None,
                    branch: default_branch.clone().unwrap_or_default(),
                    checkpoint: cp,
                    eligible: false,
                    detail: None,
                };
            }
        };
        let before_snap = RepoSnap::from_worktree_status(&status);

        if let Some(op) = status.in_progress {
            let cp = RepoCheckpoint {
                name: repo.config.name.clone(),
                path: repo.abs_path.clone(),
                remote: repo.remote.clone(),
                push_tier: repo.effective_push_tier,
                source_ref: None,
                initial_branch: before_snap.branch.clone(),
                initial_oid: before_snap.oid.clone(),
                initial_dirty: before_snap.dirty,
                prev_target_oid: None,
                new_target_oid: None,
                merge_mode: None,
                planned_action: PlannedRepoAction::Block,
                state: RepoCheckpointState::Blocked,
                switched_worktree: false,
                push_status: PushStatus::NotRequested,
                rebased_on_push_retry: false,
                merge_parents_count: None,
                diff_stat: None,
                changed_files: Vec::new(),
                conflict_files: Vec::new(),
                skip_reason: None,
                issues: vec![Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!("repository has active operation in progress: {op:?}"),
                )],
            };
            return InspectItem {
                before: Some(before_snap),
                branch: default_branch.clone().unwrap_or_default(),
                checkpoint: cp,
                eligible: false,
                detail: None,
            };
        }

        let target_branch = match (&default_branch, &status.branch) {
            (Some(b), _) => b.clone(),
            (None, Some(cur)) => cur.clone(),
            (None, None) => {
                let cp = RepoCheckpoint {
                    name: repo.config.name.clone(),
                    path: repo.abs_path.clone(),
                    remote: repo.remote.clone(),
                    push_tier: repo.effective_push_tier,
                    source_ref: None,
                    initial_branch: None,
                    initial_oid: before_snap.oid.clone(),
                    initial_dirty: before_snap.dirty,
                    prev_target_oid: None,
                    new_target_oid: None,
                    merge_mode: None,
                    planned_action: PlannedRepoAction::Block,
                    state: RepoCheckpointState::Blocked,
                    switched_worktree: false,
                    push_status: PushStatus::NotRequested,
                    rebased_on_push_retry: false,
                    merge_parents_count: None,
                    diff_stat: None,
                    changed_files: Vec::new(),
                    conflict_files: Vec::new(),
                    skip_reason: None,
                    issues: vec![Issue::error(
                        IssueCode::InvalidArguments,
                        format!(
                            "repository `{}` is in detached HEAD and no --branch was specified",
                            repo.config.name
                        ),
                    )],
                };
                return InspectItem {
                    before: Some(before_snap),
                    branch: String::new(),
                    checkpoint: cp,
                    eligible: false,
                    detail: None,
                };
            }
        };

        let local_ref = format!("refs/heads/{target_branch}");
        let Ok(local_oid) = git_repo.resolve_commit(&local_ref) else {
            let cp = RepoCheckpoint {
                name: repo.config.name.clone(),
                path: repo.abs_path.clone(),
                remote: repo.remote.clone(),
                push_tier: repo.effective_push_tier,
                source_ref: None,
                initial_branch: before_snap.branch.clone(),
                initial_oid: before_snap.oid.clone(),
                initial_dirty: before_snap.dirty,
                prev_target_oid: None,
                new_target_oid: None,
                merge_mode: None,
                planned_action: PlannedRepoAction::Skip,
                state: RepoCheckpointState::Skipped,
                switched_worktree: false,
                push_status: PushStatus::SkippedNotMerged,
                rebased_on_push_retry: false,
                merge_parents_count: None,
                diff_stat: None,
                changed_files: Vec::new(),
                conflict_files: Vec::new(),
                skip_reason: Some(IssueCode::MissingSourceBranch),
                issues: vec![Issue::info(
                    IssueCode::MissingSourceBranch,
                    format!("local branch `{target_branch}` does not exist"),
                )],
            };
            return InspectItem {
                before: Some(before_snap),
                branch: target_branch,
                checkpoint: cp,
                eligible: false,
                detail: Some("local branch missing (skipped)".to_string()),
            };
        };

        let remote_ref = format!("refs/remotes/{}/{target_branch}", repo.remote);
        let remote_oid = git_repo.resolve_commit(&remote_ref).ok();
        let parents_count = git_repo
            .commit_parents(local_oid.as_str())
            .ok()
            .map(|p| p.len());

        let should_push = match (&remote_oid, push_noop) {
            (None, _) => true,
            (Some(_), PushNoopPolicy::Always) => true,
            (Some(_), PushNoopPolicy::OnlyIfAhead) => {
                match git_repo.compare_refs(&local_ref, &remote_ref) {
                    Ok(RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }) => false,
                    Ok(
                        RefRelation::FastForwardable { .. }
                        | RefRelation::Diverged { .. }
                        | RefRelation::Unrelated { .. },
                    ) => true,
                    Err(_) => true,
                }
            }
        };

        if !should_push {
            let cp = RepoCheckpoint {
                name: repo.config.name.clone(),
                path: repo.abs_path.clone(),
                remote: repo.remote.clone(),
                push_tier: repo.effective_push_tier,
                source_ref: None,
                initial_branch: before_snap.branch.clone(),
                initial_oid: before_snap.oid.clone(),
                initial_dirty: before_snap.dirty,
                prev_target_oid: remote_oid.map(|o| o.to_string()),
                new_target_oid: Some(local_oid.to_string()),
                merge_mode: None,
                planned_action: PlannedRepoAction::Skip,
                state: RepoCheckpointState::Skipped,
                switched_worktree: false,
                push_status: PushStatus::SkippedUpToDate,
                rebased_on_push_retry: false,
                merge_parents_count: parents_count,
                diff_stat: None,
                changed_files: Vec::new(),
                conflict_files: Vec::new(),
                skip_reason: Some(IssueCode::AlreadyMerged),
                issues: Vec::new(),
            };
            return InspectItem {
                before: Some(before_snap),
                branch: target_branch.clone(),
                checkpoint: cp,
                eligible: false,
                detail: Some(format!("`{target_branch}` up to date with {}", repo.remote)),
            };
        }

        let cp = RepoCheckpoint {
            name: repo.config.name.clone(),
            path: repo.abs_path.clone(),
            remote: repo.remote.clone(),
            push_tier: repo.effective_push_tier,
            source_ref: None,
            initial_branch: before_snap.branch.clone(),
            initial_oid: before_snap.oid.clone(),
            initial_dirty: before_snap.dirty,
            prev_target_oid: remote_oid.map(|o| o.to_string()),
            new_target_oid: Some(local_oid.to_string()),
            merge_mode: None,
            planned_action: PlannedRepoAction::MergeNoWorktree,
            state: RepoCheckpointState::Merged,
            switched_worktree: false,
            push_status: PushStatus::NotRequested,
            rebased_on_push_retry: false,
            merge_parents_count: parents_count,
            diff_stat: None,
            changed_files: Vec::new(),
            conflict_files: Vec::new(),
            skip_reason: None,
            issues: Vec::new(),
        };

        InspectItem {
            before: Some(before_snap),
            branch: target_branch.clone(),
            checkpoint: cp,
            eligible: true,
            detail: Some(if opts.dry_run {
                format!("would push `{target_branch}` to {}", repo.remote)
            } else {
                format!("pushing `{target_branch}` to {}", repo.remote)
            }),
        }
    });

    let mut before_snaps: Vec<Option<RepoSnap>> = Vec::with_capacity(inspected.len());
    let mut target_branches: Vec<String> = Vec::with_capacity(inspected.len());
    let mut checkpoints: Vec<RepoCheckpoint> = Vec::with_capacity(inspected.len());
    let mut details: Vec<Option<String>> = Vec::with_capacity(inspected.len());
    let mut eligible_indices: Vec<usize> = Vec::new();

    for (idx, item) in inspected.into_iter().enumerate() {
        before_snaps.push(item.before);
        target_branches.push(item.branch);
        if item.eligible {
            eligible_indices.push(idx);
        }
        checkpoints.push(item.checkpoint);
        details.push(item.detail);
    }

    let has_blocker_or_failure = checkpoints.iter().any(|c| {
        matches!(
            c.state,
            RepoCheckpointState::Blocked | RepoCheckpointState::Failed
        )
    });

    if has_blocker_or_failure || opts.dry_run {
        let mut reports = Vec::with_capacity(checkpoints.len());
        for (idx, cp) in checkpoints.iter().enumerate() {
            let action = match cp.state {
                RepoCheckpointState::Blocked => RepoAction::Blocked,
                RepoCheckpointState::Failed => RepoAction::Failed,
                RepoCheckpointState::Skipped => RepoAction::Skipped,
                _ if opts.dry_run && !has_blocker_or_failure => RepoAction::Planned,
                _ => RepoAction::Skipped,
            };
            let mut r = RepoReport::new(cp.name.clone(), cp.path.clone(), cp.push_tier, action);
            r.before = before_snaps[idx].clone();
            r.after = before_snaps[idx].clone();
            r.push_status = cp.push_status;
            r.prev_target_oid = cp.prev_target_oid.clone();
            r.new_target_oid = cp.new_target_oid.clone();
            r.merge_parents_count = cp.merge_parents_count;
            r.detail = details[idx].clone();
            r.issues = cp.issues.clone();
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        let outcome = if opts.dry_run {
            let code = if reports.iter().any(|r| r.action == RepoAction::Failed) {
                1
            } else if reports.iter().any(|r| r.action == RepoAction::Blocked) {
                3
            } else {
                0
            };
            (OverallStatus::Planned, code)
        } else {
            derive_overall_status(&reports, false)
        };
        return Ok(finish_report(
            "push",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            outcome,
            sink,
        ));
    }

    let push_outcome = execute_tiered_push(
        &mut checkpoints,
        &target_branches,
        &eligible_indices,
        TieredPushParams {
            merge_strategy: loaded.config.policies.merge_strategy,
            rejected_push: loaded.config.policies.rejected_push,
            tier_delay_secs: loaded.config.policies.tier_delay_secs,
            concurrency: loaded.config.policies.concurrency,
            set_upstream: opts.set_upstream,
            dry_run: false,
            require_remote: true,
        },
        runner,
        sink,
    );

    if !push_outcome.paused_for_conflict {
        restore_switched_worktrees(
            &mut checkpoints,
            "",
            loaded.config.policies.restore,
            runner,
            sink,
        );
    }

    let mut reports = Vec::with_capacity(checkpoints.len());
    for (idx, cp) in checkpoints.iter().enumerate() {
        let action = match cp.state {
            RepoCheckpointState::PausedConflict => RepoAction::PausedConflict,
            RepoCheckpointState::Failed => RepoAction::Failed,
            RepoCheckpointState::Blocked => RepoAction::Blocked,
            RepoCheckpointState::Skipped => RepoAction::Skipped,
            RepoCheckpointState::Merged => match cp.push_status {
                PushStatus::Pushed | PushStatus::RebasedAndPushed => RepoAction::Pushed,
                PushStatus::Failed => RepoAction::Failed,
                _ => RepoAction::Skipped,
            },
            RepoCheckpointState::Pending | RepoCheckpointState::Aborted => RepoAction::Skipped,
        };

        let after_snap = GitRepo::open(&cp.path, RunnerRef(runner))
            .and_then(|r| r.status())
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st))
            .or_else(|| before_snaps[idx].clone());

        let mut r = RepoReport::new(cp.name.clone(), cp.path.clone(), cp.push_tier, action);
        r.before = before_snaps[idx].clone();
        r.after = after_snap;
        r.push_status = cp.push_status;
        r.prev_target_oid = cp.prev_target_oid.clone();
        r.new_target_oid = cp.new_target_oid.clone();
        r.merge_parents_count = cp.merge_parents_count;
        r.conflict_files = cp.conflict_files.clone();
        r.issues = cp.issues.clone();
        r.detail = match cp.push_status {
            PushStatus::Pushed => Some(format!(
                "pushed `{}` -> {}",
                target_branches[idx], cp.remote
            )),
            PushStatus::RebasedAndPushed => Some(format!(
                "rebased & pushed `{}` -> {}",
                target_branches[idx], cp.remote
            )),
            PushStatus::SkippedUpToDate => Some(format!(
                "`{}` up to date with {}",
                target_branches[idx], cp.remote
            )),
            _ => details[idx].clone(),
        };
        if let Some(raws) = push_outcome.raw_outputs_by_index.get(&idx) {
            r.raw_outputs = raws.clone();
        }
        sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        reports.push(r);
    }

    let (status, exit_code) = derive_overall_status(&reports, false);
    let checkpoint_meta = if push_outcome.paused_for_conflict {
        let cp_target = default_branch
            .or_else(|| target_branches.first().cloned())
            .unwrap_or_default();
        let cp_state = CheckpointState {
            run_id: run_id.clone(),
            command: "push".to_string(),
            created_at_epoch_secs: current_epoch_secs(),
            status: OverallStatus::PausedForIntervention,
            resumable: true,
            source: String::new(),
            target: cp_target,
            push_intent: true,
            restore_policy: loaded.config.policies.restore,
            merge_strategy: loaded.config.policies.merge_strategy,
            no_worktree_merge: loaded.config.policies.no_worktree_merge,
            rejected_push: loaded.config.policies.rejected_push,
            push_noop,
            tier_delay_secs: loaded.config.policies.tier_delay_secs,
            concurrency: loaded.config.policies.concurrency,
            repos: checkpoints,
        };
        save_checkpoint(&loaded.workspace_root, &cp_state)?;
        Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: true,
        })
    } else {
        None
    };

    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: "push".to_string(),
        run_id,
        status,
        exit_code,
        workspace: ws_summary,
        summary,
        repos: reports,
        issues: Vec::new(),
        checkpoint: checkpoint_meta,
    };

    if !opts.dry_run {
        append_history(&loaded.workspace_root, &report)?;
    }
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}
