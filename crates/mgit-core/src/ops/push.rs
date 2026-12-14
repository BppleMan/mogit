use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage,
    append_history, checkpoint_relative_path, current_epoch_secs, has_active_resumable_run,
    load_latest_checkpoint_if_exists, save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{
    MergeStrategy, PushNoopPolicy, RejectedPushPolicy, RestorePolicy, load_workspace_config,
};
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, derive_overall_status, emit_workspace_ready, finish_report, generate_run_id,
    raw_from_git_error, raw_from_git_output, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RawCommandOutput,
    RepoAction, RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{
    GitError, GitRepo, GitRunner, InProgressOp, PushOpts, RefRelation, is_interrupted,
};
use std::collections::{BTreeMap, HashSet};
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
    pub interrupted: bool,
    pub raw_outputs_by_index: BTreeMap<usize, Vec<RawCommandOutput>>,
}

struct SinglePushResult {
    index: usize,
    checkpoint: RepoCheckpoint,
    raw_outputs: Vec<RawCommandOutput>,
    pushed_this_step: bool,
    paused_conflict: bool,
    failed: bool,
    interrupted: bool,
}

fn board_report_after_push(cp: &RepoCheckpoint, branch: &str) -> RepoReport {
    let action = match cp.state {
        RepoCheckpointState::Merged => RepoAction::Merged,
        RepoCheckpointState::PausedConflict => RepoAction::PausedConflict,
        RepoCheckpointState::Failed => RepoAction::Failed,
        RepoCheckpointState::Blocked => RepoAction::Blocked,
        RepoCheckpointState::Skipped => match cp.push_status {
            PushStatus::Pushed | PushStatus::RebasedAndPushed => RepoAction::Pushed,
            PushStatus::Failed => RepoAction::Failed,
            _ => RepoAction::Skipped,
        },
        RepoCheckpointState::Pending | RepoCheckpointState::Aborted => RepoAction::Skipped,
    };
    let mut r = RepoReport::new(cp.name.clone(), cp.path.clone(), cp.push_tier, action);
    r.merge_mode = cp.merge_mode;
    r.push_status = cp.push_status;
    r.prev_target_oid = cp.prev_target_oid.clone();
    r.new_target_oid = cp.new_target_oid.clone();
    r.diff_stat = cp.diff_stat;
    r.changed_files = cp.changed_files.clone();
    r.conflict_files = cp.conflict_files.clone();
    r.issues = cp.issues.clone();
    r.detail = match cp.push_status {
        PushStatus::Pushed | PushStatus::RebasedAndPushed => Some(branch.to_string()),
        _ => None,
    };
    r
}

/// Shared ordered-tier push engine used by `merge`, `resume`, and standalone `push`.
///
/// Groups `eligible_indices` by `push_tier` ascending, pushes repos within each tier
/// concurrently via `parallel_map`, handles `RejectedPushPolicy::RebaseMergesOnce`,
/// and halts higher tiers if a lower tier hits conflict or failure.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_tiered_push<R: GitRunner + ?Sized>(
    repos: &mut [RepoCheckpoint],
    target_branches: &[String],
    eligible_indices: &[usize],
    workspace_root: &Path,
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
        if is_interrupted() {
            outcome.interrupted = true;
            break;
        }

        let items: Vec<(usize, RepoCheckpoint, String)> = indices
            .iter()
            .map(|&idx| (idx, repos[idx].clone(), target_branches[idx].clone()))
            .collect();

        let results = parallel_map(&items, params.concurrency, |(idx, repo_cp, branch)| {
            push_single_repo(
                *idx,
                repo_cp.clone(),
                branch,
                workspace_root,
                params,
                runner,
                sink,
            )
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
            if res.interrupted {
                outcome.interrupted = true;
            }
            if !res.raw_outputs.is_empty() {
                outcome
                    .raw_outputs_by_index
                    .entry(res.index)
                    .or_default()
                    .extend(res.raw_outputs);
            }
            let board_rep = board_report_after_push(&res.checkpoint, &target_branches[res.index]);
            sink.emit(CoreEvent::RepoBoardUpdated(Box::new(board_rep)));
            repos[res.index] = res.checkpoint;
        }

        if is_interrupted() {
            outcome.interrupted = true;
        }

        if outcome.interrupted || outcome.paused_for_conflict || outcome.had_failure {
            break;
        }

        if params.tier_delay_secs > 0 && tier_pushed_any && tier_pos + 1 < tier_list.len() {
            let delay_end = std::time::Instant::now() + Duration::from_secs(params.tier_delay_secs);
            while std::time::Instant::now() < delay_end {
                if is_interrupted() {
                    outcome.interrupted = true;
                    break;
                }
                let rem = delay_end.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(50)));
            }
            if outcome.interrupted {
                break;
            }
        }
    }

    outcome
}

fn push_single_repo<R: GitRunner + ?Sized>(
    index: usize,
    mut repo_cp: RepoCheckpoint,
    branch: &str,
    workspace_root: &Path,
    params: TieredPushParams,
    runner: &R,
    sink: &dyn EventSink,
) -> SinglePushResult {
    let mut raw_outputs = Vec::new();
    if is_interrupted() {
        return SinglePushResult {
            index,
            checkpoint: repo_cp,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: false,
            interrupted: true,
        };
    }

    let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
        Ok(r) => r,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("open", &err) {
                raw_outputs.push(raw);
            }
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
                interrupted: false,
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
                interrupted: false,
            };
        }
        repo_cp.push_status = PushStatus::SkippedNoRemote;
        return SinglePushResult {
            index,
            checkpoint: repo_cp,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: false,
            interrupted: false,
        };
    }

    let local_ref = format!("refs/heads/{branch}");
    let current_local_oid = match git_repo.resolve_commit(&local_ref) {
        Ok(oid) => oid,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("rev-parse", &err) {
                raw_outputs.push(raw);
            }
            repo_cp.push_status = PushStatus::Failed;
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.push(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "failed to resolve local branch `{branch}` in `{}` before push: {err}",
                    repo_cp.name
                ),
            ));
            return SinglePushResult {
                index,
                checkpoint: repo_cp,
                raw_outputs,
                pushed_this_step: false,
                paused_conflict: false,
                failed: true,
                interrupted: false,
            };
        }
    };

    if let Some(expected) = &repo_cp.new_target_oid
        && current_local_oid.as_str() != expected.as_str()
    {
        repo_cp.push_status = PushStatus::Failed;
        repo_cp.state = RepoCheckpointState::Failed;
        repo_cp.issues.push(Issue::error(
            IssueCode::CommandFailed,
            format!(
                "refusing to push `{branch}` in `{}`: branch tip moved from confirmed commit {} to {} after preview",
                repo_cp.name,
                expected.chars().take(8).collect::<String>(),
                current_local_oid.short()
            ),
        ));
        return SinglePushResult {
            index,
            checkpoint: repo_cp,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: true,
            interrupted: false,
        };
    }

    // For already-merged-locally repos (`state == Skipped && ahead_of_remote`), push the local
    // target commit directly; if remote rejects (non-fast-forward), fail cleanly without rebasing
    // historical commits.
    let is_previously_merged = repo_cp.state == RepoCheckpointState::Skipped;

    // Bind push refspec strictly to the verified commit OID so concurrent branch mutations
    // cannot push unconfirmed commits.
    let refspec = format!("{current_local_oid}:refs/heads/{branch}");
    let push_opts = PushOpts {
        remote: repo_cp.remote.clone(),
        refspec,
        set_upstream: false,
        dry_run: params.dry_run,
        force_with_lease: false,
    };

    sink.emit(CoreEvent::RepoProgress {
        repo: repo_cp.name.clone(),
        phase: format!("pushing {branch} -> {}", repo_cp.remote),
    });

    match git_repo.push(push_opts) {
        Ok(out) => {
            raw_outputs.push(raw_from_git_output("push", &out));
            if !params.dry_run {
                if params.set_upstream {
                    let upstream = format!("{}/{branch}", repo_cp.remote);
                    if let Err(err) = git_repo.set_branch_upstream(branch, &upstream) {
                        repo_cp.issues.push(Issue::warning(
                            IssueCode::CommandFailed,
                            format!(
                                "pushed `{branch}`, but failed to set upstream `{upstream}`: {err}"
                            ),
                        ));
                    }
                }
                repo_cp.push_status = PushStatus::Pushed;
                if is_previously_merged {
                    repo_cp.new_target_oid = Some(current_local_oid.to_string());
                    repo_cp.ahead_of_remote = false;
                }
            }
            SinglePushResult {
                index,
                checkpoint: repo_cp,
                raw_outputs,
                pushed_this_step: !params.dry_run,
                paused_conflict: false,
                failed: false,
                interrupted: is_interrupted(),
            }
        }
        Err(GitError::Interrupted) => SinglePushResult {
            index,
            checkpoint: repo_cp,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: false,
            interrupted: true,
        },
        Err(GitError::NonFastForward { .. })
            if !params.dry_run
                && !is_previously_merged
                && params.rejected_push == RejectedPushPolicy::RebaseMergesOnce
                && params.merge_strategy != MergeStrategy::FfOnly =>
        {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("rebasing {branch} onto {}/{branch}", repo_cp.remote),
            });

            if let Err(err) = git_repo.fetch_remote(&repo_cp.remote, true) {
                if matches!(err, GitError::Interrupted) {
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: false,
                        interrupted: true,
                    };
                }
                if let Some(raw) = raw_from_git_error("fetch", &err) {
                    raw_outputs.push(raw);
                }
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
                    interrupted: false,
                };
            }

            let remote_ref_check = format!("refs/remotes/{}/{branch}", repo_cp.remote);
            match git_repo.remote_has_locally_rewritten_commits(branch, &remote_ref_check) {
                Ok(true) => {
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::NonFastForward,
                        format!(
                            "local `{branch}` in `{}` was rewritten (amended/rebased) relative to `{}/{branch}`; refusing automatic rebase so rewritten commits are not resurrected (run `git push --force-with-lease` manually if intended)",
                            repo_cp.name, repo_cp.remote
                        ),
                    ));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                        interrupted: false,
                    };
                }
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("rev-list", &err) {
                        raw_outputs.push(raw);
                    }
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.state = RepoCheckpointState::Failed;
                    repo_cp.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!(
                            "failed to verify local rewrite history for `{branch}` in `{}` before auto-rebase: {err}",
                            repo_cp.name
                        ),
                    ));
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: true,
                        interrupted: false,
                    };
                }
                Ok(false) => {}
            }

            let status = match repo_status_clean_mgit(&git_repo, workspace_root) {
                Ok(st) => st,
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("status", &err) {
                        raw_outputs.push(raw);
                    }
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
                        interrupted: false,
                    };
                }
            };

            if let Some(op) = status.in_progress {
                repo_cp.push_status = PushStatus::Failed;
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "cannot run rebase-merges push retry in `{}`: active Git operation in progress ({op:?})",
                        repo_cp.name
                    ),
                ));
                return SinglePushResult {
                    index,
                    checkpoint: repo_cp,
                    raw_outputs,
                    pushed_this_step: false,
                    paused_conflict: false,
                    failed: true,
                    interrupted: false,
                };
            }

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
                    interrupted: false,
                };
            }

            if status.branch.as_deref() != Some(branch) {
                if let Err(err) = git_repo.switch(branch) {
                    if let Some(raw) = raw_from_git_error("switch", &err) {
                        raw_outputs.push(raw);
                    }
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
                        interrupted: false,
                    };
                }
                repo_cp.switched_worktree = true;
            }

            let onto = format!("refs/remotes/{}/{branch}", repo_cp.remote);
            let onto_oid = git_repo.resolve_commit(&onto).ok();
            let had_two_parent_merge = repo_cp.merge_parents_count == Some(2);
            let prior_stage = repo_cp.execution_stage;
            repo_cp.execution_stage = RepoExecutionStage::InProgress;

            match git_repo.rebase(&onto, true) {
                Ok(rebase_out) => {
                    raw_outputs.push(raw_from_git_output("rebase-merges", &rebase_out));
                }
                Err(GitError::Interrupted) => {
                    let live_op = git_repo.detect_in_progress();
                    if live_op == Some(InProgressOp::Rebasing) {
                        repo_cp.paused_in_rebase = true;
                        repo_cp.rebase_onto_oid = onto_oid.map(|o| o.to_string());
                    } else if !repo_cp.switched_worktree && live_op.is_none() {
                        repo_cp.execution_stage = prior_stage;
                    }
                    return SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: false,
                        paused_conflict: false,
                        failed: false,
                        interrupted: true,
                    };
                }
                Err(GitError::RebaseConflict { files, .. }) => {
                    let pre_rebase_owned = if repo_cp.merge_mode.is_none() {
                        repo_cp.prev_target_oid.as_deref() == Some(current_local_oid.as_str())
                            || repo_cp.rollback_target_oid.as_deref()
                                == Some(current_local_oid.as_str())
                    } else {
                        repo_cp.rollback_target_oid.as_deref() == Some(current_local_oid.as_str())
                    };
                    if !pre_rebase_owned {
                        repo_cp.rollback_target_oid = None;
                    }
                    repo_cp.execution_stage = RepoExecutionStage::InProgress;
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.push_status = PushStatus::Failed;
                    repo_cp.paused_in_rebase = true;
                    repo_cp.rebase_onto_oid = onto_oid.map(|o| o.to_string());
                    repo_cp.conflict_files = files.clone();
                    for f in &files {
                        if !repo_cp.original_conflict_files.contains(f) {
                            repo_cp.original_conflict_files.push(f.clone());
                        }
                    }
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
                        interrupted: false,
                    };
                }
                Err(err) => {
                    let live_op = git_repo.detect_in_progress();
                    if live_op == Some(InProgressOp::Rebasing) {
                        repo_cp.paused_in_rebase = true;
                        repo_cp.rebase_onto_oid = onto_oid.map(|o| o.to_string());
                    } else if !repo_cp.switched_worktree && live_op.is_none() {
                        repo_cp.execution_stage = prior_stage;
                    }
                    if let Some(raw) = raw_from_git_error("rebase-merges", &err) {
                        raw_outputs.push(raw);
                    }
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
                        interrupted: false,
                    };
                }
            }

            let new_oid = match git_repo.resolve_commit("HEAD") {
                Ok(oid) => oid,
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("rev-parse", &err) {
                        raw_outputs.push(raw);
                    }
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
                        interrupted: false,
                    };
                }
            };

            let parents = match git_repo.commit_parents(new_oid.as_str()) {
                Ok(p) => p,
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("rev-list", &err) {
                        raw_outputs.push(raw);
                    }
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
                        interrupted: false,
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
                    interrupted: false,
                };
            }

            repo_cp.execution_stage = RepoExecutionStage::Completed;
            repo_cp.new_target_oid = Some(new_oid.to_string());
            repo_cp.validated_push_oid = Some(new_oid.to_string());
            let pre_rebase_owned = if repo_cp.merge_mode.is_none() {
                repo_cp.prev_target_oid.as_deref() == Some(current_local_oid.as_str())
                    || repo_cp.rollback_target_oid.as_deref() == Some(current_local_oid.as_str())
            } else {
                repo_cp.rollback_target_oid.as_deref() == Some(current_local_oid.as_str())
            };
            repo_cp.rollback_target_oid = if pre_rebase_owned {
                Some(new_oid.to_string())
            } else {
                None
            };
            repo_cp.merge_parents_count = Some(parents.len());
            repo_cp.rebased_on_push_retry = true;
            repo_cp.paused_in_rebase = false;

            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("retrying push {branch} -> {}", repo_cp.remote),
            });

            let retry_push_opts = PushOpts {
                remote: repo_cp.remote.clone(),
                refspec: format!("{new_oid}:refs/heads/{branch}"),
                set_upstream: false,
                dry_run: params.dry_run,
                force_with_lease: false,
            };

            match git_repo.push(retry_push_opts) {
                Ok(retry_out) => {
                    raw_outputs.push(raw_from_git_output("push-retry", &retry_out));
                    if params.set_upstream {
                        let upstream = format!("{}/{branch}", repo_cp.remote);
                        if let Err(err) = git_repo.set_branch_upstream(branch, &upstream) {
                            repo_cp.issues.push(Issue::warning(
                                IssueCode::CommandFailed,
                                format!(
                                    "pushed `{branch}`, but failed to set upstream `{upstream}`: {err}"
                                ),
                            ));
                        }
                    }
                    repo_cp.push_status = PushStatus::RebasedAndPushed;
                    SinglePushResult {
                        index,
                        checkpoint: repo_cp,
                        raw_outputs,
                        pushed_this_step: true,
                        paused_conflict: false,
                        failed: false,
                        interrupted: is_interrupted(),
                    }
                }
                Err(GitError::Interrupted) => SinglePushResult {
                    index,
                    checkpoint: repo_cp,
                    raw_outputs,
                    pushed_this_step: false,
                    paused_conflict: false,
                    failed: false,
                    interrupted: true,
                },
                Err(err) => {
                    if let Some(raw) = raw_from_git_error("push-retry", &err) {
                        raw_outputs.push(raw);
                    }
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
                        interrupted: false,
                    }
                }
            }
        }
        Err(err) => {
            if let Some(raw) = raw_from_git_error("push", &err) {
                raw_outputs.push(raw);
            }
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
                interrupted: false,
            }
        }
    }
}

/// Restores any repositories whose worktree was switched during merge/push/resume
/// according to `restore_policy`. Never touches repositories with `switched_worktree == false`,
/// `PausedConflict`, `Aborted`, or outside `scope`. Stops immediately on forced interrupt.
pub(crate) fn restore_switched_worktrees<R: GitRunner + ?Sized>(
    repos: &mut [RepoCheckpoint],
    source: &str,
    restore_policy: RestorePolicy,
    scope: Option<&HashSet<String>>,
    runner: &R,
    sink: &dyn EventSink,
) {
    if restore_policy == RestorePolicy::None {
        return;
    }

    for repo_cp in repos.iter_mut() {
        if git_wrapper::is_force_interrupted() {
            break;
        }
        if let Some(allowed) = scope
            && !allowed.contains(&repo_cp.name)
        {
            continue;
        }
        if !repo_cp.switched_worktree
            || matches!(
                repo_cp.state,
                RepoCheckpointState::PausedConflict | RepoCheckpointState::Aborted
            )
        {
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

        git_wrapper::with_interrupt_cleanup(|| {
            let Ok(git_repo) = GitRepo::open(&repo_cp.path, RunnerRef(runner)) else {
                return;
            };
            if git_repo.detect_in_progress().is_some() {
                return;
            }
            if git_repo.symbolic_head_branch().ok().flatten().as_deref() == Some(branch) {
                repo_cp.switched_worktree = false;
                return;
            }
            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("restoring {branch}"),
            });
            match git_repo.switch(branch) {
                Ok(()) => {
                    repo_cp.switched_worktree = false;
                }
                Err(err) => {
                    repo_cp.issues.push(Issue::warning(
                        IssueCode::CommandFailed,
                        format!("failed to restore worktree to `{branch}`: {err}"),
                    ));
                }
            }
        });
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

    if let Some(paused_run_id) = has_active_resumable_run(&loaded.workspace_root)? {
        return Err(CoreError::RunPaused {
            run_id: paused_run_id,
        });
    }

    // Resolve target branch: explicit `--branch <REF>` or per-repo current checked-out branch.
    // Never implicitly guess from previous merge checkpoints or `state.last_target`.
    let default_branch: Option<String> = if let Some(b) = &opts.branch {
        let trimmed = b.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidArguments {
                detail: "push branch name must not be empty".to_string(),
            });
        }
        Some(trimmed.to_string())
    } else {
        None
    };

    let push_noop = opts.push_noop.unwrap_or(loaded.config.policies.push_noop);
    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

    emit_workspace_ready(
        &selected,
        &loaded.workspace_root,
        loaded.config.policies.concurrency,
        runner,
        sink,
    );

    sink.emit(CoreEvent::RunStarted {
        command: "push".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    struct InspectItem {
        before: Option<RepoSnap>,
        branch: String,
        remote_oid: Option<String>,
        checkpoint: RepoCheckpoint,
        eligible: bool,
        detail: Option<String>,
    }

    let ws_root = loaded.workspace_root.clone();
    let inspected = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                let cp = RepoCheckpoint {
                    name: repo.config.name.clone(),
                    path: repo.abs_path.clone(),
                    rel_path: Some(repo.config.path.clone()),
                    remote: repo.remote.clone(),
                    push_tier: repo.effective_push_tier,
                    target_branch: default_branch.clone(),
                    source_ref: None,
                    source_oid: None,
                    ahead_of_remote: false,
                    remote_target_oid: None,
                    ahead_commits: 0,
                    initial_branch: None,
                    initial_oid: None,
                    initial_dirty: false,
                    prev_target_oid: None,
                    new_target_oid: None,
                    validated_push_oid: None,
                    rollback_target_oid: None,
                    confirmed_push_oid: None,
                    push_declined: false,
                    merge_mode: None,
                    planned_action: PlannedRepoAction::Fail,
                    state: RepoCheckpointState::Failed,
                    execution_stage: RepoExecutionStage::NotStarted,
                    switched_worktree: false,
                    push_status: PushStatus::Failed,
                    rebased_on_push_retry: false,
                    paused_in_rebase: false,
                    rebase_onto_oid: None,
                    merge_parents_count: None,
                    diff_stat: None,
                    changed_files: Vec::new(),
                    conflict_files: Vec::new(),
                    original_conflict_files: Vec::new(),
                    skip_reason: None,
                    issues: vec![Issue::error(IssueCode::CommandFailed, err.to_string())],
                };
                return InspectItem {
                    before: None,
                    branch: default_branch.clone().unwrap_or_default(),
                    remote_oid: None,
                    checkpoint: cp,
                    eligible: false,
                    detail: None,
                };
            }
        };

        let status = match repo_status_clean_mgit(&git_repo, &ws_root) {
            Ok(st) => st,
            Err(err) => {
                let cp = RepoCheckpoint {
                    name: repo.config.name.clone(),
                    path: repo.abs_path.clone(),
                    rel_path: Some(repo.config.path.clone()),
                    remote: repo.remote.clone(),
                    push_tier: repo.effective_push_tier,
                    target_branch: default_branch.clone(),
                    source_ref: None,
                    source_oid: None,
                    ahead_of_remote: false,
                    remote_target_oid: None,
                    ahead_commits: 0,
                    initial_branch: None,
                    initial_oid: None,
                    initial_dirty: false,
                    prev_target_oid: None,
                    new_target_oid: None,
                    validated_push_oid: None,
                    rollback_target_oid: None,
                    confirmed_push_oid: None,
                    push_declined: false,
                    merge_mode: None,
                    planned_action: PlannedRepoAction::Fail,
                    state: RepoCheckpointState::Failed,
                    execution_stage: RepoExecutionStage::NotStarted,
                    switched_worktree: false,
                    push_status: PushStatus::Failed,
                    rebased_on_push_retry: false,
                    paused_in_rebase: false,
                    rebase_onto_oid: None,
                    merge_parents_count: None,
                    diff_stat: None,
                    changed_files: Vec::new(),
                    conflict_files: Vec::new(),
                    original_conflict_files: Vec::new(),
                    skip_reason: None,
                    issues: vec![Issue::error(IssueCode::CommandFailed, err.to_string())],
                };
                return InspectItem {
                    before: None,
                    branch: default_branch.clone().unwrap_or_default(),
                    remote_oid: None,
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
                rel_path: Some(repo.config.path.clone()),
                remote: repo.remote.clone(),
                push_tier: repo.effective_push_tier,
                target_branch: default_branch.clone(),
                source_ref: None,
                source_oid: None,
                ahead_of_remote: false,
                remote_target_oid: None,
                ahead_commits: 0,
                initial_branch: before_snap.branch.clone(),
                initial_oid: before_snap.oid.clone(),
                initial_dirty: before_snap.dirty,
                prev_target_oid: None,
                new_target_oid: None,
                validated_push_oid: None,
                rollback_target_oid: None,
                confirmed_push_oid: None,
                push_declined: false,
                merge_mode: None,
                planned_action: PlannedRepoAction::Block,
                state: RepoCheckpointState::Blocked,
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
                issues: vec![Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!("repository has active operation in progress: {op:?}"),
                )],
            };
            return InspectItem {
                before: Some(before_snap),
                branch: default_branch.clone().unwrap_or_default(),
                remote_oid: None,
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
                    rel_path: Some(repo.config.path.clone()),
                    remote: repo.remote.clone(),
                    push_tier: repo.effective_push_tier,
                    target_branch: None,
                    source_ref: None,
                    source_oid: None,
                    ahead_of_remote: false,
                    remote_target_oid: None,
                    ahead_commits: 0,
                    initial_branch: None,
                    initial_oid: before_snap.oid.clone(),
                    initial_dirty: before_snap.dirty,
                    prev_target_oid: None,
                    new_target_oid: None,
                    validated_push_oid: None,
                    rollback_target_oid: None,
                    confirmed_push_oid: None,
                    push_declined: false,
                    merge_mode: None,
                    planned_action: PlannedRepoAction::Block,
                    state: RepoCheckpointState::Blocked,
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
                    remote_oid: None,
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
                rel_path: Some(repo.config.path.clone()),
                remote: repo.remote.clone(),
                push_tier: repo.effective_push_tier,
                target_branch: Some(target_branch.clone()),
                source_ref: None,
                source_oid: None,
                ahead_of_remote: false,
                remote_target_oid: None,
                ahead_commits: 0,
                initial_branch: before_snap.branch.clone(),
                initial_oid: before_snap.oid.clone(),
                initial_dirty: before_snap.dirty,
                prev_target_oid: None,
                new_target_oid: None,
                validated_push_oid: None,
                rollback_target_oid: None,
                confirmed_push_oid: None,
                push_declined: false,
                merge_mode: None,
                planned_action: PlannedRepoAction::Skip,
                state: RepoCheckpointState::Skipped,
                execution_stage: RepoExecutionStage::NotStarted,
                switched_worktree: false,
                push_status: PushStatus::SkippedNotMerged,
                rebased_on_push_retry: false,
                paused_in_rebase: false,
                rebase_onto_oid: None,
                merge_parents_count: None,
                diff_stat: None,
                changed_files: Vec::new(),
                conflict_files: Vec::new(),
                original_conflict_files: Vec::new(),
                skip_reason: Some(IssueCode::MissingSourceBranch),
                issues: vec![Issue::info(
                    IssueCode::MissingSourceBranch,
                    format!("local branch `{target_branch}` does not exist"),
                )],
            };
            return InspectItem {
                before: Some(before_snap),
                branch: target_branch,
                remote_oid: None,
                checkpoint: cp,
                eligible: false,
                detail: Some("local branch missing (skipped)".to_string()),
            };
        };

        let remote_ref = format!("refs/remotes/{}/{target_branch}", repo.remote);
        let remote_oid = git_repo.resolve_commit(&remote_ref).ok();
        let remote_oid_str = remote_oid.as_ref().map(ToString::to_string);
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
                rel_path: Some(repo.config.path.clone()),
                remote: repo.remote.clone(),
                push_tier: repo.effective_push_tier,
                target_branch: Some(target_branch.clone()),
                source_ref: None,
                source_oid: None,
                ahead_of_remote: false,
                remote_target_oid: None,
                ahead_commits: 0,
                initial_branch: before_snap.branch.clone(),
                initial_oid: before_snap.oid.clone(),
                initial_dirty: before_snap.dirty,
                prev_target_oid: Some(local_oid.to_string()),
                new_target_oid: Some(local_oid.to_string()),
                validated_push_oid: None,
                rollback_target_oid: None,
                confirmed_push_oid: Some(local_oid.to_string()),
                push_declined: false,
                merge_mode: None,
                planned_action: PlannedRepoAction::Skip,
                state: RepoCheckpointState::Skipped,
                execution_stage: RepoExecutionStage::NotStarted,
                switched_worktree: false,
                push_status: PushStatus::SkippedUpToDate,
                rebased_on_push_retry: false,
                paused_in_rebase: false,
                rebase_onto_oid: None,
                merge_parents_count: parents_count,
                diff_stat: None,
                changed_files: Vec::new(),
                conflict_files: Vec::new(),
                original_conflict_files: Vec::new(),
                skip_reason: Some(IssueCode::AlreadyMerged),
                issues: Vec::new(),
            };
            return InspectItem {
                before: Some(before_snap),
                branch: target_branch.clone(),
                remote_oid: remote_oid_str,
                checkpoint: cp,
                eligible: false,
                detail: Some(format!("`{target_branch}` up to date with {}", repo.remote)),
            };
        }

        // Record the pre-push LOCAL commit OID as `prev_target_oid` so `abort` after a
        // rebase conflict restores the user's pre-existing local work instead of resetting
        // back to `remote_oid`.
        let cp = RepoCheckpoint {
            name: repo.config.name.clone(),
            path: repo.abs_path.clone(),
            rel_path: Some(repo.config.path.clone()),
            remote: repo.remote.clone(),
            push_tier: repo.effective_push_tier,
            target_branch: Some(target_branch.clone()),
            source_ref: None,
            source_oid: None,
            ahead_of_remote: false,
            remote_target_oid: None,
            ahead_commits: 0,
            initial_branch: before_snap.branch.clone(),
            initial_oid: before_snap.oid.clone(),
            initial_dirty: before_snap.dirty,
            prev_target_oid: Some(local_oid.to_string()),
            new_target_oid: Some(local_oid.to_string()),
            validated_push_oid: None,
            rollback_target_oid: None,
            confirmed_push_oid: Some(local_oid.to_string()),
            push_declined: false,
            merge_mode: None,
            planned_action: PlannedRepoAction::MergeNoWorktree,
            state: RepoCheckpointState::Merged,
            execution_stage: RepoExecutionStage::NotStarted,
            switched_worktree: false,
            push_status: PushStatus::NotRequested,
            rebased_on_push_retry: false,
            paused_in_rebase: false,
            rebase_onto_oid: None,
            merge_parents_count: parents_count,
            diff_stat: None,
            changed_files: Vec::new(),
            conflict_files: Vec::new(),
            original_conflict_files: Vec::new(),
            skip_reason: None,
            issues: Vec::new(),
        };

        InspectItem {
            before: Some(before_snap),
            branch: target_branch.clone(),
            remote_oid: remote_oid_str,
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
    let mut remote_oids: Vec<Option<String>> = Vec::with_capacity(inspected.len());
    let mut checkpoints: Vec<RepoCheckpoint> = Vec::with_capacity(inspected.len());
    let mut details: Vec<Option<String>> = Vec::with_capacity(inspected.len());
    let mut eligible_indices: Vec<usize> = Vec::new();

    for (idx, item) in inspected.into_iter().enumerate() {
        before_snaps.push(item.before);
        target_branches.push(item.branch);
        remote_oids.push(item.remote_oid);
        if item.eligible {
            eligible_indices.push(idx);
        }
        checkpoints.push(item.checkpoint);
        details.push(item.detail);
    }

    let all_missing_branch = default_branch.is_some()
        && !checkpoints.is_empty()
        && checkpoints.iter().all(|c| {
            c.state == RepoCheckpointState::Skipped
                && c.skip_reason == Some(IssueCode::MissingSourceBranch)
        });
    if all_missing_branch {
        let missing_name = default_branch.as_deref().unwrap_or("");
        let mut reports = Vec::with_capacity(checkpoints.len());
        for (idx, cp) in checkpoints.iter().enumerate() {
            let mut r = RepoReport::new(
                cp.name.clone(),
                cp.path.clone(),
                cp.push_tier,
                RepoAction::Blocked,
            );
            r.before = before_snaps[idx].clone();
            r.after = before_snaps[idx].clone();
            r.issues.push(Issue::error(
                IssueCode::MissingSourceBranch,
                format!("branch `{missing_name}` does not exist in any selected repository"),
            ));
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        return Ok(finish_report(
            "push",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            (OverallStatus::Blocked, 3),
            sink,
        ));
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
            r.prev_target_oid = remote_oids[idx]
                .clone()
                .or_else(|| cp.prev_target_oid.clone());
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
        &loaded.workspace_root,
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
            None,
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

        let after_snap = if git_wrapper::is_force_interrupted() {
            None
        } else {
            git_wrapper::with_interrupt_cleanup(|| {
                GitRepo::open(&cp.path, RunnerRef(runner))
                    .and_then(|r| repo_status_clean_mgit(&r, &loaded.workspace_root))
                    .ok()
                    .map(|st| RepoSnap::from_worktree_status(&st))
            })
        }
        .or_else(|| before_snaps[idx].clone());

        let mut r = RepoReport::new(cp.name.clone(), cp.path.clone(), cp.push_tier, action);
        r.before = before_snaps[idx].clone();
        r.after = after_snap;
        r.push_status = cp.push_status;
        r.prev_target_oid = remote_oids[idx]
            .clone()
            .or_else(|| cp.prev_target_oid.clone());
        r.new_target_oid = cp.new_target_oid.clone();
        r.merge_parents_count = cp.merge_parents_count;
        r.conflict_files = cp.conflict_files.clone();
        r.issues = cp.issues.clone();
        r.detail = match cp.push_status {
            PushStatus::Pushed => Some(format!("{} -> {}", target_branches[idx], cp.remote)),
            PushStatus::RebasedAndPushed => {
                Some(format!("{} -> {}", target_branches[idx], cp.remote))
            }
            PushStatus::SkippedUpToDate => Some(format!(
                "`{}` up to date with {}",
                target_branches[idx], cp.remote
            )),
            PushStatus::NotRequested if cp.state == RepoCheckpointState::Merged => {
                Some("not started".to_string())
            }
            _ => details[idx].clone(),
        };
        if let Some(raws) = push_outcome.raw_outputs_by_index.get(&idx) {
            r.raw_outputs = raws.clone();
        }
        sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        reports.push(r);
    }

    let (status, exit_code) = if push_outcome.interrupted {
        (OverallStatus::Failed, 130)
    } else {
        derive_overall_status(&reports, false)
    };
    let any_local_mutation = checkpoints
        .iter()
        .any(|c| c.rebased_on_push_retry || c.paused_in_rebase || c.switched_worktree);
    let checkpoint_meta = if push_outcome.paused_for_conflict {
        let cp_target = default_branch
            .or_else(|| target_branches.first().cloned())
            .unwrap_or_default();
        let cp_state = CheckpointState {
            run_id: run_id.clone(),
            command: "push".to_string(),
            created_at_epoch_secs: current_epoch_secs(),
            workspace_root: Some(loaded.workspace_root.clone()),
            status: OverallStatus::PausedForIntervention,
            resumable: true,
            zero_mutation: false,
            source: String::new(),
            target: cp_target,
            push_intent: true,
            push_confirmed: true,
            set_upstream: opts.set_upstream,
            no_fetch: false,
            missing_branch: None,
            restore_policy: loaded.config.policies.restore,
            merge_strategy: loaded.config.policies.merge_strategy,
            no_worktree_merge: loaded.config.policies.no_worktree_merge,
            rejected_push: loaded.config.policies.rejected_push,
            push_noop,
            tier_delay_secs: loaded.config.policies.tier_delay_secs,
            concurrency: loaded.config.policies.concurrency,
            filter_profile: opts.filter.profile.clone(),
            filter_repos: opts.filter.repos.clone(),
            filter_exclude: opts.filter.exclude.clone(),
            remaining_steps: Vec::new(),
            repos: checkpoints,
        };
        save_checkpoint(&loaded.workspace_root, &cp_state)?;
        Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: true,
        })
    } else if any_local_mutation {
        // If a prior `merge` checkpoint in this workspace owned the pre-rebase merge commit(s),
        // update its recorded target/rollback OIDs so `mgit abort` still rolls all the way back
        // to the original pre-merge tip; otherwise persist this push run's checkpoint.
        let mut updated_prior = None;
        if let Ok(Some(mut prev_cp)) = load_latest_checkpoint_if_exists(&loaded.workspace_root)
            && prev_cp.command != "push"
            && prev_cp.workspace_root.as_deref() == Some(loaded.workspace_root.as_path())
        {
            let mut touched = false;
            for c in &checkpoints {
                if !c.rebased_on_push_retry && !c.paused_in_rebase {
                    continue;
                }
                let Some(prev_oid) = c.prev_target_oid.as_deref() else {
                    continue;
                };
                if let Some(prev_repo) = prev_cp.repos.iter_mut().find(|r| r.name == c.name)
                    && (prev_repo.rollback_target_oid.as_deref() == Some(prev_oid)
                        || prev_repo.new_target_oid.as_deref() == Some(prev_oid))
                {
                    if prev_repo.rollback_target_oid.as_deref() == Some(prev_oid) {
                        prev_repo.rollback_target_oid = c.new_target_oid.clone();
                    }
                    prev_repo.new_target_oid = c.new_target_oid.clone();
                    prev_repo.push_status = c.push_status;
                    prev_repo.rebased_on_push_retry = true;
                    if c.paused_in_rebase {
                        prev_repo.paused_in_rebase = true;
                        prev_repo.rebase_onto_oid = c.rebase_onto_oid.clone();
                        prev_repo.execution_stage = RepoExecutionStage::InProgress;
                    }
                    touched = true;
                }
            }
            if touched {
                save_checkpoint(&loaded.workspace_root, &prev_cp)?;
                updated_prior = Some(CheckpointMeta {
                    path: checkpoint_relative_path(&prev_cp.run_id),
                    resumable: prev_cp.resumable,
                });
            }
        }
        if updated_prior.is_some() {
            updated_prior
        } else {
            let resumable = push_outcome.interrupted
                || checkpoints
                    .iter()
                    .any(|c| c.paused_in_rebase || c.state == RepoCheckpointState::Failed);
            let cp_target = default_branch
                .or_else(|| target_branches.first().cloned())
                .unwrap_or_default();
            let cp_state = CheckpointState {
                run_id: run_id.clone(),
                command: "push".to_string(),
                created_at_epoch_secs: current_epoch_secs(),
                workspace_root: Some(loaded.workspace_root.clone()),
                status,
                resumable,
                zero_mutation: false,
                source: String::new(),
                target: cp_target,
                push_intent: true,
                push_confirmed: true,
                set_upstream: opts.set_upstream,
                no_fetch: false,
                missing_branch: None,
                restore_policy: loaded.config.policies.restore,
                merge_strategy: loaded.config.policies.merge_strategy,
                no_worktree_merge: loaded.config.policies.no_worktree_merge,
                rejected_push: loaded.config.policies.rejected_push,
                push_noop,
                tier_delay_secs: loaded.config.policies.tier_delay_secs,
                concurrency: loaded.config.policies.concurrency,
                filter_profile: opts.filter.profile.clone(),
                filter_repos: opts.filter.repos.clone(),
                filter_exclude: opts.filter.exclude.clone(),
                remaining_steps: Vec::new(),
                repos: checkpoints,
            };
            save_checkpoint(&loaded.workspace_root, &cp_state)?;
            Some(CheckpointMeta {
                path: checkpoint_relative_path(&run_id),
                resumable,
            })
        }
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
