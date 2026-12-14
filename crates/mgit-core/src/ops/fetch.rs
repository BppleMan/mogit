use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, derive_overall_status, emit_workspace_ready, finish_report, generate_run_id,
    raw_from_git_output, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{ExecutionReport, Issue, IssueCode, RepoAction, RepoReport, RepoSnap};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitError, GitRepo, GitRunner};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    pub filter: RepoFilter,
    pub remote: Option<String>,
    pub ff_only: bool,
    pub dry_run: bool,
}

/// Concurrently runs `git fetch --prune <remote>` across selected repositories.
/// When `opts.ff_only` is true, fast-forwards non-protected local tracking branches safely
/// (never mutating `workspace.protected`).
pub fn run_fetch<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &FetchOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    if let Some(remote) = &opts.remote {
        let trimmed = remote.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            return Err(CoreError::InvalidArguments {
                detail: format!("invalid remote name `{remote}`"),
            });
        }
    }
    let loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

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
        command: "fetch".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    let protected: HashSet<&str> = loaded
        .config
        .workspace
        .protected
        .iter()
        .map(String::as_str)
        .collect();

    let repo_reports = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let remote_name = opts.remote.as_deref().unwrap_or(&repo.remote);
        let mut report = RepoReport::new(
            repo.config.name.clone(),
            repo.abs_path.clone(),
            repo.effective_push_tier,
            if opts.dry_run {
                RepoAction::Planned
            } else {
                RepoAction::Fetched
            },
        );

        let git_repo = match GitRepo::open(&repo.abs_path, RunnerRef(runner)) {
            Ok(r) => r,
            Err(err) => {
                report.action = RepoAction::Failed;
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }
        };

        let before_status = match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
            Ok(st) => st,
            Err(err) => {
                report.action = RepoAction::Failed;
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }
        };
        let before_snap = RepoSnap::from_worktree_status(&before_status);
        report.before = Some(before_snap.clone());

        if opts.dry_run {
            report.after = Some(before_snap);
            report.detail = Some(if opts.ff_only {
                format!(
                    "would fetch --prune {remote_name} and fast-forward non-protected tracking branches"
                )
            } else {
                format!("would fetch --prune {remote_name}")
            });
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("fetching {remote_name}"),
        });

        match git_repo.fetch_remote(remote_name, true) {
            Ok(out) => {
                report.raw_outputs.push(raw_from_git_output("fetch", &out));
            }
            Err(err) => {
                report.action = RepoAction::Failed;
                report.after = Some(before_snap);
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }
        }

        let mut fast_forwarded = Vec::new();
        if opts.ff_only {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: "fast-forwarding tracking branches".to_string(),
            });

            match git_repo.list_local_branches() {
                Ok(branches) => {
                    let current_branch = before_status.branch.as_deref();
                    for branch in branches {
                        // Guardrail: never mutate workspace.protected during fetch --ff-only.
                        if protected.contains(branch.as_str()) {
                            continue;
                        }
                        let Ok(Some(upstream)) = git_repo.upstream_branch(&branch) else {
                            continue;
                        };
                        let Ok(upstream_oid) = git_repo.resolve_commit(&upstream) else {
                            continue;
                        };
                        let local_ref = format!("refs/heads/{branch}");
                        let Ok(local_oid) = git_repo.resolve_commit(&local_ref) else {
                            continue;
                        };
                        if local_oid == upstream_oid {
                            continue;
                        }
                        if current_branch == Some(branch.as_str()) && before_status.is_dirty() {
                            report.issues.push(Issue::warning(
                                IssueCode::DirtyWorktree,
                                format!(
                                    "skipped fast-forward of checked-out branch `{branch}` due to dirty worktree"
                                ),
                            ));
                            continue;
                        }

                        match git_repo.fast_forward_local_branch(
                            &branch,
                            &upstream_oid,
                            current_branch,
                        ) {
                            Ok(()) => fast_forwarded.push(branch),
                            Err(GitError::NonFastForward { .. }) => {
                                report.issues.push(Issue::warning(
                                    IssueCode::NonFastForward,
                                    format!(
                                        "skipped non-fast-forward branch `{branch}` against `{upstream}`"
                                    ),
                                ));
                            }
                            Err(GitError::TargetBranchCheckedOut { repo: wt, .. }) => {
                                report.issues.push(Issue::warning(
                                    IssueCode::ActiveOperationInProgress,
                                    format!(
                                        "skipped fast-forward of `{branch}` because it is checked out in linked worktree `{}`",
                                        wt.display()
                                    ),
                                ));
                            }
                            Err(err) => {
                                report.issues.push(Issue::warning(
                                    IssueCode::CommandFailed,
                                    format!("failed to fast-forward `{branch}`: {err}"),
                                ));
                            }
                        }
                    }
                }
                Err(err) => {
                    report.issues.push(Issue::warning(
                        IssueCode::CommandFailed,
                        format!("failed to list local branches: {err}"),
                    ));
                }
            }
        }

        report.after = repo_status_clean_mgit(&git_repo, &loaded.workspace_root)
            .ok()
            .map(|st| RepoSnap::from_worktree_status(&st))
            .or(Some(before_snap));

        report.detail = Some(if fast_forwarded.is_empty() {
            format!("fetched {remote_name}")
        } else {
            format!(
                "fetched {remote_name}; fast-forwarded: {}",
                fast_forwarded.join(", ")
            )
        });

        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        report
    });

    let outcome = derive_overall_status(&repo_reports, opts.dry_run);
    Ok(finish_report(
        "fetch",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        outcome,
        sink,
    ))
}
