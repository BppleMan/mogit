use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage, save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{MergeStrategy, RejectedPushPolicy};
use crate::ops::deploy::DeployExecutionMode;
use crate::ops::deploy::finalize::snapshot_reports_from_checkpoint;
use crate::ops::deploy::ownership::{
    find_conflict_markers_in_git, format_conflict_marker_issue, is_pre_rebase_tip_owned,
    union_conflict_files,
};
use crate::ops::deploy::resume::ResumeOptions;
use crate::ops::{raw_from_git_error, raw_from_git_output, repo_status_clean_mogit};
use crate::ports::{CoreEvent, EventSink, InteractionError, InteractionProvider};
use crate::report::{
    CompareInfo, Issue, IssueCode, PushStatus, RawCommandOutput, RepoAction, RepoReport, RepoSnap,
};
use mogit_git::{GitError, GitRepo, GitRunner, InProgressOp, Oid, PushOpts, is_interrupted};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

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

impl SinglePushResult {
    fn failed(
        index: usize,
        checkpoint: RepoCheckpoint,
        raw_outputs: Vec<RawCommandOutput>,
    ) -> Self {
        Self {
            index,
            checkpoint,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: true,
            interrupted: false,
        }
    }

    fn interrupted(
        index: usize,
        checkpoint: RepoCheckpoint,
        raw_outputs: Vec<RawCommandOutput>,
    ) -> Self {
        Self {
            index,
            checkpoint,
            raw_outputs,
            pushed_this_step: false,
            paused_conflict: false,
            failed: false,
            interrupted: true,
        }
    }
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
    r.prev_target_oid = cp.prev_target_oid.as_ref().map(ToString::to_string);
    r.new_target_oid = cp.new_target_oid.as_ref().map(ToString::to_string);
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

/// Ordered-tier DAG push engine shared by `deploy` and `deploy --resume`.
///
/// Groups `eligible_indices` by `push_tier` ascending, pushes repos within each tier concurrently
/// via `parallel_map`, handles `RejectedPushPolicy::RebaseMergesOnce`, and halts higher tiers if
/// a lower tier hits conflict or failure.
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
            tier_pushed_any |= res.pushed_this_step;
            outcome.paused_for_conflict |= res.paused_conflict;
            outcome.had_failure |= res.failed;
            outcome.interrupted |= res.interrupted;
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

        if params.tier_delay_secs > 0
            && tier_pushed_any
            && tier_pos + 1 < tier_list.len()
            && !sleep_tier_delay_interruptible(params.tier_delay_secs)
        {
            outcome.interrupted = true;
            break;
        }
    }

    outcome
}

fn sleep_tier_delay_interruptible(tier_delay_secs: u64) -> bool {
    let delay_end = std::time::Instant::now() + Duration::from_secs(tier_delay_secs);
    while std::time::Instant::now() < delay_end {
        if is_interrupted() {
            return false;
        }
        let rem = delay_end.saturating_duration_since(std::time::Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(50)));
    }
    !is_interrupted()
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
        return SinglePushResult::interrupted(index, repo_cp, raw_outputs);
    }

    let git_repo = match GitRepo::open(&repo_cp.path, runner) {
        Ok(r) => r,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("open", &err) {
                raw_outputs.push(raw);
            }
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, err.to_string());
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
    };

    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo_cp.remote))
        .unwrap_or(false);
    if !has_remote {
        if params.require_remote {
            let msg = format!(
                "remote `{}` is not configured in `{}`",
                repo_cp.remote, repo_cp.name
            );
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, msg);
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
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
            let msg = format!(
                "failed to resolve local branch `{branch}` in `{}` before push: {err}",
                repo_cp.name
            );
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, msg);
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
    };

    if let Some(expected) = repo_cp
        .validated_push_oid
        .as_ref()
        .or(repo_cp.new_target_oid.as_ref())
        && &current_local_oid != expected
    {
        let msg = format!(
            "refusing to push `{branch}` in `{}`: branch tip moved from confirmed commit {} to {} after preview",
            repo_cp.name,
            expected.short(),
            current_local_oid.short()
        );
        mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, msg);
        return SinglePushResult::failed(index, repo_cp, raw_outputs);
    }

    let is_previously_merged = repo_cp.state == RepoCheckpointState::Skipped;
    let push_opts = PushOpts {
        remote: repo_cp.remote.clone(),
        refspec: format!("{current_local_oid}:refs/heads/{branch}"),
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
                apply_upstream_if_requested(&git_repo, &mut repo_cp, branch, params.set_upstream);
                repo_cp.push_status = PushStatus::Pushed;
                if is_previously_merged {
                    repo_cp.new_target_oid = Some(current_local_oid);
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
        Err(GitError::Interrupted) => SinglePushResult::interrupted(index, repo_cp, raw_outputs),
        Err(GitError::NonFastForward { .. })
            if !params.dry_run
                && !is_previously_merged
                && params.rejected_push == RejectedPushPolicy::RebaseMergesOnce
                && params.merge_strategy != MergeStrategy::FfOnly =>
        {
            retry_push_with_rebase_merges(
                index,
                &git_repo,
                repo_cp,
                branch,
                &current_local_oid,
                workspace_root,
                params,
                raw_outputs,
                sink,
            )
        }
        Err(err) => {
            if let Some(raw) = raw_from_git_error("push", &err) {
                raw_outputs.push(raw);
            }
            let code = match err {
                GitError::NonFastForward { .. } => IssueCode::NonFastForward,
                _ => IssueCode::CommandFailed,
            };
            mark_push_failed(&mut repo_cp, code, err.to_string());
            SinglePushResult::failed(index, repo_cp, raw_outputs)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn retry_push_with_rebase_merges<R: GitRunner>(
    index: usize,
    git_repo: &GitRepo<R>,
    mut repo_cp: RepoCheckpoint,
    branch: &str,
    current_local_oid: &Oid,
    workspace_root: &Path,
    params: TieredPushParams,
    mut raw_outputs: Vec<RawCommandOutput>,
    sink: &dyn EventSink,
) -> SinglePushResult {
    sink.emit(CoreEvent::RepoProgress {
        repo: repo_cp.name.clone(),
        phase: format!("rebasing {branch} onto {}/{branch}", repo_cp.remote),
    });

    if let Err(err) = git_repo.fetch_remote(&repo_cp.remote, true) {
        if matches!(err, GitError::Interrupted) {
            return SinglePushResult::interrupted(index, repo_cp, raw_outputs);
        }
        if let Some(raw) = raw_from_git_error("fetch", &err) {
            raw_outputs.push(raw);
        }
        mark_push_failed(
            &mut repo_cp,
            IssueCode::CommandFailed,
            format!("fetch before push retry failed: {err}"),
        );
        return SinglePushResult::failed(index, repo_cp, raw_outputs);
    }

    let remote_ref_check = format!("refs/remotes/{}/{branch}", repo_cp.remote);
    match git_repo.remote_has_locally_rewritten_commits(branch, &remote_ref_check) {
        Ok(true) => {
            let msg = format!(
                "local `{branch}` in `{}` was rewritten (amended/rebased) relative to `{}/{branch}`; refusing automatic rebase so rewritten commits are not resurrected (run `git push --force-with-lease` manually if intended)",
                repo_cp.name, repo_cp.remote
            );
            mark_push_failed(&mut repo_cp, IssueCode::NonFastForward, msg);
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
        Err(err) => {
            if let Some(raw) = raw_from_git_error("rev-list", &err) {
                raw_outputs.push(raw);
            }
            let msg = format!(
                "failed to verify local rewrite history for `{branch}` in `{}` before auto-rebase: {err}",
                repo_cp.name
            );
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, msg);
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
        Ok(false) => {}
    }

    let status = match repo_status_clean_mogit(git_repo, workspace_root) {
        Ok(st) => st,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("status", &err) {
                raw_outputs.push(raw);
            }
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, err.to_string());
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
    };

    if let Some(op) = status.in_progress {
        let msg = format!(
            "cannot run rebase-merges push retry in `{}`: active Git operation in progress ({op:?})",
            repo_cp.name
        );
        mark_push_failed(&mut repo_cp, IssueCode::ActiveOperationInProgress, msg);
        return SinglePushResult::failed(index, repo_cp, raw_outputs);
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
        return SinglePushResult::failed(index, repo_cp, raw_outputs);
    }

    if status.branch.as_deref() != Some(branch) {
        if let Err(err) = git_repo.switch(branch) {
            if let Some(raw) = raw_from_git_error("switch", &err) {
                raw_outputs.push(raw);
            }
            mark_push_failed(
                &mut repo_cp,
                IssueCode::CommandFailed,
                format!("failed to switch to `{branch}` for rebase push retry: {err}"),
            );
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
        repo_cp.switched_worktree = true;
    }

    let onto = format!("refs/remotes/{}/{branch}", repo_cp.remote);
    let onto_oid = git_repo.resolve_commit(&onto).ok();
    let had_two_parent_merge = repo_cp.merge_parents_count == Some(2);
    let prior_stage = repo_cp.execution_stage;
    repo_cp.execution_stage = RepoExecutionStage::InProgress;
    let pre_rebase_owned = is_pre_rebase_tip_owned(
        repo_cp.merge_mode.is_none(),
        repo_cp.prev_target_oid.as_ref(),
        repo_cp.rollback_target_oid.as_ref(),
        Some(current_local_oid),
    );

    match git_repo.rebase(&onto, true) {
        Ok(rebase_out) => {
            raw_outputs.push(raw_from_git_output("rebase-merges", &rebase_out));
        }
        Err(GitError::Interrupted) => {
            record_interrupted_rebase_state(git_repo, &mut repo_cp, onto_oid, prior_stage);
            return SinglePushResult::interrupted(index, repo_cp, raw_outputs);
        }
        Err(GitError::RebaseConflict { files, .. }) => {
            if !pre_rebase_owned {
                repo_cp.rollback_target_oid = None;
            }
            repo_cp.execution_stage = RepoExecutionStage::InProgress;
            repo_cp.state = RepoCheckpointState::PausedConflict;
            repo_cp.push_status = PushStatus::Failed;
            repo_cp.paused_in_rebase = true;
            repo_cp.rebase_onto_oid = onto_oid;
            repo_cp.conflict_files = files.clone();
            union_conflict_files(&mut repo_cp.original_conflict_files, &files);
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
            record_interrupted_rebase_state(git_repo, &mut repo_cp, onto_oid, prior_stage);
            if let Some(raw) = raw_from_git_error("rebase-merges", &err) {
                raw_outputs.push(raw);
            }
            mark_push_failed(
                &mut repo_cp,
                IssueCode::CommandFailed,
                format!("rebase --rebase-merges failed: {err}"),
            );
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
    }

    complete_post_rebase_push(
        index,
        git_repo,
        repo_cp,
        branch,
        had_two_parent_merge,
        pre_rebase_owned,
        params,
        raw_outputs,
        sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn complete_post_rebase_push<R: GitRunner>(
    index: usize,
    git_repo: &GitRepo<R>,
    mut repo_cp: RepoCheckpoint,
    branch: &str,
    had_two_parent_merge: bool,
    pre_rebase_owned: bool,
    params: TieredPushParams,
    mut raw_outputs: Vec<RawCommandOutput>,
    sink: &dyn EventSink,
) -> SinglePushResult {
    let new_oid = match git_repo.resolve_commit("HEAD") {
        Ok(oid) => oid,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("rev-parse", &err) {
                raw_outputs.push(raw);
            }
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, err.to_string());
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
    };

    let parents = match git_repo.commit_parents(new_oid.as_str()) {
        Ok(p) => p,
        Err(err) => {
            if let Some(raw) = raw_from_git_error("rev-list", &err) {
                raw_outputs.push(raw);
            }
            mark_push_failed(&mut repo_cp, IssueCode::CommandFailed, err.to_string());
            return SinglePushResult::failed(index, repo_cp, raw_outputs);
        }
    };

    if params.merge_strategy == MergeStrategy::NoFf && had_two_parent_merge && parents.len() != 2 {
        mark_push_failed(
            &mut repo_cp,
            IssueCode::CommandFailed,
            format!(
                "expected 2-parent merge commit after rebase --rebase-merges, found {} parent(s)",
                parents.len()
            ),
        );
        return SinglePushResult::failed(index, repo_cp, raw_outputs);
    }

    repo_cp.execution_stage = RepoExecutionStage::Completed;
    repo_cp.new_target_oid = Some(new_oid.clone());
    repo_cp.validated_push_oid = Some(new_oid.clone());
    repo_cp.rollback_target_oid = pre_rebase_owned.then(|| new_oid.clone());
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
            apply_upstream_if_requested(git_repo, &mut repo_cp, branch, params.set_upstream);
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
        Err(GitError::Interrupted) => SinglePushResult::interrupted(index, repo_cp, raw_outputs),
        Err(err) => {
            if let Some(raw) = raw_from_git_error("push-retry", &err) {
                raw_outputs.push(raw);
            }
            let code = match err {
                GitError::NonFastForward { .. } => IssueCode::NonFastForward,
                _ => IssueCode::CommandFailed,
            };
            mark_push_failed(
                &mut repo_cp,
                code,
                format!("push retry failed after rebase: {err}"),
            );
            SinglePushResult::failed(index, repo_cp, raw_outputs)
        }
    }
}

fn record_interrupted_rebase_state<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    onto_oid: Option<Oid>,
    prior_stage: RepoExecutionStage,
) {
    let live_op = git_repo.detect_in_progress();
    if live_op == Some(InProgressOp::Rebasing) {
        repo_cp.paused_in_rebase = true;
        repo_cp.rebase_onto_oid = onto_oid;
    } else if !repo_cp.switched_worktree && live_op.is_none() {
        repo_cp.execution_stage = prior_stage;
    }
}

fn apply_upstream_if_requested<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    branch: &str,
    set_upstream: bool,
) {
    if !set_upstream {
        return;
    }
    let upstream = format!("{}/{branch}", repo_cp.remote);
    if let Err(err) = git_repo.set_branch_upstream(branch, &upstream) {
        repo_cp.issues.push(Issue::warning(
            IssueCode::CommandFailed,
            format!("pushed `{branch}`, but failed to set upstream `{upstream}`: {err}"),
        ));
    }
}

fn mark_push_failed(repo_cp: &mut RepoCheckpoint, code: IssueCode, message: String) {
    repo_cp.push_status = PushStatus::Failed;
    repo_cp.state = RepoCheckpointState::Failed;
    repo_cp.issues.push(Issue::error(code, message));
}

#[derive(Default)]
pub(crate) struct PushConfirmationPhaseOutcome {
    pub stop_flow: bool,
    pub declined_push: bool,
    pub interrupted_at_confirm: bool,
    pub paused_on_push: bool,
    pub interrupted_on_push: bool,
}

enum PromptDecision {
    Confirmed,
    Declined,
    Interrupted,
}

#[allow(clippy::too_many_arguments)]
fn prompt_push_confirmation<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    workspace_root: &Path,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    prompt_indices: &[usize],
    target_label: &str,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<PromptDecision, CoreError> {
    let preview_reports = snapshot_reports_from_checkpoint(
        cp_state,
        workspace_root,
        before_snaps,
        compare_map,
        raw_outputs_map,
        runner,
        sink,
        false,
    );
    sink.emit(CoreEvent::PrePushPreview(preview_reports));
    let push_names: Vec<&str> = prompt_indices
        .iter()
        .map(|&i| cp_state.repos[i].name.as_str())
        .collect();
    let prompt = if prompt_indices.len() <= 4 {
        format!("Push `{target_label}` in {}?", push_names.join(", "))
    } else {
        format!("Push `{target_label}` in {} repos?", prompt_indices.len())
    };
    match interaction.confirm(&prompt, true) {
        Ok(true) => Ok(PromptDecision::Confirmed),
        Ok(false) => Ok(PromptDecision::Declined),
        Err(InteractionError::Cancelled) => {
            sink.emit(CoreEvent::Warning(
                "push confirmation cancelled; keeping local merges and restoring worktrees"
                    .to_string(),
            ));
            Ok(PromptDecision::Declined)
        }
        Err(InteractionError::Interrupted) => Ok(PromptDecision::Interrupted),
        Err(err) => Err(CoreError::Interaction(err)),
    }
}

/// Interactive/auto push confirmation + ordered tier push for `mogit deploy` (`Direct` mode).
///
/// Bug C fix: both `Direct { auto_confirm_push: true }` (`-y` / machine mode) and interactive
/// `Direct { auto_confirm_push: false }` answered `Yes` execute `execute_tiered_push` with
/// `require_remote: false`, so remote-less repositories record `PushStatus::SkippedNoRemote`
/// consistently across both modes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn confirm_and_execute_direct_push<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    mode: DeployExecutionMode,
    hit_merge_failure: bool,
    target: &str,
    workspace_root: &Path,
    before_snaps: &[RepoSnap],
    compare_map: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &mut BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<PushConfirmationPhaseOutcome, CoreError> {
    let mut out = PushConfirmationPhaseOutcome::default();
    let DeployExecutionMode::Direct { auto_confirm_push } = mode else {
        return Ok(out);
    };

    let eligible: Vec<usize> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_release_push_candidate())
        .map(|(i, _)| i)
        .collect();
    if eligible.is_empty() || hit_merge_failure {
        return Ok(out);
    }

    let should_push = if auto_confirm_push || !interaction.is_interactive() {
        true
    } else {
        let confirmed = match prompt_push_confirmation(
            cp_state,
            workspace_root,
            before_snaps,
            compare_map,
            raw_outputs_map,
            &eligible,
            target,
            runner,
            sink,
            interaction,
        )? {
            PromptDecision::Confirmed => true,
            PromptDecision::Declined => {
                out.stop_flow = true;
                false
            }
            PromptDecision::Interrupted => {
                out.stop_flow = true;
                out.interrupted_at_confirm = true;
                false
            }
        };
        cp_state.push_intent = confirmed;
        cp_state.push_confirmed = confirmed;
        for &i in &eligible {
            if confirmed {
                cp_state.repos[i].confirmed_push_oid = cp_state.repos[i].new_target_oid.clone();
                cp_state.repos[i].push_declined = false;
            } else {
                cp_state.repos[i].push_declined = true;
            }
        }
        save_checkpoint(workspace_root, cp_state)?;
        confirmed
    };

    if !should_push {
        return Ok(out);
    }

    for &i in &eligible {
        if cp_state.repos[i].confirmed_push_oid.is_none() {
            cp_state.repos[i].confirmed_push_oid = cp_state.repos[i].new_target_oid.clone();
        }
    }

    let target_branches = vec![target.to_string(); cp_state.repos.len()];
    let push_outcome = execute_tiered_push(
        &mut cp_state.repos,
        &target_branches,
        &eligible,
        workspace_root,
        TieredPushParams {
            merge_strategy: cp_state.merge_strategy,
            rejected_push: cp_state.rejected_push,
            tier_delay_secs: cp_state.tier_delay_secs,
            concurrency: cp_state.concurrency,
            set_upstream: false,
            dry_run: false,
            require_remote: false,
        },
        runner,
        sink,
    );
    for (idx, raws) in push_outcome.raw_outputs_by_index {
        raw_outputs_map.entry(idx).or_default().extend(raws);
    }
    out.paused_on_push = push_outcome.paused_for_conflict;
    out.interrupted_on_push = push_outcome.interrupted;
    Ok(out)
}

/// Interactive/auto push confirmation + ordered tier push for `mogit deploy --resume`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn confirm_and_execute_resume_push<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    opts: &ResumeOptions,
    is_in_scope: &dyn Fn(&str) -> bool,
    workspace_root: &Path,
    before_snaps: &[RepoSnap],
    empty_compare: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &mut BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<PushConfirmationPhaseOutcome, CoreError> {
    let mut out = PushConfirmationPhaseOutcome::default();
    let has_failed_before_push = cp_state
        .repos
        .iter()
        .any(|c| is_in_scope(&c.name) && c.state == RepoCheckpointState::Failed);

    if !cp_state.effective_push_intent() || has_failed_before_push || is_interrupted() {
        return Ok(out);
    }

    let eligible: Vec<usize> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            is_in_scope(&c.name)
                && c.needs_release_push(cp_state.push_intent)
                && (!cp_state.prepare_mode || c.push_candidate)
        })
        .map(|(i, _)| i)
        .collect();
    if eligible.is_empty() {
        return Ok(out);
    }

    let auto_confirm = cp_state.is_awaiting_prepare_approval()
        || opts.yes
        || opts.non_interactive
        || !interaction.is_interactive();
    let unconfirmed: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|&i| {
            let r = &cp_state.repos[i];
            r.new_target_oid.is_none() || r.confirmed_push_oid != r.new_target_oid
        })
        .collect();

    let should_push_now = if auto_confirm || unconfirmed.is_empty() {
        if auto_confirm {
            for &i in &eligible {
                cp_state.repos[i].confirmed_push_oid = cp_state.repos[i].new_target_oid.clone();
                cp_state.repos[i].push_declined = false;
            }
        }
        true
    } else {
        let target_label = cp_state.target.clone();
        match prompt_push_confirmation(
            cp_state,
            workspace_root,
            before_snaps,
            empty_compare,
            raw_outputs_map,
            &unconfirmed,
            &target_label,
            runner,
            sink,
            interaction,
        )? {
            PromptDecision::Confirmed => {
                for &i in &unconfirmed {
                    cp_state.repos[i].confirmed_push_oid = cp_state.repos[i].new_target_oid.clone();
                    cp_state.repos[i].push_declined = false;
                }
                true
            }
            PromptDecision::Declined => {
                out.declined_push = true;
                for &i in &eligible {
                    cp_state.repos[i].push_declined = true;
                }
                false
            }
            PromptDecision::Interrupted => {
                out.declined_push = true;
                out.interrupted_at_confirm = true;
                false
            }
        }
    };

    if should_push_now {
        let target_branches: Vec<String> = cp_state
            .repos
            .iter()
            .map(|c| c.effective_target(&cp_state.target).to_string())
            .collect();
        let push_outcome = execute_tiered_push(
            &mut cp_state.repos,
            &target_branches,
            &eligible,
            workspace_root,
            TieredPushParams {
                merge_strategy: cp_state.merge_strategy,
                rejected_push: if cp_state.prepare_mode {
                    RejectedPushPolicy::Fail
                } else {
                    cp_state.rejected_push
                },
                tier_delay_secs: cp_state.tier_delay_secs,
                concurrency: cp_state.concurrency,
                set_upstream: cp_state.set_upstream,
                dry_run: false,
                require_remote: cp_state.prepare_mode,
            },
            runner,
            sink,
        );
        for (idx, raws) in push_outcome.raw_outputs_by_index {
            raw_outputs_map.entry(idx).or_default().extend(raws);
        }
        out.paused_on_push = push_outcome.paused_for_conflict;
        out.interrupted_on_push = push_outcome.interrupted;
    }

    Ok(out)
}

/// Refreshes local target OIDs for in-scope push-eligible repos in non-prepare `resume` runs so
/// user amendments or fixup commits made after a hook rejection push cleanly, while marking
/// remote-less repos as `SkippedNoRemote`.
pub(crate) fn refresh_non_prepare_push_candidates<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    is_in_scope: &dyn Fn(&str) -> bool,
    runner: &R,
) {
    let push_intent = cp_state.push_intent;
    let is_legacy_push = cp_state.is_legacy_push_command();
    let fallback_target = cp_state.target.clone();

    for repo_cp in &mut cp_state.repos {
        if !is_in_scope(&repo_cp.name)
            || repo_cp.push_declined
            || !repo_cp.needs_release_push(push_intent)
        {
            continue;
        }
        let git_repo = match GitRepo::open(&repo_cp.path, runner) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.validated_push_oid = None;
                mark_push_failed(repo_cp, IssueCode::CommandFailed, err.to_string());
                continue;
            }
        };
        let has_remote = git_repo
            .list_remotes()
            .map(|rs| rs.iter().any(|r| r == &repo_cp.remote))
            .unwrap_or(false);
        if !has_remote {
            repo_cp.push_status = PushStatus::SkippedNoRemote;
            continue;
        }
        let repo_target = repo_cp.effective_target(&fallback_target).to_string();
        let target_ref = format!("refs/heads/{repo_target}");
        let cur_oid = match git_repo.resolve_commit(&target_ref) {
            Ok(oid) => oid,
            Err(err) => {
                repo_cp.validated_push_oid = None;
                let msg = format!(
                    "refusing to push `{repo_target}` in `{}`: local target branch does not exist ({err})",
                    repo_cp.name
                );
                mark_push_failed(repo_cp, IssueCode::CommandFailed, msg);
                continue;
            }
        };

        if repo_cp.new_target_oid.as_ref() == Some(&cur_oid)
            && repo_cp.validated_push_oid.as_ref() == Some(&cur_oid)
        {
            continue;
        }

        if repo_cp.noop_push {
            let msg = format!("refusing to push changed target `{repo_target}` as a no-op");
            mark_push_failed(repo_cp, IssueCode::TargetDivergedFromRemote, msg);
            continue;
        }

        let valid_update = if is_legacy_push {
            true
        } else {
            let prev_ok = repo_cp
                .prev_target_oid
                .as_ref()
                .is_none_or(|prev| git_repo.is_ancestor(prev, &cur_oid).unwrap_or(false));
            let src_ok = repo_cp
                .source_spec()
                .and_then(|s| git_repo.resolve_commit(s).ok())
                .is_none_or(|src| git_repo.is_ancestor(&src, &cur_oid).unwrap_or(false));
            prev_ok && src_ok
        };

        if !valid_update {
            repo_cp.validated_push_oid = None;
            let msg = format!(
                "refusing to push `{repo_target}` in `{}`: branch tip {} does not contain required source/base commit",
                repo_cp.name,
                cur_oid.short()
            );
            mark_push_failed(repo_cp, IssueCode::CommandFailed, msg);
            continue;
        }

        let mut candidate_ahead = repo_cp.ahead_commits;
        let mut candidate_stat = repo_cp.diff_stat;
        let mut candidate_files = repo_cp.changed_files.clone();
        if repo_cp.state == RepoCheckpointState::Skipped
            && repo_cp.ahead_of_remote
            && repo_cp.remote_target_oid.is_none()
        {
            match git_repo.unpushed_remote_ahead_stats(&repo_cp.remote, &cur_oid) {
                Ok((commits, stat, files)) => {
                    candidate_ahead = commits.max(1);
                    candidate_stat = Some(stat);
                    candidate_files = files;
                }
                Err(_) => candidate_ahead = 1,
            }
        } else if let Some(base_oid) = repo_cp
            .remote_target_oid
            .as_ref()
            .or(repo_cp.prev_target_oid.as_ref())
        {
            candidate_ahead = git_repo
                .rev_list_count_between(base_oid.as_str(), cur_oid.as_str())
                .unwrap_or(1)
                .max(1);
            if let Ok((stat, files)) = git_repo.diff_numstat_between(base_oid, &cur_oid) {
                candidate_stat = Some(stat);
                candidate_files = files;
            }
        }

        let mut scan_files = Vec::new();
        union_conflict_files(&mut scan_files, &repo_cp.original_conflict_files);
        union_conflict_files(&mut scan_files, &repo_cp.changed_files);
        union_conflict_files(&mut scan_files, &candidate_files);
        let hits = find_conflict_markers_in_git(&git_repo, &scan_files, Some(cur_oid.as_str()));
        if !hits.is_empty() {
            if repo_cp.validated_push_oid.as_ref() == Some(&cur_oid) {
                repo_cp.validated_push_oid = None;
            }
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.push_status = PushStatus::Failed;
            repo_cp
                .issues
                .push(format_conflict_marker_issue(&repo_cp.name, &hits));
        } else {
            repo_cp.new_target_oid = Some(cur_oid.clone());
            repo_cp.validated_push_oid = Some(cur_oid);
            repo_cp.ahead_commits = candidate_ahead;
            repo_cp.diff_stat = candidate_stat;
            repo_cp.changed_files = candidate_files;
        }
    }
}
