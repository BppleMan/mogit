use super::ledger::{
    PairWork, PendingRemoteRename, PendingRenameLedger, check_pending_ledger_preconditions,
    classify_pending_remote_state,
};
use crate::ops::raw_from_git_error;
use crate::remote_url::{ResolvedPushTarget, redact_url_credentials, resolve_single_push_target};
use crate::report::{Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport};
use crate::topology::SelectedRepo;
use mogit_git::{GitError, GitRepo, GitRunner, Oid, PushOpts};
use std::collections::HashSet;
use std::path::Path;

pub(super) struct RepoRenameCtx<'a, R: GitRunner> {
    pub git_repo: &'a GitRepo<R>,
    pub repo: &'a SelectedRepo,
    pub workspace_root: &'a Path,
    pub ledger: &'a PendingRenameLedger,
}

pub(super) fn resolve_rename_push_target<R: GitRunner>(
    git_repo: &GitRepo<R>,
    repo_path: &Path,
    remote: &str,
) -> Result<ResolvedPushTarget, (RepoAction, Issue)> {
    resolve_single_push_target(git_repo, repo_path, remote, "`--delete-remote`")
}

fn push_redacted_raw(raw_outputs: &mut Vec<RawCommandOutput>, label: &str, err: &GitError) {
    if let Some(mut raw) = raw_from_git_error(label, err) {
        raw.command = redact_url_credentials(&raw.command);
        raw.stdout = redact_url_credentials(&raw.stdout);
        raw.stderr = redact_url_credentials(&raw.stderr);
        raw_outputs.push(raw);
    }
}

fn fail_cmd(report: &mut RepoReport, message: String) {
    report.action = RepoAction::Failed;
    report
        .issues
        .push(Issue::error(IssueCode::CommandFailed, message));
}

fn block_diverged(report: &mut RepoReport, message: String) {
    report.action = RepoAction::Blocked;
    report
        .issues
        .push(Issue::error(IssueCode::TargetDivergedFromRemote, message));
}

fn resolve_local_branch_or_fail<R: GitRunner>(
    git_repo: &GitRepo<R>,
    branch: &str,
    report: &mut RepoReport,
) -> Result<Oid, ()> {
    git_repo
        .resolve_commit(&format!("refs/heads/{branch}"))
        .map_err(|err| {
            if let Some(raw) = raw_from_git_error("rev-parse", &err) {
                report.raw_outputs.push(raw);
            }
            fail_cmd(report, err.to_string());
        })
}

fn ls_remote_or_fail<R: GitRunner>(
    git_repo: &GitRepo<R>,
    push_url: &str,
    branch: &str,
    err_prefix: &str,
    report: &mut RepoReport,
) -> Result<Option<Oid>, ()> {
    git_repo.ls_remote_head(push_url, branch).map_err(|err| {
        push_redacted_raw(&mut report.raw_outputs, "ls-remote", &err);
        fail_cmd(
            report,
            format!("{err_prefix}: {}", redact_url_credentials(&err.to_string())),
        );
    })
}

fn verify_push_target_unchanged<R: GitRunner>(
    ctx: &RepoRenameCtx<'_, R>,
    expected_id: &str,
    drift_msg: String,
    report: &mut RepoReport,
) -> bool {
    match resolve_rename_push_target(ctx.git_repo, &ctx.repo.abs_path, &ctx.repo.remote) {
        Ok(t) if t.push_target_id == expected_id => true,
        Ok(_) => {
            block_diverged(report, drift_msg);
            false
        }
        Err((action, issue)) => {
            report.action = action;
            report.issues.push(issue);
            false
        }
    }
}

pub(super) fn ensure_remote_old_is_ancestor_of_local<R: GitRunner>(
    ctx: &RepoRenameCtx<'_, R>,
    same_as_fetch: bool,
    old_name: &str,
    local_branch_label: &str,
    remote_old_oid: &Oid,
    local_oid: &Oid,
    report: &mut RepoReport,
) -> bool {
    let git_repo = ctx.git_repo;
    let remote = ctx.repo.remote.as_str();
    if !git_repo.commit_exists(remote_old_oid)
        && same_as_fetch
        && let Err(err) = git_repo.fetch_remote(remote, false)
    {
        push_redacted_raw(&mut report.raw_outputs, "fetch", &err);
        fail_cmd(
            report,
            format!(
                "failed to fetch `{remote}` before deleting `{old_name}`: {}",
                redact_url_credentials(&err.to_string())
            ),
        );
        return false;
    }
    if !git_repo.commit_exists(remote_old_oid) {
        block_diverged(
            report,
            format!(
                "refusing to delete remote `{remote}/{old_name}` ({}): push destination commit is not present in local `{local_branch_label}` ({})",
                remote_old_oid.short(),
                local_oid.short()
            ),
        );
        return false;
    }
    match git_repo.is_ancestor(remote_old_oid, local_oid) {
        Ok(true) => true,
        Ok(false) => {
            block_diverged(
                report,
                format!(
                    "refusing to delete remote `{remote}/{old_name}` ({}): remote contains commits not in local `{local_branch_label}` ({})",
                    remote_old_oid.short(),
                    local_oid.short()
                ),
            );
            false
        }
        Err(err) => {
            if let Some(raw) = raw_from_git_error("merge-base", &err) {
                report.raw_outputs.push(raw);
            }
            fail_cmd(report, err.to_string());
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_retry_from_ledger<'a, R: GitRunner>(
    ctx: &RepoRenameCtx<'_, R>,
    pending: &PendingRemoteRename,
    local_set: &HashSet<&str>,
    has_remote: bool,
    dry_run: bool,
    old_name: &'a str,
    new_name: &'a str,
    report: &mut RepoReport,
) -> Result<Option<PairWork<'a>>, ()> {
    let (git_repo, repo, workspace_root, ledger) =
        (ctx.git_repo, ctx.repo, ctx.workspace_root, ctx.ledger);
    if !has_remote {
        block_diverged(
            report,
            format!(
                "refusing to resume pending remote rename `{old_name} -> {new_name}`: remote `{}` is no longer configured",
                repo.remote
            ),
        );
        return Err(());
    }

    let push_target = resolve_rename_push_target(git_repo, &repo.abs_path, &repo.remote).map_err(
        |(action, issue)| {
            report.action = action;
            report.issues.push(issue);
        },
    )?;

    if !check_pending_ledger_preconditions(
        pending,
        &repo.remote,
        &push_target.push_target_id,
        local_set,
        old_name,
        new_name,
        report,
    ) {
        return Err(());
    }

    let l_new_oid = resolve_local_branch_or_fail(git_repo, new_name, report)?;

    if l_new_oid.as_str() != pending.expected_local_new_oid {
        block_diverged(
            report,
            format!(
                "refusing to resume remote rename `{old_name} -> {new_name}`: local `{new_name}` moved from {} to {}",
                &pending.expected_local_new_oid[..pending.expected_local_new_oid.len().min(7)],
                l_new_oid.short()
            ),
        );
        return Err(());
    }

    let r_old_opt = ls_remote_or_fail(
        git_repo,
        &push_target.push_url,
        old_name,
        &format!(
            "failed to verify push destination `{}/{old_name}` before delete",
            repo.remote
        ),
        report,
    )?;
    let r_new_opt = ls_remote_or_fail(
        git_repo,
        &push_target.push_url,
        new_name,
        &format!(
            "failed to verify push destination `{}/{new_name}` before publish",
            repo.remote
        ),
        report,
    )?;

    match classify_pending_remote_state(
        pending,
        &repo.remote,
        old_name,
        new_name,
        &l_new_oid,
        r_old_opt,
        r_new_opt.as_ref(),
        report,
    )? {
        Some(remote_old_oid) => Ok(Some(PairWork::RetryRemotePublish {
            old_name,
            new_name,
            local_new_oid: l_new_oid,
            remote_old_oid,
            push_target,
        })),
        None => {
            if !dry_run {
                let _ = ledger.clear(
                    workspace_root,
                    &repo.config.name,
                    &repo.remote,
                    old_name,
                    new_name,
                );
            }
            Ok(None)
        }
    }
}

pub(super) fn preflight_fresh_remote_rename<R: GitRunner>(
    ctx: &RepoRenameCtx<'_, R>,
    push_target: &ResolvedPushTarget,
    old_name: &str,
    new_name: &str,
    report: &mut RepoReport,
) -> Result<Option<(Oid, Oid)>, ()> {
    let git_repo = ctx.git_repo;
    let remote = ctx.repo.remote.as_str();
    let l_oid = resolve_local_branch_or_fail(git_repo, old_name, report)?;

    let Some(remote_old_oid) = ls_remote_or_fail(
        git_repo,
        &push_target.push_url,
        old_name,
        &format!("failed to verify push destination `{remote}/{old_name}` before delete"),
        report,
    )?
    else {
        return Ok(None);
    };

    if !ensure_remote_old_is_ancestor_of_local(
        ctx,
        push_target.same_as_fetch,
        old_name,
        old_name,
        &remote_old_oid,
        &l_oid,
        report,
    ) {
        return Err(());
    }

    if let Some(r_new_oid) = ls_remote_or_fail(
        git_repo,
        &push_target.push_url,
        new_name,
        &format!("failed to verify push destination `{remote}/{new_name}` before rename"),
        report,
    )? && r_new_oid != l_oid
    {
        block_diverged(
            report,
            format!(
                "refusing to rename `{old_name} -> {new_name}`: push destination `{remote}/{new_name}` already exists at {} (local `{old_name}` is {})",
                r_new_oid.short(),
                l_oid.short()
            ),
        );
        return Err(());
    }
    Ok(Some((l_oid, remote_old_oid)))
}

/// Completes remote rename after a fresh local `git branch -m <old_name> <new_name>` by persisting
/// the pending ledger entry, re-verifying `push_target_id` post-branch-rename (`includeIf.onbranch`),
/// and calling [`publish_renamed_branch_and_delete_old`].
pub(super) fn complete_fresh_remote_rename<R: GitRunner>(
    ctx: &RepoRenameCtx<'_, R>,
    push_target: &ResolvedPushTarget,
    old_name: &str,
    new_name: &str,
    local_old_oid: &Oid,
    remote_old_oid: &Oid,
    report: &mut RepoReport,
) -> bool {
    let (repo, workspace_root, ledger) = (ctx.repo, ctx.workspace_root, ctx.ledger);
    if let Err(err) = ledger.record(
        workspace_root,
        PendingRemoteRename {
            repo_name: repo.config.name.clone(),
            remote: repo.remote.clone(),
            push_target_id: push_target.push_target_id.clone(),
            old_branch: old_name.to_string(),
            new_branch: new_name.to_string(),
            expected_local_new_oid: local_old_oid.to_string(),
            expected_remote_old_oid: remote_old_oid.to_string(),
        },
    ) {
        fail_cmd(
            report,
            format!("failed to persist pending remote rename ledger: {err}"),
        );
        return false;
    }

    if !verify_push_target_unchanged(
        ctx,
        &push_target.push_target_id,
        format!(
            "refusing to publish or delete remote `{}/{old_name}`: effective push destination for `{}` changed after renaming branch to `{new_name}`",
            repo.remote, repo.remote
        ),
        report,
    ) {
        return false;
    }

    let push_err_prefix = format!(
        "local branch renamed to `{new_name}`, but failed to push `{new_name}` to `{}` (kept remote `{old_name}` intact)",
        repo.remote
    );
    publish_renamed_branch_and_delete_old(
        ctx,
        push_target,
        old_name,
        new_name,
        local_old_oid,
        remote_old_oid,
        &push_err_prefix,
        report,
    )
}

/// Shared remote rename completion sequence used by BOTH fresh `LocalAndMaybeRemote` and
/// ledger-backed `RetryRemotePublish` (publish -> `ls-remote` verify -> upstream -> `push_target_id`
/// re-check -> `--force-with-lease` delete -> ledger clear).
#[allow(clippy::too_many_arguments)]
pub(super) fn publish_renamed_branch_and_delete_old<R: GitRunner>(
    ctx: &RepoRenameCtx<'_, R>,
    push_target: &ResolvedPushTarget,
    old_name: &str,
    new_name: &str,
    local_new_oid: &Oid,
    remote_old_oid: &Oid,
    push_failure_prefix: &str,
    report: &mut RepoReport,
) -> bool {
    let (git_repo, repo, workspace_root, ledger) =
        (ctx.git_repo, ctx.repo, ctx.workspace_root, ctx.ledger);
    if let Err(err) = git_repo.push(PushOpts {
        remote: repo.remote.clone(),
        refspec: format!("{local_new_oid}:refs/heads/{new_name}"),
        set_upstream: false,
        dry_run: false,
        force_with_lease: false,
    }) {
        push_redacted_raw(&mut report.raw_outputs, "push-renamed", &err);
        fail_cmd(
            report,
            format!(
                "{push_failure_prefix}: {}",
                redact_url_credentials(&err.to_string())
            ),
        );
        return false;
    }

    match ls_remote_or_fail(
        git_repo,
        &push_target.push_url,
        new_name,
        &format!(
            "refusing to delete remote `{}/{old_name}`: failed to confirm `{new_name}` on push destination",
            repo.remote
        ),
        report,
    ) {
        Ok(Some(verified_oid)) if &verified_oid == local_new_oid => {}
        Ok(other) => {
            fail_cmd(
                report,
                format!(
                    "refusing to delete remote `{}/{old_name}`: push destination `{new_name}` is {} instead of expected {}",
                    repo.remote,
                    other.as_ref().map_or("(missing)", Oid::short),
                    local_new_oid.short()
                ),
            );
            return false;
        }
        Err(()) => return false,
    }

    let _ = git_repo.set_branch_upstream(new_name, &format!("{}/{new_name}", repo.remote));

    if !verify_push_target_unchanged(
        ctx,
        &push_target.push_target_id,
        format!(
            "refusing to delete remote `{}/{old_name}`: effective push destination for `{}` changed before delete",
            repo.remote, repo.remote
        ),
        report,
    ) {
        return false;
    }

    if let Err(err) =
        git_repo.delete_remote_branch_with_lease(&repo.remote, old_name, remote_old_oid)
    {
        push_redacted_raw(&mut report.raw_outputs, "delete-remote", &err);
        fail_cmd(
            report,
            format!(
                "pushed `{new_name}`, but failed to delete remote `{}/{old_name}`: {}",
                repo.remote,
                redact_url_credentials(&err.to_string())
            ),
        );
        return false;
    }

    if let Err(err) = ledger.clear(
        workspace_root,
        &repo.config.name,
        &repo.remote,
        old_name,
        new_name,
    ) {
        report.issues.push(Issue::warning(
            IssueCode::CommandFailed,
            format!("remote rename succeeded, but failed to clear pending rename ledger: {err}"),
        ));
    }

    true
}
