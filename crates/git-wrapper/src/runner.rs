use crate::error::GitError;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Once, mpsc};
use std::time::{Duration, Instant};

#[cfg(test)]
use std::cell::Cell;
#[cfg(test)]
use std::sync::RwLock;

#[cfg(test)]
static TEST_INTERRUPT_LOCK: RwLock<()> = RwLock::new(());

#[cfg(test)]
thread_local! {
    static TEST_HOLDS_INTERRUPT_WRITE_LOCK: Cell<bool> = const { Cell::new(false) };
}

#[cfg(any(test, feature = "test-utils"))]
use std::collections::VecDeque;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::Mutex;

pub const DEFAULT_LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

static INTERRUPTED_SIGNAL: AtomicI32 = AtomicI32::new(0);
static INTERRUPT_COUNT: AtomicUsize = AtomicUsize::new(0);
static TTY_RAW_INTERRUPTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_HANDLERS_INIT: Once = Once::new();

thread_local! {
    static CLEANUP_ALLOW_UNTIL_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const MAX_ACTIVE_PGIDS: usize = 64;
static ACTIVE_PGIDS: [AtomicI32; MAX_ACTIVE_PGIDS] =
    [const { AtomicI32::new(0) }; MAX_ACTIVE_PGIDS];

#[cfg(unix)]
fn force_kill_registered_pgids() {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    for slot in &ACTIVE_PGIDS {
        let pgid = slot.load(Ordering::SeqCst);
        if pgid > 1 {
            // SAFETY: `kill()` and atomic loads are POSIX async-signal-safe.
            unsafe {
                let _ = kill(-pgid, 9);
            }
        }
    }
}

/// Registers an active child process group ID so a second `Ctrl-C` can immediately `SIGKILL`
/// the entire process group even if the group leader has already exited.
pub fn register_child_pgid(pgid: i32) {
    if pgid <= 1 {
        return;
    }
    for slot in &ACTIVE_PGIDS {
        if slot
            .compare_exchange(0, pgid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// Unregisters a previously registered child process group ID.
pub fn unregister_child_pgid(pgid: i32) {
    if pgid <= 1 {
        return;
    }
    for slot in &ACTIVE_PGIDS {
        if slot
            .compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// Returns `true` while any process remains alive in process group `-pgid`.
pub fn process_group_alive(pgid: i32) -> bool {
    #[cfg(unix)]
    {
        if pgid <= 1 {
            return false;
        }
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signal 0 only probes existence of process group `-pgid`.
        let rc = unsafe { kill(-pgid, 0) };
        if rc == 0 {
            return true;
        }
        matches!(std::io::Error::last_os_error().raw_os_error(), Some(1))
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        false
    }
}

struct PgidGuard(i32);

impl PgidGuard {
    fn new(child: &Child) -> Self {
        let pgid = i32::try_from(child.id()).unwrap_or(0);
        register_child_pgid(pgid);
        Self(pgid)
    }

    fn pgid(&self) -> i32 {
        self.0
    }
}

impl Drop for PgidGuard {
    fn drop(&mut self) {
        unregister_child_pgid(self.0);
    }
}

#[cfg(unix)]
extern "C" fn on_interrupt_signal(sig: i32) {
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    // SAFETY: `signal()`, `kill()`, and atomic ops are POSIX async-signal-safe; re-arming
    // guarantees a second `SIGINT`/`SIGTERM` is caught so `mgit` can `SIGKILL` all active
    // child process groups immediately.
    unsafe {
        let _ = signal(sig, on_interrupt_signal as *const () as usize);
    }
    INTERRUPTED_SIGNAL.store(sig, Ordering::SeqCst);
    let prev = INTERRUPT_COUNT.fetch_add(1, Ordering::SeqCst);
    if prev + 1 >= 2 {
        force_kill_registered_pgids();
    }
}

/// Installs async-signal-safe `SIGINT` / `SIGTERM` handlers so `mgit` can block waiting for
/// in-flight `git` subprocesses to finish or abort on their own before exiting cleanly.
pub fn install_signal_handlers() {
    SIGNAL_HANDLERS_INIT.call_once(|| {
        #[cfg(unix)]
        {
            const SIGINT: i32 = 2;
            const SIGTERM: i32 = 15;
            unsafe extern "C" {
                fn signal(sig: i32, handler: usize) -> usize;
            }
            let handler = on_interrupt_signal as *const () as usize;
            // SAFETY: `on_interrupt_signal` performs only an atomic store (async-signal-safe).
            unsafe {
                let _ = signal(SIGINT, handler);
                let _ = signal(SIGTERM, handler);
            }
        }
    });
}

/// Returns the received interrupt signal number (`2` for `SIGINT`, `15` for `SIGTERM`), or `0`.
pub fn interrupted_signal() -> i32 {
    INTERRUPTED_SIGNAL.load(Ordering::SeqCst)
}

/// Returns `true` if `SIGINT` or `SIGTERM` has been received.
pub fn is_interrupted() -> bool {
    interrupted_signal() != 0
}

/// Returns how many interrupt signals (`SIGINT` / `SIGTERM`) have been received.
pub fn interrupt_count() -> usize {
    INTERRUPT_COUNT.load(Ordering::SeqCst)
}

/// Returns `true` once a second `Ctrl-C` / interrupt signal arrives, requesting immediate
/// force-kill (`SIGKILL`) of in-flight child process groups.
pub fn is_force_interrupted() -> bool {
    interrupt_count() >= 2
}

/// Records an interrupt signal.
pub fn mark_interrupted(sig: i32) {
    INTERRUPTED_SIGNAL.store(sig, Ordering::SeqCst);
    INTERRUPT_COUNT.fetch_add(1, Ordering::SeqCst);
}

/// Records an interrupt signal that originated from raw-mode TTY `Ctrl-C` (where `ISIG` was
/// disabled by an interactive prompt), so exit WCE delivers `SIGINT` to the foreground process
/// group (`kill(0, sig)`) and parent shell loops/pipelines abort properly.
pub fn mark_tty_raw_interrupted(sig: i32) {
    TTY_RAW_INTERRUPTED.store(true, Ordering::SeqCst);
    mark_interrupted(sig);
}

/// Runs fast local cleanup operations (such as restoring switched worktrees or snapshotting
/// final repository status) even after a first interrupt, while still aborting immediately if
/// a second interrupt has arrived or arrives during cleanup.
pub fn with_interrupt_cleanup<T>(f: impl FnOnce() -> T) -> T {
    struct CleanupGuard(usize);
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            CLEANUP_ALLOW_UNTIL_COUNT.with(|c| c.set(self.0));
        }
    }
    if is_force_interrupted() {
        return f();
    }
    let prev = CLEANUP_ALLOW_UNTIL_COUNT.with(|c| c.replace(1));
    let _guard = CleanupGuard(prev);
    f()
}

fn is_blocked_by_interrupt() -> bool {
    let count = interrupt_count();
    if count == 0 {
        return false;
    }
    let allowed = CLEANUP_ALLOW_UNTIL_COUNT.with(std::cell::Cell::get);
    allowed == 0 || count > allowed
}

#[doc(hidden)]
pub fn clear_interrupted() {
    INTERRUPTED_SIGNAL.store(0, Ordering::SeqCst);
    INTERRUPT_COUNT.store(0, Ordering::SeqCst);
    TTY_RAW_INTERRUPTED.store(false, Ordering::SeqCst);
    CLEANUP_ALLOW_UNTIL_COUNT.with(|c| c.set(0));
}

/// POSIX Wait-and-Cooperative-Exit (WCE): if `mgit` caught `SIGINT` or `SIGTERM`, flushes stdio,
/// restores the default signal handler, and re-raises the same signal so parent shells
/// (`bash`/`zsh` scripts & loops) observe `WIFSIGNALED` and abort immediately instead of continuing.
///
/// When the interrupt originated from raw-mode TTY `Ctrl-C` (`!ISIG`), delivers the signal to
/// the foreground process group (`kill(0, sig)`) so parent shell loops and pipelines also receive
/// `SIGINT`. Only call this at the very end of the top-level binary `main` entry point.
pub fn reraise_interrupt_if_needed() {
    #[cfg(unix)]
    {
        if is_force_interrupted() {
            force_kill_registered_pgids();
        }
        let sig = interrupted_signal();
        if sig != 0 {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            unsafe extern "C" {
                fn signal(sig: i32, handler: usize) -> usize;
                fn getpid() -> i32;
                fn kill(pid: i32, sig: i32) -> i32;
            }
            let target_pid = if TTY_RAW_INTERRUPTED.load(Ordering::SeqCst) {
                0
            } else {
                // SAFETY: `getpid` is always safe.
                unsafe { getpid() }
            };
            // SAFETY: restoring SIG_DFL (0) and re-raising the already-caught signal.
            unsafe {
                let _ = signal(sig, 0);
                let _ = kill(target_pid, sig);
            }
        }
    }
}

const INHERITED_GIT_HOOK_ENVS: &[&str] = &[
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

#[derive(Debug, Clone)]
pub enum ExecutionMode {
    Captured { timeout: Duration },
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
}

pub trait GitRunner: Send + Sync {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError>;
}

pub(crate) fn format_command_display(args: &[OsString]) -> String {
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
            // delivers `sig` strictly once to git and its helper children (e.g., ssh/hooks).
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

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessGitRunner;

impl GitRunner for ProcessGitRunner {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
        #[cfg(test)]
        let _test_interrupt_read_guard = if TEST_HOLDS_INTERRUPT_WRITE_LOCK.with(Cell::get) {
            None
        } else {
            Some(
                TEST_INTERRUPT_LOCK
                    .read()
                    .unwrap_or_else(|err| err.into_inner()),
            )
        };

        if is_blocked_by_interrupt() {
            return Err(GitError::Interrupted);
        }

        let cmd_display = format_command_display(&invocation.args);
        let mut command = Command::new("git");
        command.current_dir(&invocation.cwd).args(&invocation.args);

        for key in INHERITED_GIT_HOOK_ENVS {
            command.env_remove(key);
        }

        match invocation.mode {
            ExecutionMode::Captured { timeout } => {
                for (key, val) in FORCED_NON_INTERACTIVE_ENVS {
                    command.env(key, val);
                }
                if std::env::var_os("GIT_SSH_COMMAND").is_none()
                    && std::env::var_os("GIT_SSH").is_none()
                {
                    command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
                }
                for (key, val) in &invocation.envs {
                    command.env(key, val);
                }

                if invocation.stdin.is_some() {
                    command.stdin(Stdio::piped());
                } else {
                    command.stdin(Stdio::null());
                }
                command.stdout(Stdio::piped());
                command.stderr(Stdio::piped());
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    // Isolate child into its own process group so:
                    // 1) Ctrl-C is forwarded strictly once via `kill(-pid, SIGINT)` (never doubled),
                    //    while mgit blocks waiting for git to finish/exit on its own;
                    // 2) timeouts cleanly kill the entire process group (including ssh/hooks).
                    command.process_group(0);
                }

                let mut child = command.spawn().map_err(|source| GitError::SpawnFailed {
                    cmd: cmd_display.clone(),
                    source,
                })?;
                let pgid_guard = PgidGuard::new(&child);

                let child_stdin = child.stdin.take();
                let stdout_rx = spawn_chunk_reader(child.stdout.take());
                let stderr_rx = spawn_chunk_reader(child.stderr.take());
                let deadline = Instant::now() + timeout;

                let stdin_handle = invocation.stdin.clone().map(|bytes| {
                    std::thread::spawn(move || {
                        if let Some(mut pipe) = child_stdin {
                            let _ = pipe.write_all(&bytes);
                            // Drop pipe immediately to close stdin and deliver EOF.
                        }
                    })
                });

                let mut timed_out = false;
                let mut force_killed = false;
                let mut forwarded_sig = false;
                let status_result = loop {
                    match child.try_wait() {
                        Ok(Some(status)) => break Ok(Some(status)),
                        Ok(None) => {
                            if is_blocked_by_interrupt() {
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
                                    // 1st Ctrl-C: block waiting for git to finish or abort on its own.
                                    std::thread::sleep(Duration::from_millis(10));
                                    continue;
                                }
                            }
                            let now = Instant::now();
                            if now >= deadline {
                                timed_out = true;
                                signal_child_group(&child, 9);
                                let _ = child.kill();
                                let _ = child.wait();
                                break Ok(None);
                            }
                            let remaining = deadline.saturating_duration_since(now);
                            std::thread::sleep(remaining.min(Duration::from_millis(10)));
                        }
                        Err(err) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break Err(err);
                        }
                    }
                };

                // If interrupted and the group leader exited while hooks/grandchildren remain
                // alive in `-pgid`, keep cooperating on 1st Ctrl-C and SIGKILL `-pgid` on 2nd.
                if !timed_out && !force_killed && is_blocked_by_interrupt() {
                    let pgid = pgid_guard.pgid();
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

                if force_killed {
                    if let Some(handle) = stdin_handle {
                        let _ = handle.join();
                    }
                    let _ = drain_pipe_chunks(&stdout_rx, Duration::from_millis(20));
                    let _ = drain_pipe_chunks(&stderr_rx, Duration::from_millis(10));
                    return Err(GitError::Interrupted);
                }

                if timed_out {
                    let _ = drain_pipe_chunks(&stdout_rx, Duration::from_millis(20));
                    let _ = drain_pipe_chunks(&stderr_rx, Duration::from_millis(10));
                    return Err(GitError::Timeout {
                        cmd: cmd_display,
                        timeout_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
                    });
                }

                if let Some(handle) = stdin_handle {
                    let _ = handle.join();
                }
                // Bounded post-exit drain collects 100% of git output without hanging if a hook
                // spawned a background process that kept stdout/stderr open.
                let stdout_bytes = drain_pipe_chunks(&stdout_rx, Duration::from_millis(50));
                let stderr_bytes = drain_pipe_chunks(&stderr_rx, Duration::from_millis(50));

                let status = status_result.map_err(|source| GitError::SpawnFailed {
                    cmd: cmd_display.clone(),
                    source,
                })?;

                let exit_code = status.and_then(|s| s.code());
                if is_blocked_by_interrupt() && exit_code != Some(0) {
                    return Err(GitError::Interrupted);
                }

                Ok(GitOutput {
                    command_display: cmd_display,
                    exit_code,
                    stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
                })
            }
            ExecutionMode::Interactive => {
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
                            if is_force_interrupted() {
                                let _ = child.kill();
                                let _ = child.wait();
                                return Err(GitError::Interrupted);
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(source) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(GitError::SpawnFailed {
                                cmd: cmd_display.clone(),
                                source,
                            });
                        }
                    }
                };

                if is_interrupted() && status.code() != Some(0) {
                    return Err(GitError::Interrupted);
                }

                Ok(GitOutput {
                    command_display: cmd_display,
                    exit_code: status.code(),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }
        }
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
        self.push_response(Ok(GitOutput {
            command_display: String::new(),
            exit_code: Some(exit_code),
            stdout: stdout.into(),
            stderr: stderr.into(),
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
    use std::path::Path;

    #[test]
    fn process_runner_isolates_non_interactive_env_and_allows_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let runner = ProcessGitRunner;
        let invocation = GitInvocation {
            cwd: dir.path().to_path_buf(),
            args: vec![
                OsString::from("-c"),
                OsString::from(
                    "alias.dumpenv=!printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s' \"$GIT_TERMINAL_PROMPT\" \"$GIT_PAGER\" \"$LC_ALL\" \"$LANGUAGE\" \"$GIT_EDITOR\" \"$VISUAL\" \"$EDITOR\" \"$SSH_ASKPASS_REQUIRE\" \"$GCM_INTERACTIVE\" \"$MGIT_TEST_OVERRIDE\"",
                ),
                OsString::from("dumpenv"),
            ],
            envs: vec![(
                OsString::from("MGIT_TEST_OVERRIDE"),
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
            stdin: Some(b"hello mgit\n".to_vec()),
            mode: ExecutionMode::Captured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };

        let out = runner.run(&invocation).expect("hash-object should succeed");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout.trim().len(), 40);
    }

    #[test]
    fn fake_runner_records_invocations_and_replays_responses() {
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
        let out = fake.run(&inv).expect("fake run");
        assert_eq!(out.command_display, "git --version");
        assert_eq!(out.stdout, "git version 2.45.0\n");
        assert_eq!(fake.invocations().len(), 1);
        assert_eq!(fake.remaining_responses(), 0);
    }

    #[test]
    fn with_interrupt_cleanup_allows_first_interrupt_and_blocks_after_second() {
        struct InterruptTestGuard<'a> {
            _lock: std::sync::RwLockWriteGuard<'a, ()>,
        }
        impl Drop for InterruptTestGuard<'_> {
            fn drop(&mut self) {
                clear_interrupted();
                TEST_HOLDS_INTERRUPT_WRITE_LOCK.with(|flag| flag.set(false));
            }
        }

        let lock = TEST_INTERRUPT_LOCK
            .write()
            .unwrap_or_else(|err| err.into_inner());
        TEST_HOLDS_INTERRUPT_WRITE_LOCK.with(|flag| flag.set(true));
        clear_interrupted();
        let _guard = InterruptTestGuard { _lock: lock };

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

        // 1st Ctrl-C: blocked outside cleanup, allowed inside `with_interrupt_cleanup`.
        mark_interrupted(2);
        assert_eq!(interrupt_count(), 1);
        assert!(!is_force_interrupted());
        assert!(is_blocked_by_interrupt());
        assert!(matches!(
            runner.run(&version_inv),
            Err(GitError::Interrupted)
        ));

        with_interrupt_cleanup(|| {
            assert!(!is_blocked_by_interrupt());
            let out = runner
                .run(&version_inv)
                .expect("cleanup git command should succeed after first interrupt");
            assert_eq!(out.exit_code, Some(0));

            // 2nd Ctrl-C arriving mid-cleanup immediately blocks any further commands.
            mark_interrupted(2);
            assert!(is_force_interrupted());
            assert!(is_blocked_by_interrupt());
            assert!(matches!(
                runner.run(&version_inv),
                Err(GitError::Interrupted)
            ));
        });

        // Entering `with_interrupt_cleanup` AFTER the 2nd Ctrl-C must NOT re-enable spawning.
        assert_eq!(interrupt_count(), 2);
        assert!(is_force_interrupted());
        with_interrupt_cleanup(|| {
            assert!(is_blocked_by_interrupt());
            assert!(matches!(
                runner.run(&version_inv),
                Err(GitError::Interrupted)
            ));
        });

        // Cleanup allowance MUST be thread-local so another worker thread never becomes unblocked.
        clear_interrupted();
        mark_interrupted(2);
        with_interrupt_cleanup(|| {
            assert!(!is_blocked_by_interrupt());
            let sibling_blocked = std::thread::spawn(is_blocked_by_interrupt)
                .join()
                .expect("join sibling thread");
            assert!(
                sibling_blocked,
                "sibling worker thread must remain blocked while another thread runs cleanup"
            );
        });
    }
}
