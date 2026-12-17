#![forbid(unsafe_code)]

use crate::error::GitError;
use crate::sys_unix::{
    InterruptToken, PgidGuard, SIGKILL, configure_process_group, process_group_alive,
    signal_child_group, signal_process_group, terminate_and_reap_child_group,
};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::sys_unix::{SIGINT, SIGTERM};

#[cfg(any(test, feature = "test-utils"))]
use std::collections::VecDeque;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::Mutex;

pub use crate::sys_unix::{
    clear_interrupted, install_signal_handlers, interrupt_count, interrupted_signal,
    is_force_interrupted, is_interrupted, mark_interrupted, mark_tty_raw_interrupted,
    register_child_pgid, reraise_interrupt_if_needed, unregister_child_pgid,
    with_interrupt_cleanup,
};

pub const DEFAULT_LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

pub const INHERITED_GIT_HOOK_ENVS: &[&str] = &[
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

const FORCED_NON_INTERACTIVE_ENVS: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", ""),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
    ("GCM_INTERACTIVE", "never"),
    ("GIT_PAGER", "cat"),
    ("LC_ALL", "C"),
    ("LANGUAGE", "C"),
    ("GIT_EDITOR", "true"),
    ("VISUAL", "true"),
    ("EDITOR", "true"),
];

/// Environment overrides for external `mogit exec` subprocesses: disables credential prompts,
/// pagers, and interactive editors without overriding user locale.
pub const EXEC_NON_INTERACTIVE_ENVS: &[(&str, &str)] = &[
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

/// Environment overrides for user Git passthrough in captured / machine mode:
/// disables credential prompts and pagers, preserves user locale (does NOT force `LC_ALL=C`),
/// and sets editor variables to `false` so commands requiring interactive editing fail cleanly
/// instead of silently succeeding with an unedited buffer via `true`.
pub const PASSTHROUGH_NON_INTERACTIVE_ENVS: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", ""),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
    ("GCM_INTERACTIVE", "never"),
    ("GIT_PAGER", "cat"),
    ("GIT_EDITOR", "false"),
    ("GIT_SEQUENCE_EDITOR", "false"),
    ("VISUAL", "false"),
    ("EDITOR", "false"),
];

#[derive(Debug, Clone)]
pub enum ExecutionMode {
    Captured { timeout: Duration },
    PassthroughCaptured { timeout: Duration },
    Interactive,
}

#[derive(Debug, Clone)]
pub struct GitInvocation {
    pub cwd: PathBuf,
    pub args: Vec<OsString>,
    pub envs: Vec<(OsString, OsString)>,
    pub stdin: Option<Vec<u8>>,
    pub mode: ExecutionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub command_display: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: Vec<u8>,
    pub stderr_bytes: Vec<u8>,
}

pub trait GitRunner: Send + Sync {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError>;
}

impl<R: GitRunner + ?Sized> GitRunner for &R {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
        (**self).run(invocation)
    }
}

pub fn format_command_display(args: &[OsString]) -> String {
    let mut out = String::from("git");
    for arg in args {
        out.push(' ');
        let s = arg.to_string_lossy();
        if s.is_empty() || s.chars().any(char::is_whitespace) {
            out.push('\'');
            out.push_str(&s.replace('\'', "'\\''"));
            out.push('\'');
        } else {
            out.push_str(&s);
        }
    }
    out
}

struct PipeReader {
    rx: mpsc::Receiver<Vec<u8>>,
    handle: std::thread::JoinHandle<()>,
}

impl PipeReader {
    fn spawn<R: Read + Send + 'static>(reader: Option<R>) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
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
        Self { rx, handle }
    }

    /// Drains all buffered bytes and cleanly joins the reader thread whenever the pipe reaches EOF
    /// (`Disconnected`), while bounding post-exit wait to `grace` if an external background daemon
    /// inherited and held the pipe descriptor open.
    fn drain(self, grace: Duration) -> Vec<u8> {
        let Self { rx, handle } = self;
        let mut out = Vec::new();
        let deadline = Instant::now() + grace;
        loop {
            match rx.try_recv() {
                Ok(chunk) => {
                    out.extend_from_slice(&chunk);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let _ = handle.join();
                    return out;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let now = Instant::now();
            if now >= deadline {
                return out;
            }
            match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                Ok(chunk) => out.extend_from_slice(&chunk),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                    return out;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return out,
            }
        }
    }
}

/// Specification for running an arbitrary external command inside an isolated process group with
/// cooperative 1st-interrupt forwarding, 2nd-interrupt `SIGKILL`, optional timeout, and pipe capture.
#[derive(Debug, Clone)]
pub struct CapturedCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub envs: Vec<(OsString, OsString)>,
    pub scrub_git_hook_envs: bool,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturedTermination {
    Exited(Option<i32>),
    TimedOut,
    ForceKilled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedCommandOutput {
    pub termination: CapturedTermination,
    pub stdout_bytes: Vec<u8>,
    pub stderr_bytes: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum CapturedCommandError {
    #[error("failed to spawn: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("failed while waiting: {0}")]
    Wait(#[source] std::io::Error),
}

fn wait_for_surviving_pgid(
    child: &Child,
    pgid: i32,
    interrupt: &InterruptToken,
    forwarded: &mut bool,
) -> bool {
    while process_group_alive(pgid) {
        if interrupt.is_force_interrupted() {
            signal_child_group(child, SIGKILL);
            return true;
        }
        if !*forwarded {
            let sig = interrupt.interrupted_signal();
            if sig != 0 {
                *forwarded = true;
                signal_child_group(child, sig);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Runs `spec` in an isolated Unix process group, cooperating with the global [`InterruptToken`].
pub fn run_captured_command(
    spec: &CapturedCommand,
) -> Result<CapturedCommandOutput, CapturedCommandError> {
    run_captured_command_with_interrupt(spec, InterruptToken::global())
}

/// Runs `spec` in an isolated Unix process group using an explicit [`InterruptToken`].
pub fn run_captured_command_with_interrupt(
    spec: &CapturedCommand,
    interrupt: &InterruptToken,
) -> Result<CapturedCommandOutput, CapturedCommandError> {
    let mut command = Command::new(&spec.program);
    command.current_dir(&spec.cwd).args(&spec.args);

    if spec.scrub_git_hook_envs {
        for key in INHERITED_GIT_HOOK_ENVS {
            command.env_remove(key);
        }
    }
    for (key, val) in &spec.envs {
        command.env(key, val);
    }

    if spec.stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_process_group(&mut command);

    let mut child = command.spawn().map_err(CapturedCommandError::Spawn)?;
    let pgid_guard = PgidGuard::new(&child);

    let child_stdin = child.stdin.take();
    let stdout_reader = PipeReader::spawn(child.stdout.take());
    let stderr_reader = PipeReader::spawn(child.stderr.take());
    let deadline = spec.timeout.map(|dur| Instant::now() + dur);

    let stdin_handle = spec.stdin.clone().map(|bytes| {
        std::thread::spawn(move || {
            if let Some(mut pipe) = child_stdin {
                let _ = pipe.write_all(&bytes);
            }
        })
    });

    let mut timed_out = false;
    let mut force_killed = false;
    let mut forwarded_sig = false;

    let status_result: Result<Option<ExitStatus>, std::io::Error> = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) => {
                if interrupt.is_blocked() {
                    if interrupt.is_force_interrupted() {
                        force_killed = true;
                        signal_child_group(&child, SIGKILL);
                        let _ = child.kill();
                        let _ = child.wait();
                        break Ok(None);
                    }
                    let sig = interrupt.interrupted_signal();
                    if sig != 0 {
                        if !forwarded_sig {
                            forwarded_sig = true;
                            signal_child_group(&child, sig);
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                }
                if let Some(dl) = deadline {
                    let now = Instant::now();
                    if now >= dl {
                        timed_out = true;
                        signal_child_group(&child, SIGKILL);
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
                signal_child_group(&child, SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
                break Err(err);
            }
        }
    };

    if !timed_out && !force_killed && interrupt.is_blocked() {
        force_killed =
            wait_for_surviving_pgid(&child, pgid_guard.pgid(), interrupt, &mut forwarded_sig);
    }
    drop(pgid_guard);

    if let Some(handle) = stdin_handle {
        let _ = handle.join();
    }

    let drain_grace = if force_killed || timed_out {
        Duration::from_millis(20)
    } else {
        Duration::from_millis(50)
    };
    let stdout_bytes = stdout_reader.drain(drain_grace);
    let stderr_bytes = stderr_reader.drain(drain_grace);

    let status = status_result.map_err(CapturedCommandError::Wait)?;
    let termination = if force_killed {
        CapturedTermination::ForceKilled
    } else if timed_out {
        CapturedTermination::TimedOut
    } else {
        CapturedTermination::Exited(status.and_then(|s| s.code()))
    };

    Ok(CapturedCommandOutput {
        termination,
        stdout_bytes,
        stderr_bytes,
    })
}

/// Outcome of streaming a long-output `git` passthrough subprocess (`log`, `diff`, `show`, `grep`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamingGitOutcome {
    Completed {
        exit_code: Option<i32>,
        stderr_bytes: Vec<u8>,
    },
    /// Downstream consumer (such as a pager or shell pipeline) closed early (`EPIPE`).
    BrokenPipe,
    /// Interrupted by `SIGINT` / `SIGTERM`.
    Interrupted,
}

#[derive(Debug, thiserror::Error)]
pub enum StreamingGitError {
    #[error("failed to spawn git: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("failed to write streaming git output: {0}")]
    Write(#[source] std::io::Error),
}

/// Spawns `git` in an isolated process group with passthrough non-interactive environment safety,
/// streaming `stdout` chunks directly into `on_stdout_chunk` and cleanly terminating/reaping the
/// child process group on `BrokenPipe` or interrupt signals.
pub fn run_streaming_git<F>(
    cwd: &Path,
    args: &[OsString],
    envs: &[(OsString, OsString)],
    stdin: Option<&[u8]>,
    on_stdout_chunk: F,
) -> Result<StreamingGitOutcome, StreamingGitError>
where
    F: FnMut(&[u8]) -> std::io::Result<()>,
{
    run_streaming_git_with_interrupt(
        cwd,
        args,
        envs,
        stdin,
        InterruptToken::global(),
        on_stdout_chunk,
    )
}

fn run_streaming_git_with_interrupt<F>(
    cwd: &Path,
    args: &[OsString],
    envs: &[(OsString, OsString)],
    stdin: Option<&[u8]>,
    interrupt: &InterruptToken,
    mut on_stdout_chunk: F,
) -> Result<StreamingGitOutcome, StreamingGitError>
where
    F: FnMut(&[u8]) -> std::io::Result<()>,
{
    if interrupt.is_blocked() {
        return Ok(StreamingGitOutcome::Interrupted);
    }

    let mut command = Command::new("git");
    command.current_dir(cwd).args(args);
    for key in INHERITED_GIT_HOOK_ENVS {
        command.env_remove(key);
    }
    for (k, v) in PASSTHROUGH_NON_INTERACTIVE_ENVS {
        command.env(k, v);
    }
    if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none() {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    for (k, v) in envs {
        command.env(k, v);
    }

    if stdin.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_process_group(&mut command);

    let mut child = command.spawn().map_err(StreamingGitError::Spawn)?;
    let pgid_guard = PgidGuard::new(&child);
    let pgid = pgid_guard.pgid();

    let child_stdin = child.stdin.take();
    let stdin_handle = stdin.map(|bytes| {
        let owned = bytes.to_vec();
        std::thread::spawn(move || {
            if let Some(mut pipe) = child_stdin {
                let _ = pipe.write_all(&owned);
            }
        })
    });

    let mut child_stdout = child.stdout.take();
    let stderr_reader = PipeReader::spawn(child.stderr.take());

    let mut chunk_buf = [0u8; 8192];
    let mut forwarded_sig = false;

    if let Some(ref mut out_pipe) = child_stdout {
        loop {
            if interrupt.is_force_interrupted() {
                drop(child_stdout);
                signal_process_group(pgid, SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdin_handle {
                    let _ = h.join();
                }
                let _ = stderr_reader.drain(Duration::from_millis(20));
                drop(pgid_guard);
                return Ok(StreamingGitOutcome::Interrupted);
            }
            if interrupt.is_blocked() && !forwarded_sig {
                let sig = interrupt.interrupted_signal();
                if sig != 0 {
                    forwarded_sig = true;
                    signal_process_group(pgid, sig);
                }
            }
            match out_pipe.read(&mut chunk_buf) {
                Ok(0) => break,
                Ok(n) => match on_stdout_chunk(&chunk_buf[..n]) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                        drop(child_stdout);
                        terminate_and_reap_child_group(&mut child, pgid, Duration::from_millis(60));
                        if let Some(h) = stdin_handle {
                            let _ = h.join();
                        }
                        let _ = stderr_reader.drain(Duration::from_millis(20));
                        drop(pgid_guard);
                        return Ok(StreamingGitOutcome::BrokenPipe);
                    }
                    Err(err) => {
                        drop(child_stdout);
                        terminate_and_reap_child_group(&mut child, pgid, Duration::from_millis(60));
                        if let Some(h) = stdin_handle {
                            let _ = h.join();
                        }
                        let _ = stderr_reader.drain(Duration::from_millis(20));
                        drop(pgid_guard);
                        return Err(StreamingGitError::Write(err));
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    drop(child_stdout);

    let mut force_killed = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if interrupt.is_force_interrupted() {
                    force_killed = true;
                    signal_process_group(pgid, SIGKILL);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                if interrupt.is_blocked() && !forwarded_sig {
                    let sig = interrupt.interrupted_signal();
                    if sig != 0 {
                        forwarded_sig = true;
                        signal_process_group(pgid, sig);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    if !force_killed && interrupt.is_blocked() {
        let _ = wait_for_surviving_pgid(&child, pgid, interrupt, &mut forwarded_sig);
    }
    drop(pgid_guard);

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stderr_bytes = stderr_reader.drain(Duration::from_millis(50));

    if force_killed || interrupt.is_blocked() {
        return Ok(StreamingGitOutcome::Interrupted);
    }

    Ok(StreamingGitOutcome::Completed {
        exit_code: status.and_then(|s| s.code()),
        stderr_bytes,
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessGitRunner;

impl ProcessGitRunner {
    /// Runs `invocation` against an explicit [`InterruptToken`] without touching global state.
    pub fn run_with_interrupt(
        &self,
        invocation: &GitInvocation,
        interrupt: &InterruptToken,
    ) -> Result<GitOutput, GitError> {
        if interrupt.is_blocked() {
            return Err(GitError::Interrupted);
        }

        let cmd_display = format_command_display(&invocation.args);

        match invocation.mode {
            ExecutionMode::Captured { timeout }
            | ExecutionMode::PassthroughCaptured { timeout } => {
                let base_envs = match invocation.mode {
                    ExecutionMode::PassthroughCaptured { .. } => PASSTHROUGH_NON_INTERACTIVE_ENVS,
                    _ => FORCED_NON_INTERACTIVE_ENVS,
                };
                let mut envs = Vec::with_capacity(base_envs.len() + invocation.envs.len() + 1);
                for (key, val) in base_envs {
                    envs.push((OsString::from(key), OsString::from(val)));
                }
                if std::env::var_os("GIT_SSH_COMMAND").is_none()
                    && std::env::var_os("GIT_SSH").is_none()
                {
                    envs.push((
                        OsString::from("GIT_SSH_COMMAND"),
                        OsString::from("ssh -o BatchMode=yes"),
                    ));
                }
                envs.extend(invocation.envs.iter().cloned());

                let spec = CapturedCommand {
                    program: OsString::from("git"),
                    args: invocation.args.clone(),
                    cwd: invocation.cwd.clone(),
                    envs,
                    scrub_git_hook_envs: true,
                    stdin: invocation.stdin.clone(),
                    timeout: Some(timeout),
                };

                let out =
                    run_captured_command_with_interrupt(&spec, interrupt).map_err(
                        |err| match err {
                            CapturedCommandError::Spawn(source) => GitError::SpawnFailed {
                                cmd: cmd_display.clone(),
                                source,
                            },
                            CapturedCommandError::Wait(source) => GitError::Io {
                                context: format!("wait for `{cmd_display}`"),
                                source,
                            },
                        },
                    )?;

                let exit_code = match out.termination {
                    CapturedTermination::ForceKilled => return Err(GitError::Interrupted),
                    CapturedTermination::TimedOut => {
                        return Err(GitError::Timeout {
                            cmd: cmd_display,
                            timeout_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
                        });
                    }
                    CapturedTermination::Exited(code) => code,
                };

                if interrupt.is_blocked() && exit_code != Some(0) {
                    return Err(GitError::Interrupted);
                }

                let stdout = String::from_utf8_lossy(&out.stdout_bytes).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr_bytes).into_owned();

                Ok(GitOutput {
                    command_display: cmd_display,
                    exit_code,
                    stdout,
                    stderr,
                    stdout_bytes: out.stdout_bytes,
                    stderr_bytes: out.stderr_bytes,
                })
            }
            ExecutionMode::Interactive => {
                let mut command = Command::new("git");
                command.current_dir(&invocation.cwd).args(&invocation.args);
                for key in INHERITED_GIT_HOOK_ENVS {
                    command.env_remove(key);
                }
                for (key, val) in &invocation.envs {
                    command.env(key, val);
                }
                command
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit());

                let mut child = command.spawn().map_err(|source| GitError::SpawnFailed {
                    cmd: cmd_display.clone(),
                    source,
                })?;

                let status = loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break status,
                        Ok(None) => {
                            if interrupt.is_force_interrupted() {
                                let _ = child.kill();
                                let _ = child.wait();
                                return Err(GitError::Interrupted);
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(source) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(GitError::Io {
                                context: format!("wait for `{cmd_display}`"),
                                source,
                            });
                        }
                    }
                };

                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    if let Some(sig) = status.signal()
                        && matches!(sig, SIGINT | SIGTERM)
                    {
                        if !interrupt.is_interrupted() {
                            let _ = interrupt.record_signal(sig);
                        }
                        return Err(GitError::Interrupted);
                    }
                }

                if interrupt.is_interrupted() && status.code() != Some(0) {
                    return Err(GitError::Interrupted);
                }

                Ok(GitOutput {
                    command_display: cmd_display,
                    exit_code: status.code(),
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_bytes: Vec::new(),
                    stderr_bytes: Vec::new(),
                })
            }
        }
    }

    /// Streams a long-output passthrough `git` command in `cwd`, delivering stdout chunks to
    /// `on_stdout_chunk` and terminating cleanly on `BrokenPipe` or interrupt signals.
    pub fn run_streaming<F>(
        &self,
        cwd: &Path,
        args: &[OsString],
        stdin: Option<&[u8]>,
        on_stdout_chunk: F,
    ) -> Result<StreamingGitOutcome, StreamingGitError>
    where
        F: FnMut(&[u8]) -> std::io::Result<()>,
    {
        run_streaming_git(cwd, args, &[], stdin, on_stdout_chunk)
    }
}

impl GitRunner for ProcessGitRunner {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
        self.run_with_interrupt(invocation, InterruptToken::global())
    }
}

/// Deterministic in-memory [`GitRunner`] for zero-disk unit tests.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Default)]
pub struct FakeGitRunner {
    responses: Mutex<VecDeque<Result<GitOutput, GitError>>>,
    invocations: Mutex<Vec<GitInvocation>>,
}

#[cfg(any(test, feature = "test-utils"))]
impl FakeGitRunner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_responses<I>(responses: I) -> Self
    where
        I: IntoIterator<Item = Result<GitOutput, GitError>>,
    {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
            invocations: Mutex::new(Vec::new()),
        }
    }

    pub fn push_response(&self, response: Result<GitOutput, GitError>) {
        self.responses
            .lock()
            .expect("FakeGitRunner responses mutex poisoned")
            .push_back(response);
    }

    pub fn push_ok(&self, stdout: impl Into<String>) {
        self.push_exit(0, stdout, "");
    }

    pub fn push_exit(&self, exit_code: i32, stdout: impl Into<String>, stderr: impl Into<String>) {
        let stdout = stdout.into();
        let stderr = stderr.into();
        let stdout_bytes = stdout.as_bytes().to_vec();
        let stderr_bytes = stderr.as_bytes().to_vec();
        self.push_response(Ok(GitOutput {
            command_display: String::new(),
            exit_code: Some(exit_code),
            stdout,
            stderr,
            stdout_bytes,
            stderr_bytes,
        }));
    }

    pub fn push_exit_bytes(&self, exit_code: i32, stdout_bytes: Vec<u8>, stderr_bytes: Vec<u8>) {
        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
        self.push_response(Ok(GitOutput {
            command_display: String::new(),
            exit_code: Some(exit_code),
            stdout,
            stderr,
            stdout_bytes,
            stderr_bytes,
        }));
    }

    pub fn invocations(&self) -> Vec<GitInvocation> {
        self.invocations
            .lock()
            .expect("FakeGitRunner invocations mutex poisoned")
            .clone()
    }

    pub fn remaining_responses(&self) -> usize {
        self.responses
            .lock()
            .expect("FakeGitRunner responses mutex poisoned")
            .len()
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl GitRunner for FakeGitRunner {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
        let cmd_display = format_command_display(&invocation.args);
        self.invocations
            .lock()
            .expect("FakeGitRunner invocations mutex poisoned")
            .push(invocation.clone());

        let next = self
            .responses
            .lock()
            .expect("FakeGitRunner responses mutex poisoned")
            .pop_front();

        match next {
            Some(Ok(mut output)) => {
                if output.command_display.is_empty() {
                    output.command_display = cmd_display;
                }
                Ok(output)
            }
            Some(Err(err)) => Err(err),
            None => Err(GitError::CommandFailed {
                cmd: cmd_display,
                exit_code: None,
                stdout: String::new(),
                stderr: "FakeGitRunner response queue exhausted".to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys_unix::SIGINT;

    #[test]
    fn process_runner_isolates_non_interactive_env_and_allows_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = ProcessGitRunner;
        let invocation = GitInvocation {
            cwd: dir.path().to_path_buf(),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    "alias.dumpenv=!printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s' \"$GIT_TERMINAL_PROMPT\" \"$GIT_PAGER\" \"$LC_ALL\" \"$LANGUAGE\" \"$GIT_EDITOR\" \"$VISUAL\" \"$EDITOR\" \"$SSH_ASKPASS_REQUIRE\" \"$GCM_INTERACTIVE\" \"$MOGIT_TEST_OVERRIDE\"",
                ),
                OsString::from("dumpenv"),
            ],
            envs: vec![(
                OsString::from("MOGIT_TEST_OVERRIDE"),
                OsString::from("custom"),
            )],
            stdin: None,
            mode: ExecutionMode::Captured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };

        let out = runner.run(&invocation).expect("env dump should run");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, "0|cat|C|C|true|true|true|never|never|custom");
    }

    #[test]
    fn process_runner_kills_command_on_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = ProcessGitRunner;
        let invocation = GitInvocation {
            cwd: dir.path().to_path_buf(),
            args: vec![
                OsString::from("-c"),
                OsString::from("alias.slow=!sleep 2"),
                OsString::from("slow"),
            ],
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Captured {
                timeout: Duration::from_millis(40),
            },
        };

        let start = Instant::now();
        let err = runner
            .run(&invocation)
            .expect_err("slow git alias should time out");
        let elapsed = start.elapsed();
        match err {
            GitError::Timeout { timeout_ms, .. } => assert_eq!(timeout_ms, 40),
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_millis(400),
            "timeout kill should not wait for grandchild sleep (elapsed={elapsed:?})"
        );
    }

    #[test]
    fn process_runner_pipes_stdin_and_closes_eof() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = ProcessGitRunner;
        let invocation = GitInvocation {
            cwd: dir.path().to_path_buf(),
            args: vec![OsString::from("hash-object"), OsString::from("--stdin")],
            envs: Vec::new(),
            stdin: Some(b"hello mogit\n".to_vec()),
            mode: ExecutionMode::Captured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };

        let out = runner.run(&invocation).expect("hash-object should succeed");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout.trim().len(), 40);
    }

    #[test]
    fn fake_runner_and_reference_blanket_impl_record_invocations() {
        let fake = FakeGitRunner::new();
        fake.push_ok("git version 2.45.0\n");
        let inv = GitInvocation {
            cwd: Path::new("/virtual/repo").to_path_buf(),
            args: vec![OsString::from("--version")],
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Captured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };
        let runner_ref: &FakeGitRunner = &fake;
        let out = GitRunner::run(&runner_ref, &inv).expect("fake run via &R");
        assert_eq!(out.command_display, "git --version");
        assert_eq!(out.stdout, "git version 2.45.0\n");
        assert_eq!(fake.invocations().len(), 1);
        assert_eq!(fake.remaining_responses(), 0);
    }

    #[test]
    fn with_interrupt_cleanup_allows_first_interrupt_and_blocks_after_second() {
        let token = InterruptToken::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = ProcessGitRunner;
        let version_inv = GitInvocation {
            cwd: dir.path().to_path_buf(),
            args: vec![OsString::from("--version")],
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Captured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };

        // 1st Ctrl-C: blocked outside cleanup, allowed inside `with_cleanup`.
        token.record_signal(SIGINT);
        assert_eq!(token.interrupt_count(), 1);
        assert!(!token.is_force_interrupted());
        assert!(token.is_blocked());
        assert!(matches!(
            runner.run_with_interrupt(&version_inv, &token),
            Err(GitError::Interrupted)
        ));

        token.with_cleanup(|| {
            assert!(!token.is_blocked());
            let out = runner
                .run_with_interrupt(&version_inv, &token)
                .expect("cleanup git command should succeed after first interrupt");
            assert_eq!(out.exit_code, Some(0));

            // 2nd Ctrl-C arriving mid-cleanup immediately blocks any further commands.
            token.record_signal(SIGINT);
            assert!(token.is_force_interrupted());
            assert!(token.is_blocked());
            assert!(matches!(
                runner.run_with_interrupt(&version_inv, &token),
                Err(GitError::Interrupted)
            ));
        });

        // Entering `with_cleanup` AFTER the 2nd Ctrl-C must NOT re-enable spawning.
        assert_eq!(token.interrupt_count(), 2);
        assert!(token.is_force_interrupted());
        token.with_cleanup(|| {
            assert!(token.is_blocked());
            assert!(matches!(
                runner.run_with_interrupt(&version_inv, &token),
                Err(GitError::Interrupted)
            ));
        });

        // Cleanup allowance MUST be thread-local so another worker thread never becomes unblocked.
        token.clear();
        token.record_signal(SIGINT);
        token.with_cleanup(|| {
            assert!(!token.is_blocked());
            let sibling_blocked = std::thread::scope(|s| s.spawn(|| token.is_blocked()).join())
                .expect("join sibling thread");
            assert!(
                sibling_blocked,
                "sibling worker thread must remain blocked while another thread runs cleanup"
            );
        });
    }

    #[test]
    fn passthrough_captured_preserves_locale_sets_editor_false_and_retains_raw_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = ProcessGitRunner;
        let invocation = GitInvocation {
            cwd: dir.path().to_path_buf(),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    "alias.dump=!printf '%s|%s|%s|%s|%s|%s\\0\\377' \"$GIT_TERMINAL_PROMPT\" \"$GIT_PAGER\" \"$GIT_EDITOR\" \"$GIT_SEQUENCE_EDITOR\" \"$VISUAL\" \"$EDITOR\"",
                ),
                OsString::from("dump"),
            ],
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::PassthroughCaptured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };

        let out = runner.run(&invocation).expect("passthrough dump");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout_bytes, b"0|cat|false|false|false|false\x00\xff");
    }

    #[test]
    fn streaming_runner_terminates_cleanly_on_broken_pipe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args = vec![
            OsString::from("-c"),
            OsString::from("alias.stream=!sh -c 'echo first; sleep 5'"),
            OsString::from("stream"),
        ];
        let start = Instant::now();
        let mut received = Vec::new();
        let outcome = ProcessGitRunner
            .run_streaming(dir.path(), &args, None, |chunk| {
                received.extend_from_slice(chunk);
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "pager closed",
                ))
            })
            .expect("broken pipe is handled gracefully");
        assert_eq!(outcome, StreamingGitOutcome::BrokenPipe);
        assert!(received.starts_with(b"first"));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "streaming BrokenPipe termination must reap child group promptly"
        );
    }
}
