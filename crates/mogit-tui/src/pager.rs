use std::io::{self, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PagerSpec {
    Disabled,
    DefaultLess,
    Shell(String),
}

pub(crate) fn resolve_pager_spec(git_pager: Option<&str>, pager: Option<&str>) -> PagerSpec {
    match git_pager.or(pager) {
        Some("" | "cat") => PagerSpec::Disabled,
        Some(custom) => PagerSpec::Shell(custom.to_string()),
        None => PagerSpec::DefaultLess,
    }
}

/// Single terminal pager (`$GIT_PAGER`, `$PAGER`, or `less -FRX`) shared across grouped
/// multi-repository long-output streaming (`mogit log`, `mogit diff`, etc.).
pub struct UnifiedPager {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl UnifiedPager {
    /// Attempts to spawn the configured terminal pager, returning `None` when paging is disabled
    /// (`GIT_PAGER=cat` / `""`) or the pager binary cannot be launched.
    pub fn try_spawn() -> Option<Self> {
        let git_pager = std::env::var("GIT_PAGER").ok();
        let pager = std::env::var("PAGER").ok();
        let spec = resolve_pager_spec(git_pager.as_deref(), pager.as_deref());
        Self::try_spawn_spec(&spec, true)
    }

    fn try_spawn_spec(spec: &PagerSpec, inherit_terminal_out: bool) -> Option<Self> {
        let mut cmd = match spec {
            PagerSpec::Disabled => return None,
            PagerSpec::Shell(custom) => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(custom);
                c
            }
            PagerSpec::DefaultLess => {
                let mut c = Command::new("less");
                c.arg("-FRX");
                c
            }
        };

        if std::env::var_os("LESS").is_none() {
            cmd.env("LESS", "FRX");
        }
        if std::env::var_os("LV").is_none() {
            cmd.env("LV", "-c");
        }

        cmd.stdin(Stdio::piped());
        if inherit_terminal_out {
            cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        } else {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }

        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take();
        Some(Self { child, stdin })
    }

    /// Writes `bytes` into the pager's standard input, returning [`io::ErrorKind::BrokenPipe`]
    /// once the user quits the pager (`q`).
    pub fn write_chunk(&mut self, bytes: &[u8]) -> io::Result<()> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pager stdin already closed",
            ));
        };
        stdin.write_all(bytes)
    }

    /// Closes the pager's input pipe and waits for the pager subprocess to exit cleanly.
    pub fn finish(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

impl Drop for UnifiedPager {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::{PagerSpec, UnifiedPager, resolve_pager_spec};
    use std::io::ErrorKind;

    #[test]
    fn resolve_pager_spec_honors_git_pager_precedence_and_cat_disable() {
        assert_eq!(resolve_pager_spec(None, None), PagerSpec::DefaultLess);
        assert_eq!(
            resolve_pager_spec(Some("cat"), Some("less")),
            PagerSpec::Disabled
        );
        assert_eq!(
            resolve_pager_spec(Some(""), Some("less")),
            PagerSpec::Disabled
        );
        assert_eq!(resolve_pager_spec(None, Some("cat")), PagerSpec::Disabled);
        assert_eq!(
            resolve_pager_spec(Some("less -R"), Some("more")),
            PagerSpec::Shell("less -R".to_string())
        );
        assert_eq!(
            resolve_pager_spec(None, Some("more")),
            PagerSpec::Shell("more".to_string())
        );
    }

    #[test]
    fn unified_pager_streams_chunks_reports_broken_pipe_on_early_close_and_reaps_cleanly() {
        assert!(UnifiedPager::try_spawn_spec(&PagerSpec::Disabled, false).is_none());

        // Spawn a pager command that exits immediately (`true`), closing its stdin pipe.
        let mut pager = UnifiedPager::try_spawn_spec(&PagerSpec::Shell("true".to_string()), false)
            .expect("spawn shell pager");
        // Wait briefly or write repeated chunks until pipe break is observed.
        let chunk = vec![b'x'; 65_536];
        let mut saw_epipe = false;
        for _ in 0..32 {
            match pager.write_chunk(&chunk) {
                Ok(()) => std::thread::sleep(std::time::Duration::from_millis(2)),
                Err(err) => {
                    assert_eq!(err.kind(), ErrorKind::BrokenPipe);
                    saw_epipe = true;
                    break;
                }
            }
        }
        assert!(saw_epipe, "expected BrokenPipe after pager child exited");
        pager.finish();
        assert_eq!(
            pager.write_chunk(b"after finish").unwrap_err().kind(),
            ErrorKind::BrokenPipe
        );
    }
}
