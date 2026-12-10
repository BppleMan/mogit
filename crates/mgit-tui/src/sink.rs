use crate::format::{format_repo_settled, format_run_summary};
use console::Style;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use mgit_core::{CoreEvent, EventSink};
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Gradle-style main-screen dual-zone terminal sink.
///
/// - In TTY mode: manages a borderless lower live-status zone (`indicatif::MultiProgress`)
///   for concurrent per-repo spinners, emits settled fact blocks into upper scrollback via
///   `MultiProgress::println`, and clears the live zone completely before prompts and on finish.
/// - In non-TTY mode: disables `MultiProgress` completely and writes plain-text fact lines
///   with zero ANSI escapes directly to the target writer (stdout by default).
pub struct DualZoneEventSink {
    use_color: bool,
    verbose: bool,
    started_at: Instant,
    mp: Option<MultiProgress>,
    bars: Mutex<HashMap<String, ProgressBar>>,
    writer: Option<Mutex<Box<dyn Write + Send>>>,
}

impl DualZoneEventSink {
    /// Creates a sink that auto-detects TTY and `NO_COLOR` from the current terminal environment.
    pub fn new(verbose: bool) -> Self {
        let is_tty = std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
        let use_color = is_tty && std::env::var_os("NO_COLOR").is_none();
        Self {
            use_color,
            verbose,
            started_at: Instant::now(),
            mp: if is_tty {
                Some(MultiProgress::new())
            } else {
                None
            },
            bars: Mutex::new(HashMap::new()),
            writer: None,
        }
    }

    /// Creates a non-interactive plain-text sink writing directly to stdout with zero ANSI escapes
    /// and `MultiProgress` disabled, even when stdout is attached to a PTY/TTY.
    pub fn new_plain_stdout(verbose: bool) -> Self {
        Self {
            use_color: false,
            verbose,
            started_at: Instant::now(),
            mp: None,
            bars: Mutex::new(HashMap::new()),
            writer: None,
        }
    }

    /// Creates a deterministic non-TTY plain-text sink writing to an arbitrary `Write` target.
    pub fn new_plain(verbose: bool, writer: Box<dyn Write + Send>) -> Self {
        Self {
            use_color: false,
            verbose,
            started_at: Instant::now(),
            mp: None,
            bars: Mutex::new(HashMap::new()),
            writer: Some(Mutex::new(writer)),
        }
    }

    /// Returns whether ANSI styling is active for this sink.
    pub fn use_color(&self) -> bool {
        self.use_color
    }

    /// Clears all active spinner lines in the lower live-status zone without leaving
    /// transient progress noise in terminal scrollback.
    pub fn clear_live_zone(&self) {
        if let Ok(mut bars) = self.bars.lock() {
            for (_, pb) in bars.drain() {
                pb.finish_and_clear();
            }
        }
        if let Some(mp) = &self.mp {
            let _ = mp.clear();
        }
    }

    fn write_plain_bytes(&self, bytes: &[u8]) {
        if let Some(writer_lock) = &self.writer {
            if let Ok(mut w) = writer_lock.lock() {
                let _ = w.write_all(bytes);
                let _ = w.flush();
            }
        } else {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(bytes);
            let _ = out.flush();
        }
    }
}

impl Drop for DualZoneEventSink {
    fn drop(&mut self) {
        self.clear_live_zone();
    }
}

impl EventSink for DualZoneEventSink {
    fn emit(&self, event: CoreEvent) {
        match event {
            CoreEvent::RunStarted { .. } => {}
            CoreEvent::RepoProgress { repo, phase } => {
                let Some(mp) = &self.mp else {
                    return;
                };
                let msg = format!("  {repo:<16} {phase}...");
                if let Ok(mut bars) = self.bars.lock() {
                    if let Some(pb) = bars.get(&repo) {
                        pb.set_message(msg);
                    } else {
                        let pb = mp.add(ProgressBar::new_spinner());
                        if let Ok(style) = ProgressStyle::with_template("{spinner:.cyan} {msg}") {
                            pb.set_style(style);
                        }
                        pb.enable_steady_tick(Duration::from_millis(80));
                        pb.set_message(msg);
                        bars.insert(repo, pb);
                    }
                }
            }
            CoreEvent::RepoFinished(report) => {
                if let Ok(mut bars) = self.bars.lock()
                    && let Some(pb) = bars.remove(&report.name)
                {
                    pb.finish_and_clear();
                    if let Some(mp) = &self.mp {
                        mp.remove(&pb);
                    }
                }

                let mut buf = Vec::new();
                if format_repo_settled(&mut buf, &report, self.verbose, self.use_color).is_ok()
                    && !buf.is_empty()
                {
                    if let Some(mp) = &self.mp {
                        mp.suspend(|| self.write_plain_bytes(&buf));
                    } else {
                        self.write_plain_bytes(&buf);
                    }
                }
            }
            CoreEvent::Warning(msg) => {
                let line = if self.use_color {
                    Style::new()
                        .yellow()
                        .force_styling(true)
                        .apply_to(format!("! warning: {msg}"))
                        .to_string()
                } else {
                    format!("! warning: {msg}")
                };
                let mut bytes = line.into_bytes();
                bytes.push(b'\n');
                if let Some(mp) = &self.mp {
                    mp.suspend(|| self.write_plain_bytes(&bytes));
                } else {
                    self.write_plain_bytes(&bytes);
                }
            }
            CoreEvent::RunFinished(report) => {
                self.clear_live_zone();
                let mut buf = Vec::new();
                if format_run_summary(&mut buf, &report, self.started_at.elapsed(), self.use_color)
                    .is_ok()
                {
                    self.write_plain_bytes(&buf);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DualZoneEventSink;
    use mgit_core::{
        CoreEvent, EventSink, ExecutionReport, OverallStatus, RepoAction, RepoReport,
        SummaryCounts, WorkspaceSummary,
    };
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("lock buf").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn non_tty_plain_sink_emits_only_clean_fact_stream_without_ansi() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink =
            DualZoneEventSink::new_plain(false, Box::new(SharedBuffer(Arc::clone(&storage))));

        sink.emit(CoreEvent::RunStarted {
            command: "fetch".to_string(),
            run_id: "r1".to_string(),
            total_repos: 1,
        });
        sink.emit(CoreEvent::RepoProgress {
            repo: "alpha".to_string(),
            phase: "fetching origin".to_string(),
        });
        let r = RepoReport::new("alpha", PathBuf::from("/ws/alpha"), 0, RepoAction::Fetched);
        sink.emit(CoreEvent::RepoFinished(Box::new(r.clone())));
        sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "fetch".to_string(),
            run_id: "r1".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
            },
            summary: SummaryCounts::from_repos(&[r]),
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: None,
        })));

        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        assert!(out.contains("✓ alpha  fetched\n"));
        assert!(out.contains("Done in "));
        assert!(out.contains("1 fetched, 0 skipped"));
        assert!(!out.contains("fetching origin"));
    }

    #[test]
    fn plain_stdout_sink_disables_color_and_multi_progress() {
        let sink = DualZoneEventSink::new_plain_stdout(false);
        assert!(!sink.use_color());
        assert!(sink.mp.is_none());
    }
}
