use crate::CoreError;
use crate::checkpoint::{
    RepoCheckpointState, append_history, checkpoint_relative_path, load_checkpoint, save_checkpoint,
};
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{RunnerRef, workspace_summary};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RepoAction,
    RepoReport, RepoSnap, SummaryCounts,
};
use crate::topology::RepoFilter;
use git_wrapper::{GitRepo, GitRunner, InProgressOp, Oid, RefRelation};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct AbortOptions {
    pub run_id: Option<String>,
}

/// Safely aborts a persisted checkpoint run:
/// - Aborts active merge/rebase operations.
/// - Rolls back locally merged & UNPUSHED target refs back to `prev_target_oid`
///   (`reset --hard` if checked out, CAS `update-ref` if not checked out).
/// - Refuses to reset or force-push ALREADY-PUSHED target refs, emitting
///   `IssueCode::AlreadyPushedCannotAutoRollback`.
/// - Restores all switched worktrees back to `initial_branch`.
pub fn run_abort<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &AbortOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let loaded = load_workspace_config(start_dir)?;
    let _lock = WorkspaceLock::acquire(&loaded.workspace_root)?;

    let mut cp_state = load_checkpoint(&loaded.workspace_root, opts.run_id.as_deref())?;
    let ws_summary = workspace_summary(&loaded, &RepoFilter::default());
    let run_id = cp_state.run_id.clone();

    sink.emit(CoreEvent::RunStarted {
        command: "abort".to_string(),
        run_id: run_id.clone(),
        total_repos: cp_state.repos.len(),
    });

    let target_branch = cp_state.target.clone();
    let local_target_ref = format!("refs/heads/{target_branch}");

    let mut reports = Vec::with_capacity(cp_state.repos.len());
    let mut top_issues = Vec::new();
    let mut had_failure = false;

    for repo_cp in &mut cp_state.repos {
        let mut r = RepoReport::new(
            repo_cp.name.clone(),
            repo_cp.path.clone(),
            repo_cp.push_tier,
            RepoAction::Skipped,
        );
        r.push_status = repo_cp.push_status;
        r.prev_target_oid = repo_cp.prev_target_oid.clone();
        r.new_target_oid = repo_cp.new_target_oid.clone();

        let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
            Ok(repo) => repo,
            Err(err) => {
                had_failure = true;
                r.action = RepoAction::Failed;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                repo_cp.state = RepoCheckpointState::Failed;
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
                continue;
            }
        };

        let before_status = match git_repo.status() {
            Ok(st) => st,
            Err(err) => {
                had_failure = true;
                r.action = RepoAction::Failed;
                r.issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                repo_cp.state = RepoCheckpointState::Failed;
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                reports.push(r);
                continue;
            }
        };
        let before_snap = RepoSnap::from_worktree_status(&before_status);
        r.before = Some(before_snap.clone());

        let mut did_rollback = false;
        let mut protected_already_pushed = false;
        let mut repo_failed = false;

        // 1. Abort active in-progress merge or rebase.
        match before_status.in_progress {
            Some(InProgressOp::Merging) => {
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
            Some(InProgressOp::Rebasing) => {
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
            _ => {}
        }

        // 2. Roll back unpushed local target ref if it moved past `prev_target_oid`.
        if !repo_failed
            && !target_branch.is_empty()
            && let Some(prev_oid_str) = &repo_cp.prev_target_oid
            && let Ok(current_target_oid) = git_repo.resolve_commit(&local_target_ref)
            && current_target_oid.as_str() != prev_oid_str.as_str()
        {
            let mut already_pushed = matches!(
                repo_cp.push_status,
                PushStatus::Pushed | PushStatus::RebasedAndPushed
            );

            if !already_pushed {
                let remote_ref = format!("refs/remotes/{}/{target_branch}", repo_cp.remote);
                if git_repo.resolve_commit(&remote_ref).is_ok()
                    && let Ok(rel) = git_repo.compare_refs(current_target_oid.as_str(), &remote_ref)
                    && matches!(
                        rel,
                        RefRelation::Same { .. } | RefRelation::AlreadyMerged { .. }
                    )
                {
                    already_pushed = true;
                }
            }

            if already_pushed {
                protected_already_pushed = true;
                let issue = Issue::warning(
                    IssueCode::AlreadyPushedCannotAutoRollback,
                    format!(
                        "refusing to roll back `{target_branch}` in `{}` because commit {} was already pushed to `{}`; use `git revert` if rollback is required",
                        repo_cp.name,
                        current_target_oid.short(),
                        repo_cp.remote
                    ),
                );
                r.issues.push(issue.clone());
                top_issues.push(issue);
            } else {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: format!("rolling back local `{target_branch}`"),
                });
                let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
                if cur_branch.as_deref() == Some(target_branch.as_str()) {
                    if let Err(err) = git_repo.reset_hard(prev_oid_str) {
                        repo_failed = true;
                        r.issues.push(Issue::error(
                            IssueCode::CommandFailed,
                            format!("failed to reset `{target_branch}` to {prev_oid_str}: {err}"),
                        ));
                    } else {
                        did_rollback = true;
                    }
                } else {
                    match Oid::parse(prev_oid_str) {
                        Ok(prev_oid) => {
                            if let Err(err) = git_repo.update_branch_ref(
                                &target_branch,
                                &prev_oid,
                                Some(&current_target_oid),
                                "mgit: abort rollback",
                            ) {
                                repo_failed = true;
                                r.issues.push(Issue::error(
                                    IssueCode::CommandFailed,
                                    format!(
                                        "failed to CAS-reset `{target_branch}` to {prev_oid_str}: {err}"
                                    ),
                                ));
                            } else {
                                did_rollback = true;
                            }
                        }
                        Err(err) => {
                            repo_failed = true;
                            r.issues
                                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        }
                    }
                }
            }
        }

        // 3. Restore worktree if switched during the run.
        if !repo_failed
            && repo_cp.switched_worktree
            && let Some(orig_branch) = &repo_cp.initial_branch
        {
            let cur_branch = git_repo.symbolic_head_branch().ok().flatten();
            if cur_branch.as_deref() != Some(orig_branch.as_str()) {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo_cp.name.clone(),
                    phase: format!("restoring `{orig_branch}`"),
                });
                if let Err(err) = git_repo.switch(orig_branch) {
                    repo_failed = true;
                    r.issues.push(Issue::error(
                        IssueCode::CommandFailed,
                        format!("failed to restore worktree to `{orig_branch}`: {err}"),
                    ));
                } else {
                    did_rollback = true;
                }
            }
        }

        r.after = git_repo
            .status()
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st))
            .or(Some(before_snap));

        if repo_failed {
            had_failure = true;
            r.action = RepoAction::Failed;
            repo_cp.state = RepoCheckpointState::Failed;
        } else if protected_already_pushed {
            r.action = RepoAction::AbortedSkippedAlreadyPushed;
            r.detail = Some(format!(
                "kept `{target_branch}` intact (already pushed to `{}`)",
                repo_cp.remote
            ));
            repo_cp.state = RepoCheckpointState::Aborted;
        } else if did_rollback {
            r.action = RepoAction::Aborted;
            r.detail = Some("aborted and rolled back local state".to_string());
            repo_cp.state = RepoCheckpointState::Aborted;
        } else {
            r.action = RepoAction::Skipped;
            r.detail = Some("no rollback needed".to_string());
            repo_cp.state = RepoCheckpointState::Aborted;
        }

        sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        reports.push(r);
    }

    let (final_status, exit_code) = if had_failure {
        (OverallStatus::Failed, 1)
    } else {
        (OverallStatus::Aborted, 0)
    };

    cp_state.resumable = false;
    cp_state.status = final_status;
    save_checkpoint(&loaded.workspace_root, &cp_state)?;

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
            resumable: false,
        }),
    };

    append_history(&loaded.workspace_root, &report)?;
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}
