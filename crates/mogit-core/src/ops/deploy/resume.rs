use crate::CoreError;
use crate::checkpoint::{
    CheckpointState, PlannedRepoAction, RepoCheckpoint, RepoCheckpointState, RepoExecutionStage,
    checkpoint_relative_path, format_deploy_recovery_cmd, load_checkpoint,
    load_latest_checkpoint_if_exists, resolve_checkpoint_repo_path, save_checkpoint_with_latest,
};
use crate::concurrency::parallel_map;
use crate::config::{LoadedConfig, load_workspace_config_with_mode};
use crate::lock::WorkspaceLock;
use crate::ops::deploy::execute::execute_repo_merge;
use crate::ops::deploy::finalize::{
    CheckpointFinalize, PushHintMode, build_reports_from_checkpoint, finalize_checkpoint_step,
    record_completed_step_branches,
};
use crate::ops::deploy::ownership::{
    find_conflict_markers_in_git, format_conflict_marker_issue, is_pre_rebase_tip_owned,
    resolve_expected_rebase_onto, union_conflict_files, validate_resolved_conflict_commit,
    verify_merge_invariants, verify_paused_operation_ownership, verify_pre_push_merge_invariants,
    verify_reflog_rebase_finish_ownership,
};
use crate::ops::deploy::prepare::{
    PrepareBarrierResult, complete_prepare_barrier, verify_in_scope_prepared_candidates,
    verify_prepared_candidate_before_push,
};
use crate::ops::deploy::push_tier::{
    confirm_and_execute_resume_push, refresh_non_prepare_push_candidates,
};
use crate::ops::deploy::worktree::restore_switched_worktrees;
use crate::ops::deploy::{DeployExecutionMode, DeployOptions, run_deploy_steps};
use crate::ops::{
    emit_workspace_ready_from_paths, finish_report, raw_from_git_error, raw_from_git_output,
    repo_status_clean_mogit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionProvider};
use crate::report::{
    CheckpointMeta, CompareInfo, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus,
    RawCommandOutput, RepoAction, RepoReport, RepoSnap, SummaryCounts, WorkspaceSummary,
};
use crate::topology::{RepoFilter, select_repos};
use mogit_git::{GitError, GitRepo, GitRunner, InProgressOp, is_interrupted};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct ResumeOptions {
    pub filter: RepoFilter,
    pub run_id: Option<String>,
    pub dry_run: bool,
    pub yes: bool,
    pub non_interactive: bool,
}

/// Resumes a paused checkpoint run (`.mogit/runs/<run_id>.json` or `latest.json`).
pub fn run_resume<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &ResumeOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let mut loaded = load_workspace_config_with_mode(start_dir, opts.dry_run)?;
    let has_explicit_filter = opts.filter.profile.is_some()
        || !opts.filter.repos.is_empty()
        || !opts.filter.exclude.is_empty();
    let filtered_names: HashSet<String> = if has_explicit_filter {
        select_repos(&loaded, &opts.filter)?
            .into_iter()
            .map(|r| r.config.name)
            .collect()
    } else {
        HashSet::new()
    };

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    let mut cp_state = load_checkpoint(&loaded.workspace_root, opts.run_id.as_deref())?;
    let cp_ws_root = cp_state.workspace_root.clone();
    for repo_cp in &mut cp_state.repos {
        repo_cp.path = resolve_checkpoint_repo_path(&loaded, cp_ws_root.as_deref(), repo_cp);
        if repo_cp.original_conflict_files.is_empty() && !repo_cp.conflict_files.is_empty() {
            repo_cp.original_conflict_files = repo_cp.conflict_files.clone();
        }
    }
    let is_latest_run = opts.run_id.is_none()
        || load_latest_checkpoint_if_exists(&loaded.workspace_root)?
            .is_none_or(|latest| latest.run_id == cp_state.run_id);

    if !cp_state.resumable {
        return Err(CoreError::InvalidArguments {
            detail: format!(
                "checkpoint `{}` is not resumable (status: {:?})",
                cp_state.run_id, cp_state.status
            ),
        });
    }

    let effective_filter = if has_explicit_filter {
        opts.filter.clone()
    } else {
        cp_state.saved_filter()
    };
    let ws_summary = workspace_summary(&loaded, &effective_filter);
    let run_id = cp_state.run_id.clone();

    let prior_declined: HashSet<String> = cp_state
        .repos
        .iter()
        .filter(|r| r.push_declined)
        .map(|r| r.name.clone())
        .collect();
    let is_in_scope = |name: &str| !has_explicit_filter || filtered_names.contains(name);

    let ready_entries: Vec<(String, std::path::PathBuf)> = cp_state
        .repos
        .iter()
        .map(|r| (r.name.clone(), r.path.clone()))
        .collect();
    emit_workspace_ready_from_paths(
        &ready_entries,
        &loaded.workspace_root,
        cp_state.concurrency,
        runner,
        sink,
    );

    sink.emit(CoreEvent::RunStarted {
        command: "resume".to_string(),
        run_id: run_id.clone(),
        total_repos: cp_state.repos.len(),
    });

    let before_snaps: Vec<RepoSnap> = cp_state
        .repos
        .iter()
        .map(|repo_cp| {
            GitRepo::open(&repo_cp.path, runner)
                .and_then(|r| repo_status_clean_mogit(&r, &loaded.workspace_root))
                .map(|st| RepoSnap::from_worktree_status(&st))
                .unwrap_or_default()
        })
        .collect();

    let mut raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>> = BTreeMap::new();
    let empty_compare = BTreeMap::new();

    if !opts.dry_run {
        reset_transient_failures_for_retry(&mut cp_state, &is_in_scope);
    }

    // Phase 1a: Pre-check that all in-scope `PausedConflict` repos match our paused operation,
    // have zero remaining unmerged files, and have zero conflict markers in staged index blobs.
    if precheck_paused_conflicts(&mut cp_state, &is_in_scope, &loaded.workspace_root, runner) {
        if !opts.dry_run {
            return finalize_checkpoint_step(
                &mut cp_state,
                &loaded.workspace_root,
                &before_snaps,
                &empty_compare,
                &raw_outputs_map,
                CheckpointFinalize::paused("resume", is_latest_run, false, ws_summary),
                runner,
                sink,
            );
        }
        let reports = build_reports_from_checkpoint(
            &cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            runner,
            sink,
        );
        let summary = SummaryCounts::from_repos(&reports);
        let report = ExecutionReport {
            command: "resume".to_string(),
            run_id: run_id.clone(),
            status: OverallStatus::PausedForIntervention,
            exit_code: 2,
            workspace: ws_summary,
            summary,
            repos: reports,
            issues: Vec::new(),
            checkpoint: Some(CheckpointMeta {
                path: checkpoint_relative_path(&run_id),
                resumable: true,
            }),
        };
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    if opts.dry_run {
        return Ok(plan_dry_run_resume(
            &cp_state,
            &loaded.workspace_root,
            &effective_filter,
            ws_summary,
            &before_snaps,
            &is_in_scope,
            runner,
            sink,
        ));
    }

    // Phase 1b: Finalize & validate each in-scope resolved `PausedConflict` repo.
    let paused_again = continue_paused_conflicts(
        &mut cp_state,
        &is_in_scope,
        &loaded.workspace_root,
        &mut raw_outputs_map,
        runner,
        sink,
    );
    if paused_again {
        return finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            CheckpointFinalize::paused("resume", is_latest_run, false, ws_summary),
            runner,
            sink,
        );
    }

    let phase1_failed = cp_state
        .repos
        .iter()
        .any(|c| is_in_scope(&c.name) && c.state == RepoCheckpointState::Failed);
    if phase1_failed || is_interrupted() {
        let code = if is_interrupted() { 130 } else { 1 };
        return finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            CheckpointFinalize::suppressed(
                "resume",
                OverallStatus::Failed,
                code,
                true,
                is_latest_run,
                ws_summary,
            ),
            runner,
            sink,
        );
    }

    save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

    // Phase 2: Execute any remaining in-scope `Pending` repos from the checkpoint.
    execute_pending_merges(
        &mut cp_state,
        &is_in_scope,
        &loaded.workspace_root,
        &mut raw_outputs_map,
        runner,
        sink,
    );

    let hit_conflict = cp_state
        .repos
        .iter()
        .any(|c| is_in_scope(&c.name) && c.state == RepoCheckpointState::PausedConflict);
    if hit_conflict {
        return finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            CheckpointFinalize::paused("resume", is_latest_run, true, ws_summary),
            runner,
            sink,
        );
    }

    // Two-step `--prepare` conflict barrier: freeze candidates and stop before pushing!
    let scope_opt = has_explicit_filter.then_some(&filtered_names);
    if cp_state.needs_prepare_barrier()
        && let Some(report) = handle_resume_prepare_barrier(
            &mut loaded,
            &mut cp_state,
            scope_opt,
            &is_in_scope,
            &effective_filter,
            &ws_summary,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            is_latest_run,
            runner,
            sink,
        )?
    {
        return Ok(report);
    }

    // Refresh push candidates for non-prepare runs (never mutating frozen `--prepare` OIDs!).
    if cp_state.effective_push_intent() && !cp_state.prepare_mode {
        refresh_non_prepare_push_candidates(&mut cp_state, &is_in_scope, runner);
    }

    if !cp_state.is_legacy_push_command() {
        verify_pre_push_merge_invariants(&mut cp_state, scope_opt, runner);
    }
    save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

    // Pre-push re-verification across all in-scope approved `--prepare` candidates BEFORE pushing!
    if cp_state.is_awaiting_prepare_approval() && !is_interrupted() {
        let abort_hint = format_deploy_recovery_cmd(&effective_filter, "--abort", Some(&run_id));
        let (overrides, had_failure) =
            verify_in_scope_prepared_candidates(&cp_state, &is_in_scope, &abort_hint, runner);
        if !overrides.is_empty() {
            let (final_status, exit_code) = if had_failure {
                (OverallStatus::Failed, 1)
            } else {
                (OverallStatus::Blocked, 3)
            };
            return finalize_checkpoint_step(
                &mut cp_state,
                &loaded.workspace_root,
                &before_snaps,
                &empty_compare,
                &raw_outputs_map,
                CheckpointFinalize {
                    report_command: "resume",
                    status: final_status,
                    exit_code,
                    resumable: true,
                    update_latest: is_latest_run,
                    write_history: true,
                    push_hints: PushHintMode::Suppress,
                    workspace: ws_summary,
                    overrides,
                },
                runner,
                sink,
            );
        }
    }

    // Phase 3: Confirm & execute ordered tier push.
    let push_phase = confirm_and_execute_resume_push(
        &mut cp_state,
        opts,
        &is_in_scope,
        &loaded.workspace_root,
        &before_snaps,
        &empty_compare,
        &mut raw_outputs_map,
        runner,
        sink,
        interaction,
    )?;

    if push_phase.paused_on_push {
        return finalize_checkpoint_step(
            &mut cp_state,
            &loaded.workspace_root,
            &before_snaps,
            &empty_compare,
            &raw_outputs_map,
            CheckpointFinalize::paused("resume", is_latest_run, true, ws_summary),
            runner,
            sink,
        );
    }

    // Phase 4: Universal State Conservation & Invariant Verification.
    let source = cp_state.source.clone();
    let restore_policy = cp_state.restore_policy;
    restore_switched_worktrees(
        &mut cp_state.repos,
        &source,
        restore_policy,
        scope_opt,
        runner,
        sink,
    );

    let was_interrupted =
        push_phase.interrupted_at_confirm || push_phase.interrupted_on_push || is_interrupted();
    if !cp_state.is_legacy_push_command() && !was_interrupted {
        verify_merge_invariants(&mut cp_state, scope_opt, runner);
    }

    let has_any_failure = cp_state.repos.iter().any(|c| {
        is_in_scope(&c.name)
            && (c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed)
    });
    let has_remaining_paused_conflict = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::PausedConflict);

    let still_incomplete = was_interrupted || has_any_failure || cp_state.has_incomplete_repos();

    let (final_status, exit_code) = if was_interrupted {
        (OverallStatus::Failed, 130)
    } else if has_any_failure {
        (OverallStatus::Failed, 1)
    } else if has_remaining_paused_conflict {
        (OverallStatus::PausedForIntervention, 2)
    } else {
        (OverallStatus::Succeeded, 0)
    };

    if !still_incomplete {
        cp_state.awaiting_external_check = false;
    }
    cp_state.resumable = still_incomplete;
    cp_state.status = final_status;
    save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;

    if exit_code == 0 {
        let src = cp_state.source.clone();
        let tgt = cp_state.target.clone();
        record_completed_step_branches(&mut loaded, &src, &tgt)?;
    }

    // Advance remaining steps of a multi-step `--flow` once all repositories in this step succeed.
    if exit_code == 0
        && !still_incomplete
        && !push_phase.declined_push
        && !cp_state.remaining_steps.is_empty()
        && let Some(flow_report) = continue_remaining_flow_steps(
            &mut loaded,
            &cp_state,
            opts,
            &is_in_scope,
            runner,
            sink,
            interaction,
        )?
    {
        return Ok(flow_report);
    }

    let push_hints = if still_incomplete || cp_state.local_only || cp_state.prepare_mode {
        PushHintMode::Suppress
    } else {
        let unpushed: Vec<String> = cp_state
            .repos
            .iter()
            .filter(|c| {
                is_in_scope(&c.name)
                    && c.state == RepoCheckpointState::Merged
                    && !matches!(
                        c.push_status,
                        PushStatus::Pushed
                            | PushStatus::RebasedAndPushed
                            | PushStatus::SkippedNoRemote
                            | PushStatus::SkippedUpToDate
                    )
                    && !prior_declined.contains(&c.name)
            })
            .map(|c| c.name.clone())
            .collect();
        PushHintMode::ComputeFromRepos(&loaded, unpushed)
    };

    finalize_checkpoint_step(
        &mut cp_state,
        &loaded.workspace_root,
        &before_snaps,
        &empty_compare,
        &raw_outputs_map,
        CheckpointFinalize {
            report_command: "resume",
            status: final_status,
            exit_code,
            resumable: still_incomplete,
            update_latest: is_latest_run,
            write_history: true,
            push_hints,
            workspace: ws_summary,
            overrides: Vec::new(),
        },
        runner,
        sink,
    )
}

fn reset_transient_failures_for_retry(
    cp_state: &mut CheckpointState,
    is_in_scope: &dyn Fn(&str) -> bool,
) {
    let is_legacy_push = cp_state.is_legacy_push_command();
    for repo_cp in &mut cp_state.repos {
        if !is_in_scope(&repo_cp.name) {
            continue;
        }
        if repo_cp.state == RepoCheckpointState::Skipped
            && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
            && (repo_cp.ahead_of_remote || repo_cp.noop_push)
            && repo_cp.push_status == PushStatus::Failed
        {
            repo_cp.push_status = PushStatus::NotRequested;
            repo_cp.issues.clear();
            continue;
        }
        if repo_cp.state != RepoCheckpointState::Failed {
            continue;
        }
        if is_legacy_push {
            if repo_cp.paused_in_rebase {
                repo_cp.state = RepoCheckpointState::PausedConflict;
                repo_cp.issues.clear();
            } else if !matches!(
                repo_cp.planned_action,
                PlannedRepoAction::Skip | PlannedRepoAction::Block
            ) {
                repo_cp.state = RepoCheckpointState::Merged;
                repo_cp.push_status = PushStatus::NotRequested;
                repo_cp.issues.clear();
            }
            continue;
        }
        match repo_cp.execution_stage {
            RepoExecutionStage::NotStarted => {
                if repo_cp.push_status == PushStatus::Failed
                    && repo_cp.skip_reason == Some(IssueCode::AlreadyMerged)
                    && (repo_cp.ahead_of_remote || repo_cp.noop_push)
                {
                    repo_cp.state = RepoCheckpointState::Skipped;
                    repo_cp.push_status = PushStatus::NotRequested;
                    repo_cp.issues.clear();
                } else if matches!(
                    repo_cp.planned_action,
                    PlannedRepoAction::MergeNoWorktree
                        | PlannedRepoAction::MergeWorktree
                        | PlannedRepoAction::MaterializeConflict
                ) {
                    repo_cp.state = RepoCheckpointState::Pending;
                    repo_cp.issues.clear();
                }
            }
            RepoExecutionStage::InProgress => {
                if repo_cp.paused_in_rebase
                    || repo_cp.planned_action == PlannedRepoAction::MaterializeConflict
                    || !repo_cp.original_conflict_files.is_empty()
                {
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.issues.clear();
                } else if repo_cp.new_target_oid.is_some() {
                    repo_cp.execution_stage = RepoExecutionStage::Completed;
                    repo_cp.state = RepoCheckpointState::Merged;
                    if repo_cp.push_status == PushStatus::Failed {
                        repo_cp.push_status = PushStatus::NotRequested;
                    }
                    repo_cp.issues.clear();
                } else if matches!(
                    repo_cp.planned_action,
                    PlannedRepoAction::MergeNoWorktree | PlannedRepoAction::MergeWorktree
                ) {
                    repo_cp.state = RepoCheckpointState::Pending;
                    repo_cp.issues.clear();
                }
            }
            RepoExecutionStage::Completed => {
                if repo_cp.paused_in_rebase {
                    repo_cp.state = RepoCheckpointState::PausedConflict;
                    repo_cp.issues.clear();
                } else if repo_cp.new_target_oid.is_some() {
                    repo_cp.state = RepoCheckpointState::Merged;
                    if repo_cp.push_status == PushStatus::Failed {
                        repo_cp.push_status = PushStatus::NotRequested;
                    }
                    repo_cp.issues.clear();
                }
            }
        }
    }
}

fn precheck_paused_conflicts<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    is_in_scope: &dyn Fn(&str) -> bool,
    workspace_root: &Path,
    runner: &R,
) -> bool {
    let fallback_target = cp_state.target.clone();
    let mut still_unmerged = false;

    for repo_cp in &mut cp_state.repos {
        if repo_cp.state != RepoCheckpointState::PausedConflict || !is_in_scope(&repo_cp.name) {
            continue;
        }
        let repo_target = repo_cp.effective_target(&fallback_target).to_string();
        let git_repo = match GitRepo::open(&repo_cp.path, runner) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        let st = match repo_status_clean_mogit(&git_repo, workspace_root) {
            Ok(st) => st,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };

        if let Err(issue) = verify_paused_operation_ownership(&git_repo, repo_cp, &repo_target, &st)
        {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.clear();
            repo_cp.issues.push(issue);
            continue;
        }

        if !st.unmerged_files.is_empty() {
            still_unmerged = true;
            union_conflict_files(&mut repo_cp.original_conflict_files, &st.unmerged_files);
            repo_cp.conflict_files = st.unmerged_files.clone();
            repo_cp.issues.clear();
            repo_cp.issues.push(
                Issue::error(
                    IssueCode::MergeConflict,
                    format!(
                        "repository `{}` still has {} unresolved conflict file(s)",
                        repo_cp.name,
                        st.unmerged_files.len()
                    ),
                )
                .with_files(st.unmerged_files),
            );
            continue;
        }

        let mut files_to_scan = Vec::new();
        union_conflict_files(&mut files_to_scan, &repo_cp.original_conflict_files);
        union_conflict_files(&mut files_to_scan, &repo_cp.conflict_files);
        let in_progress = matches!(
            st.in_progress,
            Some(InProgressOp::Merging | InProgressOp::Rebasing)
        );
        let marker_hits = if in_progress {
            union_conflict_files(&mut files_to_scan, &st.staged_files);
            find_conflict_markers_in_git(&git_repo, &files_to_scan, None)
        } else {
            let target_ref = format!("refs/heads/{repo_target}");
            match git_repo.resolve_commit(&target_ref) {
                Ok(target_oid) => {
                    if let Some(prev_oid) = repo_cp.prev_target_oid.as_ref()
                        && let Ok((_, changed)) =
                            git_repo.diff_numstat_between(prev_oid, &target_oid)
                    {
                        union_conflict_files(&mut files_to_scan, &changed);
                    }
                    find_conflict_markers_in_git(
                        &git_repo,
                        &files_to_scan,
                        Some(target_oid.as_str()),
                    )
                }
                Err(_) => Vec::new(),
            }
        };

        if !marker_hits.is_empty() {
            still_unmerged = true;
            let issue = format_conflict_marker_issue(&repo_cp.name, &marker_hits);
            union_conflict_files(&mut repo_cp.original_conflict_files, &issue.files);
            repo_cp.conflict_files = issue.files.clone();
            repo_cp.issues.clear();
            repo_cp.issues.push(issue);
        } else {
            repo_cp.conflict_files.clear();
            repo_cp.issues.clear();
        }
    }

    still_unmerged
}

#[allow(clippy::too_many_arguments)]
fn plan_dry_run_resume<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    workspace_root: &Path,
    effective_filter: &RepoFilter,
    ws_summary: WorkspaceSummary,
    before_snaps: &[RepoSnap],
    is_in_scope: &dyn Fn(&str) -> bool,
    runner: &R,
    sink: &dyn EventSink,
) -> ExecutionReport {
    let run_id = cp_state.run_id.clone();
    let abort_hint = format_deploy_recovery_cmd(effective_filter, "--abort", Some(&run_id));
    let mut reports = Vec::with_capacity(cp_state.repos.len());
    let mut had_failure = false;
    let mut had_blocked = false;

    for (idx, repo_cp) in cp_state.repos.iter().enumerate() {
        let rep = plan_dry_run_resume_repo(
            cp_state,
            repo_cp,
            before_snaps.get(idx).cloned(),
            is_in_scope(&repo_cp.name),
            workspace_root,
            &abort_hint,
            &mut had_failure,
            &mut had_blocked,
            runner,
        );
        sink.emit(CoreEvent::RepoFinished(Box::new(rep.clone())));
        reports.push(rep);
    }

    let outcome = if had_failure {
        (OverallStatus::Failed, 1)
    } else if had_blocked {
        (OverallStatus::Blocked, 3)
    } else {
        (OverallStatus::Planned, 0)
    };
    let mut dry_issues = Vec::new();
    if !cp_state.remaining_steps.is_empty() {
        let step_desc: Vec<String> = cp_state
            .remaining_steps
            .iter()
            .map(|s| format!("{} -> {}", s.from, s.to))
            .collect();
        dry_issues.push(Issue::info(
            IssueCode::CommandFailed,
            format!(
                "remaining flow step(s) after this step: {}",
                step_desc.join(", ")
            ),
        ));
    }
    let mut report = finish_report(
        "resume",
        run_id.clone(),
        ws_summary,
        reports,
        dry_issues,
        outcome,
        sink,
    );
    report.checkpoint = Some(CheckpointMeta {
        path: checkpoint_relative_path(&run_id),
        resumable: true,
    });
    report
}

#[allow(clippy::too_many_arguments)]
fn plan_dry_run_resume_repo<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    before_snap: Option<RepoSnap>,
    in_scope: bool,
    workspace_root: &Path,
    abort_hint: &str,
    had_failure: &mut bool,
    had_blocked: &mut bool,
    runner: &R,
) -> RepoReport {
    let repo_target = repo_cp.effective_target(&cp_state.target).to_string();
    let mut r = RepoReport::new(
        repo_cp.name.clone(),
        repo_cp.path.clone(),
        repo_cp.push_tier,
        RepoAction::Skipped,
    );
    r.before = before_snap;
    r.after = r.before.clone();
    r.merge_mode = repo_cp.merge_mode;
    r.push_status = repo_cp.push_status;
    r.prev_target_oid = repo_cp.prev_target_oid.as_ref().map(ToString::to_string);
    r.new_target_oid = repo_cp.new_target_oid.as_ref().map(ToString::to_string);
    r.issues = repo_cp.issues.clone();

    if !in_scope {
        r.detail = Some("excluded by filter".to_string());
        return r;
    }

    match repo_cp.state {
        RepoCheckpointState::PausedConflict => {
            let mut validated_ok = true;
            if let Ok(git_repo) = GitRepo::open(&repo_cp.path, runner)
                && let Ok(st) = repo_status_clean_mogit(&git_repo, workspace_root)
                && st.in_progress.is_none()
            {
                let target_ref = format!("refs/heads/{repo_target}");
                match git_repo.resolve_commit(&target_ref) {
                    Ok(new_oid) => {
                        let parents = git_repo
                            .commit_parents(new_oid.as_str())
                            .unwrap_or_default();
                        if let Err(issue) = validate_resolved_conflict_commit(
                            &git_repo,
                            cp_state,
                            repo_cp,
                            &repo_target,
                            repo_cp.paused_in_rebase,
                            &new_oid,
                            &parents,
                        ) {
                            validated_ok = false;
                            *had_failure = true;
                            r.action = RepoAction::Failed;
                            r.issues.push(issue);
                        }
                    }
                    Err(err) => {
                        validated_ok = false;
                        *had_failure = true;
                        r.action = RepoAction::Failed;
                        r.issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    }
                }
            }
            if validated_ok {
                r.action = RepoAction::Planned;
                r.display_meta.board_hint = Some(crate::report::RepoBoardHint::PlannedMerge);
                r.detail = Some(if cp_state.needs_prepare_barrier() {
                    format!("would continue resolution on `{repo_target}` and prepare")
                } else if cp_state.effective_push_intent() {
                    format!("would continue resolution on `{repo_target}` and push")
                } else {
                    format!("would continue resolution on `{repo_target}`")
                });
            }
        }
        RepoCheckpointState::Pending => {
            r.action = RepoAction::Planned;
            r.display_meta.board_hint = Some(crate::report::RepoBoardHint::PlannedMerge);
            r.detail = Some(if cp_state.needs_prepare_barrier() {
                format!("would merge into `{repo_target}` and prepare")
            } else if cp_state.effective_push_intent() {
                format!("would merge into `{repo_target}` and push")
            } else {
                format!("would merge into `{repo_target}`")
            });
        }
        RepoCheckpointState::Merged => {
            let needs_push = !cp_state.needs_prepare_barrier()
                && repo_cp.needs_release_push(cp_state.effective_push_intent());
            if needs_push {
                plan_dry_run_push_check(
                    cp_state,
                    repo_cp,
                    &repo_target,
                    abort_hint,
                    true,
                    &mut r,
                    had_failure,
                    had_blocked,
                    runner,
                );
            } else {
                r.detail = Some("already completed".to_string());
            }
        }
        RepoCheckpointState::Failed => {
            *had_failure = true;
            r.action = RepoAction::Failed;
        }
        RepoCheckpointState::Blocked => {
            r.action = RepoAction::Blocked;
        }
        RepoCheckpointState::Skipped => {
            let needs_ahead_push = !cp_state.needs_prepare_barrier()
                && repo_cp.needs_release_push(cp_state.effective_push_intent());
            if needs_ahead_push {
                plan_dry_run_push_check(
                    cp_state,
                    repo_cp,
                    &repo_target,
                    abort_hint,
                    false,
                    &mut r,
                    had_failure,
                    had_blocked,
                    runner,
                );
            } else {
                r.detail = Some("skipped".to_string());
            }
        }
        RepoCheckpointState::Aborted => {
            r.detail = Some("skipped".to_string());
        }
    }

    r
}

#[allow(clippy::too_many_arguments)]
fn plan_dry_run_push_check<R: GitRunner + ?Sized>(
    cp_state: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    abort_hint: &str,
    scan_markers_on_tip_drift: bool,
    r: &mut RepoReport,
    had_failure: &mut bool,
    had_blocked: &mut bool,
    runner: &R,
) {
    if cp_state.is_awaiting_prepare_approval() {
        match GitRepo::open(&repo_cp.path, runner) {
            Ok(git_repo) => match verify_prepared_candidate_before_push(
                &git_repo,
                repo_cp,
                repo_target,
                abort_hint,
            ) {
                Ok(()) => {
                    r.action = RepoAction::Planned;
                    r.display_meta.board_hint = Some(crate::report::RepoBoardHint::PlannedPush);
                    r.detail = Some(format!("would push `{repo_target}` to {}", repo_cp.remote));
                }
                Err((RepoAction::Blocked, issue)) => {
                    *had_blocked = true;
                    r.action = RepoAction::Blocked;
                    r.issues.push(issue);
                }
                Err((_, issue)) => {
                    *had_failure = true;
                    r.action = RepoAction::Failed;
                    r.issues.push(issue);
                }
            },
            Err(err) => {
                *had_failure = true;
                r.action = RepoAction::Failed;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
        return;
    }

    let git_repo = match GitRepo::open(&repo_cp.path, runner) {
        Ok(gr) => gr,
        Err(err) => {
            *had_failure = true;
            r.action = RepoAction::Failed;
            r.issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return;
        }
    };
    let target_ref = format!("refs/heads/{repo_target}");
    let cur_oid = match git_repo.resolve_commit(&target_ref) {
        Ok(oid) => oid,
        Err(err) => {
            *had_failure = true;
            r.action = RepoAction::Failed;
            r.issues.push(Issue::error(
                IssueCode::CommandFailed,
                format!(
                    "refusing to push `{repo_target}` in `{}`: local target branch is missing ({err})",
                    repo_cp.name
                ),
            ));
            return;
        }
    };

    if scan_markers_on_tip_drift
        && (repo_cp.new_target_oid.as_ref() != Some(&cur_oid)
            || repo_cp.validated_push_oid.as_ref() != Some(&cur_oid))
    {
        let mut scan_files = Vec::new();
        union_conflict_files(&mut scan_files, &repo_cp.original_conflict_files);
        union_conflict_files(&mut scan_files, &repo_cp.changed_files);
        if let Some(base_oid) = repo_cp
            .remote_target_oid
            .as_ref()
            .or(repo_cp.prev_target_oid.as_ref())
            && let Ok((_, files)) = git_repo.diff_numstat_between(base_oid, &cur_oid)
        {
            union_conflict_files(&mut scan_files, &files);
        }
        let hits = find_conflict_markers_in_git(&git_repo, &scan_files, Some(cur_oid.as_str()));
        if !hits.is_empty() {
            *had_failure = true;
            r.action = RepoAction::Failed;
            r.issues
                .push(format_conflict_marker_issue(&repo_cp.name, &hits));
            return;
        }
    }

    r.action = RepoAction::Planned;
    r.display_meta.board_hint = Some(crate::report::RepoBoardHint::PlannedPush);
    r.detail = Some(format!("would push `{repo_target}` to {}", repo_cp.remote));
}

fn continue_paused_conflicts<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    is_in_scope: &dyn Fn(&str) -> bool,
    workspace_root: &Path,
    raw_outputs_map: &mut BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
) -> bool {
    let mut paused_again = false;
    let cp_snapshot = cp_state.clone();

    for (idx, repo_cp) in cp_state.repos.iter_mut().enumerate() {
        if repo_cp.state != RepoCheckpointState::PausedConflict || !is_in_scope(&repo_cp.name) {
            continue;
        }
        if is_interrupted() {
            break;
        }
        let repo_target = repo_cp.effective_target(&cp_snapshot.target).to_string();
        let git_repo = match GitRepo::open(&repo_cp.path, runner) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        let st = match repo_status_clean_mogit(&git_repo, workspace_root) {
            Ok(st) => st,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };

        if let Err(issue) = verify_paused_operation_ownership(&git_repo, repo_cp, &repo_target, &st)
        {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.clear();
            repo_cp.issues.push(issue);
            continue;
        }

        let was_rebase =
            repo_cp.paused_in_rebase || matches!(st.in_progress, Some(InProgressOp::Rebasing));
        let continued_by_mogit = matches!(
            st.in_progress,
            Some(InProgressOp::Merging | InProgressOp::Rebasing)
        );

        match st.in_progress {
            Some(InProgressOp::Merging) => {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "continuing merge".to_string(),
                });
                match git_repo.merge_continue(false) {
                    Ok(out) => {
                        raw_outputs_map
                            .entry(idx)
                            .or_default()
                            .push(raw_from_git_output("merge-continue", &out));
                    }
                    Err(GitError::MergeConflict { files, .. }) => {
                        paused_again = true;
                        union_conflict_files(&mut repo_cp.original_conflict_files, &files);
                        repo_cp.conflict_files = files.clone();
                        repo_cp.issues.clear();
                        repo_cp.issues.push(
                            Issue::error(
                                IssueCode::MergeConflict,
                                format!(
                                    "merge --continue still has conflicts in `{}`",
                                    repo_cp.name
                                ),
                            )
                            .with_files(files),
                        );
                        continue;
                    }
                    Err(err) => {
                        if let Some(raw) = raw_from_git_error("merge-continue", &err) {
                            raw_outputs_map.entry(idx).or_default().push(raw);
                        }
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        continue;
                    }
                }
            }
            Some(InProgressOp::Rebasing) => {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "continuing rebase".to_string(),
                });
                match git_repo.rebase_continue() {
                    Ok(out) => {
                        raw_outputs_map
                            .entry(idx)
                            .or_default()
                            .push(raw_from_git_output("rebase-continue", &out));
                        repo_cp.rebased_on_push_retry = true;
                    }
                    Err(GitError::RebaseConflict { files, .. }) => {
                        paused_again = true;
                        repo_cp.paused_in_rebase = true;
                        union_conflict_files(&mut repo_cp.original_conflict_files, &files);
                        repo_cp.conflict_files = files.clone();
                        repo_cp.issues.clear();
                        repo_cp.issues.push(
                            Issue::error(
                                IssueCode::RebaseConflict,
                                format!(
                                    "rebase --continue hit another conflict in `{}`",
                                    repo_cp.name
                                ),
                            )
                            .with_files(files),
                        );
                        continue;
                    }
                    Err(err) => {
                        if let Some(raw) = raw_from_git_error("rebase-continue", &err) {
                            raw_outputs_map.entry(idx).or_default().push(raw);
                        }
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        continue;
                    }
                }
            }
            _ => {}
        }

        let target_ref = format!("refs/heads/{repo_target}");
        let new_oid = match git_repo.resolve_commit(&target_ref) {
            Ok(oid) => oid,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        let parents = git_repo
            .commit_parents(new_oid.as_str())
            .unwrap_or_default();

        if let Err(issue) = validate_resolved_conflict_commit(
            &git_repo,
            &cp_snapshot,
            repo_cp,
            &repo_target,
            was_rebase,
            &new_oid,
            &parents,
        ) {
            repo_cp.state = RepoCheckpointState::Failed;
            repo_cp.issues.clear();
            repo_cp.issues.push(issue);
            continue;
        }

        if let Some(prev_oid) = repo_cp.prev_target_oid.as_ref()
            && let Ok((stat, files)) = git_repo.diff_numstat_between(prev_oid, &new_oid)
        {
            repo_cp.diff_stat = Some(stat);
            repo_cp.changed_files = files;
        }

        let pre_rebase_tip = repo_cp.new_target_oid.clone();
        repo_cp.execution_stage = RepoExecutionStage::Completed;
        repo_cp.rollback_target_oid = compute_resolved_rollback_oid(
            &git_repo,
            &cp_snapshot,
            repo_cp,
            &repo_target,
            was_rebase,
            continued_by_mogit,
            pre_rebase_tip.as_ref(),
            &new_oid,
            &parents,
        );
        repo_cp.new_target_oid = Some(new_oid.clone());
        repo_cp.validated_push_oid = Some(new_oid);
        repo_cp.merge_parents_count = Some(parents.len());
        repo_cp.rebased_on_push_retry = was_rebase || repo_cp.rebased_on_push_retry;
        repo_cp.paused_in_rebase = false;
        repo_cp.conflict_files.clear();
        repo_cp.issues.clear();
        repo_cp.state = RepoCheckpointState::Merged;
        if repo_cp.push_status == PushStatus::Failed {
            repo_cp.push_status = PushStatus::NotRequested;
        }
    }

    paused_again
}

#[allow(clippy::too_many_arguments)]
fn compute_resolved_rollback_oid<R: GitRunner>(
    git_repo: &GitRepo<R>,
    cp_snapshot: &CheckpointState,
    repo_cp: &RepoCheckpoint,
    repo_target: &str,
    was_rebase: bool,
    continued_by_mogit: bool,
    pre_rebase_tip: Option<&mogit_git::Oid>,
    new_oid: &mogit_git::Oid,
    parents: &[mogit_git::Oid],
) -> Option<mogit_git::Oid> {
    if was_rebase {
        let is_legacy_push = cp_snapshot.is_legacy_push_command();
        let pre_rebase_owned = is_pre_rebase_tip_owned(
            is_legacy_push,
            repo_cp.prev_target_oid.as_ref(),
            repo_cp.rollback_target_oid.as_ref(),
            pre_rebase_tip,
        );
        if !pre_rebase_owned {
            return None;
        }
        if continued_by_mogit {
            return Some(new_oid.clone());
        }
        let onto_oid = resolve_expected_rebase_onto(git_repo, repo_cp, repo_target)?;
        let base_tip = if is_legacy_push {
            repo_cp.prev_target_oid.as_ref()?
        } else {
            pre_rebase_tip?
        };
        return verify_reflog_rebase_finish_ownership(
            git_repo,
            repo_target,
            &onto_oid,
            base_tip,
            new_oid,
        )
        .then(|| new_oid.clone());
    }

    if continued_by_mogit {
        return Some(new_oid.clone());
    }

    let prev = repo_cp.prev_target_oid.as_ref()?;
    let src = repo_cp
        .source_spec()
        .and_then(|s| git_repo.resolve_commit(s).ok())?;
    if parents.len() == 2 && &parents[0] == prev && parents[1] == src {
        Some(new_oid.clone())
    } else {
        git_repo
            .find_direct_two_parent_merge(prev, new_oid, &src)
            .ok()
            .flatten()
    }
}

fn execute_pending_merges<R: GitRunner + ?Sized>(
    cp_state: &mut CheckpointState,
    is_in_scope: &dyn Fn(&str) -> bool,
    workspace_root: &Path,
    raw_outputs_map: &mut BTreeMap<usize, Vec<RawCommandOutput>>,
    runner: &R,
    sink: &dyn EventSink,
) {
    let pending_items: Vec<(usize, RepoCheckpoint, String)> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| c.state == RepoCheckpointState::Pending && is_in_scope(&c.name))
        .map(|(idx, c)| {
            let repo_target = c.effective_target(&cp_state.target).to_string();
            (idx, c.clone(), repo_target)
        })
        .collect();

    if pending_items.is_empty() {
        return;
    }

    let source = cp_state.source.clone();
    let strategy = cp_state.merge_strategy;
    let results = parallel_map(
        &pending_items,
        cp_state.concurrency,
        |(idx, repo_cp, repo_target)| {
            let (updated, raws) = execute_repo_merge(
                repo_cp.clone(),
                &source,
                repo_target,
                strategy,
                workspace_root,
                runner,
                sink,
            );
            (*idx, updated, raws)
        },
    );
    for (idx, updated, raws) in results {
        cp_state.repos[idx] = updated;
        if !raws.is_empty() {
            raw_outputs_map.entry(idx).or_default().extend(raws);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_resume_prepare_barrier<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    cp_state: &mut CheckpointState,
    scope_opt: Option<&HashSet<String>>,
    is_in_scope: &dyn Fn(&str) -> bool,
    effective_filter: &RepoFilter,
    ws_summary: &WorkspaceSummary,
    before_snaps: &[RepoSnap],
    empty_compare: &BTreeMap<usize, CompareInfo>,
    raw_outputs_map: &BTreeMap<usize, Vec<RawCommandOutput>>,
    is_latest_run: bool,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<Option<ExecutionReport>, CoreError> {
    if scope_opt.is_some() {
        let source = cp_state.source.clone();
        let restore_policy = cp_state.restore_policy;
        restore_switched_worktrees(
            &mut cp_state.repos,
            &source,
            restore_policy,
            scope_opt,
            runner,
            sink,
        );
        if !is_interrupted() {
            verify_merge_invariants(cp_state, scope_opt, runner);
        }

        let was_interrupted = is_interrupted();
        let in_scope_failed = cp_state.repos.iter().any(|c| {
            is_in_scope(&c.name)
                && (c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed)
        });
        if was_interrupted || in_scope_failed {
            cp_state.awaiting_external_check = false;
            return finalize_checkpoint_step(
                cp_state,
                &loaded.workspace_root,
                before_snaps,
                empty_compare,
                raw_outputs_map,
                CheckpointFinalize::suppressed(
                    "resume",
                    OverallStatus::Failed,
                    if was_interrupted { 130 } else { 1 },
                    true,
                    is_latest_run,
                    ws_summary.clone(),
                ),
                runner,
                sink,
            )
            .map(Some);
        }

        let any_unmerged_repo = cp_state.repos.iter().any(|c| {
            matches!(
                c.state,
                RepoCheckpointState::PausedConflict
                    | RepoCheckpointState::Pending
                    | RepoCheckpointState::Failed
            )
        });
        if any_unmerged_repo {
            let has_rem_conflict = cp_state
                .repos
                .iter()
                .any(|c| c.state == RepoCheckpointState::PausedConflict);
            let (st, code) = if has_rem_conflict {
                (OverallStatus::PausedForIntervention, 2)
            } else {
                (OverallStatus::Succeeded, 0)
            };
            cp_state.awaiting_external_check = false;
            return finalize_checkpoint_step(
                cp_state,
                &loaded.workspace_root,
                before_snaps,
                empty_compare,
                raw_outputs_map,
                CheckpointFinalize::suppressed(
                    "resume",
                    st,
                    code,
                    true,
                    is_latest_run,
                    ws_summary.clone(),
                ),
                runner,
                sink,
            )
            .map(Some);
        }
    }

    match complete_prepare_barrier(
        loaded,
        cp_state,
        "resume",
        effective_filter,
        ws_summary.clone(),
        before_snaps,
        empty_compare,
        raw_outputs_map,
        is_latest_run,
        true,
        runner,
        sink,
    )? {
        PrepareBarrierResult::Finalized { report, .. } => Ok(Some(*report)),
        PrepareBarrierResult::EmptyCandidatesContinueResume => Ok(None),
    }
}

fn continue_remaining_flow_steps<R: GitRunner + ?Sized>(
    loaded: &mut LoadedConfig,
    cp_state: &CheckpointState,
    opts: &ResumeOptions,
    is_in_scope: &dyn Fn(&str) -> bool,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<Option<ExecutionReport>, CoreError> {
    let active_repo_names: Vec<String> = cp_state
        .repos
        .iter()
        .filter(|r| {
            r.state != RepoCheckpointState::Aborted && !r.push_declined && is_in_scope(&r.name)
        })
        .map(|r| r.name.clone())
        .collect();
    if active_repo_names.is_empty() {
        return Ok(None);
    }

    let step1_pushed = cp_state
        .repos
        .iter()
        .filter(|r| {
            matches!(
                r.push_status,
                PushStatus::Pushed | PushStatus::RebasedAndPushed
            )
        })
        .count();
    let step1_merged = cp_state
        .repos
        .iter()
        .filter(|r| r.state == RepoCheckpointState::Merged)
        .count();
    let step1_summary = if step1_pushed > 0 {
        format!("{step1_pushed} pushed")
    } else {
        format!("{step1_merged} merged")
    };
    sink.emit(CoreEvent::Log(format!(
        "> Resumed step: {} -> {} ({step1_summary})",
        cp_state.source, cp_state.target
    )));

    let next_steps: Vec<(String, String)> = cp_state
        .remaining_steps
        .iter()
        .map(|s| (s.from.clone(), s.to.clone()))
        .collect();
    let flow_filter = RepoFilter {
        profile: None,
        repos: active_repo_names,
        exclude: Vec::new(),
    };
    let flow_selected = select_repos(loaded, &flow_filter)?;
    let next_mode = if cp_state.local_only || !cp_state.push_intent {
        DeployExecutionMode::LocalOnly
    } else if cp_state.prepare_mode {
        DeployExecutionMode::Prepare
    } else {
        DeployExecutionMode::Direct {
            auto_confirm_push: opts.yes || opts.non_interactive || !interaction.is_interactive(),
        }
    };
    let flow_opts = DeployOptions {
        filter: flow_filter,
        from: None,
        to: None,
        flow: None,
        mode: next_mode,
        no_fetch: cp_state.no_fetch,
        materialize_conflicts: false,
        restore: Some(cp_state.restore_policy),
        missing_branch: cp_state.missing_branch,
    };

    run_deploy_steps(
        loaded,
        &flow_selected,
        &next_steps,
        &flow_opts,
        &cp_state.command,
        runner,
        sink,
        interaction,
    )
    .map(Some)
}
