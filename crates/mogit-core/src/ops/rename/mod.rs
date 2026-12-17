mod ledger;
mod remote;

use self::ledger::{
    PairWork, PendingRenameLedger, build_validated_rename_pairs, find_blocked_protected_branches,
    format_dry_run_work,
};
use self::remote::{
    RepoRenameCtx, complete_fresh_remote_rename, ensure_remote_old_is_ancestor_of_local,
    plan_retry_from_ledger, preflight_fresh_remote_rename, publish_renamed_branch_and_delete_old,
    resolve_rename_push_target,
};
use crate::CoreError;
use crate::checkpoint::has_active_resumable_run;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config_with_mode;
use crate::lock::WorkspaceLock;
use crate::ops::{
    collect_branch_choices, derive_overall_status, emit_workspace_ready, finish_report,
    generate_run_id, raw_from_git_error, repo_status_clean_mogit, workspace_summary,
};
use crate::ports::{CoreEvent, EventSink, InteractionProvider};
use crate::report::{
    ExecutionReport, Issue, IssueCode, OverallStatus, RepoAction, RepoReport, RepoSnap,
};
use crate::topology::{RepoFilter, SelectedRepo, select_repos};
use mogit_git::{GitRepo, GitRunner};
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
    let loaded = load_workspace_config_with_mode(start_dir, opts.dry_run)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    let _lock = if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
        None
    } else {
        let lock = WorkspaceLock::acquire(&loaded.workspace_root)?;
        if let Ok(Some(run_id)) = has_active_resumable_run(&loaded.workspace_root) {
            return Err(CoreError::RunPaused { run_id });
        }
        Some(lock)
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

    let pending_ledger = PendingRenameLedger::load(&loaded.workspace_root)?;
    let repo_branches: Vec<Result<Vec<String>, String>> =
        parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
            GitRepo::open(&repo.abs_path, runner)
                .and_then(|r| r.list_local_branches())
                .map_err(|e| e.to_string())
        });

    let target_branches = resolve_target_branches(
        opts,
        &selected,
        &repo_branches,
        &pending_ledger,
        &loaded,
        runner,
        interaction,
    )?;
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
    let rename_pairs = build_validated_rename_pairs(&target_branches, &from_prefix, &to_prefix)?;

    sink.emit(CoreEvent::RunStarted {
        command: "rename".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    let blocked_protected =
        find_blocked_protected_branches(&rename_pairs, &loaded.config.workspace.protected);

    if !blocked_protected.is_empty() {
        let top_issue = Issue::error(
            IssueCode::ProtectedBranchBlocked,
            format!(
                "refusing to rename protected branch(es): {}",
                blocked_protected.join(", ")
            ),
        );
        let reports: Vec<RepoReport> = selected
            .iter()
            .map(|repo| {
                let mut r = RepoReport::new(
                    repo.config.name.clone(),
                    repo.abs_path.clone(),
                    repo.effective_push_tier,
                    RepoAction::Blocked,
                );
                r.issues.push(top_issue.clone());
                sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
                r
            })
            .collect();
        return Ok(finish_report(
            "rename",
            run_id,
            ws_summary,
            reports,
            vec![top_issue],
            (OverallStatus::Blocked, 3),
            sink,
        ));
    }

    let pairs: Vec<_> = selected.iter().zip(repo_branches).collect();
    let repo_reports = parallel_map(
        &pairs,
        loaded.config.policies.concurrency,
        |(repo, local_res)| {
            let report = rename_single_repo(
                repo,
                local_res,
                &loaded.workspace_root,
                opts,
                &rename_pairs,
                &pending_ledger,
                runner,
                sink,
            );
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

fn resolve_target_branches<R: GitRunner + ?Sized>(
    opts: &RenameOptions,
    selected: &[SelectedRepo],
    repo_branches: &[Result<Vec<String>, String>],
    pending_ledger: &PendingRenameLedger,
    loaded: &crate::config::LoadedConfig,
    runner: &R,
    interaction: &dyn InteractionProvider,
) -> Result<Vec<String>, CoreError> {
    if !opts.branches.is_empty() {
        let mut parsed = Vec::new();
        for raw in &opts.branches {
            for part in raw.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    return Err(CoreError::InvalidArguments {
                        detail: "--branches contains an empty branch name".to_string(),
                    });
                }
                parsed.push(trimmed.to_string());
            }
        }
        return Ok(parsed);
    }

    if let Some(prefix) = &opts.from_prefix {
        let mut matched = BTreeSet::new();
        for list in repo_branches.iter().flatten() {
            for branch in list.iter().filter(|b| b.starts_with(prefix)) {
                matched.insert(branch.clone());
            }
        }
        if opts.delete_remote {
            for (repo, local_res) in selected.iter().zip(repo_branches.iter()) {
                if local_res.is_ok() {
                    matched.extend(pending_ledger.matching_old_branches(
                        &repo.config.name,
                        &repo.remote,
                        prefix,
                        opts.to_prefix.as_deref(),
                    ));
                }
            }
        }
        return Ok(matched.into_iter().collect());
    }

    let choices = collect_branch_choices(selected, loaded, runner);
    Ok(interaction.multi_select_branches("Select branches to rename", &choices)?)
}

#[allow(clippy::too_many_arguments)]
fn rename_single_repo<R: GitRunner + ?Sized>(
    repo: &SelectedRepo,
    local_res: &Result<Vec<String>, String>,
    workspace_root: &Path,
    opts: &RenameOptions,
    rename_pairs: &[(String, String)],
    pending_ledger: &PendingRenameLedger,
    runner: &R,
    sink: &dyn EventSink,
) -> RepoReport {
    let mut report = RepoReport::new(
        repo.config.name.clone(),
        repo.abs_path.clone(),
        repo.effective_push_tier,
        RepoAction::Skipped,
    );

    let (local_branches, git_repo) = match (local_res, GitRepo::open(&repo.abs_path, runner)) {
        (Ok(b), Ok(r)) => (b, r),
        (Err(err), _) => {
            report.action = RepoAction::Failed;
            report
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.clone()));
            return report;
        }
        (Ok(_), Err(err)) => {
            report.action = RepoAction::Failed;
            report
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return report;
        }
    };

    let before_snap = repo_status_clean_mogit(&git_repo, workspace_root)
        .ok()
        .map(|st| RepoSnap::from_worktree_status(&st));
    report.before = before_snap.clone();

    let local_set: HashSet<&str> = local_branches.iter().map(String::as_str).collect();
    let has_remote = opts.delete_remote
        && git_repo
            .list_remotes()
            .is_ok_and(|remotes| remotes.iter().any(|r| r == &repo.remote));

    let ctx = RepoRenameCtx {
        git_repo: &git_repo,
        repo,
        workspace_root,
        ledger: pending_ledger,
    };

    let mut work: Vec<PairWork<'_>> = Vec::new();
    for (old_name, new_name) in rename_pairs {
        if local_set.contains(old_name.as_str()) {
            let push_target = if opts.delete_remote && has_remote {
                match resolve_rename_push_target(&git_repo, &repo.abs_path, &repo.remote) {
                    Ok(target) => Some(target),
                    Err((action, issue)) => {
                        report.action = action;
                        report.issues.push(issue);
                        break;
                    }
                }
            } else {
                None
            };
            work.push(PairWork::LocalAndMaybeRemote {
                old_name: old_name.as_str(),
                new_name: new_name.as_str(),
                push_target,
            });
        } else if opts.delete_remote
            && let Some(pending) =
                pending_ledger.find(&repo.config.name, &repo.remote, old_name, new_name)
        {
            match plan_retry_from_ledger(
                &ctx,
                &pending,
                &local_set,
                has_remote,
                opts.dry_run,
                old_name.as_str(),
                new_name.as_str(),
                &mut report,
            ) {
                Ok(Some(item)) => work.push(item),
                Ok(None) => {}
                Err(()) => break,
            }
        }
    }

    if matches!(report.action, RepoAction::Failed | RepoAction::Blocked) {
        report.after = before_snap;
        return report;
    }
    if work.is_empty() {
        report.action = RepoAction::Skipped;
        report.after = before_snap;
        report.detail = Some("no matching branch".to_string());
        return report;
    }
    if opts.dry_run {
        report.action = RepoAction::Planned;
        report.after = before_snap;
        report.detail = Some(format_dry_run_work(&work));
        return report;
    }

    let mut renamed_desc = Vec::new();
    for item in work {
        match item {
            PairWork::LocalAndMaybeRemote {
                old_name,
                new_name,
                push_target: planned_push_target,
            } => {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo.config.name.clone(),
                    phase: format!("renaming {old_name} -> {new_name}"),
                });
                let mut verified_remote_pair = None;
                if let Some(push_target) = planned_push_target {
                    match preflight_fresh_remote_rename(
                        &ctx,
                        &push_target,
                        old_name,
                        new_name,
                        &mut report,
                    ) {
                        Ok(Some((l_oid, r_oid))) => {
                            verified_remote_pair = Some((l_oid, r_oid, push_target));
                        }
                        Ok(None) => {}
                        Err(()) => break,
                    }
                }
                if let Err(err) = git_repo.rename_branch(old_name, new_name) {
                    report.action = RepoAction::Failed;
                    if let Some(raw) = raw_from_git_error("branch-rename", &err) {
                        report.raw_outputs.push(raw);
                    }
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
                    break;
                }
                if let Some((l_oid, r_oid, push_target)) = verified_remote_pair
                    && !complete_fresh_remote_rename(
                        &ctx,
                        &push_target,
                        old_name,
                        new_name,
                        &l_oid,
                        &r_oid,
                        &mut report,
                    )
                {
                    break;
                }
                renamed_desc.push(format!("{old_name} -> {new_name}"));
            }
            PairWork::RetryRemotePublish {
                old_name,
                new_name,
                local_new_oid,
                remote_old_oid,
                push_target,
            } => {
                sink.emit(CoreEvent::RepoProgress {
                    repo: repo.config.name.clone(),
                    phase: format!("publishing rename {old_name} -> {new_name}"),
                });
                if !ensure_remote_old_is_ancestor_of_local(
                    &ctx,
                    push_target.same_as_fetch,
                    old_name,
                    new_name,
                    &remote_old_oid,
                    &local_new_oid,
                    &mut report,
                ) {
                    break;
                }
                let push_err_prefix = format!(
                    "failed to publish `{new_name}` to `{}` (kept remote `{old_name}` intact)",
                    repo.remote
                );
                if !publish_renamed_branch_and_delete_old(
                    &ctx,
                    &push_target,
                    old_name,
                    new_name,
                    &local_new_oid,
                    &remote_old_oid,
                    &push_err_prefix,
                    &mut report,
                ) {
                    break;
                }
                renamed_desc.push(format!("{old_name} -> {new_name}"));
            }
        }
    }

    if !matches!(report.action, RepoAction::Failed | RepoAction::Blocked) {
        report.action = RepoAction::Renamed;
        report.detail = Some(renamed_desc.join(", "));
    }
    report.after = repo_status_clean_mogit(&git_repo, workspace_root)
        .ok()
        .map(|st| RepoSnap::from_worktree_status(&st))
        .or(before_snap);
    report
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
