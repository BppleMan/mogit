use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config_with_mode;
use crate::lock::WorkspaceLock;
use crate::ops::{derive_overall_status, finish_report, generate_run_id, workspace_summary};
use crate::ports::{CoreEvent, EventSink, RepoInitialSnap};
use crate::report::{ExecutionReport, Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport};
use crate::topology::{RepoFilter, select_repos};
use mogit_git::{
    CapturedCommand, CapturedCommandError, CapturedTermination, EXEC_NON_INTERACTIVE_ENVS, GitRepo,
    ProcessGitRunner, is_interrupted, run_captured_command,
};
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub filter: RepoFilter,
    pub shell: bool,
    pub cmd: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub dry_run: bool,
}

/// Runs a command across selected repositories in deterministic repo order, capturing per-repo
/// exit code, stdout, and stderr. Exits with code `1` if any repository exits non-zero.
pub fn run_exec(
    start_dir: &Path,
    opts: &ExecOptions,
    sink: &dyn EventSink,
) -> Result<ExecutionReport, CoreError> {
    if opts.cmd.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "exec command must not be empty".to_string(),
        });
    }

    let loaded = load_workspace_config_with_mode(start_dir, opts.dry_run)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
    }

    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

    if sink.wants_workspace_ready() {
        sink.emit(CoreEvent::WorkspaceReady {
            repos: selected
                .iter()
                .map(|r| RepoInitialSnap {
                    name: r.config.name.clone(),
                    snap: None,
                })
                .collect(),
        });
    }

    sink.emit(CoreEvent::RunStarted {
        command: "exec".to_string(),
        run_id: run_id.clone(),
        total_repos: selected.len(),
    });

    let display_cmd = if opts.shell {
        format!("sh -c {}", opts.cmd.join(" "))
    } else {
        opts.cmd.join(" ")
    };

    let exec_envs: Vec<(OsString, OsString)> = EXEC_NON_INTERACTIVE_ENVS
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();

    let repo_reports = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
        let mut report = RepoReport::new(
            repo.config.name.clone(),
            repo.abs_path.clone(),
            repo.effective_push_tier,
            if opts.dry_run {
                RepoAction::Planned
            } else {
                RepoAction::Executed
            },
        );

        if let Err(err) = GitRepo::open(&repo.abs_path, ProcessGitRunner) {
            report.action = RepoAction::Failed;
            report
                .issues
                .push(Issue::error(IssueCode::CommandFailed, err.to_string()));
            sink.emit(CoreEvent::RepoBoardUpdated(Box::new(report.clone())));
            return report;
        }

        if opts.dry_run {
            report.detail = Some(format!("would execute `{display_cmd}`"));
            sink.emit(CoreEvent::RepoBoardUpdated(Box::new(report.clone())));
            return report;
        }

        if is_interrupted() {
            report.action = RepoAction::Skipped;
            report.detail = Some("interrupted".to_string());
            sink.emit(CoreEvent::RepoBoardUpdated(Box::new(report.clone())));
            return report;
        }

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("running `{display_cmd}`"),
        });

        let (program, args) = if opts.shell {
            (
                OsString::from("sh"),
                vec![OsString::from("-c"), OsString::from(opts.cmd.join(" "))],
            )
        } else {
            (
                OsString::from(&opts.cmd[0]),
                opts.cmd[1..].iter().map(OsString::from).collect(),
            )
        };

        let spec = CapturedCommand {
            program,
            args,
            cwd: repo.abs_path.clone(),
            envs: exec_envs.clone(),
            scrub_git_hook_envs: true,
            stdin: None,
            timeout: opts.timeout_secs.map(Duration::from_secs),
        };

        match run_captured_command(&spec) {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout_bytes).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr_bytes).into_owned();
                match out.termination {
                    CapturedTermination::ForceKilled => {
                        report.action = RepoAction::Failed;
                        let msg =
                            format!("command `{display_cmd}` force-killed by second interrupt");
                        report.detail = Some("killed by signal".to_string());
                        report.raw_outputs.push(RawCommandOutput {
                            label: "exec".to_string(),
                            command: display_cmd.clone(),
                            exit_code: None,
                            stdout,
                            stderr,
                        });
                        report
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, msg));
                    }
                    CapturedTermination::TimedOut => {
                        report.action = RepoAction::Failed;
                        let msg = format!(
                            "command `{display_cmd}` timed out after {}s",
                            opts.timeout_secs.unwrap_or(0)
                        );
                        report.detail = Some(msg.clone());
                        report.raw_outputs.push(RawCommandOutput {
                            label: "exec".to_string(),
                            command: display_cmd.clone(),
                            exit_code: None,
                            stdout,
                            stderr,
                        });
                        report
                            .issues
                            .push(Issue::error(IssueCode::CommandFailed, msg));
                    }
                    CapturedTermination::Exited(code) => {
                        report.raw_outputs.push(RawCommandOutput {
                            label: "exec".to_string(),
                            command: display_cmd.clone(),
                            exit_code: code,
                            stdout,
                            stderr: stderr.clone(),
                        });

                        if code == Some(0) {
                            report.action = RepoAction::Executed;
                            report.detail = None;
                        } else {
                            report.action = RepoAction::Failed;
                            let status_str = match code {
                                Some(c) => format!("exit {c}"),
                                None => "terminated by signal".to_string(),
                            };
                            let msg = if stderr.trim().is_empty() {
                                format!("command `{display_cmd}` failed ({status_str})")
                            } else {
                                format!(
                                    "command `{display_cmd}` failed ({status_str}): {}",
                                    stderr.trim()
                                )
                            };
                            report.detail = Some(status_str);
                            report
                                .issues
                                .push(Issue::error(IssueCode::CommandFailed, msg));
                        }
                    }
                }
            }
            Err(CapturedCommandError::Spawn(err)) => {
                report.action = RepoAction::Failed;
                let msg = format!("failed to spawn `{display_cmd}`: {err}");
                report.detail = Some(msg.clone());
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, msg));
            }
            Err(CapturedCommandError::Wait(err)) => {
                report.action = RepoAction::Failed;
                let msg = format!("failed while waiting for `{display_cmd}`: {err}");
                report.detail = Some(msg.clone());
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, msg));
            }
        }

        sink.emit(CoreEvent::RepoBoardUpdated(Box::new(report.clone())));
        report
    });

    for report in &repo_reports {
        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
    }

    let outcome = if is_interrupted() {
        (crate::report::OverallStatus::Failed, 130)
    } else {
        derive_overall_status(&repo_reports, opts.dry_run)
    };
    Ok(finish_report(
        "exec",
        run_id,
        ws_summary,
        repo_reports,
        Vec::new(),
        outcome,
        sink,
    ))
}
