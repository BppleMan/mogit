use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage,
    current_epoch_secs, format_deploy_recovery_cmd, save_checkpoint,
};
use crate::config::{FlowStep, LoadedConfig, MergeStrategy, RestorePolicy};
use crate::ops::deploy::DeployOptions;
use crate::ops::deploy::finalize::{
    CheckpointFinalize, ZeroMutationFinalize, build_repo_checkpoint, finalize_checkpoint_step,
    finalize_zero_mutation_step, preview_report_from_plan, report_from_plan,
};
use crate::ops::deploy::ownership::union_conflict_files;
use crate::ops::deploy::plan::{PlanAction, PlannedRepo};
use crate::ops::deploy::worktree::restore_switched_worktrees;
use crate::ops::{finish_report, raw_from_git_error, raw_from_git_output, repo_status_clean_mogit};
use crate::ports::{CoreEvent, EventSink, InteractionError, InteractionProvider};
use crate::report::{
    CompareInfo, ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus, PushStatus,
    RawCommandOutput, RepoAction, RepoReport, RepoSnap, WorkspaceSummary,
};
use crate::topology::{RepoFilter, SelectedRepo};
use mogit_git::{
    GitError, GitRepo, GitRunner, MergeOpts, NoWorktreeMergeOpts, Oid, RefRelation, WorktreeStatus,
    is_interrupted,
};
use std::collections::BTreeMap;
use std::path::Path;

/// Initializes or fast-forwards local `refs/heads/<target>` to `refs/remotes/<remote>/<target>`
/// ONLY once the workspace pre-flight gate has passed and mutation is authorized.
pub(crate) fn sync_local_target_to_remote_if_needed<R: GitRunner>(
    git_repo: &GitRepo<R>,
    remote: &str,
    target: &str,
    workspace_root: &Path,
) -> Result<Option<Oid>, Issue> {
    let local_ref = format!("refs/heads/{target}");
    let remote_ref = format!("refs/remotes/{remote}/{target}");
    let local_oid = git_repo.resolve_commit(&local_ref).ok();
    let remote_oid = git_repo.resolve_commit(&remote_ref).ok();

    match (local_oid, remote_oid) {
        (None, Some(r_oid)) => {
            let msg = format!("mogit: init {target} from {remote}/{target}");
            git_repo
                .update_branch_ref(target, &r_oid, None, &msg)
                .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
            Ok(Some(r_oid))
        }
        (Some(l_oid), Some(r_oid)) if l_oid != r_oid => {
            match git_repo.compare_refs(&remote_ref, &local_ref) {
                Ok(RefRelation::FastForwardable { .. }) => {
                    let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
                    if cur_branch
                        .as_deref()
                        .is_some_and(|b| b == target || b.eq_ignore_ascii_case(target))
                        && let Ok(st) = repo_status_clean_mogit(git_repo, workspace_root)
                        && st.is_dirty()
                    {
                        return Err(Issue::error(
                            IssueCode::DirtyWorktree,
                            format!(
                                "cannot fast-forward checked-out `{target}` because working tree became dirty"
                            ),
                        )
                        .with_files(st.dirty_files));
                    }
                    git_repo
                        .fast_forward_local_branch(target, &r_oid, cur_branch.as_deref())
                        .map_err(|err| Issue::error(IssueCode::CommandFailed, err.to_string()))?;
                    Ok(Some(r_oid))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Fast-forwards local target branches on `Skipped(AlreadyMerged)` repos (when behind remote)
/// once Step 4 passed, and immediately settles `Skipped` rows on the TTY Top Board.
pub(crate) fn settle_skipped_repos_before_merge<R: GitRunner + ?Sized>(
    checkpoint_repos: &mut [RepoCheckpoint],
    before_snaps: &[RepoSnap],
    source: &str,
    target: &str,
    workspace_root: &Path,
    runner: &R,
    sink: &dyn EventSink,
) {
    for (idx, repo_cp) in checkpoint_repos.iter_mut().enumerate() {
        if repo_cp.state != RepoCheckpointState::Skipped {
            continue;
        }
        if repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
            && let Ok(git_repo) = GitRepo::open(&repo_cp.path, runner)
            && let Ok(Some(synced_oid)) = sync_local_target_to_remote_if_needed(
                &git_repo,
                &repo_cp.remote,
                target,
                workspace_root,
            )
        {
            repo_cp.prev_target_oid = Some(synced_oid);
        }
        let mut board_rep = RepoReport::new(
            repo_cp.name.clone(),
            repo_cp.path.clone(),
            repo_cp.push_tier,
            RepoAction::Skipped,
        );
        board_rep.before = before_snaps.get(idx).cloned();
        board_rep.after = board_rep.before.clone();
        board_rep.push_status = repo_cp.push_status;
        board_rep.issues = repo_cp.issues.clone();
        if repo_cp.skip_reason == Some(IssueCode::MissingSourceBranch) {
            board_rep.display_meta.missing_source_branch = Some(source.to_string());
        }
        board_rep.detail = if repo_cp.push_status == PushStatus::SkippedNoRemote {
            Some(format!("skipped (no remote `{}`)", repo_cp.remote))
        } else {
            repo_cp.skip_reason.map(|r| format!("skipped ({r:?})"))
        };
        sink.emit(CoreEvent::RepoBoardUpdated(Box::new(board_rep)));
    }
}

/// Validates live repository status (zero active operation, clean worktree for conflict
/// materialization, target ref not diverged since plan) and syncs local target to remote if behind.
/// Returns `Ok((live_status, mutated_before_merge))` when ready to merge.
fn verify_live_preconditions_and_sync_target<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    target: &str,
    workspace_root: &Path,
    action_verb: &str,
) -> Result<(WorktreeStatus, bool), ()> {
    let live_status = match repo_status_clean_mogit(git_repo, workspace_root) {
        Ok(st) => st,
        Err(err) => {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return Err(());
        }
    };

    if let Some(op) = live_status.in_progress {
        repo_cp.state = RepoCheckpointState::Failed;
        repo_cp.issues.push(Issue::error(
            IssueCode::ActiveOperationInProgress,
            format!(
                "repository `{}` already has an active Git operation in progress ({op:?}); refusing to {action_verb} over user operation",
                repo_cp.name
            ),
        ));
        return Err(());
    }

    if repo_cp.planned_action == PlannedRepoAction::MaterializeConflict && live_status.is_dirty() {
        repo_cp.state = RepoCheckpointState::Failed;
        repo_cp.issues.push(
            Issue::error(
                IssueCode::DirtyWorktreeCannotMaterialize,
                format!(
                    "cannot materialize conflict in `{}` because working tree is dirty",
                    repo_cp.name
                ),
            )
            .with_files(live_status.dirty_files),
        );
        return Err(());
    }

    if matches!(
        repo_cp.planned_action,
        PlannedRepoAction::MergeNoWorktree
            | PlannedRepoAction::MergeWorktree
            | PlannedRepoAction::MaterializeConflict
    ) {
        if repo_cp.execution_stage == RepoExecutionStage::NotStarted
            && let Some(expected_prev) = repo_cp.prev_target_oid.clone()
            && let Ok(local_oid) = git_repo.resolve_commit(&format!("refs/heads/{target}"))
            && local_oid != expected_prev
        {
            let remote_ref = format!("refs/remotes/{}/{target}", repo_cp.remote);
            let is_deferred_ff = git_repo
                .resolve_commit(&remote_ref)
                .ok()
                .is_some_and(|r_oid| {
                    r_oid == expected_prev
                        && git_repo.is_ancestor(&local_oid, &r_oid).unwrap_or(false)
                });
            if !is_deferred_ff {
                repo_cp.rollback_target_oid = None;
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(Issue::error(
                    IssueCode::TargetDivergedFromRemote,
                    format!(
                        "refusing to {action_verb} `{target}` in `{}`: branch moved to {} since plan ({}); re-run `mogit deploy` to re-plan",
                        repo_cp.name,
                        local_oid.short(),
                        expected_prev.short()
                    ),
                ));
                return Err(());
            }
        }

        let local_before_sync = git_repo
            .resolve_commit(&format!("refs/heads/{target}"))
            .ok();
        match sync_local_target_to_remote_if_needed(
            git_repo,
            &repo_cp.remote,
            target,
            workspace_root,
        ) {
            Ok(Some(synced_oid)) => {
                let mutated = local_before_sync.as_ref() != Some(&synced_oid);
                repo_cp.prev_target_oid = Some(synced_oid);
                return Ok((live_status, mutated));
            }
            Ok(None) => return Ok((live_status, false)),
            Err(issue) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp.issues.push(issue);
                return Err(());
            }
        }
    }

    Ok((live_status, false))
}

/// Materializes predicted conflicts in conflicted repositories while leaving all other
/// repositories untouched, persisting `execution_stage = InProgress` before each repository's
/// `git merge` invocation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_predicted_conflicts<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    source: &str,
    target: &str,
    filter: &RepoFilter,
    workspace_root: &Path,
    raw_outputs_map: &mut BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<(), CoreError> {
    let run_id = cp_state.run_id.clone();

    for idx in 0..cp_state.repos.len() {
        if cp_state.repos[idx].planned_action != PlannedRepoAction::MaterializeConflict {
            continue;
        }
        if is_interrupted() {
            break;
        }
        let Some(source_ref) = cp_state.repos[idx].source_spec().map(ToString::to_string) else {
            continue;
        };
        let git_repo = match GitRepo::open(&cp_state.repos[idx].path, runner) {
            Ok(r) => r,
            Err(err) => {
                cp_state.repos[idx].state = RepoCheckpointState::Failed;
                cp_state.repos[idx]
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };

        let Ok((live_status, mut mutated_before_merge)) = verify_live_preconditions_and_sync_target(
            &git_repo,
            &mut cp_state.repos[idx],
            target,
            workspace_root,
            "materialize conflict on",
        ) else {
            continue;
        };

        if live_status.branch.as_deref() != Some(target) {
            sink.emit(CoreEvent::RepoProgress {
                repo: cp_state.repos[idx].name.clone(),
                phase: format!("switching to {target} to materialize conflict"),
            });
            if let Err(err) = git_repo.switch(target) {
                cp_state.repos[idx].state = RepoCheckpointState::Failed;
                if let Some(raw) = raw_from_git_error("switch", &err) {
                    raw_outputs_map.entry(idx).or_default().push(raw);
                }
                cp_state.repos[idx]
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
            cp_state.repos[idx].switched_worktree = true;
            mutated_before_merge = true;
        }

        // Persist `InProgress` ONLY once live preconditions passed and before `git merge`.
        cp_state.repos[idx].execution_stage = RepoExecutionStage::InProgress;
        save_checkpoint(workspace_root, cp_state)?;

        sink.emit(CoreEvent::RepoProgress {
            repo: cp_state.repos[idx].name.clone(),
            phase: format!("materializing merge conflict for {source} -> {target}"),
        });

        let merge_msg = format!("Merge branch '{source}' into {target}");
        let repo_cp = &mut cp_state.repos[idx];
        match git_repo.merge_worktree(
            &source_ref,
            MergeOpts {
                no_ff: true,
                no_commit: false,
                edit: false,
                message: Some(merge_msg),
            },
        ) {
            Err(GitError::MergeConflict { files, .. }) => {
                let resume_hint = format_deploy_recovery_cmd(filter, "--resume", Some(&run_id));
                let abort_hint = format_deploy_recovery_cmd(filter, "--abort", Some(&run_id));
                record_paused_merge_conflict(
                    repo_cp,
                    Some(MergeMode::Worktree),
                    files.clone(),
                    format!(
                        "merge conflict materialized in `{}` on `{target}`; resolve and run `{resume_hint}` (or `{abort_hint}`)",
                        repo_cp.name
                    ),
                );
            }
            Ok(out) => {
                raw_outputs_map
                    .entry(idx)
                    .or_default()
                    .push(raw_from_git_output("merge", &out));
                if let Ok(new_oid) = git_repo.resolve_commit(&format!("refs/heads/{target}")) {
                    repo_cp.merge_parents_count = git_repo
                        .commit_parents(new_oid.as_str())
                        .ok()
                        .map(|p| p.len());
                    repo_cp.new_target_oid = Some(new_oid.clone());
                    repo_cp.validated_push_oid = Some(new_oid.clone());
                    repo_cp.rollback_target_oid = Some(new_oid);
                }
                repo_cp.execution_stage = RepoExecutionStage::Completed;
                repo_cp.merge_mode = Some(MergeMode::Worktree);
                repo_cp.state = RepoCheckpointState::Merged;
                repo_cp.conflict_files.clear();
                repo_cp.issues.clear();
            }
            Err(err) => {
                let target_unchanged = git_repo
                    .resolve_commit(&format!("refs/heads/{target}"))
                    .ok()
                    == repo_cp.prev_target_oid;
                if git_repo.detect_in_progress().is_none()
                    && (target_unchanged || (!repo_cp.switched_worktree && !mutated_before_merge))
                {
                    repo_cp.execution_stage = RepoExecutionStage::NotStarted;
                }
                repo_cp.state = RepoCheckpointState::Failed;
                if let Some(raw) = raw_from_git_error("merge", &err) {
                    raw_outputs_map.entry(idx).or_default().push(raw);
                }
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    Ok(())
}

/// Executes a single `Pending` repository merge (`MergeNoWorktree`, `MergeWorktree`, or
/// `MaterializeConflict` during `resume` Phase 2) and emits `CoreEvent::RepoBoardUpdated`.
pub(crate) fn execute_repo_merge<R: GitRunner + ?Sized>(
    mut repo_cp: RepoCheckpoint,
    source: &str,
    target: &str,
    merge_strategy: MergeStrategy,
    workspace_root: &Path,
    runner: &R,
    sink: &dyn EventSink,
) -> (RepoCheckpoint, Vec<RawCommandOutput>) {
    let mut raws = Vec::new();
    let Some(source_ref) = repo_cp.source_spec().map(ToString::to_string) else {
        repo_cp.state = RepoCheckpointState::Skipped;
        repo_cp.push_status = PushStatus::SkippedNotMerged;
        return (repo_cp, raws);
    };

    let git_repo = match GitRepo::open(&repo_cp.path, runner) {
        Ok(r) => r,
        Err(err) => {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return (repo_cp, raws);
        }
    };

    if verify_live_preconditions_and_sync_target(
        &git_repo,
        &mut repo_cp,
        target,
        workspace_root,
        "merge into",
    )
    .is_err()
    {
        return (repo_cp, raws);
    }

    let merge_msg = format!("Merge branch '{source}' into {target}");

    match repo_cp.planned_action {
        PlannedRepoAction::MergeNoWorktree => {
            run_no_worktree_merge(
                &git_repo,
                &mut repo_cp,
                &source_ref,
                source,
                target,
                merge_msg,
                &mut raws,
                sink,
            );
        }
        PlannedRepoAction::MergeWorktree | PlannedRepoAction::MaterializeConflict => {
            run_worktree_merge(
                &git_repo,
                &mut repo_cp,
                &source_ref,
                source,
                target,
                merge_strategy,
                merge_msg,
                &mut raws,
                sink,
            );
            if matches!(
                repo_cp.state,
                RepoCheckpointState::PausedConflict | RepoCheckpointState::Failed
            ) {
                return (repo_cp, raws);
            }
        }
        PlannedRepoAction::Skip => {
            repo_cp.state = RepoCheckpointState::Skipped;
            repo_cp.push_status = PushStatus::SkippedNotMerged;
        }
        PlannedRepoAction::Block | PlannedRepoAction::Fail => {}
    }

    emit_settled_merge_board_row(&repo_cp, source, target, sink);
    (repo_cp, raws)
}

#[allow(clippy::too_many_arguments)]
fn run_no_worktree_merge<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    source_ref: &str,
    source: &str,
    target: &str,
    merge_msg: String,
    raws: &mut Vec<RawCommandOutput>,
    sink: &dyn EventSink,
) {
    sink.emit(CoreEvent::RepoProgress {
        repo: repo_cp.name.clone(),
        phase: format!("merging (no-worktree) {source} -> {target}"),
    });
    match git_repo.merge_no_worktree(NoWorktreeMergeOpts {
        source_ref: source_ref.to_string(),
        target_branch: target.to_string(),
        message: merge_msg,
        sign: false,
    }) {
        Ok(outcome) => {
            repo_cp.execution_stage = RepoExecutionStage::Completed;
            repo_cp.merge_mode = Some(MergeMode::NoWorktree);
            repo_cp.prev_target_oid = Some(outcome.prev_target_oid);
            repo_cp.new_target_oid = Some(outcome.new_target_oid.clone());
            repo_cp.validated_push_oid = Some(outcome.new_target_oid.clone());
            repo_cp.rollback_target_oid = Some(outcome.new_target_oid);
            repo_cp.merge_parents_count = Some(outcome.parents.len());
            repo_cp.diff_stat = Some(outcome.diff_stat);
            repo_cp.changed_files = outcome.changed_files;
            repo_cp.state = RepoCheckpointState::Merged;
        }
        Err(GitError::MergeConflict { files, .. }) => {
            let msg = format!("merge conflict in `{}`", repo_cp.name);
            record_paused_merge_conflict(repo_cp, repo_cp.merge_mode, files, msg);
        }
        Err(err) => {
            if let Some(raw) = raw_from_git_error("merge", &err) {
                raws.push(raw);
            }
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worktree_merge<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    source_ref: &str,
    source: &str,
    target: &str,
    merge_strategy: MergeStrategy,
    merge_msg: String,
    raws: &mut Vec<RawCommandOutput>,
    sink: &dyn EventSink,
) {
    let prior_stage = repo_cp.execution_stage;
    let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
    if cur_branch.as_deref() != Some(target) {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo_cp.name.clone(),
            phase: format!("switching to {target}"),
        });
        if let Err(err) = git_repo.switch(target) {
            repo_cp.execution_stage = prior_stage;
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return;
        }
        repo_cp.switched_worktree = true;
        repo_cp.execution_stage = RepoExecutionStage::InProgress;
    }

    let prev_oid = match repo_cp.prev_target_oid.clone().or_else(|| {
        git_repo
            .resolve_commit(&format!("refs/heads/{target}"))
            .ok()
    }) {
        Some(oid) => oid,
        None => {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.push(Issue::error(
                IssueCode::CommandFailed,
                format!("failed to resolve local `{target}` before merge"),
            ));
            return;
        }
    };
    repo_cp.prev_target_oid = Some(prev_oid.clone());

    sink.emit(CoreEvent::RepoProgress {
        repo: repo_cp.name.clone(),
        phase: format!("merging (worktree) {source} -> {target}"),
    });

    repo_cp.execution_stage = RepoExecutionStage::InProgress;
    if merge_strategy == MergeStrategy::FfOnly {
        let source_oid = match git_repo.resolve_commit(source_ref) {
            Ok(oid) => oid,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                return;
            }
        };
        if let Err(err) = git_repo.fast_forward_local_branch(target, &source_oid, Some(target)) {
            restore_prior_stage_if_unmutated(git_repo, repo_cp, target, prior_stage);
            let code = match err {
                GitError::NonFastForward { .. } => IssueCode::NonFastForward,
                _ => IssueCode::CommandFailed,
            };
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.push(Issue::error(code, err.to_string()));
            return;
        }
    } else {
        match git_repo.merge_worktree(
            source_ref,
            MergeOpts {
                no_ff: merge_strategy == MergeStrategy::NoFf,
                no_commit: false,
                edit: false,
                message: Some(merge_msg),
            },
        ) {
            Ok(out) => raws.push(raw_from_git_output("merge", &out)),
            Err(GitError::MergeConflict { files, .. }) => {
                let msg = format!("merge conflict in `{}`", repo_cp.name);
                record_paused_merge_conflict(repo_cp, Some(MergeMode::Worktree), files, msg);
                return;
            }
            Err(err) => {
                restore_prior_stage_if_unmutated(git_repo, repo_cp, target, prior_stage);
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                return;
            }
        }
    }

    let new_oid = match git_repo.resolve_commit(&format!("refs/heads/{target}")) {
        Ok(oid) => oid,
        Err(err) => {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return;
        }
    };

    let parents = git_repo
        .commit_parents(new_oid.as_str())
        .unwrap_or_default();
    if let Ok((stat, files)) = git_repo.diff_numstat_between(&prev_oid, &new_oid) {
        repo_cp.diff_stat = Some(stat);
        repo_cp.changed_files = files;
    }
    repo_cp.execution_stage = RepoExecutionStage::Completed;
    repo_cp.merge_mode = Some(MergeMode::Worktree);
    repo_cp.new_target_oid = Some(new_oid.clone());
    repo_cp.validated_push_oid = Some(new_oid.clone());
    repo_cp.rollback_target_oid = Some(new_oid);
    repo_cp.merge_parents_count = Some(parents.len());
    repo_cp.state = RepoCheckpointState::Merged;
}

fn restore_prior_stage_if_unmutated<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &mut RepoCheckpoint,
    target: &str,
    prior_stage: RepoExecutionStage,
) {
    let target_unchanged = git_repo
        .resolve_commit(&format!("refs/heads/{target}"))
        .ok()
        == repo_cp.prev_target_oid;
    if git_repo.detect_in_progress().is_none() && (target_unchanged || !repo_cp.switched_worktree) {
        repo_cp.execution_stage = prior_stage;
    }
}

fn record_paused_merge_conflict(
    repo_cp: &mut RepoCheckpoint,
    merge_mode: Option<MergeMode>,
    files: Vec<String>,
    message: String,
) {
    repo_cp.execution_stage = RepoExecutionStage::InProgress;
    repo_cp.merge_mode = merge_mode;
    repo_cp.state = RepoCheckpointState::PausedConflict;
    repo_cp.conflict_files = files.clone();
    union_conflict_files(&mut repo_cp.original_conflict_files, &files);
    repo_cp.issues.clear();
    repo_cp
        .issues
        .push(Issue::error(IssueCode::MergeConflict, message).with_files(files));
}

fn emit_settled_merge_board_row(
    repo_cp: &RepoCheckpoint,
    source: &str,
    target: &str,
    sink: &dyn EventSink,
) {
    let board_action = match repo_cp.state {
        RepoCheckpointState::Merged => RepoAction::Merged,
        RepoCheckpointState::PausedConflict => RepoAction::PausedConflict,
        RepoCheckpointState::Failed => RepoAction::Failed,
        RepoCheckpointState::Blocked => RepoAction::Blocked,
        _ => RepoAction::Skipped,
    };
    let mut board_rep = RepoReport::new(
        repo_cp.name.clone(),
        repo_cp.path.clone(),
        repo_cp.push_tier,
        board_action,
    );
    board_rep.merge_mode = repo_cp.merge_mode;
    board_rep.push_status = repo_cp.push_status;
    board_rep.prev_target_oid = repo_cp.prev_target_oid.as_ref().map(ToString::to_string);
    board_rep.new_target_oid = repo_cp.new_target_oid.as_ref().map(ToString::to_string);
    board_rep.diff_stat = repo_cp.diff_stat;
    board_rep.changed_files = repo_cp.changed_files.clone();
    board_rep.conflict_files = repo_cp.conflict_files.clone();
    board_rep.issues = repo_cp.issues.clone();
    board_rep.detail = Some(format!("merged `{source}` into `{target}`"));
    board_rep.display_meta.target_branch = Some(target.to_string());
    sink.emit(CoreEvent::RepoBoardUpdated(Box::new(board_rep)));
}

pub(crate) struct StepCheckpointInit {
    pub cp_state: CheckpointState,
    pub compare_map: BTreeMap<usize, CompareInfo>,
    pub raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn initialize_step_checkpoint<R: GitRunner + ?Sized>(
    loaded: &LoadedConfig,
    selected: &[SelectedRepo],
    planned: Vec<PlannedRepo>,
    before_snaps: &[RepoSnap],
    cmd_name: &str,
    run_id: &str,
    source: &str,
    target: &str,
    remaining_steps: &[FlowStep],
    opts: &DeployOptions,
    restore_policy: RestorePolicy,
    will_push_in_deploy: bool,
    initial_status: OverallStatus,
    resumable: bool,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<StepCheckpointInit, CoreError> {
    let mut raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>> = BTreeMap::new();
    let mut compare_map: BTreeMap<usize, CompareInfo> = BTreeMap::new();
    let mut checkpoint_repos = Vec::with_capacity(selected.len());

    for (idx, (repo, mut p)) in selected.iter().zip(planned).enumerate() {
        let raws = std::mem::take(&mut p.raw_outputs);
        if !raws.is_empty() {
            raw_outputs_map.insert(idx, raws);
        }
        if let Some(cmp) = p.compare.take() {
            compare_map.insert(idx, cmp);
        }
        checkpoint_repos.push(build_repo_checkpoint(repo, &p, target, will_push_in_deploy));
    }

    if !resumable {
        settle_skipped_repos_before_merge(
            &mut checkpoint_repos,
            before_snaps,
            source,
            target,
            &loaded.workspace_root,
            runner,
            sink,
        );
    }

    let policies = &loaded.config.policies;
    let (push_intent, push_confirmed) = opts.mode.initial_push_flags();
    let cp_state = CheckpointState {
        run_id: run_id.to_string(),
        command: cmd_name.to_string(),
        created_at_epoch_secs: current_epoch_secs(),
        workspace_root: Some(loaded.workspace_root.clone()),
        status: initial_status,
        resumable,
        zero_mutation: false,
        source: source.to_string(),
        target: target.to_string(),
        local_only: opts.mode.is_local_only(),
        prepare_mode: opts.mode.is_prepare(),
        awaiting_external_check: false,
        push_intent,
        push_confirmed,
        set_upstream: false,
        no_fetch: opts.no_fetch,
        missing_branch: opts.missing_branch,
        restore_policy,
        merge_strategy: policies.merge_strategy,
        no_worktree_merge: policies.no_worktree_merge,
        rejected_push: policies.rejected_push,
        push_noop: policies.push_noop,
        tier_delay_secs: policies.tier_delay_secs,
        concurrency: policies.concurrency,
        filter_profile: opts.filter.profile.clone(),
        filter_repos: opts.filter.repos.clone(),
        filter_exclude: opts.filter.exclude.clone(),
        remaining_steps: remaining_steps.to_vec(),
        repos: checkpoint_repos,
    };

    save_checkpoint(&loaded.workspace_root, &cp_state)?;
    Ok(StepCheckpointInit {
        cp_state,
        compare_map,
        raw_outputs_map,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_predicted_conflicts<R: GitRunner + ?Sized>(
    loaded: &LoadedConfig,
    selected: &[SelectedRepo],
    planned: Vec<PlannedRepo>,
    before_snaps: &[RepoSnap],
    cmd_name: &str,
    run_id: String,
    source: &str,
    target: &str,
    remaining_steps: &[FlowStep],
    opts: &DeployOptions,
    restore_policy: RestorePolicy,
    will_push_in_deploy: bool,
    ws_summary: WorkspaceSummary,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let should_materialize = if opts.materialize_conflicts {
        true
    } else if !interaction.is_interactive() {
        false
    } else {
        let preview_reports: Vec<RepoReport> = selected
            .iter()
            .zip(planned.iter())
            .map(|(repo, p)| preview_report_from_plan(repo, p, source))
            .collect();
        sink.emit(CoreEvent::PreConflictPreview(preview_reports));
        let conflicted_names: Vec<&str> = selected
            .iter()
            .zip(planned.iter())
            .filter_map(|(repo, p)| {
                matches!(p.plan, PlanAction::ConflictPredicted { .. })
                    .then_some(repo.config.name.as_str())
            })
            .collect();
        let conflict_prompt = if conflicted_names.is_empty() {
            "Open conflict in conflicted repo worktrees to resolve now?".to_string()
        } else {
            format!(
                "Open conflict in {} to resolve now?",
                conflicted_names.join(", ")
            )
        };
        match interaction.confirm(&conflict_prompt, false) {
            Ok(ans) => ans,
            Err(InteractionError::Cancelled) => false,
            Err(InteractionError::Interrupted) => {
                let mut reports = Vec::with_capacity(selected.len());
                for (repo, p) in selected.iter().zip(planned) {
                    let r = report_from_plan(repo, p, false, will_push_in_deploy, source, target);
                    sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                    reports.push(r);
                }
                return Ok(finish_report(
                    cmd_name,
                    run_id,
                    ws_summary,
                    reports,
                    Vec::new(),
                    (OverallStatus::Failed, 130),
                    sink,
                ));
            }
            Err(err) => return Err(CoreError::Interaction(err)),
        }
    };

    if !should_materialize {
        let mut zero_mut_repos = Vec::with_capacity(selected.len());
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let mut cp = build_repo_checkpoint(repo, &p, target, will_push_in_deploy);
            cp.state = match cp.planned_action {
                PlannedRepoAction::Skip => RepoCheckpointState::Skipped,
                _ => RepoCheckpointState::Blocked,
            };
            zero_mut_repos.push(cp);
            let r = report_from_plan(repo, p, false, will_push_in_deploy, source, target);
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        return Ok(finalize_zero_mutation_step(
            loaded,
            ZeroMutationFinalize {
                command: cmd_name,
                run_id,
                source,
                target,
                dry_run: false,
                local_only: opts.mode.is_local_only(),
                prepare_mode: opts.mode.is_prepare(),
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                filter: &opts.filter,
                workspace: ws_summary,
                repos: zero_mut_repos,
                reports,
                issues: Vec::new(),
                outcome: (OverallStatus::PausedForIntervention, 2),
            },
            sink,
        ));
    }

    let dirty_conflicted = planned.iter().any(|p| {
        matches!(p.plan, PlanAction::ConflictPredicted { .. })
            && p.before.as_ref().is_some_and(|b| b.dirty)
    });
    if dirty_conflicted {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, p) in selected.iter().zip(planned) {
            let is_dirty_conflict = matches!(p.plan, PlanAction::ConflictPredicted { .. })
                && p.before.as_ref().is_some_and(|b| b.dirty);
            let mut r = report_from_plan(repo, p, false, will_push_in_deploy, source, target);
            if is_dirty_conflict {
                let dirty_files = r
                    .before
                    .as_ref()
                    .map(|b| b.dirty_files.clone())
                    .unwrap_or_default();
                r.action = RepoAction::Blocked;
                r.display_meta.board_hint = None;
                r.issues.push(
                    Issue::error(
                        IssueCode::DirtyWorktreeCannotMaterialize,
                        format!(
                            "cannot materialize conflict in `{}` because working tree is dirty",
                            repo.config.name
                        ),
                    )
                    .with_files(dirty_files),
                );
            }
            sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
            reports.push(r);
        }
        return Ok(finalize_zero_mutation_step(
            loaded,
            ZeroMutationFinalize {
                command: cmd_name,
                run_id,
                source,
                target,
                dry_run: false,
                local_only: opts.mode.is_local_only(),
                prepare_mode: opts.mode.is_prepare(),
                no_fetch: opts.no_fetch,
                missing_branch: opts.missing_branch,
                restore_policy,
                filter: &opts.filter,
                workspace: ws_summary,
                repos: Vec::new(),
                reports,
                issues: Vec::new(),
                outcome: (OverallStatus::Blocked, 3),
            },
            sink,
        ));
    }

    let StepCheckpointInit {
        mut cp_state,
        compare_map,
        mut raw_outputs_map,
    } = initialize_step_checkpoint(
        loaded,
        selected,
        planned,
        before_snaps,
        cmd_name,
        &run_id,
        source,
        target,
        remaining_steps,
        opts,
        restore_policy,
        will_push_in_deploy,
        OverallStatus::PausedForIntervention,
        true,
        runner,
        sink,
    )?;

    materialize_predicted_conflicts(
        &mut cp_state,
        source,
        target,
        &opts.filter,
        &loaded.workspace_root,
        &mut raw_outputs_map,
        runner,
        sink,
    )?;

    // Bug B fix: pass computed `restore_policy` (`opts.restore.unwrap_or(policies.restore)`)
    // rather than raw `loaded.config.policies.restore` so `--restore` is honored on conflict
    // materialization paths as well!
    restore_switched_worktrees(
        &mut cp_state.repos,
        source,
        restore_policy,
        None,
        runner,
        sink,
    );

    let any_paused_conflict = cp_state
        .repos
        .iter()
        .any(|r| r.state == RepoCheckpointState::PausedConflict);
    let any_failed = cp_state
        .repos
        .iter()
        .any(|r| r.state == RepoCheckpointState::Failed);
    let (final_status, exit_code) = if is_interrupted() {
        (OverallStatus::Failed, 130)
    } else if !any_paused_conflict && any_failed {
        (OverallStatus::Failed, 1)
    } else {
        (OverallStatus::PausedForIntervention, 2)
    };

    finalize_checkpoint_step(
        &mut cp_state,
        &loaded.workspace_root,
        before_snaps,
        &compare_map,
        &raw_outputs_map,
        CheckpointFinalize {
            report_command: cmd_name,
            status: final_status,
            exit_code,
            resumable: true,
            update_latest: true,
            write_history: true,
            push_hints: crate::ops::deploy::finalize::PushHintMode::KeepExisting,
            workspace: ws_summary,
            overrides: Vec::new(),
        },
        runner,
        sink,
    )
}
