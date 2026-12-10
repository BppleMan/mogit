use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{
    RunnerRef, collect_branch_choices, derive_overall_status, finish_report, generate_run_id,
    workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionProvider};
use crate::report::{ExecutionReport, Issue, IssueCode, RepoAction, RepoReport, RepoSnap};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{GitRepo, GitRunner};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct RenameOptions {
    pub filter: RepoFilter,
    pub branches: Vec<String>,
    pub from_prefix: Option<String>,
    pub to_prefix: Option<String>,
    pub delete_remote: bool,
    pub dry_run: bool,
}

/// Computes the longest common prefix across `strings` strictly on UTF-8 `char` boundaries.
/// Never slices inside a multi-byte UTF-8 character.
pub fn common_prefix<'a>(strings: &[&'a str]) -> &'a str {
    let Some(&first) = strings.first() else {
        return "";
    };
    if strings.len() == 1 {
        return first;
    }

    let mut prefix_byte_len = first.len();
    for &other in &strings[1..] {
        let mut matched = 0usize;
        for ((idx, c1), c2) in first[..prefix_byte_len].char_indices().zip(other.chars()) {
            if c1 == c2 {
                matched = idx + c1.len_utf8();
            } else {
                break;
            }
        }
        prefix_byte_len = matched;
        if prefix_byte_len == 0 {
            break;
        }
    }

    &first[..prefix_byte_len]
}

/// Renames branches across selected repositories using UTF-8-safe prefix replacement,
/// enforcing the `workspace.protected` guardrail prior to any mutation.
pub fn run_rename<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &RenameOptions,
    runner: &R,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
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

    // Gather local branches for every selected repo up front.
    let repo_branches: Vec<Result<Vec<String>, String>> =
        parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
            GitRepo::open(&repo.abs_path, RunnerRef(runner))
                .and_then(|r| r.list_local_branches())
                .map_err(|e| e.to_string())
        });

    let target_branches: Vec<String> = if !opts.branches.is_empty() {
        opts.branches.clone()
    } else if let Some(prefix) = &opts.from_prefix {
        let mut matched = BTreeSet::new();
        for list in repo_branches.iter().flatten() {
            for branch in list {
                if branch.starts_with(prefix) {
                    matched.insert(branch.clone());
                }
            }
        }
        matched.into_iter().collect()
    } else {
        let choices = collect_branch_choices(&selected, &loaded, runner);
        interaction.multi_select_branches("Select branches to rename", &choices)?
    };

    if target_branches.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "no matching branches selected for rename".to_string(),
        });
    }

    let branch_refs: Vec<&str> = target_branches.iter().map(String::as_str).collect();
    let computed_prefix = common_prefix(&branch_refs);

    let from_prefix = match &opts.from_prefix {
        Some(p) => p.clone(),
        None => interaction.input_text("Prefix to replace", Some(computed_prefix))?,
    };
    let to_prefix = match &opts.to_prefix {
        Some(p) => p.clone(),
        None => interaction.input_text("Replacement prefix", None)?,
    };

    let mut rename_pairs: Vec<(String, String)> = Vec::with_capacity(target_branches.len());
    for old_name in &target_branches {
        let Some(suffix) = old_name.strip_prefix(&from_prefix) else {
            return Err(CoreError::InvalidArguments {
                detail: format!("branch `{old_name}` does not start with prefix `{from_prefix}`"),
            });
        };
        let new_name = format!("{to_prefix}{suffix}");
        if new_name.trim().is_empty() {
            return Err(CoreError::InvalidArguments {
                detail: format!("renaming `{old_name}` would produce an empty branch name"),
            });
        }
        if new_name == *old_name {
            return Err(CoreError::InvalidArguments {
                detail: format!("renaming `{old_name}` produces identical branch name"),
            });
        }
        rename_pairs.push((old_name.clone(), new_name));
    }

    sink.emit(CoreEvent::RunStarted {
        command: "rename".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    // Guardrail: refuse to rename any protected branch (as source OR target) before any mutation.
    let protected: HashSet<&str> = loaded
        .config
        .workspace
        .protected
        .iter()
        .map(String::as_str)
        .collect();
    let blocked_protected: Vec<String> = rename_pairs
        .iter()
        .filter_map(|(old_name, new_name)| {
            if protected.contains(old_name.as_str()) {
                Some(old_name.clone())
            } else if protected.contains(new_name.as_str()) {
                Some(new_name.clone())
            } else {
                None
            }
        })
        .collect();

    if !blocked_protected.is_empty() {
        let top_issue = Issue::error(
            IssueCode::ProtectedBranchBlocked,
            format!(
                "refusing to rename protected branch(es): {}",
                blocked_protected.join(", ")
            ),
        );
        let mut reports = Vec::with_capacity(selected.len());
        for repo in &selected {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Blocked,
            );
            report.issues.push(top_issue.clone());
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            reports.push(report);
        }
        return Ok(finish_report(
            "rename",
            run_id,
            ws_summary,
            reports,
            vec![top_issue],
            (crate::report::OverallStatus::Blocked, 3),
            sink,
        ));
    }

    let pairs: Vec<_> = selected.iter().zip(repo_branches).collect();
    let repo_reports = parallel_map(
        &pairs,
        loaded.config.policies.concurrency,
        |(repo, local_res)| {
            let mut report = RepoReport::new(
                repo.config.name.clone(),
                repo.abs_path.clone(),
                repo.effective_push_tier,
                RepoAction::Skipped,
            );

            let local_branches = match local_res {
                Ok(b) => b,
                Err(err) => {
                    report.action = RepoAction::Failed;
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.clone()));
                    sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                    return report;
                }
            };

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

            let before_snap = git_repo
                .status()
                .ok()
                .map(|st| RepoSnap::from_worktree_status(&st));
            report.before = before_snap.clone();

            let local_set: HashSet<&str> = local_branches.iter().map(String::as_str).collect();
            let applicable: Vec<&(String, String)> = rename_pairs
                .iter()
                .filter(|(old_name, _)| local_set.contains(old_name.as_str()))
                .collect();

            if applicable.is_empty() {
                report.action = RepoAction::Skipped;
                report.after = before_snap;
                report.detail = Some("no matching local branches (skipped)".to_string());
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }

            if opts.dry_run {
                report.action = RepoAction::Planned;
                report.after = before_snap;
                let desc: Vec<String> = applicable
                    .iter()
                    .map(|(old_name, new_name)| format!("{old_name} -> {new_name}"))
                    .collect();
                report.detail = Some(format!("would rename: {}", desc.join(", ")));
                sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
                return report;
            }

            let mut renamed_desc = Vec::new();
            for (old_name, new_name) in applicable {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo.config.name.clone(),
                    phase: format!("renaming {old_name} -> {new_name}"),
                });

                if let Err(err) = git_repo.rename_branch(old_name, new_name) {
                    report.action = RepoAction::Failed;
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    break;
                }

                if opts.delete_remote {
                    let remote_ref = format!("refs/remotes/{}/{old_name}", repo.remote);
                    if git_repo.resolve_commit(&remote_ref).is_ok()
                        && let Err(err) = git_repo.delete_remote_branch(&repo.remote, old_name)
                    {
                        report.issues.push(Issue::warning(
                            IssueCode::CommandFailed,
                            format!(
                                "local branch renamed, but failed to delete remote `{}/{old_name}`: {err}",
                                repo.remote
                            ),
                        ));
                    }
                }

                renamed_desc.push(format!("{old_name} -> {new_name}"));
            }

            if report.action != RepoAction::Failed {
                report.action = RepoAction::Renamed;
                report.detail = Some(format!("renamed: {}", renamed_desc.join(", ")));
            }
            report.after = git_repo
                .status()
                .ok()
                .map(|st| RepoSnap::from_worktree_status(&st))
                .or(before_snap);

            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            report
        },
    );

    let outcome = derive_overall_status(&repo_reports, opts.dry_run);
    Ok(finish_report(
        "rename",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        outcome,
        sink,
    ))
}

#[cfg(test)]
mod tests {
    use super::common_prefix;

    #[test]
    fn common_prefix_is_utf8_char_boundary_safe() {
        assert_eq!(
            common_prefix(&["fs-feature/中文一", "fs-feature/中文二"]),
            "fs-feature/中文"
        );
        assert_eq!(common_prefix(&["🎉alpha", "🎉beta"]), "🎉");
        assert_eq!(common_prefix(&["中文", "英文"]), "");
        assert_eq!(common_prefix(&["single"]), "single");
        assert_eq!(common_prefix(&[]), "");
    }
}
