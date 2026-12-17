use super::classify::split_at_double_dash;
use super::execute::populate_failed_passthrough_report;
use super::validate::validate_output_utf8;
use super::{
    InspectedGitCommand, PassthroughOptions, PreRepoObservation, ValidatedPassthroughRepo,
};
use crate::ops::repo_status_clean_mogit;
use crate::report::{
    Issue, IssueCode, PushStatus, RawCommandOutput, RepoAction, RepoReport, RepoSnap,
};
use mogit_git::{
    DEFAULT_LOCAL_TIMEOUT, ExecutionMode, GitCmd, GitError, GitInvocation, GitOutput, GitRepo,
    GitRunner,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

fn list_remote_tracking_refs<R: GitRunner>(
    git_repo: &GitRepo<R>,
) -> Option<BTreeMap<String, String>> {
    let inv = GitInvocation {
        cwd: git_repo.toplevel().to_path_buf(),
        args: GitCmd::new("for-each-ref")
            .flag("--format=%(refname:short)\t%(objectname)")
            .arg("refs/remotes")
            .into_args(),
        envs: Vec::new(),
        stdin: None,
        mode: ExecutionMode::Captured {
            timeout: DEFAULT_LOCAL_TIMEOUT,
        },
    };
    let out = git_repo.runner().run(&inv).ok()?;
    if out.exit_code != Some(0) {
        return None;
    }
    Some(
        out.stdout
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(r, oid)| (r.trim().to_string(), oid.trim().to_string()))
            .collect(),
    )
}

fn open_repo_snap<'a, R: GitRunner + ?Sized>(
    toplevel: &Path,
    workspace_root: &Path,
    runner: &'a R,
) -> Option<(GitRepo<&'a R>, RepoSnap)> {
    let git_repo = GitRepo::open(toplevel, runner).ok()?;
    let st = repo_status_clean_mogit(&git_repo, workspace_root).ok()?;
    let snap = RepoSnap::from_worktree_status(&st);
    Some((git_repo, snap))
}

/// Captures optional read-only pre-execution facts for adapted Git commands.
/// Never fails or blocks user command execution if a snapshot query fails.
pub fn capture_pre_observation<R: GitRunner + ?Sized>(
    vrepo: &ValidatedPassthroughRepo,
    workspace_root: &Path,
    inspected: &InspectedGitCommand,
    runner: &R,
) -> PreRepoObservation {
    if !inspected.is_adapted() || inspected.is_bare_status {
        return PreRepoObservation::default();
    }
    let sub = inspected.subcommand.as_deref();
    let Ok(git_repo) = GitRepo::open(&vrepo.toplevel, runner) else {
        return PreRepoObservation::default();
    };

    let before_snap = repo_status_clean_mogit(&git_repo, workspace_root)
        .ok()
        .map(|st| RepoSnap::from_worktree_status(&st));
    let before_head_oid = git_repo.read_head_oid_direct();
    let raw_head_contents = vrepo
        .git_dir
        .as_ref()
        .and_then(|gd| std::fs::read_to_string(gd.join("HEAD")).ok());
    let remote_refs = (sub == Some("fetch"))
        .then(|| list_remote_tracking_refs(&git_repo))
        .flatten();
    let upstream_oid = (sub == Some("push"))
        .then(|| {
            before_snap
                .as_ref()?
                .upstream
                .as_deref()
                .and_then(|up| git_repo.resolve_commit(&format!("refs/remotes/{up}")).ok())
        })
        .flatten();

    PreRepoObservation {
        before_snap,
        before_head_oid,
        raw_head_contents,
        remote_refs,
        upstream_oid,
    }
}

fn is_checkout_path_restore(
    sub_args: &[OsString],
    pre: &PreRepoObservation,
    raw_head_after: Option<&str>,
    after_snap: Option<&RepoSnap>,
) -> bool {
    let (opts_before_dd, paths_after_dd) = split_at_double_dash(sub_args);
    if paths_after_dd.is_some_and(|paths| !paths.is_empty()) {
        return true;
    }
    if opts_before_dd.iter().filter_map(|t| t.to_str()).any(|s| {
        matches!(s, "-p" | "--patch" | "--ours" | "--theirs")
            || s.starts_with("--conflict=")
            || s.starts_with("--pathspec-from-file")
    }) {
        return true;
    }
    if opts_before_dd.iter().any(|a| {
        matches!(
            a.to_str(),
            Some("-b" | "-B" | "--orphan" | "-d" | "--detach")
        )
    }) {
        return false;
    }
    if pre.raw_head_contents.is_some()
        && raw_head_after.is_some()
        && pre.raw_head_contents.as_deref() != raw_head_after
    {
        return false;
    }
    let current_branch = after_snap
        .and_then(|s| s.branch.as_deref())
        .or_else(|| pre.before_snap.as_ref().and_then(|s| s.branch.as_deref()));
    let positionals: Vec<&str> = opts_before_dd
        .iter()
        .filter_map(|a| a.to_str())
        .filter(|s| !s.starts_with('-') || *s == "-")
        .collect();
    !(positionals.len() == 1 && (positionals[0] == "-" || Some(positionals[0]) == current_branch))
}

/// Converts a single repository's completed `GitOutput` (or `GitError`) plus optional read-only
/// pre/post observations into a `RepoReport`. Never re-runs write commands.
pub fn finalize_repo_passthrough<R: GitRunner + ?Sized>(
    vrepo: &ValidatedPassthroughRepo,
    workspace_root: &Path,
    opts: &PassthroughOptions,
    inspected: &InspectedGitCommand,
    pre: PreRepoObservation,
    run_res: Result<GitOutput, GitError>,
    runner: &R,
) -> RepoReport {
    let mut report = RepoReport::new(
        vrepo.selected.config.name.clone(),
        vrepo.toplevel.clone(),
        vrepo.selected.effective_push_tier,
        RepoAction::Ok,
    );
    report.before = pre.before_snap.clone();

    let out = match run_res {
        Ok(out) => out,
        Err(err) => {
            report.action = RepoAction::Failed;
            if let Some(raw) = crate::ops::raw_from_git_error(&inspected.command_label, &err) {
                report.raw_outputs.push(raw);
            }
            report
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            return report;
        }
    };

    let Some((exact_stdout, exact_stderr)) = validate_output_utf8(
        &mut report,
        &vrepo.selected.config.name,
        inspected,
        opts.strict_utf8_output,
        &out,
    ) else {
        return report;
    };

    report.raw_outputs.push(RawCommandOutput {
        label: inspected.command_label.clone(),
        command: out.command_display.clone(),
        exit_code: out.exit_code,
        stdout: exact_stdout.clone(),
        stderr: exact_stderr.clone(),
    });

    let sub = inspected.subcommand.as_deref();
    let sub_args: &[OsString] = match inspected.subcommand_idx {
        Some(sc_idx) if sc_idx < opts.args.len() => &opts.args[sc_idx + 1..],
        _ => &[],
    };
    let (opts_before_dd, _) = split_at_double_dash(sub_args);
    let has_cmd_dry_run = opts_before_dd
        .iter()
        .any(|a| matches!(a.to_str(), Some("--dry-run" | "-n")));

    if out.exit_code != Some(0) {
        populate_failed_passthrough_report(
            &mut report,
            vrepo,
            workspace_root,
            opts,
            &pre,
            sub,
            sub_args,
            &out,
            &exact_stdout,
            &exact_stderr,
            runner,
        );
        return report;
    }

    if inspected.has_help_or_version {
        return report;
    }
    if inspected.is_bare_status {
        if let Some((_gr, snap)) = open_repo_snap(&vrepo.toplevel, workspace_root, runner) {
            report.before = Some(snap.clone());
            report.after = Some(snap);
        }
        return report;
    }

    apply_succeeded_adapter(
        &mut report,
        vrepo,
        workspace_root,
        sub,
        sub_args,
        opts_before_dd,
        has_cmd_dry_run,
        &pre,
        runner,
    );
    report
}

fn detached_detail(snap: &RepoSnap) -> Option<String> {
    if snap.detached
        && let Some(oid) = &snap.oid
    {
        let short: String = oid.chars().take(7).collect();
        return Some(format!("(detached at {short})"));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn apply_succeeded_adapter<R: GitRunner + ?Sized>(
    report: &mut RepoReport,
    vrepo: &ValidatedPassthroughRepo,
    workspace_root: &Path,
    sub: Option<&str>,
    sub_args: &[OsString],
    opts_before_dd: &[OsString],
    has_cmd_dry_run: bool,
    pre: &PreRepoObservation,
    runner: &R,
) {
    match sub {
        Some("switch") => {
            if let Some((_gr, snap)) = open_repo_snap(&vrepo.toplevel, workspace_root, runner) {
                report.detail = detached_detail(&snap);
                report.after = Some(snap);
            }
            report.action = RepoAction::Switched;
        }
        Some("checkout") => {
            let raw_head_after = vrepo
                .git_dir
                .as_ref()
                .and_then(|gd| std::fs::read_to_string(gd.join("HEAD")).ok());
            if let Some((_gr, snap)) = open_repo_snap(&vrepo.toplevel, workspace_root, runner) {
                report.after = Some(snap);
            }
            if is_checkout_path_restore(
                sub_args,
                pre,
                raw_head_after.as_deref(),
                report.after.as_ref(),
            ) {
                report.action = RepoAction::Ok;
                report.detail = Some("restored paths".to_string());
            } else {
                report.detail = report.after.as_ref().and_then(detached_detail);
                report.action = RepoAction::Switched;
            }
        }
        Some("fetch") if !has_cmd_dry_run => {
            report.action = RepoAction::Fetched;
            if let Some((git_repo, snap)) = open_repo_snap(&vrepo.toplevel, workspace_root, runner)
            {
                if let (Some(before_refs), Some(after_refs)) =
                    (&pre.remote_refs, list_remote_tracking_refs(&git_repo))
                {
                    let changed = after_refs
                        .iter()
                        .filter(|(k, v)| before_refs.get(*k) != Some(*v))
                        .count()
                        + before_refs
                            .keys()
                            .filter(|k| !after_refs.contains_key(*k))
                            .count();
                    if changed > 0 {
                        let word = if changed == 1 { "ref" } else { "refs" };
                        report.detail = Some(format!("({changed} {word} updated)"));
                    }
                }
                report.after = Some(snap);
            }
        }
        Some("add") if !has_cmd_dry_run => {
            if let Ok(git_repo) = GitRepo::open(&vrepo.toplevel, runner)
                && let Ok(st) = repo_status_clean_mogit(&git_repo, workspace_root)
            {
                let staged_n = st.staged_files.len();
                report.changed_files = st.staged_files.clone();
                report.after = Some(RepoSnap::from_worktree_status(&st));
                let word = if staged_n == 1 { "file" } else { "files" };
                report.detail = Some(format!("staged ({staged_n} {word})"));
            }
        }
        Some("commit")
            if !has_cmd_dry_run
                && !opts_before_dd.iter().any(|a| {
                    matches!(a.to_str(), Some("--short" | "--porcelain" | "--status"))
                        || a.to_str().is_some_and(|s| s.starts_with("--porcelain="))
                }) =>
        {
            if let Some((git_repo, snap)) = open_repo_snap(&vrepo.toplevel, workspace_root, runner)
            {
                if let Some(new_oid) = git_repo.read_head_oid_direct()
                    && Some(&new_oid) != pre.before_head_oid.as_ref()
                {
                    report.action = RepoAction::Committed;
                    report.prev_target_oid = pre.before_head_oid.as_ref().map(ToString::to_string);
                    report.new_target_oid = Some(new_oid.to_string());
                    let parent = git_repo
                        .commit_parents(new_oid.as_str())
                        .ok()
                        .and_then(|p| p.into_iter().next());
                    if let Ok((stat, files)) =
                        git_repo.commit_diff_numstat(&new_oid, parent.as_ref())
                    {
                        let n = files.len();
                        report.diff_stat = Some(stat);
                        report.changed_files = files;
                        report.detail =
                            Some(format!("{n} {}", if n == 1 { "file" } else { "files" }));
                    }
                }
                report.after = Some(snap);
            }
        }
        Some("merge" | "pull") if !has_cmd_dry_run => {
            if let Some((git_repo, snap)) = open_repo_snap(&vrepo.toplevel, workspace_root, runner)
            {
                if let Some(new_oid) = git_repo.read_head_oid_direct()
                    && Some(&new_oid) != pre.before_head_oid.as_ref()
                {
                    report.action = RepoAction::Merged;
                    report.prev_target_oid = pre.before_head_oid.as_ref().map(ToString::to_string);
                    report.new_target_oid = Some(new_oid.to_string());
                    report.merge_parents_count = git_repo
                        .commit_parents(new_oid.as_str())
                        .ok()
                        .map(|p| p.len());
                    if let Ok((stat, files)) =
                        git_repo.commit_diff_numstat(&new_oid, pre.before_head_oid.as_ref())
                    {
                        report.diff_stat = Some(stat);
                        report.changed_files = files;
                    }
                }
                report.after = Some(snap);
            }
        }
        Some("push") if !has_cmd_dry_run => {
            report.action = RepoAction::Pushed;
            report.push_status = PushStatus::Pushed;
            if let Some((git_repo, after_snap)) =
                open_repo_snap(&vrepo.toplevel, workspace_root, runner)
            {
                let pos_n = opts_before_dd
                    .iter()
                    .filter(|a| a.to_str().is_none_or(|s| !s.starts_with('-')))
                    .count();
                if pos_n <= 1
                    && let Some(up) = after_snap.upstream.as_deref()
                    && let Ok(after_up_oid) = git_repo.resolve_commit(&format!("refs/remotes/{up}"))
                    && let Some(before_up_oid) = &pre.upstream_oid
                {
                    if &after_up_oid != before_up_oid {
                        report.prev_target_oid = Some(before_up_oid.to_string());
                        report.new_target_oid = Some(after_up_oid.to_string());
                    } else {
                        report.detail = Some("everything up-to-date".to_string());
                    }
                }
                report.after = Some(after_snap);
            }
        }
        _ => {}
    }
}
