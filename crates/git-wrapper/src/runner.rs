use crate::error::GitError;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(any(test, feature = "test-utils"))]
use std::collections::VecDeque;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::Mutex;

pub const DEFAULT_LOCAL_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

const INHERITED_GIT_HOOK_ENVS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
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

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessGitRunner;

impl GitRunner for ProcessGitRunner {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError> {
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
                if std::env::var_os("GIT_SSH_COMMAND").is_none() {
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

                let mut child = command.spawn().map_err(|source| GitError::SpawnFailed {
                    cmd: cmd_display.clone(),
                    source,
                })?;

                let mut child_stdin = child.stdin.take();
                let child_stdout = child.stdout.take();
                let child_stderr = child.stderr.take();
                let stdin_bytes = invocation.stdin.as_deref();
                let deadline = Instant::now() + timeout;

                let (timed_out, status_result, stdout_bytes, stderr_bytes) =
                    std::thread::scope(|scope| {
                        let stdout_handle = scope.spawn(move || {
                            let mut buf = Vec::new();
                            if let Some(mut out) = child_stdout {
                                let _ = out.read_to_end(&mut buf);
                            }
                            buf
                        });
                        let stderr_handle = scope.spawn(move || {
                            let mut buf = Vec::new();
                            if let Some(mut err) = child_stderr {
                                let _ = err.read_to_end(&mut buf);
                            }
                            buf
                        });
                        let stdin_handle = stdin_bytes.map(|bytes| {
                            let stdin_pipe = child_stdin.take();
                            scope.spawn(move || {
                                if let Some(mut pipe) = stdin_pipe {
                                    let _ = pipe.write_all(bytes);
                                    // Drop pipe immediately to close stdin and deliver EOF.
                                }
                            })
                        });
                        drop(child_stdin);

                        let mut timed_out = false;
                        let status_result = loop {
                            match child.try_wait() {
                                Ok(Some(status)) => break Ok(Some(status)),
                                Ok(None) => {
                                    let now = Instant::now();
                                    if now >= deadline {
                                        timed_out = true;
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

                        if let Some(handle) = stdin_handle {
                            let _ = handle.join();
                        }
                        let stdout_bytes = stdout_handle.join().unwrap_or_default();
                        let stderr_bytes = stderr_handle.join().unwrap_or_default();
                        (timed_out, status_result, stdout_bytes, stderr_bytes)
                    });

                if timed_out {
                    return Err(GitError::Timeout {
                        cmd: cmd_display,
                        timeout_ms: timeout.as_millis().try_into().unwrap_or(u64::MAX),
                    });
                }

                let status = status_result.map_err(|source| GitError::SpawnFailed {
                    cmd: cmd_display.clone(),
                    source,
                })?;

                Ok(GitOutput {
                    command_display: cmd_display,
                    exit_code: status.and_then(|s| s.code()),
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

                let status = command.status().map_err(|source| GitError::SpawnFailed {
                    cmd: cmd_display.clone(),
                    source,
                })?;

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
                OsString::from("alias.slow=!sleep 0.4"),
                OsString::from("slow"),
            ],
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Captured {
                timeout: Duration::from_millis(40),
            },
        };

        let err = runner
            .run(&invocation)
            .expect_err("slow git alias should time out");
        match err {
            GitError::Timeout { timeout_ms, .. } => assert_eq!(timeout_ms, 40),
            other => panic!("expected Timeout, got {other:?}"),
        }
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
}
