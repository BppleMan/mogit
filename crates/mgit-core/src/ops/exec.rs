use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::{derive_overall_status, finish_report, generate_run_id, workspace_summary};
use crate::ports::{CoreEvent, EventSink, RepoInitialSnap};
use crate::report::{ExecutionReport, Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport};
use crate::topology::{RepoFilter, select_repos};
use git_wrapper::{
    GitRepo, ProcessGitRunner, interrupted_signal, is_force_interrupted, is_interrupted,
    process_group_alive, register_child_pgid, unregister_child_pgid,
};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    pub filter: RepoFilter,
    pub shell: bool,
    pub cmd: Vec<String>,
    pub timeout_secs: Option<u64>,
    pub dry_run: bool,
}

const SCRUBBED_GIT_ENVS: &[&str] = &[
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_QUARANTINE_PATH",
];

const EXEC_NON_INTERACTIVE_ENVS: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", ""),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
    ("GCM_INTERACTIVE", "never"),
    ("GIT_PAGER", "cat"),
    ("GIT_EDITOR", "true"),
    ("VISUAL", "true"),
    ("EDITOR", "true"),
];

fn spawn_chunk_reader<R: Read + Send + 'static>(reader: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Some(mut r) = reader {
            let mut buf = [0u8; 4096];
            loop {
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    });
    rx
}

fn drain_pipe_chunks(rx: &mpsc::Receiver<Vec<u8>>, grace: Duration) -> Vec<u8> {
    let mut out = Vec::new();
    let deadline = Instant::now() + grace;
    loop {
        while let Ok(chunk) = rx.try_recv() {
            out.extend_from_slice(&chunk);
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline.saturating_duration_since(now)) {
            Ok(chunk) => out.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    out
}

fn signal_child_group(child: &Child, sig: i32) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        if let Ok(pid) = i32::try_from(child.id())
            && pid > 1
        {
            // SAFETY: child was spawned in its own process group (`process_group(0)`), so `-pid`
            // delivers `sig` strictly once to the child and any sub-processes it spawned.
            unsafe {
                if kill(-pid, sig) != 0 {
                    let _ = kill(pid, sig);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (child, sig);
    }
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

        let mut command = if opts.shell {
            let mut c = Command::new("sh");
            c.arg("-c").arg(opts.cmd.join(" "));
            c
        } else {
            let mut c = Command::new(&opts.cmd[0]);
            c.args(&opts.cmd[1..]);
            c
        };

        for key in SCRUBBED_GIT_ENVS {
            command.env_remove(key);
        }
        for (k, v) in EXEC_NON_INTERACTIVE_ENVS {
            command.env(k, v);
        }

        command
            .current_dir(&repo.abs_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }

        match command.spawn() {
            Ok(mut child) => {
                struct ExecPgidGuard(i32);
                impl Drop for ExecPgidGuard {
                    fn drop(&mut self) {
                        unregister_child_pgid(self.0);
                    }
                }
                let pgid = i32::try_from(child.id()).unwrap_or(0);
                register_child_pgid(pgid);
                let pgid_guard = ExecPgidGuard(pgid);

                let stdout_rx = spawn_chunk_reader(child.stdout.take());
                let stderr_rx = spawn_chunk_reader(child.stderr.take());
                let deadline = opts
                    .timeout_secs
                    .map(|secs| Instant::now() + Duration::from_secs(secs));
                let mut timed_out = false;
                let mut force_killed = false;
                let mut forwarded_sig = false;

                let wait_res = loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break Ok(Some(status)),
                        Ok(None) => {
                            if is_force_interrupted() {
                                force_killed = true;
                                signal_child_group(&child, 9);
                                let _ = child.kill();
                                let _ = child.wait();
                                break Ok(None);
                            }
                            let sig = interrupted_signal();
                            if sig != 0 {
                                if !forwarded_sig {
                                    forwarded_sig = true;
                                    signal_child_group(&child, sig);
                                }
                                std::thread::sleep(Duration::from_millis(10));
                                continue;
                            }
                            if let Some(dl) = deadline {
                                let now = Instant::now();
                                if now >= dl {
                                    timed_out = true;
                                    signal_child_group(&child, 9);
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break Ok(None);
                                }
                                let rem = dl.saturating_duration_since(now);
                                std::thread::sleep(rem.min(Duration::from_millis(10)));
                            } else {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                        Err(err) => {
                            signal_child_group(&child, 9);
                            let _ = child.kill();
                            let _ = child.wait();
                            break Err(err);
                        }
                    }
                };

                // If interrupted and the group leader exited while grandchildren remain alive in
                // `-pgid`, keep cooperating on 1st Ctrl-C and SIGKILL `-pgid` on 2nd Ctrl-C.
                if !timed_out && !force_killed && is_interrupted() {
                    while process_group_alive(pgid) {
                        if is_force_interrupted() {
                            force_killed = true;
                            signal_child_group(&child, 9);
                            break;
                        }
                        if !forwarded_sig {
                            let sig = interrupted_signal();
                            if sig != 0 {
                                forwarded_sig = true;
                                signal_child_group(&child, sig);
                            }
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                drop(pgid_guard);

                let drain_grace = if force_killed {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(50)
                };
                let stdout = String::from_utf8_lossy(&drain_pipe_chunks(&stdout_rx, drain_grace))
                    .into_owned();
                let stderr = String::from_utf8_lossy(&drain_pipe_chunks(&stderr_rx, drain_grace))
                    .into_owned();

                if force_killed {
                    report.action = RepoAction::Failed;
                    let msg = format!("command `{display_cmd}` force-killed by second interrupt");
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
                } else if timed_out {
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
                } else {
                    match wait_res {
                        Ok(status) => {
                            let code = status.and_then(|s| s.code());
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
                        Err(err) => {
                            report.action = RepoAction::Failed;
                            let msg = format!("failed while waiting for `{display_cmd}`: {err}");
                            report.detail = Some(msg.clone());
                            report
                                .issues
                                .push(Issue::error(IssueCode::CommandFailed, msg));
                        }
                    }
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
