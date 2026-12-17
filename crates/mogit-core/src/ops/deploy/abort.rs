use crate::CoreError;
use crate::checkpoint::{
    RepoCheckpoint, RepoCheckpointState, RepoExecutionStage, append_history,
    checkpoint_relative_path, format_deploy_recovery_cmd, load_checkpoint,
    load_latest_checkpoint_if_exists, resolve_checkpoint_repo_path, save_checkpoint_with_latest,
};
use crate::config::load_workspace_config_with_mode;
use crate::lock::WorkspaceLock;
use crate::ops::deploy::ownership::{
    ActiveOpOwnership, classify_active_operation_ownership, is_pre_rebase_tip_owned,
    resolve_expected_rebase_onto, verify_reflog_rebase_finish_ownership,
};
use crate::ops::deploy::worktree::{AbortWorktreeRestore, restore_aborted_worktree};
use crate::ops::{emit_workspace_ready_from_paths, repo_status_clean_mogit, workspace_summary};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RepoAction,
    RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::{RepoFilter, select_repos};
use mogit_git::{GitRepo, GitRunner, Oid, RefRelation, WorktreeStatus};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct AbortOptions {
    pub filter: RepoFilter,
    pub run_id: Option<String>,
    pub dry_run: bool,
}

enum PublicationCheck {
    Unpublished,
    Published { reason: String },
}

fn has_non_dir_ancestor(toplevel: &Path, rel_path: &str) -> bool {
    let mut cur = Path::new(rel_path).parent();
    while let Some(anc) = cur {
        if anc.as_os_str().is_empty() {
            break;
        }
        if let Ok(meta) = toplevel.join(anc).symlink_metadata()
            && !meta.file_type().is_dir()
        {
            return true;
        }
        cur = anc.parent();
    }
    false
}

/// Verifies whether `current_target_oid` is already published on `repo_cp.remote` (or cannot be
/// confirmed unpublished). Never silently resets a published or unverifiable remote branch.
fn verify_remote_publication<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    target_branch: &str,
    current_target_oid: &Oid,
    dry_run: bool,
) -> PublicationCheck {
    if matches!(
        repo_cp.push_status,
        PushStatus::Pushed | PushStatus::RebasedAndPushed
    ) {
        return PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}` because commit {} was already pushed to `{}`; use `git revert` if rollback is required",
                repo_cp.name,
                current_target_oid.short(),
                repo_cp.remote
            ),
        };
    }

    let remote_ref = format!("refs/remotes/{}/{target_branch}", repo_cp.remote);
    if git_repo.resolve_commit(&remote_ref).is_ok()
        && let Ok(rel) = git_repo.compare_refs(current_target_oid.as_str(), &remote_ref)
        && matches!(
            rel,
            RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }
        )
    {
        return PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}` because commit {} is already contained in `{remote_ref}`; use `git revert` if rollback is required",
                repo_cp.name,
                current_target_oid.short()
            ),
        };
    }

    let has_remote = git_repo
        .list_remotes()
        .map(|remotes| remotes.iter().any(|r| r == &repo_cp.remote))
        .unwrap_or(false);
    if !has_remote {
        return PublicationCheck::Unpublished;
    }

    match git_repo.ls_remote_head(&repo_cp.remote, target_branch) {
        Ok(None) => PublicationCheck::Unpublished,
        Ok(Some(remote_oid)) => {
            if &remote_oid == current_target_oid {
                return PublicationCheck::Published {
                    reason: format!(
                        "refusing to roll back `{target_branch}` in `{}` because commit {} is already published on `{}/{target_branch}`; use `git revert` if rollback is required",
                        repo_cp.name,
                        current_target_oid.short(),
                        repo_cp.remote
                    ),
                };
            }

            if git_repo.commit_exists(&remote_oid) {
                return check_remote_ancestry(
                    git_repo,
                    repo_cp,
                    target_branch,
                    current_target_oid,
                    &remote_oid,
                    false,
                );
            }

            if dry_run {
                return PublicationCheck::Published {
                    reason: format!(
                        "cannot confirm `{target_branch}` ({}) is unpublished in `--dry-run` because `{}/{target_branch}` advanced to unfetched commit {}; preserving local ref",
                        current_target_oid.short(),
                        repo_cp.remote,
                        remote_oid.short()
                    ),
                };
            }

            match git_repo.fetch_remote(&repo_cp.remote, false) {
                Ok(_) => check_remote_ancestry(
                    git_repo,
                    repo_cp,
                    target_branch,
                    current_target_oid,
                    &remote_oid,
                    true,
                ),
                Err(err) => PublicationCheck::Published {
                    reason: format!(
                        "refusing to roll back `{target_branch}` in `{}`: failed to fetch `{}` to confirm commit {} is unpublished ({err}); preserving local ref",
                        repo_cp.name,
                        repo_cp.remote,
                        current_target_oid.short()
                    ),
                },
            }
        }
        Err(err) => PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}`: unable to query `{}` to confirm commit {} is unpublished ({err}); preserving local ref",
                repo_cp.name,
                repo_cp.remote,
                current_target_oid.short()
            ),
        },
    }
}

fn check_remote_ancestry<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    target_branch: &str,
    current_target_oid: &Oid,
    remote_oid: &Oid,
    after_fetch: bool,
) -> PublicationCheck {
    match git_repo.is_ancestor(current_target_oid, remote_oid) {
        Ok(true) => PublicationCheck::Published {
            reason: format!(
                "refusing to roll back `{target_branch}` in `{}` because commit {} is already an ancestor of `{}/{target_branch}` ({}); use `git revert` if rollback is required",
                repo_cp.name,
                current_target_oid.short(),
                repo_cp.remote,
                remote_oid.short()
            ),
        },
        Ok(false) => PublicationCheck::Unpublished,
        Err(err) => {
            let reason = if after_fetch {
                format!(
                    "refusing to roll back `{target_branch}` in `{}`: could not verify remote ancestry after fetch ({err}); preserving local ref",
                    repo_cp.name
                )
            } else {
                format!(
                    "refusing to roll back `{target_branch}` in `{}`: could not verify remote ancestry against `{}/{target_branch}` ({err}); preserving local ref",
                    repo_cp.name, repo_cp.remote
                )
            };
            PublicationCheck::Published { reason }
        }
    }
}

/// Safely aborts a persisted checkpoint run (`mogit deploy --abort`).
pub fn run_abort<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &AbortOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let loaded = load_workspace_config_with_mode(start_dir, opts.dry_run)?;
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
    }
    let is_latest_run = opts.run_id.is_none()
        || load_latest_checkpoint_if_exists(&loaded.workspace_root)?
            .is_none_or(|latest| latest.run_id == cp_state.run_id);
    let effective_filter = if has_explicit_filter {
        opts.filter.clone()
    } else {
        cp_state.saved_filter()
    };
    let ws_summary = workspace_summary(&loaded, &opts.filter);
    let run_id = cp_state.run_id.clone();
    let abort_hint = format_deploy_recovery_cmd(&effective_filter, "--abort", Some(&run_id));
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
        command: "abort".to_string(),
        run_id: run_id.clone(),
        total_repos: cp_state.repos.len(),
    });

    let cp_fallback_target = cp_state.target.clone();
    let zero_mutation = cp_state.zero_mutation;
    let is_legacy_push = cp_state.is_legacy_push_command();

    let mut reports = Vec::with_capacity(cp_state.repos.len());
    let mut top_issues = Vec::new();
    let mut had_failure = false;
    let mut had_blocked = false;

    for repo_cp in &mut cp_state.repos {
        let rep = abort_single_repo(
            repo_cp,
            &cp_fallback_target,
            is_in_scope(&repo_cp.name),
            zero_mutation,
            is_legacy_push,
            opts.dry_run,
            &abort_hint,
            &loaded.workspace_root,
            &mut top_issues,
            &mut had_failure,
            &mut had_blocked,
            runner,
            sink,
        );
        sink.emit(CoreEvent::RepoFinished(Box::new(rep.clone())));
        reports.push(rep);
    }

    let (final_status, exit_code) = if mogit_git::is_interrupted() {
        (OverallStatus::Failed, 130)
    } else if had_failure {
        (OverallStatus::Failed, 1)
    } else if had_blocked {
        (OverallStatus::Blocked, 3)
    } else if opts.dry_run {
        (OverallStatus::Planned, 0)
    } else {
        (OverallStatus::Aborted, 0)
    };

    let effective_push_intent = cp_state.effective_push_intent();
    let unselected_still_active = has_explicit_filter
        && cp_state.repos.iter().any(|c| {
            !is_in_scope(&c.name)
                && (matches!(
                    c.state,
                    RepoCheckpointState::PausedConflict
                        | RepoCheckpointState::Pending
                        | RepoCheckpointState::Failed
                ) || c.needs_release_push(effective_push_intent))
        });
    let final_resumable = if opts.dry_run || had_blocked || had_failure || unselected_still_active {
        cp_state.resumable
    } else {
        false
    };

    let any_aborted_this_run = reports.iter().any(|r| r.action == RepoAction::Aborted);
    if !opts.dry_run && (!had_blocked || any_aborted_this_run) {
        if !final_resumable {
            cp_state.awaiting_external_check = false;
        }
        cp_state.resumable = final_resumable;
        if !unselected_still_active && !had_failure && !had_blocked {
            cp_state.status = final_status;
        }
        save_checkpoint_with_latest(&loaded.workspace_root, &cp_state, is_latest_run)?;
    }

    let summary = SummaryCounts::from_repos(&reports);
    let report = ExecutionReport {
        command: "abort".to_string(),
        run_id: run_id.clone(),
        status: final_status,
        exit_code,
        workspace: ws_summary,
        summary,
        repos: reports,
        issues: top_issues,
        checkpoint: Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: final_resumable,
        }),
    };

    if !opts.dry_run {
        append_history(&loaded.workspace_root, &report)?;
    }
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn abort_single_repo<R: GitRunner + ?Sized>(
    repo_cp: &mut RepoCheckpoint,
    cp_fallback_target: &str,
    in_scope: bool,
    zero_mutation: bool,
    is_legacy_push: bool,
    dry_run: bool,
    abort_hint: &str,
    workspace_root: &Path,
    top_issues: &mut Vec<Issue>,
    had_failure: &mut bool,
    had_blocked: &mut bool,
    runner: &R,
    sink: &dyn EventSink,
) -> RepoReport {
    let target_branch = repo_cp.effective_target(cp_fallback_target).to_string();
    let local_target_ref = format!("refs/heads/{target_branch}");

    let mut r = RepoReport::new(
        repo_cp.name.clone(),
        repo_cp.path.clone(),
        repo_cp.push_tier,
        RepoAction::Skipped,
    );
    r.push_status = repo_cp.push_status;
    r.prev_target_oid = repo_cp.prev_target_oid.as_ref().map(ToString::to_string);
    r.new_target_oid = repo_cp.new_target_oid.as_ref().map(ToString::to_string);

    if !in_scope {
        r.detail = Some("excluded by filter".to_string());
        return r;
    }
    if zero_mutation || repo_cp.state == RepoCheckpointState::Aborted {
        r.detail = Some("no rollback needed".to_string());
        return r;
    }
    if matches!(
        repo_cp.state,
        RepoCheckpointState::Skipped | RepoCheckpointState::Blocked
    ) && !repo_cp.switched_worktree
    {
        r.detail = Some("no rollback needed".to_string());
        if !dry_run {
            repo_cp.state = RepoCheckpointState::Aborted;
            repo_cp.switched_worktree = false;
        }
        return r;
    }

    let git_repo = match GitRepo::open(&repo_cp.path, runner) {
        Ok(repo) => repo,
        Err(err) => {
            *had_failure = true;
            r.action = RepoAction::Failed;
            r.issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return r;
        }
    };
    let before_status = match repo_status_clean_mogit(&git_repo, workspace_root) {
        Ok(st) => st,
        Err(err) => {
            *had_failure = true;
            r.action = RepoAction::Failed;
            r.issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return r;
        }
    };
    let before_snap = RepoSnap::from_worktree_status(&before_status);
    r.before = Some(before_snap.clone());

    let mut did_rollback = false;
    let mut protected_already_pushed = false;
    let mut repo_blocked = false;
    let mut repo_failed = false;
    let mut planned_steps: Vec<String> = Vec::new();
    let mut post_abort_status = before_status.clone();

    let legacy_merged = repo_cp.execution_stage == RepoExecutionStage::NotStarted
        && !is_legacy_push
        && repo_cp.state == RepoCheckpointState::Merged;
    let repo_was_started =
        repo_cp.execution_stage != RepoExecutionStage::NotStarted || legacy_merged;

    let ownership = classify_active_operation_ownership(
        &git_repo,
        repo_cp,
        &target_branch,
        &before_status,
        repo_was_started,
        true,
    );
    let had_in_progress = matches!(
        ownership,
        ActiveOpOwnership::OwnedMerge | ActiveOpOwnership::OwnedRebase
    );

    match ownership {
        ActiveOpOwnership::None => {}
        ActiveOpOwnership::Foreign(other_op) => {
            if repo_was_started {
                repo_blocked = true;
                r.issues.push(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "refusing to abort active {other_op:?} in `{}`: it was not started by this run",
                        repo_cp.name
                    ),
                ));
            }
        }
        ActiveOpOwnership::OwnedMerge => {
            if dry_run {
                did_rollback = true;
                planned_steps.push("abort active merge".to_string());
            } else {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "aborting merge".to_string(),
                });
                if let Err(err) = git_repo.merge_abort() {
                    repo_failed = true;
                    r.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("git merge --abort failed: {err}"),
                    ));
                } else {
                    did_rollback = true;
                }
            }
        }
        ActiveOpOwnership::OwnedRebase => {
            if dry_run {
                did_rollback = true;
                planned_steps.push("abort active rebase".to_string());
            } else {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: "aborting rebase".to_string(),
                });
                if let Err(err) = git_repo.rebase_abort() {
                    repo_failed = true;
                    r.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("git rebase --abort failed: {err}"),
                    ));
                } else {
                    did_rollback = true;
                }
            }
        }
    }

    if !dry_run && had_in_progress && !repo_failed {
        match repo_status_clean_mogit(&git_repo, workspace_root) {
            Ok(st) => post_abort_status = st,
            Err(err) => {
                repo_failed = true;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    if repo_was_started
        && !repo_failed
        && !repo_blocked
        && !target_branch.is_empty()
        && let Some(prev_oid) = repo_cp.prev_target_oid.clone()
        && let Ok(current_target_oid) = git_repo.resolve_commit(&local_target_ref)
        && current_target_oid != prev_oid
    {
        rollback_unpushed_target_ref(
            &git_repo,
            repo_cp,
            &target_branch,
            &prev_oid,
            &current_target_oid,
            &post_abort_status,
            legacy_merged,
            is_legacy_push,
            had_in_progress,
            dry_run,
            abort_hint,
            &mut did_rollback,
            &mut protected_already_pushed,
            &mut repo_blocked,
            &mut repo_failed,
            &mut planned_steps,
            &mut r,
            top_issues,
            sink,
        );
    }

    if !repo_failed && !repo_blocked {
        match restore_aborted_worktree(
            &git_repo,
            repo_cp,
            &post_abort_status,
            had_in_progress,
            dry_run,
            sink,
        ) {
            AbortWorktreeRestore::Noop => {}
            AbortWorktreeRestore::Planned(step) => {
                did_rollback = true;
                planned_steps.push(step);
            }
            AbortWorktreeRestore::Restored => {
                did_rollback = true;
            }
            AbortWorktreeRestore::Blocked(issue) => {
                repo_blocked = true;
                r.issues.push(issue);
            }
            AbortWorktreeRestore::Failed(issue) => {
                repo_failed = true;
                r.issues.push(issue);
            }
        }
    }

    r.after = if dry_run {
        Some(before_snap)
    } else {
        repo_status_clean_mogit(&git_repo, workspace_root)
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st))
            .or(Some(before_snap))
    };

    if repo_failed {
        *had_failure = true;
        r.action = RepoAction::Failed;
    } else if repo_blocked {
        *had_blocked = true;
        r.action = RepoAction::Blocked;
    } else if protected_already_pushed {
        r.action = RepoAction::AbortedSkippedAlreadyPushed;
        r.detail = Some(format!(
            "kept `{target_branch}` intact (already pushed to `{}`)",
            repo_cp.remote
        ));
        if !dry_run {
            repo_cp.state = RepoCheckpointState::Aborted;
            repo_cp.switched_worktree = false;
        }
    } else if did_rollback {
        if dry_run {
            r.action = RepoAction::Planned;
            r.detail = Some(format!("would {}", planned_steps.join(" and ")));
        } else {
            r.action = RepoAction::Aborted;
            r.detail = Some("aborted and rolled back local state".to_string());
            repo_cp.state = RepoCheckpointState::Aborted;
            repo_cp.switched_worktree = false;
        }
    } else {
        r.action = RepoAction::Skipped;
        r.detail = Some("no rollback needed".to_string());
        if !dry_run {
            repo_cp.state = RepoCheckpointState::Aborted;
            repo_cp.switched_worktree = false;
        }
    }

    r
}

#[allow(clippy::too_many_arguments)]
fn rollback_unpushed_target_ref<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    target_branch: &str,
    prev_oid: &Oid,
    current_target_oid: &Oid,
    post_abort_status: &WorktreeStatus,
    legacy_merged: bool,
    is_legacy_push: bool,
    had_in_progress: bool,
    dry_run: bool,
    abort_hint: &str,
    did_rollback: &mut bool,
    protected_already_pushed: &mut bool,
    repo_blocked: &mut bool,
    repo_failed: &mut bool,
    planned_steps: &mut Vec<String>,
    r: &mut RepoReport,
    top_issues: &mut Vec<Issue>,
    sink: &dyn EventSink,
) {
    if let PublicationCheck::Published { reason } = verify_remote_publication(
        git_repo,
        repo_cp,
        target_branch,
        current_target_oid,
        dry_run,
    ) {
        *protected_already_pushed = true;
        let issue = Issue::warning(IssueCode::AlreadyPushedCannotAutoRollback, reason);
        r.issues.push(issue.clone());
        top_issues.push(issue);
        return;
    }

    let expected_rollback_oid = repo_cp.rollback_target_oid.as_ref().or_else(|| {
        legacy_merged
            .then_some(repo_cp.new_target_oid.as_ref())
            .flatten()
    });
    if !target_tip_belongs_to_run(
        git_repo,
        repo_cp,
        target_branch,
        prev_oid,
        current_target_oid,
        expected_rollback_oid,
        is_legacy_push,
    ) {
        *repo_blocked = true;
        r.issues.push(Issue::error(
            IssueCode::TargetDivergedFromRemote,
            format!(
                "refusing to roll back `{target_branch}` in `{}`: current tip {} does not match run commit {}; branch has commits outside this run (reset manually to {} and re-run `{abort_hint}` if you want to discard them)",
                repo_cp.name,
                current_target_oid.short(),
                expected_rollback_oid.map_or("(none)", Oid::short),
                prev_oid.short(),
            ),
        ));
        return;
    }

    let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
    if cur_branch.as_deref() == Some(target_branch) {
        if worktree_has_blocking_reset_changes(
            git_repo,
            prev_oid,
            current_target_oid,
            post_abort_status,
        ) && !(dry_run && had_in_progress)
        {
            *repo_blocked = true;
            r.issues.push(
                Issue::error(
                    IssueCode::DirtyWorktree,
                    format!(
                        "refusing to hard-reset `{target_branch}` in `{}` because working tree or index has uncommitted changes",
                        repo_cp.name
                    ),
                )
                .with_files(post_abort_status.dirty_files.clone()),
            );
        } else if dry_run {
            *did_rollback = true;
            planned_steps.push(format!("reset `{target_branch}` to {}", prev_oid.short()));
        } else {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo_cp.name.clone(),
                phase: format!("rolling back local `{target_branch}`"),
            });
            if let Err(err) = git_repo.reset_hard(prev_oid.as_str()) {
                *repo_failed = true;
                r.issues.push(Issue::error(
                    IssueCode::CommandFailed,
                    format!("failed to reset `{target_branch}` to {prev_oid}: {err}"),
                ));
            } else {
                *did_rollback = true;
            }
        }
    } else {
        match git_repo.other_worktree_for_branch(target_branch) {
            Ok(Some(other_wt)) => {
                *repo_blocked = true;
                r.issues.push(Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!(
                        "refusing to roll back `{target_branch}` in `{}` because it is checked out in linked worktree `{}`",
                        repo_cp.name,
                        other_wt.display()
                    ),
                ));
            }
            Err(err) => {
                *repo_failed = true;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
            Ok(None) => {
                if dry_run {
                    *did_rollback = true;
                    planned_steps.push(format!(
                        "reset ref `{target_branch}` to {}",
                        prev_oid.short()
                    ));
                } else {
                    sink.emit(CoreEvent::RepoProgress {
                        repo: repo_cp.name.clone(),
                        phase: format!("rolling back local `{target_branch}`"),
                    });
                    if let Err(err) = git_repo.update_branch_ref(
                        target_branch,
                        prev_oid,
                        Some(current_target_oid),
                        "mogit: abort rollback",
                    ) {
                        *repo_failed = true;
                        r.issues.push(Issue::error(
                            IssueCode::CommandFailed,
                            format!("failed to CAS-reset `{target_branch}` to {prev_oid}: {err}"),
                        ));
                    } else {
                        *did_rollback = true;
                    }
                }
            }
        }
    }
}

fn target_tip_belongs_to_run<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_cp: &RepoCheckpoint,
    target_branch: &str,
    prev_oid: &Oid,
    current_target_oid: &Oid,
    expected_rollback_oid: Option<&Oid>,
    is_legacy_push: bool,
) -> bool {
    if expected_rollback_oid == Some(current_target_oid) {
        return true;
    }
    if !(repo_cp.rollback_target_oid.is_none() || repo_cp.paused_in_rebase)
        || repo_cp.execution_stage != RepoExecutionStage::InProgress
        || !matches!(
            repo_cp.state,
            RepoCheckpointState::PausedConflict
                | RepoCheckpointState::Failed
                | RepoCheckpointState::Pending
        )
    {
        return false;
    }

    if repo_cp.paused_in_rebase {
        let pre_rebase_owned = is_pre_rebase_tip_owned(
            is_legacy_push,
            Some(prev_oid),
            repo_cp.rollback_target_oid.as_ref(),
            repo_cp.new_target_oid.as_ref(),
        );
        if !pre_rebase_owned {
            return false;
        }
        let Some(onto_oid) = resolve_expected_rebase_onto(git_repo, repo_cp, target_branch) else {
            return false;
        };
        let base_tip = if is_legacy_push {
            prev_oid
        } else {
            repo_cp
                .new_target_oid
                .as_ref()
                .or(repo_cp.rollback_target_oid.as_ref())
                .unwrap_or(prev_oid)
        };
        verify_reflog_rebase_finish_ownership(
            git_repo,
            target_branch,
            &onto_oid,
            base_tip,
            current_target_oid,
        )
    } else {
        let expected_source_oid = repo_cp
            .source_spec()
            .and_then(|s| git_repo.resolve_commit(s).ok());
        let parents = git_repo
            .commit_parents(current_target_oid.as_str())
            .unwrap_or_default();
        parents.len() == 2
            && &parents[0] == prev_oid
            && expected_source_oid.as_ref() == Some(&parents[1])
    }
}

fn worktree_has_blocking_reset_changes<R: GitRunner>(
    git_repo: &GitRepo<R>,
    prev_oid: &Oid,
    current_target_oid: &Oid,
    post_abort_status: &WorktreeStatus,
) -> bool {
    if post_abort_status.has_tracked_changes() {
        return true;
    }
    let Ok(entries) = git_repo.diff_name_status(&format!("{prev_oid}..{current_target_oid}"))
    else {
        return false;
    };
    let paths_collide = |a: &str, b: &str| -> bool {
        a == b
            || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
            || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
    };
    let mut diff_paths: Vec<&str> = Vec::new();
    for entry in &entries {
        diff_paths.push(entry.path.as_str());
        if let Some(orig) = entry.orig_path.as_deref() {
            diff_paths.push(orig);
        }
        if entry.status == "D"
            && git_repo
                .toplevel()
                .join(&entry.path)
                .symlink_metadata()
                .is_ok()
        {
            return true;
        }
        if let Some(orig) = entry.orig_path.as_deref()
            && orig != entry.path
            && git_repo.toplevel().join(orig).symlink_metadata().is_ok()
        {
            return true;
        }
        if has_non_dir_ancestor(git_repo.toplevel(), &entry.path)
            || entry
                .orig_path
                .as_deref()
                .is_some_and(|orig| has_non_dir_ancestor(git_repo.toplevel(), orig))
        {
            return true;
        }
    }
    post_abort_status
        .untracked_files
        .iter()
        .any(|u| diff_paths.iter().any(|d| paths_collide(u.as_str(), d)))
}
