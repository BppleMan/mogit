use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{derive_overall_status, finish_report, generate_run_id, workspace_summary};
use crate::ports::{CoreEvent, EventSink};
use crate::report::{ExecutionReport, Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport};
use crate::topology::{RepoFilter, select_repos};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub filter: RepoFilter,
    pub shell: bool,
    pub cmd: Vec<String>,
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

    let loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    if opts.dry_run {
        WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;
    }

    let run_id = generate_run_id();
    let ws_summary = workspace_summary(&loaded, &opts.filter);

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

        if opts.dry_run {
            report.detail = Some(format!("would execute `{display_cmd}`"));
            sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
            return report;
        }

        sink.emit(CoreEvent::RepoProgress {
            repo: repo.config.name.clone(),
            phase: format!("running `{display_cmd}`"),
        });

        let mut command = if opts.shell {
            let mut c = Command::new("sh");
            c.arg("-c").arg(opts.cmd.join(" "));
            c
        } else {
            let mut c = Command::new(&opts.cmd[0]);
            c.args(&opts.cmd[1..]);
            c
        };

        command
            .current_dir(&repo.abs_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        match command.output() {
            Ok(out) => {
                let code = out.status.code();
                let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                report.raw_outputs.push(RawCommandOutput {
                    label: "exec".to_string(),
                    command: display_cmd.clone(),
                    exit_code: code,
                    stdout,
                    stderr: stderr.clone(),
                });

                if code == Some(0) {
                    report.action = RepoAction::Executed;
                    report.detail = Some("exited with code 0".to_string());
                } else {
                    report.action = RepoAction::Failed;
                    let msg = if stderr.trim().is_empty() {
                        format!("command `{display_cmd}` exited with {code:?}")
                    } else {
                        format!(
                            "command `{display_cmd}` exited with {code:?}: {}",
                            stderr.trim()
                        )
                    };
                    report.detail = Some(msg.clone());
                    report
                        .issues
                        .push(Issue::error(IssueCode::CommandFailed, msg));
                }
            }
            Err(err) => {
                report.action = RepoAction::Failed;
                let msg = format!("failed to spawn `{display_cmd}`: {err}");
                report.detail = Some(msg.clone());
                report
                    .issues
                    .push(Issue::error(IssueCode::CommandFailed, msg));
            }
        }

        sink.emit(CoreEvent::RepoFinished(Box::new(report.clone())));
        report
    });

    let outcome = derive_overall_status(&repo_reports, opts.dry_run);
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
