use crate::CoreError;
use crate::checkpoint::{
    RepoCheckpoint, RepoCheckpointState, append_history, checkpoint_relative_path, load_checkpoint,
    save_checkpoint,
};
use crate::concurrency::parallel_map;
use crate::config::{load_workspace_config, save_state_if_v5};
use crate::lock::WorkspaceLock;
use crate::ops::merge::{
    build_reports_from_checkpoint, execute_repo_merge, verify_merge_invariants,
};
use crate::ops::push::{TieredPushParams, execute_tiered_push, restore_switched_worktrees};
use crate::ops::{RunnerRef, raw_from_git_output, workspace_summary};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CheckpointMeta, ExecutionReport, Issue, IssueCode, OverallStatus, PushStatus, RawCommandOutput,
    RepoSnap, SummaryCounts,
};
use crate::topology::RepoFilter;
use git_wrapper::{GitError, GitRepo, GitRunner, InProgressOp, Oid};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct ResumeOptions {
    pub run_id: Option<String>,
}

/// Resumes a paused checkpoint run (`.mgit/runs/<run_id>.json` or `latest.json`):
/// 1. Completes resolved `PausedConflict` repos (`merge --continue` / `rebase --continue` / already committed).
/// 2. Executes remaining `Pending` repos from the checkpoint.
/// 3. Pushes `Merged` repos in ascending `push_tier` order if `push_intent` is true.
/// 4. Restores switched worktrees and verifies merge invariants.
pub fn run_resume<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &ResumeOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let mut loaded = load_workspace_config(start_dir)?;
    let _lock = WorkspaceLock::acquire(&loaded.workspace_root)?;

    let mut cp_state = load_checkpoint(&loaded.workspace_root, opts.run_id.as_deref())?;
    if !cp_state.resumable {
        return Err(CoreError::InvalidArguments {
            detail: format!(
                "checkpoint `{}` is not resumable (status: {:?})",
                cp_state.run_id, cp_state.status
            ),
        });
    }

    let ws_summary = workspace_summary(&loaded, &RepoFilter::default());
    let run_id = cp_state.run_id.clone();

    sink.emit(CoreEvent::RunStarted {
        command: "resume".to_string(),
        run_id: run_id.clone(),
        total_repos: cp_state.repos.len(),
    });

    let before_snaps: Vec<RepoSnap> = cp_state
        .repos
        .iter()
        .map(|repo_cp| {
            GitRepo::open(&repo_cp.path, RunnerRef(runner))
                .and_then(|r| r.status())
                .map(|st| RepoSnap::from_worktree_status(&st))
                .unwrap_or_default()
        })
        .collect();

    let mut raw_outputs_map: BTreeMap<usize, Vec<RawCommandOutput>> = BTreeMap::new();
    let empty_compare = BTreeMap::new();

    // Phase 1a: Pre-check that ALL `PausedConflict` repos have zero remaining unmerged files.
    let mut still_unmerged = false;
    for repo_cp in &mut cp_state.repos {
        if repo_cp.state != RepoCheckpointState::PausedConflict {
            continue;
        }
        let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        match git_repo.status() {
            Ok(st) if !st.unmerged_files.is_empty() => {
                still_unmerged = true;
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
            }
            Ok(_) => {}
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    if still_unmerged {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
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

    // Phase 1b: Finalize each resolved `PausedConflict` repo.
    let mut paused_again = false;
    for (idx, repo_cp) in cp_state.repos.iter_mut().enumerate() {
        if repo_cp.state != RepoCheckpointState::PausedConflict {
            continue;
        }
        let git_repo = match GitRepo::open(&repo_cp.path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };
        let st = match git_repo.status() {
            Ok(st) => st,
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                continue;
            }
        };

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
                        repo_cp.state = RepoCheckpointState::Failed;
                        repo_cp
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        continue;
                    }
                }
            }
            _ => {
                // User or IDE already committed the conflict resolution; accept current target HEAD.
            }
        }

        let target_ref = format!("refs/heads/{}", cp_state.target);
        match git_repo.resolve_commit(&target_ref) {
            Ok(new_oid) => {
                let parents = git_repo
                    .commit_parents(new_oid.as_str())
                    .unwrap_or_default();
                if let Some(prev_str) = &repo_cp.prev_target_oid
                    && let Ok(prev_oid) = Oid::parse(prev_str)
                    && let Ok((stat, files)) = git_repo.diff_numstat_between(&prev_oid, &new_oid)
                {
                    repo_cp.diff_stat = Some(stat);
                    repo_cp.changed_files = files;
                }
                repo_cp.new_target_oid = Some(new_oid.to_string());
                repo_cp.merge_parents_count = Some(parents.len());
                repo_cp.conflict_files.clear();
                repo_cp.issues.clear();
                repo_cp.state = RepoCheckpointState::Merged;
                if repo_cp.push_status == PushStatus::Failed {
                    repo_cp.push_status = PushStatus::NotRequested;
                }
            }
            Err(err) => {
                repo_cp.state = RepoCheckpointState::Failed;
                repo_cp
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }
    }

    if paused_again {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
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

    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    // Phase 2: Execute any remaining `Pending` repos from the checkpoint.
    let pending_items: Vec<(usize, RepoCheckpoint)> = cp_state
        .repos
        .iter()
        .enumerate()
        .filter(|(_, c)| c.state == RepoCheckpointState::Pending)
        .map(|(idx, c)| (idx, c.clone()))
        .collect();

    if !pending_items.is_empty() {
        let source = cp_state.source.clone();
        let target = cp_state.target.clone();
        let strategy = cp_state.merge_strategy;
        let results = parallel_map(&pending_items, cp_state.concurrency, |(idx, repo_cp)| {
            let (updated, raws) =
                execute_repo_merge(repo_cp.clone(), &source, &target, strategy, runner, sink);
            (*idx, updated, raws)
        });
        for (idx, updated, raws) in results {
            cp_state.repos[idx] = updated;
            if !raws.is_empty() {
                raw_outputs_map.entry(idx).or_default().extend(raws);
            }
        }
    }

    let hit_conflict = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::PausedConflict);
    if hit_conflict {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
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
        append_history(&loaded.workspace_root, &report)?;
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    // Phase 3: Push merged repos not yet pushed if `push_intent` is true.
    let has_failed_before_push = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed);

    let mut paused_on_push = false;
    if cp_state.push_intent && !has_failed_before_push {
        let eligible: Vec<usize> = cp_state
            .repos
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.state == RepoCheckpointState::Merged
                    && !matches!(
                        c.push_status,
                        PushStatus::Pushed | PushStatus::RebasedAndPushed
                    )
            })
            .map(|(i, _)| i)
            .collect();

        if !eligible.is_empty() {
            let target_branches = vec![cp_state.target.clone(); cp_state.repos.len()];
            let push_outcome = execute_tiered_push(
                &mut cp_state.repos,
                &target_branches,
                &eligible,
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
            paused_on_push = push_outcome.paused_for_conflict;
        }
    }

    if paused_on_push {
        cp_state.resumable = true;
        cp_state.status = OverallStatus::PausedForIntervention;
        save_checkpoint(&loaded.workspace_root, &cp_state)?;

        let reports = build_reports_from_checkpoint(
            &cp_state,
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
        append_history(&loaded.workspace_root, &report)?;
        sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
        return Ok(report);
    }

    // Phase 4: Universal State Conservation & Invariant Verification.
    let source = cp_state.source.clone();
    let restore_policy = cp_state.restore_policy;
    restore_switched_worktrees(&mut cp_state.repos, &source, restore_policy, runner, sink);

    if cp_state.command != "push" {
        verify_merge_invariants(&mut cp_state, runner);
    }

    let has_any_failure = cp_state
        .repos
        .iter()
        .any(|c| c.state == RepoCheckpointState::Failed || c.push_status == PushStatus::Failed);
    let (final_status, exit_code) = if has_any_failure {
        (OverallStatus::Failed, 1)
    } else {
        (OverallStatus::Succeeded, 0)
    };

    cp_state.resumable = false;
    cp_state.status = final_status;
    save_checkpoint(&loaded.workspace_root, &cp_state)?;

    if exit_code == 0 && !cp_state.target.is_empty() {
        if !cp_state.source.is_empty() {
            loaded.config.state.record_used_branch(&cp_state.source);
            loaded.config.state.last_source = Some(cp_state.source.clone());
        }
        loaded.config.state.record_used_branch(&cp_state.target);
        loaded.config.state.last_target = Some(cp_state.target.clone());
        save_state_if_v5(&loaded)?;
    }

    let reports = build_reports_from_checkpoint(
        &cp_state,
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
        status: final_status,
        exit_code,
        workspace: ws_summary,
        summary,
        repos: reports,
        issues: Vec::new(),
        checkpoint: Some(CheckpointMeta {
            path: checkpoint_relative_path(&run_id),
            resumable: false,
        }),
    };

    append_history(&loaded.workspace_root, &report)?;
    sink.emit(CoreEvent::RunFinished(Box::new(report.clone())));
    Ok(report)
}
