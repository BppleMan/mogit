use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::ops::{
    RunnerRef, derive_overall_status, emit_workspace_ready, finish_report, generate_run_id,
    raw_from_git_output, repo_status_clean_mgit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    CompareInfo, ExecutionReport, Issue, IssueCode, RepoAction, RepoReport, RepoSnap,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitError, GitRepo, GitRunner, RefRelation};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct StatusOptions {
    pub filter: RepoFilter,
    pub fetch: bool,
    pub compare: Option<String>,
}

/// Runs a concurrent read-only multi-repo status snapshot (and optional `--fetch` / `--compare`).
/// When `opts.fetch == false`, performs zero disk writes.
pub fn run_status<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &StatusOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;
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
        command: "status".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    let repo_reports = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let mut report = RepoReport::new(
            repo.config.name.clone(),
            repo.abs_path.clone(),
            repo.effective_push_tier,
            RepoAction::Ok,
        );

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "inspecting status".to_string(),
        });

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

        if opts.fetch {
            sink.emit(CoreEvent::RepoProgress {
                repo: repo.config.name.clone(),
                phase: format!("fetching {}", repo.remote),
            });
            match git_repo.fetch_remote(&repo.remote, true) {
                Ok(out) => report.raw_outputs.push(raw_from_git_output("fetch", &out)),
                Err(err) => {
                    report.action = RepoAction::Failed;
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
            }
        }

        let status = match repo_status_clean_mgit(&git_repo, &loaded.workspace_root) {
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

        let snap = RepoSnap::from_worktree_status(&status);
        report.before = Some(snap.clone());
        report.after = Some(snap);

        if let Some(target_ref) = &opts.compare {
            let source_ref = status
                .branch
                .clone()
                .or_else(|| status.head_oid.as_ref().map(ToString::to_string))
                .unwrap_or_else(|| "HEAD".to_string());

            match git_repo.compare_refs(&source_ref, target_ref) {
                Ok(relation) => {
                    let preview = match &relation {
                        RefRelation::FastForwardable { .. } | RefRelation::Diverged { .. } => {
                            match git_repo.preview_merge(target_ref, &source_ref) {
                                Ok(p) => Some(p),
                                Err(err) => {
                                    report.issues.push(Issue::warning(
                                        IssueCode::CommandFailed,
                                        format!("merge preview failed: {err}"),
                                    ));
                                    None
                                }
                            }
                        }
                        RefRelation::Same { .. }
                        | RefRelation::AlreadyMerged { .. }
                        | RefRelation::Unrelated { .. } => None,
                    };
                    report.compare = Some(CompareInfo {
                        target_ref: target_ref.clone(),
                        relation,
                        preview,
                    });
                }
                Err(GitError::RefNotFound { reference, .. }) => {
                    report.issues.push(Issue::warning(
                        IssueCode::MissingSourceBranch,
                        format!("comparison ref `{reference}` not found"),
                    ));
                }
                Err(err) => {
                    report.issues.push(Issue::warning(
                        IssueCode::CommandFailed,
                        format!("compare failed: {err}"),
                    ));
                }
            }
        }

        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        report
    });

    let outcome = derive_overall_status(&repo_reports, false);
    let mut top_issues = Vec::new();
    if let Ok(Some(paused_run_id)) =
        crate::checkpoint::has_active_resumable_run(&loaded.workspace_root)
    {
        top_issues.push(Issue::warning(
            IssueCode::WorkspaceLocked,
            format!("Last run ({paused_run_id}) is paused. Run: mgit resume (or mgit abort)"),
        ));
    }
    Ok(finish_report(
        "status",
        run_id,
        ws_summary,
        repo_reports,
        top_issues,
        outcome,
        sink,
    ))
}
