use super::adapt::{capture_pre_observation, finalize_repo_passthrough};
use super::validate::retired_subcommand_hint;
use super::{
    InspectedGitCommand, PassthroughOptions, PreRepoObservation, PreparedPassthrough,
    ValidatedPassthroughRepo,
};
use crate::CoreError;
use crate::checkpoint::has_active_resumable_run;
use crate::concurrency::parallel_map;
use crate::ops::{emit_workspace_ready, finish_report, generate_run_id, repo_status_clean_mogit};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{
    ExecutionReport, Issue, IssueCode, IssueSeverity, OverallStatus, PushStatus, RepoAction,
    RepoReport, RepoSnap,
};
use crate::topology::SelectedRepo;
use mogit_git::{
    DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, ExecutionMode, GitError, GitInvocation,
    GitOutput, GitRepo, GitRunner, InProgressOp, is_interrupted, with_interrupt_cleanup,
};
use std::ffi::OsString;
use std::path::Path;

pub fn build_passthrough_invocation(
    toplevel: &Path,
    opts: &PassthroughOptions,
    inspected: &InspectedGitCommand,
    interactive: bool,
) -> GitInvocation {
    let mut envs = Vec::new();
    if inspected.subcommand.as_deref() == Some("status") {
        envs.push((OsString::from("GIT_OPTIONAL_LOCKS"), OsString::from("0")));
    }
    let timeout = if inspected.is_network_command {
        DEFAULT_NETWORK_TIMEOUT
    } else {
        DEFAULT_LOCAL_TIMEOUT
    };
    let mode = if interactive {
        ExecutionMode::Interactive
    } else {
        ExecutionMode::PassthroughCaptured { timeout }
    };
    GitInvocation {
        cwd: toplevel.to_path_buf(),
        args: opts.args.clone(),
        envs,
        stdin: if interactive {
            None
        } else {
            opts.stdin_bytes.clone()
        },
        mode,
    }
}

pub fn derive_passthrough_overall(repos: &[RepoReport]) -> (OverallStatus, u8) {
    if is_interrupted() {
        return (OverallStatus::Failed, 130);
    }
    if repos.iter().any(|r| r.action == RepoAction::Failed) {
        (OverallStatus::Failed, 1)
    } else {
        (OverallStatus::Succeeded, 0)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn populate_failed_passthrough_report<R: GitRunner + ?Sized>(
    report: &mut RepoReport,
    vrepo: &ValidatedPassthroughRepo,
    workspace_root: &Path,
    opts: &PassthroughOptions,
    pre: &PreRepoObservation,
    sub: Option<&str>,
    sub_args: &[OsString],
    out: &GitOutput,
    exact_stdout: &str,
    exact_stderr: &str,
    runner: &R,
) {
    report.action = RepoAction::Failed;
    let mut issue_code = IssueCode::CommandFailed;

    if !is_interrupted()
        && let Ok(git_repo) = GitRepo::open(&vrepo.toplevel, runner)
    {
        if let Ok(st) =
            with_interrupt_cleanup(|| repo_status_clean_mogit(&git_repo, workspace_root))
        {
            if !st.unmerged_files.is_empty() {
                report.conflict_files = st.unmerged_files.clone();
            }
            match st.in_progress {
                Some(InProgressOp::Merging) if matches!(sub, Some("merge" | "pull")) => {
                    issue_code = IssueCode::MergeConflict;
                }
                Some(InProgressOp::Rebasing) if matches!(sub, Some("rebase" | "pull")) => {
                    issue_code = IssueCode::RebaseConflict;
                }
                _ => {}
            }
            report.after = Some(RepoSnap::from_worktree_status(&st));
        }
        if sub == Some("commit") {
            let after_head = git_repo.read_head_oid_direct();
            if after_head.is_some() && after_head != pre.before_head_oid {
                report.prev_target_oid = pre.before_head_oid.as_ref().map(ToString::to_string);
                report.new_target_oid = after_head.as_ref().map(ToString::to_string);
            }
        }
    }

    if sub == Some("push") {
        report.push_status = PushStatus::Failed;
        let lower = exact_stderr.to_ascii_lowercase();
        if lower.contains("non-fast-forward")
            || lower.contains("fetch first")
            || exact_stderr.contains("非快进")
            || exact_stderr.contains("先获取")
        {
            issue_code = IssueCode::NonFastForward;
        }
    }

    let status = out.exit_code.map_or_else(
        || "terminated by signal".to_string(),
        |c| format!("exit {c}"),
    );
    let detail = if !exact_stderr.trim().is_empty() {
        exact_stderr.trim()
    } else {
        exact_stdout.trim()
    };
    let msg = if detail.is_empty() {
        format!("`{}` failed ({status})", out.command_display)
    } else {
        format!("`{}` failed ({status}): {detail}", out.command_display)
    };

    report.issues.push(Issue::error(issue_code, msg));
    if let Some(hint) = retired_subcommand_hint(
        &vrepo.toplevel,
        sub,
        sub_args,
        opts.escaped_via_double_dash,
        out.exit_code,
        exact_stderr,
        runner,
    ) {
        report.issues.push(hint);
    }
}

fn collect_passthrough_top_issues(
    workspace_root: &Path,
    inspected: &InspectedGitCommand,
    repo_reports: &[RepoReport],
) -> Vec<Issue> {
    let mut top_issues = Vec::new();
    if inspected.is_bare_status
        && let Ok(Some(paused_run_id)) = has_active_resumable_run(workspace_root)
    {
        top_issues.push(Issue::warning(
            IssueCode::WorkspaceLocked,
            format!(
                "Last run ({paused_run_id}) is paused. Run: mogit deploy --resume --run-id {paused_run_id} (or mogit deploy --abort --run-id {paused_run_id})"
            ),
        ));
    }
    for r in repo_reports {
        for iss in &r.issues {
            if iss.severity == IssueSeverity::Info
                && !top_issues
                    .iter()
                    .any(|existing| existing.message == iss.message)
            {
                top_issues.push(iss.clone());
            }
        }
    }
    top_issues
}

/// Wraps an already-captured single-repository `GitOutput` (or `GitError`) into a complete
/// [`ExecutionReport`] and emits [`CoreEvent::RunStarted`], [`CoreEvent::RepoFinished`], and
/// [`CoreEvent::RunFinished`] through `sink` without re-running the Git subprocess.
pub fn complete_single_repo_passthrough<R: GitRunner + ?Sized>(
    prepared: &PreparedPassthrough,
    opts: &PassthroughOptions,
    pre: PreRepoObservation,
    run_res: Result<GitOutput, GitError>,
    runner: &R,
    sink: &dyn EventSink,
) -> ExecutionReport {
    debug_assert_eq!(prepared.repos.len(), 1);
    let run_id = generate_run_id();
    sink.emit(CoreEvent::RunStarted {
        command: prepared.inspected.command_label.clone(),
        run_id: run_id.clone(),
        total_repos: prepared.repos.len(),
    });

    let repo_report = finalize_repo_passthrough(
        &prepared.repos[0],
        &prepared.loaded.workspace_root,
        opts,
        &prepared.inspected,
        pre,
        run_res,
        runner,
    );
    sink.emit(CoreEvent::RepoFinished(Box::new(repo_report.clone())));

    let repo_reports = vec![repo_report];
    let outcome = derive_passthrough_overall(&repo_reports);
    let top_issues = collect_passthrough_top_issues(
        &prepared.loaded.workspace_root,
        &prepared.inspected,
        &repo_reports,
    );

    finish_report(
        &prepared.inspected.command_label,
        run_id,
        prepared.ws_summary.clone(),
        repo_reports,
        top_issues,
        outcome,
        sink,
    )
}

/// Runs a prepared universal Git passthrough request across selected repositories in captured mode
/// with bounded concurrency, invoking the user's `git <args...>` at most once per repository with
/// unmodified `argv`.
pub fn execute_prepared_passthrough<R: GitRunner + ?Sized>(
    prepared: &PreparedPassthrough,
    opts: &PassthroughOptions,
    runner: &R,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    let run_id = generate_run_id();
    let selected_only: Vec<SelectedRepo> =
        prepared.repos.iter().map(|v| v.selected.clone()).collect();

    if !prepared.inspected.is_bare_status && !prepared.inspected.is_long_output {
        emit_workspace_ready(
            &selected_only,
            &prepared.loaded.workspace_root,
            prepared.loaded.config.policies.concurrency,
            runner,
            sink,
        );
    }

    sink.emit(CoreEvent::RunStarted {
        command: prepared.inspected.command_label.clone(),
        run_id: run_id.clone(),
        total_repos: prepared.repos.len(),
    });

    let repo_reports = parallel_map(
        &prepared.repos,
        prepared.loaded.config.policies.concurrency,
        |vrepo| {
            if is_interrupted() {
                let mut skipped = RepoReport::new(
                    vrepo.selected.config.name.clone(),
                    vrepo.toplevel.clone(),
                    vrepo.selected.effective_push_tier,
                    RepoAction::Skipped,
                );
                skipped.detail = Some("interrupted".to_string());
                sink.emit(CoreEvent::RepoFinished(Box::new(skipped.clone())));
                return skipped;
            }

            sink.emit(CoreEvent::RepoProgress {
                repo: vrepo.selected.config.name.clone(),
                phase: format!("git {}", prepared.inspected.command_label),
            });

            let pre = capture_pre_observation(
                vrepo,
                &prepared.loaded.workspace_root,
                &prepared.inspected,
                runner,
            );
            let inv =
                build_passthrough_invocation(&vrepo.toplevel, opts, &prepared.inspected, false);
            let run_res = runner.run(&inv);
            let report = finalize_repo_passthrough(
                vrepo,
                &prepared.loaded.workspace_root,
                opts,
                &prepared.inspected,
                pre,
                run_res,
                runner,
            );
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            report
        },
    );

    let outcome = derive_passthrough_overall(&repo_reports);
    let top_issues = collect_passthrough_top_issues(
        &prepared.loaded.workspace_root,
        &prepared.inspected,
        &repo_reports,
    );

    Ok(finish_report(
        &prepared.inspected.command_label,
        run_id,
        prepared.ws_summary.clone(),
        repo_reports,
        top_issues,
        outcome,
        sink,
    ))
}
