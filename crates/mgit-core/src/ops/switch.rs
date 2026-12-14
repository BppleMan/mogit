use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::{MissingBranchPolicy, load_workspace_config, save_state_if_v5};
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, collect_branch_choices, derive_overall_status, emit_workspace_ready, finish_report,
    generate_run_id, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionProvider};
use crate::report::{ExecutionReport, Issue, IssueCode, RepoAction, RepoReport, RepoSnap};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitRepo, GitRunner};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct SwitchOptions {
    pub filter: RepoFilter,
    pub branch: Option<String>,
    pub missing_branch: Option<MissingBranchPolicy>,
    pub dry_run: bool,
}

#[derive(Debug)]
enum SwitchPlan {
    AlreadyOnBranch(RepoSnap),
    Switch(RepoSnap),
    SkipMissing(RepoSnap),
    Block(Option<RepoSnap>, Issue),
    Fail(Issue),
}

/// Switches selected repositories to a target branch with pre-mutation dirty-worktree and
/// missing-branch validation. Updates V5 `[state]` only when config source is `.mgit/config.toml`.
pub fn run_switch<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &SwitchOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let mut loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    emit_workspace_ready(
        &selected,
        &loaded.workspace_root,
        loaded.config.policies.concurrency,
        runner,
        sink,
    );

    let target_branch = match &opts.branch {
        Some(b) => {
            let trimmed = b.trim();
            if trimmed.is_empty() {
                return Err(CoreError::InvalidArguments {
                    detail: "target branch name must not be empty".to_string(),
                });
            }
            trimmed.to_string()
        }
        None => {
            let choices = collect_branch_choices(&selected, &loaded, runner);
            interaction.select_branch(
                "Select branch to switch to",
                &choices,
                loaded.config.state.last_source.as_deref(),
            )?
        }
    };

    let missing_policy = opts
        .missing_branch
        .unwrap_or(loaded.config.policies.missing_branch);

    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

    sink.emit(CoreEvent::RunStarted {
        command: "switch".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    // Phase 1: Concurrent read-only pre-flight checks across all selected repos.
    let plans = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "checking preconditions".to_string(),
        });

        let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                return SwitchPlan::Fail(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        };

        let status = match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
            Ok(st) => st,
            Err(err) => {
                return SwitchPlan::Fail(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        };
        let snap = RepoSnap::from_worktree_status(&status);

        if let Some(op) = status.in_progress {
            return SwitchPlan::Block(
                Some(snap),
                Issue::error(
                    IssueCode::ActiveOperationInProgress,
                    format!("repository has active operation in progress: {op:?}"),
                ),
            );
        }

        if status.branch.as_deref() == Some(target_branch.as_str()) {
            return SwitchPlan::AlreadyOnBranch(snap);
        }

        let local_exists = git_repo
            .resolve_commit(&format!("refs/heads/{target_branch}"))
            .is_ok();
        let remote_exists = local_exists
            || git_repo
                .resolve_commit(&format!("refs/remotes/{}/{target_branch}", repo.remote))
                .is_ok();

        if !remote_exists {
            return match missing_policy {
                MissingBranchPolicy::Skip => SwitchPlan::SkipMissing(snap),
                MissingBranchPolicy::Fail => SwitchPlan::Block(
                    Some(snap),
                    Issue::error(
                        IssueCode::MissingSourceBranch,
                        format!(
                            "branch `{target_branch}` does not exist in `{}`",
                            repo.config.name
                        ),
                    ),
                ),
            };
        }

        if status.is_dirty() {
            return SwitchPlan::Block(
                Some(snap),
                Issue::error(
                    IssueCode::DirtyWorktree,
                    format!(
                        "working tree in `{}` is dirty; cannot safely switch to `{target_branch}`",
                        repo.config.name
                    ),
                )
                .with_files(status.dirty_files),
            );
        }

        SwitchPlan::Switch(snap)
    });

    let all_missing_target = !plans.is_empty()
        && plans
            .iter()
            .all(|p| matches!(p, SwitchPlan::SkipMissing(_)));
    if all_missing_target {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, plan) in selected.iter().zip(plans) {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Blocked,
            );
            if let SwitchPlan::SkipMissing(snap) = plan {
                report.before = Some(snap.clone());
                report.after = Some(snap);
            }
            report.issues.push(Issue::error(
                IssueCode::MissingSourceBranch,
                format!("branch `{target_branch}` does not exist in any selected repository"),
            ));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            reports.push(report);
        }
        return Ok(finish_report(
            "switch",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            (crate::report::OverallStatus::Blocked, 3),
            sink,
        ));
    }

    let has_blocker_or_failure = plans
        .iter()
        .any(|p| matches!(p, SwitchPlan::Block(_, _) | SwitchPlan::Fail(_)));

    if has_blocker_or_failure || opts.dry_run {
        let mut reports = Vec::with_capacity(selected.len());
        for (repo, plan) in selected.iter().zip(plans) {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Skipped,
            );
            match plan {
                SwitchPlan::AlreadyOnBranch(snap) => {
                    report.action = RepoAction::Skipped;
                    report.before = Some(snap.clone());
                    report.after = Some(snap);
                    report.detail = Some(format!("already on `{target_branch}`"));
                }
                SwitchPlan::SkipMissing(snap) => {
                    report.action = RepoAction::Skipped;
                    report.before = Some(snap.clone());
                    report.after = Some(snap);
                    report.detail = Some(format!("branch `{target_branch}` missing (skipped)"));
                    report.issues.push(Issue::info(
                        IssueCode::MissingSourceBranch,
                        format!("branch `{target_branch}` not found"),
                    ));
                }
                SwitchPlan::Switch(snap) => {
                    report.action = if opts.dry_run && !has_blocker_or_failure {
                        RepoAction::Planned
                    } else {
                        RepoAction::Skipped
                    };
                    report.before = Some(snap.clone());
                    report.after = Some(snap);
                    report.detail = Some(if opts.dry_run && !has_blocker_or_failure {
                        format!("would switch to `{target_branch}`")
                    } else {
                        "not switched due to workspace blocker".to_string()
                    });
                }
                SwitchPlan::Block(snap, issue) => {
                    report.action = RepoAction::Blocked;
                    report.before = snap.clone();
                    report.after = snap;
                    report.issues.push(issue);
                }
                SwitchPlan::Fail(issue) => {
                    report.action = RepoAction::Failed;
                    report.issues.push(issue);
                }
            }
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            reports.push(report);
        }

        let outcome = derive_overall_status(&reports, opts.dry_run);
        return Ok(finish_report(
            "switch",
            run_id,
            ws_summary,
            reports,
            Vec::new(),
            outcome,
            sink,
        ));
    }

    // Phase 2: Concurrent switch execution.
    let pairs: Vec<_> = selected.iter().zip(plans).collect();
    let reports = parallel_map(
        &pairs,
        loaded.config.policies.concurrency,
        |(repo, plan)| {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Skipped,
            );

            match plan {
                SwitchPlan::AlreadyOnBranch(snap) => {
                    report.action = RepoAction::Skipped;
                    report.before = Some(snap.clone());
                    report.after = Some(snap.clone());
                    report.detail = Some(format!("already on `{target_branch}`"));
                }
                SwitchPlan::SkipMissing(snap) => {
                    report.action = RepoAction::Skipped;
                    report.before = Some(snap.clone());
                    report.after = Some(snap.clone());
                    report.detail = Some(format!("branch `{target_branch}` missing (skipped)"));
                    report.issues.push(Issue::info(
                        IssueCode::MissingSourceBranch,
                        format!("branch `{target_branch}` not found"),
                    ));
                }
                SwitchPlan::Switch(before_snap) => {
                    report.before = Some(before_snap.clone());
                    sink.emit(CoreEvent::RepoProgress {
                        repo: repo.config.name.clone(),
                        phase: format!("switching to {target_branch}"),
                    });
                    match GitRepo::open(&repo.abs_path, RunnerRef(runner))
                        .and_then(|r| r.switch(&target_branch).map(|()| r))
                    {
                        Ok(git_repo) => {
                            report.action = RepoAction::Switched;
                            report.after =
                                repo_status_clean_mgit(&git_repo, &loaded.workspace_root)
                                    .ok()
                                    .map(|st| RepoSnap::from_worktree_status(&st));
                            report.detail = Some(format!("switched to `{target_branch}`"));
                        }
                        Err(err) => {
                            report.action = RepoAction::Failed;
                            report.after = Some(before_snap.clone());
                            report
                                .issues
                                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                        }
                    }
                }
                SwitchPlan::Block(_, _) | SwitchPlan::Fail(_) => {}
            }

            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            report
        },
    );

    let outcome = derive_overall_status(&reports, false);
    if outcome.1 == 0 {
        loaded.config.state.record_used_branch(&target_branch);
        loaded.config.state.last_source = Some(target_branch);
        save_state_if_v5(&loaded)?;
    }

    Ok(finish_report(
        "switch",
        run_id,
        ws_summary,
        reports,
        Vec::new(),
        outcome,
        sink,
    ))
}
