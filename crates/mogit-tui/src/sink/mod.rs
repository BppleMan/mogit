mod plain;
mod state;
mod tty;

pub use state::PromptRecord;

use self::state::{
    BoardState, LocalMergeCounts, RepoSlot, SPINNER_FRAMES, SPINNER_TICK, SinkInner, SlotState,
};
use crate::format::{display_width, format_run_summary_lines};
use console::Style;
use mogit_core::{CoreEvent, EventSink, OverallStatus, RepoAction};
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Main-screen strict two-zone terminal sink:
///
/// - **Top Zone (Immovable Pixel Anchor)**: Fixed `N` single-row repository slots (`1 repo = 1 row`,
///   clamped to `<= term_cols - 1`) plus a 1-row `────` divider.
/// - **Bottom Zone (Rolling Log & Prompts)**: Concise plan/confirm log lines, clickable conflict
///   paths, warnings, final summary, and active `inquire` menus opening strictly below the divider.
/// - **Non-TTY / Machine Plain Mode**: Disables ANSI cursor movement and spinner threads entirely,
///   streaming clean plain-text settled lines with zero escape sequences.
pub struct DualZoneEventSink {
    inner: Arc<SinkInner>,
    started_at: Instant,
    paused_duration: Mutex<Duration>,
    plain_preview_emitted: AtomicBool,
    spinner_thread: Mutex<Option<JoinHandle<()>>>,
}

impl DualZoneEventSink {
    fn from_inner(inner: SinkInner) -> Self {
        Self {
            inner: Arc::new(inner),
            started_at: Instant::now(),
            paused_duration: Mutex::new(Duration::ZERO),
            plain_preview_emitted: AtomicBool::new(false),
            spinner_thread: Mutex::new(None),
        }
    }

    /// Creates a sink that auto-detects TTY and `NO_COLOR` from the current terminal environment.
    pub fn new(verbose: bool) -> Self {
        let is_tty = std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
        let use_color = is_tty && std::env::var_os("NO_COLOR").is_none();
        Self::from_inner(SinkInner {
            tty_mode: is_tty,
            spawn_spinner: is_tty,
            use_color,
            verbose,
            forced_size: None,
            name_width: AtomicUsize::new(0),
            state: Mutex::new(BoardState::default()),
            spinner_cv: Condvar::new(),
            writer: None,
        })
    }

    /// Creates a non-interactive plain-text sink writing directly to stdout with zero ANSI escapes
    /// even when stdout is attached to a PTY/TTY.
    pub fn new_plain_stdout(verbose: bool) -> Self {
        Self::from_inner(SinkInner {
            tty_mode: false,
            spawn_spinner: false,
            use_color: false,
            verbose,
            forced_size: None,
            name_width: AtomicUsize::new(0),
            state: Mutex::new(BoardState::default()),
            spinner_cv: Condvar::new(),
            writer: None,
        })
    }

    /// Creates a deterministic non-TTY plain-text sink writing to an arbitrary `Write` target.
    pub fn new_plain(verbose: bool, writer: Box<dyn Write + Send>) -> Self {
        Self::from_inner(SinkInner {
            tty_mode: false,
            spawn_spinner: false,
            use_color: false,
            verbose,
            forced_size: None,
            name_width: AtomicUsize::new(0),
            state: Mutex::new(BoardState::default()),
            spinner_cv: Condvar::new(),
            writer: Some(Mutex::new(writer)),
        })
    }

    #[cfg(test)]
    pub(crate) fn new_tty_for_test(
        verbose: bool,
        use_color: bool,
        term_rows: usize,
        term_cols: usize,
        writer: Box<dyn Write + Send>,
    ) -> Self {
        Self::from_inner(SinkInner {
            tty_mode: true,
            spawn_spinner: false,
            use_color,
            verbose,
            forced_size: Some((term_rows, term_cols)),
            name_width: AtomicUsize::new(0),
            state: Mutex::new(BoardState::default()),
            spinner_cv: Condvar::new(),
            writer: Some(Mutex::new(writer)),
        })
    }

    #[cfg(test)]
    fn new_tty_with_spinner_for_test(writer: Box<dyn Write + Send>) -> Self {
        Self::from_inner(SinkInner {
            tty_mode: true,
            spawn_spinner: true,
            use_color: false,
            verbose: false,
            forced_size: Some((24, 100)),
            name_width: AtomicUsize::new(0),
            state: Mutex::new(BoardState::default()),
            spinner_cv: Condvar::new(),
            writer: Some(Mutex::new(writer)),
        })
    }

    /// Pre-seeds the repository name column alignment width (clamped to a reasonable cap).
    pub fn set_name_width(&self, width: usize) {
        self.inner.set_name_width(width);
    }

    /// Returns whether ANSI styling is active for this sink.
    pub fn use_color(&self) -> bool {
        self.inner.use_color
    }

    /// Resumes execution timing by excluding elapsed time spent waiting on interactive input.
    pub fn resume_timer(&self, paused_since: Instant) {
        if let Ok(mut total) = self.paused_duration.lock() {
            *total += paused_since.elapsed();
        }
    }

    /// Freezes the Top Board spinner and returns `(paused_since, adaptive_page_size)` before
    /// an `inquire` prompt opens strictly below the divider.
    pub fn begin_prompt(&self) -> (Instant, usize) {
        let paused_since = Instant::now();
        let (term_rows, _) = self.inner.terminal_size();
        let page_size = if let Ok(mut state) = self.inner.state.lock() {
            if self.inner.tty_mode && state.drawn_lines == 0 && !state.slots.is_empty() {
                self.inner.redraw_tty_locked(&mut state);
            }
            state.prompt_active = true;
            term_rows.saturating_sub(state.drawn_lines + 3).clamp(3, 10)
        } else {
            8
        };
        (paused_since, page_size)
    }

    /// Resumes execution timing, folds the completed prompt into the Bottom Zone log, and
    /// atomically redraws the Top Board + Bottom Zone.
    pub fn end_prompt(&self, paused_since: Instant, record: PromptRecord) {
        self.resume_timer(paused_since);
        if let Ok(mut state) = self.inner.state.lock() {
            state.prompt_active = false;
            if !self.inner.tty_mode {
                return;
            }
            let board_active = !state.slots.is_empty() || state.drawn_lines > 0;
            match record {
                PromptRecord::Cancelled => {
                    if board_active {
                        state.drawn_lines += 1;
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
                PromptRecord::Interrupted => {
                    state.drawn_lines = 0;
                    state.finished = true;
                    self.inner.spinner_cv.notify_all();
                    if board_active {
                        self.inner.write_bytes(b"\n");
                    }
                }
                PromptRecord::SourceBranch(src) => {
                    state.drawn_lines += 1;
                    self.inner.set_plan_source_locked(&mut state, src);
                    self.inner.redraw_tty_locked(&mut state);
                }
                PromptRecord::TargetBranch(dst) => {
                    state.drawn_lines += 1;
                    self.inner.set_plan_target_locked(&mut state, dst);
                    self.inner.redraw_tty_locked(&mut state);
                }
                PromptRecord::Confirm { prompt, answer } => {
                    if board_active {
                        state.drawn_lines += 1;
                        let line = self.inner.style_confirm_line(&prompt, answer);
                        state.log_lines.push(line);
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
                PromptRecord::Selection { prompt, answer } => {
                    if board_active {
                        state.drawn_lines += 1;
                        let line = self.inner.style_selection_line(&prompt, &answer);
                        state.log_lines.push(line);
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
        }
    }

    fn active_elapsed(&self) -> Duration {
        let paused = self
            .paused_duration
            .lock()
            .map(|d| *d)
            .unwrap_or(Duration::ZERO);
        self.started_at.elapsed().saturating_sub(paused)
    }

    fn ensure_spinner_started(&self) {
        if !self.inner.spawn_spinner {
            return;
        }
        let Ok(mut guard) = self.spinner_thread.lock() else {
            return;
        };
        if guard.is_some() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let handle = thread::spawn(move || {
            let Ok(mut state) = inner.state.lock() else {
                return;
            };
            loop {
                let Ok((next_state, _)) = inner.spinner_cv.wait_timeout(state, SPINNER_TICK) else {
                    break;
                };
                state = next_state;
                if state.finished {
                    break;
                }
                if !state.prompt_active && state.has_active_slot() {
                    state.spinner_idx = (state.spinner_idx + 1) % SPINNER_FRAMES.len();
                    inner.redraw_tty_locked(&mut state);
                }
            }
        });
        *guard = Some(handle);
    }

    /// Stops any active spinner thread instantaneously (via `Condvar` wakeup, zero 80ms polling
    /// lag) without erasing the already-rendered Top Board, so subsequent error lines print
    /// cleanly below the board.
    pub fn stop_spinner(&self) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.finished = true;
            self.inner.spinner_cv.notify_all();
        }
        if let Ok(mut guard) = self.spinner_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for DualZoneEventSink {
    fn drop(&mut self) {
        self.stop_spinner();
    }
}

impl EventSink for DualZoneEventSink {
    fn wants_workspace_ready(&self) -> bool {
        self.inner.tty_mode
    }

    fn emit(&self, event: CoreEvent) {
        match event {
            CoreEvent::WorkspaceReady { repos } => {
                for r in &repos {
                    self.inner.set_name_width(display_width(&r.name));
                }
                if !self.inner.tty_mode {
                    return;
                }
                if let Ok(mut state) = self.inner.state.lock() {
                    if state.slots.is_empty() {
                        for r in repos {
                            let idx = state.slots.len();
                            state.slot_index.insert(r.name.clone(), idx);
                            state.slots.push(RepoSlot {
                                name: r.name,
                                state: SlotState::Initial(r.snap),
                            });
                        }
                    } else {
                        for r in repos {
                            let idx = state.ensure_slot(&r.name);
                            if matches!(state.slots[idx].state, SlotState::Initial(_)) {
                                state.slots[idx].state = SlotState::Initial(r.snap);
                            }
                        }
                    }
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::RunStarted { .. } => {
                self.plain_preview_emitted.store(false, Ordering::Relaxed);
                if self.inner.tty_mode {
                    if let Ok(mut state) = self.inner.state.lock() {
                        state.finished = false;
                        state.emitted_detail_counts.clear();
                    }
                    self.ensure_spinner_started();
                }
            }
            CoreEvent::PlanAnnounced {
                source,
                target,
                step,
            } => {
                if !self.inner.tty_mode {
                    return;
                }
                if let Ok(mut state) = self.inner.state.lock()
                    && self
                        .inner
                        .apply_plan_announced_locked(&mut state, source, target, step)
                    && !state.prompt_active
                {
                    self.inner.redraw_tty_locked(&mut state);
                }
            }
            CoreEvent::RepoBoardUpdated(report) => {
                self.inner.set_name_width(display_width(&report.name));
                if !self.inner.tty_mode {
                    return;
                }
                if let Ok(mut state) = self.inner.state.lock() {
                    let idx = state.ensure_slot(&report.name);
                    state.slots[idx].state = SlotState::Settled(report);
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::RepoProgress { repo, phase } => {
                self.inner.set_name_width(display_width(&repo));
                if !self.inner.tty_mode {
                    return;
                }
                self.ensure_spinner_started();
                if let Ok(mut state) = self.inner.state.lock() {
                    let idx = state.ensure_slot(&repo);
                    let prev_settled = match std::mem::replace(
                        &mut state.slots[idx].state,
                        SlotState::Initial(None),
                    ) {
                        SlotState::Settled(prev) => Some(prev),
                        SlotState::Active { prev_settled, .. } => prev_settled,
                        SlotState::Initial(_) => None,
                    };
                    state.slots[idx].state = SlotState::Active {
                        phase,
                        prev_settled,
                    };
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::PreConflictPreview(reports) => {
                for report in &reports {
                    self.inner.set_name_width(display_width(&report.name));
                }
                if !self.inner.tty_mode {
                    return;
                }
                if let Ok(mut state) = self.inner.state.lock() {
                    let layout = self.inner.current_layout();
                    for report in reports {
                        let idx = state.ensure_slot(&report.name);
                        self.inner
                            .append_repo_details_locked(&mut state, &report, layout);
                        state.slots[idx].state = SlotState::Settled(Box::new(report));
                    }
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::PrePushPreview(reports) => {
                for report in &reports {
                    self.inner.set_name_width(display_width(&report.name));
                }
                if !self.inner.tty_mode {
                    self.plain_preview_emitted.store(true, Ordering::Relaxed);
                    self.inner.write_plain_pre_push_preview(&reports);
                    return;
                }

                let counts = LocalMergeCounts {
                    merged: reports
                        .iter()
                        .filter(|r| r.action == RepoAction::Merged)
                        .count(),
                    skipped: reports
                        .iter()
                        .filter(|r| r.action == RepoAction::Skipped)
                        .count(),
                    failed: reports
                        .iter()
                        .filter(|r| matches!(r.action, RepoAction::Failed | RepoAction::Blocked))
                        .count(),
                };

                if let Ok(mut state) = self.inner.state.lock() {
                    let layout = self.inner.current_layout();
                    for report in reports {
                        let idx = state.ensure_slot(&report.name);
                        self.inner
                            .append_repo_details_locked(&mut state, &report, layout);
                        state.slots[idx].state = SlotState::Settled(Box::new(report));
                    }
                    self.inner
                        .apply_local_merge_summary_locked(&mut state, counts);
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::RepoFinished(report) => {
                self.inner.set_name_width(display_width(&report.name));
                if !self.inner.tty_mode {
                    let post = self.plain_preview_emitted.load(Ordering::Relaxed);
                    self.inner.write_plain_repo_finished(&report, post);
                    return;
                }

                if let Ok(mut state) = self.inner.state.lock() {
                    let layout = self.inner.current_layout();
                    let idx = state.ensure_slot(&report.name);
                    self.inner
                        .append_repo_details_locked(&mut state, &report, layout);
                    state.slots[idx].state = SlotState::Settled(report);
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::Log(msg) => {
                if !self.inner.tty_mode {
                    return;
                }
                if let Ok(mut state) = self.inner.state.lock() {
                    state.log_lines.push(self.inner.style_plan_line(&msg));
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::Warning(msg) => {
                let line = if self.inner.use_color {
                    Style::new()
                        .yellow()
                        .force_styling(true)
                        .apply_to(format!("! warning: {msg}"))
                        .to_string()
                } else {
                    format!("! warning: {msg}")
                };
                if !self.inner.tty_mode {
                    let mut bytes = line.into_bytes();
                    bytes.push(b'\n');
                    self.inner.write_bytes(&bytes);
                    return;
                }
                if let Ok(mut state) = self.inner.state.lock() {
                    state.log_lines.push(line);
                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::RunFinished(report) => {
                let elapsed = self.active_elapsed();
                if !self.inner.tty_mode {
                    self.inner.write_plain_run_finished(&report, elapsed);
                    return;
                }

                let summary_lines =
                    format_run_summary_lines(&report, elapsed, self.inner.use_color);
                let resumable_hint = if report.checkpoint.as_ref().is_some_and(|cp| cp.resumable) {
                    let text = if report.status == OverallStatus::PausedForIntervention {
                        format!(
                            "  hint: resolve conflicts & stage files, then run `mogit deploy --resume --run-id {}` (or `mogit deploy --abort --run-id {}`)",
                            report.run_id, report.run_id
                        )
                    } else if report.status == OverallStatus::Succeeded {
                        format!(
                            "  hint: verify target commits, then run `mogit deploy --resume --run-id {}` (or `mogit deploy --abort --run-id {}`)",
                            report.run_id, report.run_id
                        )
                    } else {
                        String::new()
                    };
                    (!text.is_empty()).then(|| {
                        if self.inner.use_color {
                            Style::new()
                                .dim()
                                .force_styling(true)
                                .apply_to(&text)
                                .to_string()
                        } else {
                            text
                        }
                    })
                } else {
                    None
                };
                if let Ok(mut state) = self.inner.state.lock() {
                    state.finished = true;
                    self.inner.spinner_cv.notify_all();
                    state.log_lines.extend(summary_lines);
                    if let Some(hint) = resumable_hint {
                        state.log_lines.push(hint);
                    }
                    self.inner.redraw_tty_locked(&mut state);
                }
                self.stop_spinner();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DualZoneEventSink;
    use mogit_core::{CoreEvent, EventSink};
    use std::io;
    use std::time::{Duration, Instant};

    #[test]
    fn plain_stdout_sink_disables_color_and_excludes_interactive_wait_time() {
        let sink = DualZoneEventSink::new_plain_stdout(false);
        assert!(!sink.use_color());
        assert!(!sink.inner.tty_mode);

        let (paused, _) = sink.begin_prompt();
        std::thread::sleep(Duration::from_millis(25));
        sink.resume_timer(paused);
        assert!(
            sink.active_elapsed() < Duration::from_millis(20),
            "active elapsed should exclude prompt wait time, got {:?}",
            sink.active_elapsed()
        );
    }

    #[test]
    fn condvar_spinner_stops_instantaneously_without_80ms_sleep_lag() {
        let sink = DualZoneEventSink::new_tty_with_spinner_for_test(Box::new(io::sink()));
        sink.emit(CoreEvent::RunStarted {
            command: "status".to_string(),
            run_id: "r-spin".to_string(),
            total_repos: 1,
        });
        sink.emit(CoreEvent::RepoProgress {
            repo: "core".to_string(),
            phase: "git status".to_string(),
        });
        // Give the spinner thread a brief moment to enter `Condvar::wait_timeout`.
        std::thread::sleep(Duration::from_millis(5));

        let stop_started = Instant::now();
        sink.stop_spinner();
        let stop_elapsed = stop_started.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(35),
            "stop_spinner should wake via Condvar instantaneously (<35ms, not 80ms), took {stop_elapsed:?}"
        );
    }
}
