use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, derive_overall_status, finish_report, generate_run_id, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    ExecutionReport, Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport, RepoSnap,
};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitError, GitRepo, GitRunner};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct CommitOptions {
    pub filter: RepoFilter,
    pub message: String,
    pub files_by_repo: BTreeMap<String, Vec<String>>,
    pub dry_run: bool,
}

fn is_forbidden_blanket_pathspec(path: &str) -> bool {
    let trimmed = path.trim();
    trimmed.is_empty()
        || matches!(
            trimmed,
            "." | "./" | ".." | "../" | "-A" | "--all" | "-a" | "*" | ":/" | ":(top)"
        )
        || trimmed.starts_with(":(")
}

/// Multi-repo selective staging & commit accepting explicit per-repo file lists.
/// Refuses empty messages, empty file maps, and wildcard/blanket staging entries;
/// runs `git diff --check` and `git diff --cached --check` before committing.
pub fn run_commit<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &CommitOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    if opts.message.trim().is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "commit message must not be empty".to_string(),
        });
    }
    if opts.files_by_repo.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "files_by_repo must not be empty; specify explicit file paths per repository"
                .to_string(),
        });
    }

    let mut has_any_file = false;
    for (repo_name, files) in &opts.files_by_repo {
        for path in files {
            if is_forbidden_blanket_pathspec(path) {
                return Err(CoreError::InvalidArguments {
                    detail: format!(
                        "refusing blanket or wildcard pathspec `{path}` for repository `{repo_name}`; specify explicit file paths"
                    ),
                });
            }
            has_any_file = true;
        }
    }
    if !has_any_file {
        return Err(CoreError::InvalidArguments {
            detail: "files_by_repo contains no file paths to commit".to_string(),
        });
    }

    let loaded = load_workspace_config(start_dir)?;
    let configured_names: HashSet<&str> = loaded
        .config
        .repos
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    for repo_name in opts.files_by_repo.keys() {
        if !configured_names.contains(repo_name.as_str()) {
            return Err(CoreError::InvalidArguments {
                detail: format!("unknown repository `{repo_name}` in files_by_repo"),
            });
        }
    }

    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        Some(WorkspaceLock::acquire(&loaded.workspace_root)?)
    };

    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

    sink.emit(CoreEvent::RunStarted {
        command: "commit".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    let repo_reports = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let mut report = RepoReport::new(
            repo.config.name.clone(),
            repo.abs_path.clone(),
            repo.effective_push_tier,
            RepoAction::Skipped,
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

        let before_status = match git_repo.status() {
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

        let Some(files) = opts.files_by_repo.get(&repo.config.name) else {
            report.after = Some(before_snap);
            report.detail = Some("not listed in commit file map (skipped)".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        };
        if files.is_empty() {
            report.after = Some(before_snap);
            report.detail = Some("no files listed for repository (skipped)".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        if let Some(op) = before_status.in_progress {
            report.action = RepoAction::Blocked;
            report.after = Some(before_snap);
            report.issues.push(Issue::error(
                IssueCode::ActiveOperationInProgress,
                format!("repository has active operation in progress: {op:?}"),
            ));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        let dirty_set: HashSet<&str> = before_status
            .dirty_files
            .iter()
            .map(String::as_str)
            .collect();
        let dirty_dirs: Vec<&str> = before_status
            .dirty_files
            .iter()
            .map(String::as_str)
            .filter(|p| p.ends_with('/'))
            .collect();

        // Verify listed files exist on disk or are tracked as dirty (e.g. deleted files).
        let mut missing_files = Vec::new();
        let mut any_dirty_match = false;
        for file in files {
            let in_status = dirty_set.contains(file.as_str())
                || dirty_dirs.iter().any(|dir| file.starts_with(dir));
            if in_status {
                any_dirty_match = true;
            }
            if !in_status && !git_repo.toplevel().join(file).exists() {
                missing_files.push(file.clone());
            }
        }

        if !missing_files.is_empty() {
            report.action = RepoAction::Blocked;
            report.after = Some(before_snap);
            report.issues.push(
                Issue::error(
                    IssueCode::InvalidArguments,
                    format!(
                        "specified file(s) not found in `{}`: {}",
                        repo.config.name,
                        missing_files.join(", ")
                    ),
                )
                .with_files(missing_files),
            );
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        if !before_status.is_dirty() || !any_dirty_match {
            report.action = RepoAction::Skipped;
            report.after = Some(before_snap);
            report.detail =
                Some("specified files have no uncommitted changes (skipped)".to_string());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        if opts.dry_run {
            report.action = RepoAction::Planned;
            report.after = Some(before_snap);
            report.changed_files = files.clone();
            report.detail = Some(format!("would stage {} file(s) and commit", files.len()));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("staging {} file(s)", files.len()),
        });

        if let Err(err) = git_repo.stage_paths(files.iter().map(String::as_str)) {
            report.action = RepoAction::Failed;
            report.after = git_repo
                .status()
                .ok()
                .map(|st| RepoSnap::from_worktree_status(&st))
                .or(Some(before_snap));
            report
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "running diff --check".to_string(),
        });

        for (cached, label) in [(false, "diff_check"), (true, "diff_cached_check")] {
            if let Err(err) = git_repo.diff_check(cached) {
                report.action = RepoAction::Blocked;
                report.after = git_repo
                    .status()
                    .ok()
                    .map(|st| RepoSnap::from_worktree_status(&st))
                    .or(Some(before_snap));
                let detail = match &err {
                    GitError::CommandFailed {
                        cmd,
                        exit_code,
                        stdout,
                        stderr,
                    } => {
                        report.raw_outputs.push(RawCommandOutput {
                            label: label.to_string(),
                            command: cmd.clone(),
                            exit_code: *exit_code,
                            stdout: stdout.clone(),
                            stderr: stderr.clone(),
                        });
                        let snippet = if !stdout.trim().is_empty() {
                            stdout.trim().to_string()
                        } else if !stderr.trim().is_empty() {
                            stderr.trim().to_string()
                        } else {
                            err.to_string()
                        };
                        format!("{label} failed: {snippet}")
                    }
                    other => format!("{label} failed: {other}"),
                };
                report
                    .issues
                    .push(Issue::error(IssueCode::DiffCheckFailed, detail));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }
        }

        // Verify staged changes actually exist before committing (refuse empty commits).
        match git_repo.status() {
            Ok(staged_check) if staged_check.staged_files.is_empty() => {
                report.action = RepoAction::Skipped;
                report.after = Some(RepoSnap::from_worktree_status(&staged_check));
                report.detail = Some("no staged changes after staging (skipped)".to_string());
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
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
            Ok(_) => {}
        }

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: "committing".to_string(),
        });

        match git_repo.commit(&opts.message) {
            Ok(new_oid) => {
                report.action = RepoAction::Committed;
                report.prev_target_oid = before_snap.oid.clone();
                report.new_target_oid = Some(new_oid.to_string());
                report.changed_files = files.clone();
                report.after = git_repo
                    .status()
                    .ok()
                    .map(|st| RepoSnap::from_worktree_status(&st));
                report.detail = Some(format!(
                    "committed {} file(s) at {}",
                    files.len(),
                    new_oid.short()
                ));
            }
            Err(err) => {
                report.action = RepoAction::Failed;
                report.after = git_repo
                    .status()
                    .ok()
                    .map(|st| RepoSnap::from_worktree_status(&st))
                    .or(Some(before_snap));
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            }
        }

        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        report
    });

    let outcome = derive_overall_status(&repo_reports, opts.dry_run);
    Ok(finish_report(
        "commit",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        outcome,
        sink,
    ))
}
