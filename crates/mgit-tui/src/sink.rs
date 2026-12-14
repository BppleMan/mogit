use crate::format::{
    LayoutOpts, clamp_single_line, extract_bottom_details, format_board_active_line,
    format_board_initial_line, format_board_settled_line, format_repo_settled_with_layout,
    format_run_summary, format_run_summary_lines, strip_all_ansi,
};
use console::{Style, Term};
use mgit_core::{
    CoreEvent, EventSink, OverallStatus, PushStatus, RepoAction, RepoReport, RepoSnap,
};
use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_ALIGNED_NAME_WIDTH: usize = 28;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_TICK: Duration = Duration::from_millis(80);

/// Structured interactive prompt result folded cleanly into the Bottom Zone log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptRecord {
    SourceBranch(String),
    TargetBranch(String),
    Confirm { prompt: String, answer: bool },
    Selection { prompt: String, answer: String },
    Cancelled,
    Interrupted,
}

enum SlotState {
    Initial(Option<RepoSnap>),
    Active {
        phase: String,
        prev_settled: Option<Box<RepoReport>>,
    },
    Settled(Box<RepoReport>),
}

struct RepoSlot {
    name: String,
    state: SlotState,
}

#[derive(Default)]
struct BoardState {
    slots: Vec<RepoSlot>,
    slot_index: HashMap<String, usize>,
    log_lines: Vec<String>,
    emitted_detail_counts: HashMap<String, HashMap<String, usize>>,
    pending_source: Option<String>,
    drawn_lines: usize,
    prompt_active: bool,
    spinner_idx: usize,
    finished: bool,
}

impl BoardState {
    fn ensure_slot(&mut self, name: &str) -> usize {
        if let Some(&idx) = self.slot_index.get(name) {
            return idx;
        }
        let idx = self.slots.len();
        self.slots.push(RepoSlot {
            name: name.to_string(),
            state: SlotState::Initial(None),
        });
        self.slot_index.insert(name.to_string(), idx);
        idx
    }

    fn has_active_slot(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot.state, SlotState::Active { .. }))
    }

    fn upsert_plan_line(&mut self, new_line: String) {
        if let Some(pos) = self
            .log_lines
            .iter()
            .rposition(|line| console::strip_ansi_codes(line).starts_with("> Plan: "))
        {
            self.log_lines[pos] = new_line;
        } else {
            self.log_lines.push(new_line);
        }
    }
}

fn format_operator_conflict_path(repo_path: &Path, file: &str) -> String {
    let full = repo_path.join(file);
    if let Ok(cwd) = std::env::current_dir() {
        if let Ok(rel) = full.strip_prefix(&cwd) {
            return rel.display().to_string();
        }
        if let (Ok(c_repo), Ok(c_cwd)) = (
            std::fs::canonicalize(repo_path),
            std::fs::canonicalize(&cwd),
        ) && let Ok(rel_repo) = c_repo.strip_prefix(&c_cwd)
        {
            return if rel_repo.as_os_str().is_empty() {
                file.to_string()
            } else {
                rel_repo.join(file).display().to_string()
            };
        }
    }
    full.display().to_string()
}

struct SinkInner {
    tty_mode: bool,
    spawn_spinner: bool,
    use_color: bool,
    verbose: bool,
    forced_size: Option<(usize, usize)>,
    name_width: AtomicUsize,
    state: Mutex<BoardState>,
    writer: Option<Mutex<Box<dyn Write + Send>>>,
}

impl SinkInner {
    fn set_name_width(&self, width: usize) {
        self.name_width
            .fetch_max(width.min(MAX_ALIGNED_NAME_WIDTH), Ordering::Relaxed);
    }

    fn terminal_size(&self) -> (usize, usize) {
        if let Some((rows, cols)) = self.forced_size {
            return (rows.max(10), cols.max(40));
        }
        if self.tty_mode {
            let (rows, cols) = Term::stdout().size_checked().unwrap_or((30, 120));
            ((rows as usize).max(10), (cols as usize).max(60))
        } else {
            (40, 120)
        }
    }

    fn current_layout(&self) -> LayoutOpts {
        let (_rows, cols) = self.terminal_size();
        LayoutOpts {
            name_width: self.name_width.load(Ordering::Relaxed),
            term_cols: cols,
            max_file_lines: 1,
            verbose: self.verbose,
            use_color: self.use_color,
        }
    }

    fn write_bytes(&self, bytes: &[u8]) {
        let cleaned_buf: Option<Vec<u8>> =
            if !self.tty_mode && !self.use_color && bytes.contains(&0x1b) {
                let text = String::from_utf8_lossy(bytes);
                Some(strip_all_ansi(&text).into_bytes())
            } else {
                None
            };
        let payload = cleaned_buf.as_deref().unwrap_or(bytes);
        if let Some(writer_lock) = &self.writer {
            if let Ok(mut w) = writer_lock.lock() {
                let _ = w.write_all(payload);
                let _ = w.flush();
            }
        } else {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(payload);
            let _ = out.flush();
        }
    }

    fn style_plan_line(&self, text: &str) -> String {
        if !self.use_color {
            return text.to_string();
        }
        if let Some(rest) = text.strip_prefix("> ") {
            let arrow = Style::new().dim().force_styling(true).apply_to(">");
            format!("{arrow} {rest}")
        } else {
            text.to_string()
        }
    }

    fn style_confirm_line(&self, prompt: &str, answer: bool) -> String {
        let ans_text = if answer { "Yes" } else { "No" };
        if !self.use_color {
            return format!("> {prompt} {ans_text}");
        }
        let arrow = Style::new().dim().force_styling(true).apply_to(">");
        let styled_ans = if answer {
            Style::new().cyan().force_styling(true).apply_to(ans_text)
        } else {
            Style::new().dim().force_styling(true).apply_to(ans_text)
        };
        format!("{arrow} {prompt} {styled_ans}")
    }

    fn style_selection_line(&self, prompt: &str, answer: &str) -> String {
        if !self.use_color {
            return format!("> {prompt} {answer}");
        }
        let arrow = Style::new().dim().force_styling(true).apply_to(">");
        let styled_ans = Style::new().cyan().force_styling(true).apply_to(answer);
        format!("{arrow} {prompt} {styled_ans}")
    }

    fn render_tty_frame(
        &self,
        state: &BoardState,
        layout: LayoutOpts,
        max_rows: Option<usize>,
    ) -> Vec<String> {
        let max_cols = layout.term_cols.saturating_sub(1).max(20);
        let spinner = SPINNER_FRAMES[state.spinner_idx % SPINNER_FRAMES.len()];
        let mut board_lines = Vec::with_capacity(state.slots.len() + 1);

        // Top Zone: strictly N lines (1 repo = 1 line, immovable pixel anchor at rows 0..N).
        for slot in &state.slots {
            let row = match &slot.state {
                SlotState::Initial(snap) => {
                    format_board_initial_line(&slot.name, snap.as_ref(), layout)
                }
                SlotState::Active {
                    phase,
                    prev_settled,
                } => format_board_active_line(
                    &slot.name,
                    spinner,
                    phase,
                    prev_settled.as_deref(),
                    layout,
                ),
                SlotState::Settled(report) => format_board_settled_line(report, layout),
            };
            board_lines.push(clamp_single_line(&row, max_cols, self.use_color));
        }

        // Single-row horizontal divider between Top Board and Bottom Rolling Log / Prompts.
        if !state.slots.is_empty() {
            let div_width = max_cols.min(76);
            let raw_div = "─".repeat(div_width);
            let div = if self.use_color {
                Style::new()
                    .dim()
                    .force_styling(true)
                    .apply_to(raw_div)
                    .to_string()
            } else {
                raw_div
            };
            board_lines.push(div);
        }

        // Bottom Zone: rolling concise log lines & settled details.
        let log_lines: Vec<String> = state
            .log_lines
            .iter()
            .map(|log_line| clamp_single_line(log_line, max_cols, self.use_color))
            .collect();

        if let Some(cap) = max_rows
            && board_lines.len() + log_lines.len() > cap
        {
            let mut out = Vec::with_capacity(cap);
            if board_lines.len() < cap {
                out.extend(board_lines);
                let avail_log = cap - out.len();
                if avail_log == 1 {
                    let marker = format!("  … (+{} log lines)", log_lines.len());
                    let styled_marker = if self.use_color {
                        Style::new()
                            .dim()
                            .force_styling(true)
                            .apply_to(&marker)
                            .to_string()
                    } else {
                        marker
                    };
                    out.push(clamp_single_line(&styled_marker, max_cols, self.use_color));
                } else {
                    let tail_count = avail_log - 1;
                    let hidden = log_lines.len().saturating_sub(tail_count);
                    let marker = format!("  … (+{hidden} earlier lines)");
                    let styled_marker = if self.use_color {
                        Style::new()
                            .dim()
                            .force_styling(true)
                            .apply_to(&marker)
                            .to_string()
                    } else {
                        marker
                    };
                    out.push(clamp_single_line(&styled_marker, max_cols, self.use_color));
                    out.extend(log_lines.into_iter().skip(hidden));
                }
            } else {
                let keep = cap.saturating_sub(1);
                let hidden = board_lines.len() + log_lines.len() - keep;
                out.extend(board_lines.into_iter().take(keep));
                let marker = format!("  … (+{hidden} more rows)");
                let styled_marker = if self.use_color {
                    Style::new()
                        .dim()
                        .force_styling(true)
                        .apply_to(&marker)
                        .to_string()
                } else {
                    marker
                };
                out.push(clamp_single_line(&styled_marker, max_cols, self.use_color));
            }
            return out;
        }

        board_lines.extend(log_lines);
        board_lines
    }

    fn redraw_tty_locked(&self, state: &mut BoardState) {
        if !self.tty_mode {
            return;
        }
        let (term_rows, _) = self.terminal_size();
        let max_live = term_rows.saturating_sub(1).max(6);
        let layout = self.current_layout();
        let frame = self.render_tty_frame(
            state,
            layout,
            if state.finished { None } else { Some(max_live) },
        );
        let new_h = frame.len();
        let old_h = state.drawn_lines;

        let mut out = String::with_capacity(new_h * 96 + 64);
        if old_h > 0 {
            let up = old_h.min(term_rows.saturating_sub(1).max(1));
            let _ = write!(out, "\x1b[{up}A\r");
        }
        for line in &frame {
            out.push_str(line);
            out.push_str("\x1b[K\n");
        }
        if old_h > new_h {
            let diff = old_h - new_h;
            for _ in 0..diff {
                out.push_str("\x1b[K\n");
            }
            let _ = write!(out, "\x1b[{diff}A\r");
        }

        self.write_bytes(out.as_bytes());
        if state.finished && new_h > max_live {
            // Final tall frame scrolled into terminal history; freeze it cleanly so no
            // subsequent step attempts a partial cursor-up overwrite.
            state.drawn_lines = 0;
            state.log_lines.clear();
        } else {
            state.drawn_lines = new_h;
        }
    }

    fn append_repo_details_locked(
        &self,
        state: &mut BoardState,
        report: &RepoReport,
        layout: LayoutOpts,
    ) {
        let details = if matches!(
            report.action,
            RepoAction::ConflictPredicted | RepoAction::PausedConflict
        ) && !report.conflict_files.is_empty()
        {
            let mut prefixed: Vec<String> = report
                .conflict_files
                .iter()
                .map(|file| {
                    let path = format_operator_conflict_path(&report.path, file);
                    let styled_path = if self.use_color {
                        Style::new()
                            .yellow()
                            .force_styling(true)
                            .apply_to(&path)
                            .to_string()
                    } else {
                        path
                    };
                    format!("    {styled_path}")
                })
                .collect();
            for issue in &report.issues {
                if issue.code == mgit_core::IssueCode::DiffCheckFailed {
                    for line in issue.message.lines() {
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let clean = if self.use_color {
                            Style::new()
                                .red()
                                .force_styling(true)
                                .apply_to(trimmed)
                                .to_string()
                        } else {
                            console::strip_ansi_codes(trimmed).into_owned()
                        };
                        prefixed.push(format!("    {clean}"));
                    }
                }
            }
            if layout.verbose && !report.raw_outputs.is_empty() {
                let raw_only = extract_bottom_details(report, layout);
                // Skip the unprefixed conflict file lines and diff-check issue lines already emitted.
                for line in raw_only {
                    let stripped = console::strip_ansi_codes(&line);
                    if stripped.trim_start().starts_with("[raw:") || stripped.starts_with("      ")
                    {
                        prefixed.push(line);
                    }
                }
            }
            prefixed
        } else {
            extract_bottom_details(report, layout)
        };
        if details.is_empty() {
            return;
        }
        let prev_counts = state
            .emitted_detail_counts
            .entry(report.name.clone())
            .or_default();
        let mut skip_counts = prev_counts.clone();
        let mut new_details = Vec::new();
        for line in details {
            let key = console::strip_ansi_codes(&line).into_owned();
            if let Some(remaining) = skip_counts.get_mut(&key)
                && *remaining > 0
            {
                *remaining -= 1;
                continue;
            }
            *prev_counts.entry(key).or_insert(0) += 1;
            new_details.push(line);
        }
        if new_details.is_empty() {
            return;
        }

        let header = match report.action {
            RepoAction::ConflictPredicted | RepoAction::PausedConflict => {
                let text = format!("! {} conflict:", report.name);
                if self.use_color {
                    Style::new()
                        .yellow()
                        .bold()
                        .force_styling(true)
                        .apply_to(text)
                        .to_string()
                } else {
                    text
                }
            }
            RepoAction::Blocked | RepoAction::Failed => {
                let text = format!("✗ {}:", report.name);
                if self.use_color {
                    Style::new()
                        .red()
                        .bold()
                        .force_styling(true)
                        .apply_to(text)
                        .to_string()
                } else {
                    text
                }
            }
            _ => {
                let text = format!("  {}:", report.name);
                if self.use_color {
                    Style::new()
                        .dim()
                        .force_styling(true)
                        .apply_to(text)
                        .to_string()
                } else {
                    text
                }
            }
        };
        state.log_lines.push(header);
        state.log_lines.extend(new_details);
    }
}

/// Main-screen strict two-zone terminal sink:
///
/// - **Top Zone (Immovable Pixel Anchor)**: Fixed `N` single-row repository slots (`1 repo = 1 row`,
///   clamped to `<= term_cols - 1`) plus a 1-row `────` divider. Updated atomically in place from
///   Frame 0 (`WorkspaceReady`) through active spinners, `[local]` pre-push preview, and final
///   `[pushed]` settled status without vertical jumping or scrolling.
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
    /// Creates a sink that auto-detects TTY and `NO_COLOR` from the current terminal environment.
    pub fn new(verbose: bool) -> Self {
        let is_tty = std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
        let use_color = is_tty && std::env::var_os("NO_COLOR").is_none();
        Self {
            inner: Arc::new(SinkInner {
                tty_mode: is_tty,
                spawn_spinner: is_tty,
                use_color,
                verbose,
                forced_size: None,
                name_width: AtomicUsize::new(0),
                state: Mutex::new(BoardState::default()),
                writer: None,
            }),
            started_at: Instant::now(),
            paused_duration: Mutex::new(Duration::ZERO),
            plain_preview_emitted: AtomicBool::new(false),
            spinner_thread: Mutex::new(None),
        }
    }

    /// Creates a non-interactive plain-text sink writing directly to stdout with zero ANSI escapes
    /// even when stdout is attached to a PTY/TTY.
    pub fn new_plain_stdout(verbose: bool) -> Self {
        Self {
            inner: Arc::new(SinkInner {
                tty_mode: false,
                spawn_spinner: false,
                use_color: false,
                verbose,
                forced_size: None,
                name_width: AtomicUsize::new(0),
                state: Mutex::new(BoardState::default()),
                writer: None,
            }),
            started_at: Instant::now(),
            paused_duration: Mutex::new(Duration::ZERO),
            plain_preview_emitted: AtomicBool::new(false),
            spinner_thread: Mutex::new(None),
        }
    }

    /// Creates a deterministic non-TTY plain-text sink writing to an arbitrary `Write` target.
    pub fn new_plain(verbose: bool, writer: Box<dyn Write + Send>) -> Self {
        Self {
            inner: Arc::new(SinkInner {
                tty_mode: false,
                spawn_spinner: false,
                use_color: false,
                verbose,
                forced_size: None,
                name_width: AtomicUsize::new(0),
                state: Mutex::new(BoardState::default()),
                writer: Some(Mutex::new(writer)),
            }),
            started_at: Instant::now(),
            paused_duration: Mutex::new(Duration::ZERO),
            plain_preview_emitted: AtomicBool::new(false),
            spinner_thread: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_tty_for_test(
        verbose: bool,
        use_color: bool,
        term_rows: usize,
        term_cols: usize,
        writer: Box<dyn Write + Send>,
    ) -> Self {
        Self {
            inner: Arc::new(SinkInner {
                tty_mode: true,
                spawn_spinner: false,
                use_color,
                verbose,
                forced_size: Some((term_rows, term_cols)),
                name_width: AtomicUsize::new(0),
                state: Mutex::new(BoardState::default()),
                writer: Some(Mutex::new(writer)),
            }),
            started_at: Instant::now(),
            paused_duration: Mutex::new(Duration::ZERO),
            plain_preview_emitted: AtomicBool::new(false),
            spinner_thread: Mutex::new(None),
        }
    }

    /// Pre-seeds the repository name column alignment width (clamped to a reasonable cap).
    pub fn set_name_width(&self, width: usize) {
        self.inner.set_name_width(width);
    }

    /// Returns whether ANSI styling is active for this sink.
    pub fn use_color(&self) -> bool {
        self.inner.use_color
    }

    /// Pauses active execution timing prior to interactive input (kept for compatibility).
    pub fn pause_timer(&self) -> Instant {
        Instant::now()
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
            match record {
                PromptRecord::Cancelled => {
                    // `inquire` leaves 1 rendered prompt line ending with `\n` on Esc;
                    // account for that row so the next cursor-up redraw never duplicates row 0.
                    state.drawn_lines += 1;
                    self.inner.redraw_tty_locked(&mut state);
                }
                PromptRecord::Interrupted => {
                    // `Ctrl-C` inside a multi-line `Select`/`MultiSelect` prompt may leave the
                    // dropdown rows on screen; never cursor-up redraw a duplicate Top Board.
                    state.drawn_lines = 0;
                    state.finished = true;
                    self.inner.write_bytes(b"\n");
                }
                PromptRecord::SourceBranch(src) => {
                    // `inquire` emitted 1 settled line ending with `\n`.
                    state.drawn_lines += 1;
                    state.pending_source = Some(src.clone());
                    let line = self.inner.style_plan_line(&format!("> Plan: {src} -> ..."));
                    state.upsert_plan_line(line);
                    self.inner.redraw_tty_locked(&mut state);
                }
                PromptRecord::TargetBranch(dst) => {
                    state.drawn_lines += 1;
                    let src = state
                        .pending_source
                        .take()
                        .unwrap_or_else(|| "?".to_string());
                    let line = self
                        .inner
                        .style_plan_line(&format!("> Plan: {src} -> {dst}"));
                    state.upsert_plan_line(line);
                    self.inner.redraw_tty_locked(&mut state);
                }
                PromptRecord::Confirm { prompt, answer } => {
                    state.drawn_lines += 1;
                    let line = self.inner.style_confirm_line(&prompt, answer);
                    state.log_lines.push(line);
                    self.inner.redraw_tty_locked(&mut state);
                }
                PromptRecord::Selection { prompt, answer } => {
                    state.drawn_lines += 1;
                    let line = self.inner.style_selection_line(&prompt, &answer);
                    state.log_lines.push(line);
                    self.inner.redraw_tty_locked(&mut state);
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
            loop {
                thread::sleep(SPINNER_TICK);
                let Ok(mut state) = inner.state.lock() else {
                    break;
                };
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

    fn stop_spinner(&self) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.finished = true;
        }
        if let Ok(mut guard) = self.spinner_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }

    /// Stops any active spinner thread without erasing the already-rendered Top Board, so
    /// subsequent error lines print cleanly below the board.
    pub fn clear_live_zone(&self) {
        self.stop_spinner();
    }

    fn write_plain_post_preview_line(&self, report: &RepoReport) {
        let layout = self.inner.current_layout();
        let name = {
            let disp_w = console::measure_text_width(&report.name);
            let pad = layout.name_width.saturating_sub(disp_w);
            format!("{}{}", report.name, " ".repeat(pad))
        };
        let mut buf = Vec::new();
        match report.push_status {
            PushStatus::Pushed | PushStatus::RebasedAndPushed => {
                let rebased = if report.push_status == PushStatus::RebasedAndPushed {
                    " (rebased)"
                } else {
                    ""
                };
                let range = match (
                    report.prev_target_oid.as_deref(),
                    report.new_target_oid.as_deref(),
                ) {
                    (Some(p), Some(n)) => {
                        let ps: String = p.chars().take(7).collect();
                        let ns: String = n.chars().take(7).collect();
                        format!("  {ps}..{ns}")
                    }
                    _ => String::new(),
                };
                let _ = writeln!(buf, "↑ {name}  pushed{rebased}{range}");
            }
            PushStatus::Failed => {
                let _ = writeln!(buf, "✗ {name}  push failed");
                for detail in extract_bottom_details(report, layout) {
                    let _ = writeln!(buf, "{detail}");
                }
            }
            _ => {
                if report.action == RepoAction::Failed {
                    let _ = writeln!(buf, "✗ {name}  failed");
                    for detail in extract_bottom_details(report, layout) {
                        let _ = writeln!(buf, "{detail}");
                    }
                }
            }
        }
        if !buf.is_empty() {
            self.inner.write_bytes(&buf);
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
                    self.inner
                        .set_name_width(console::measure_text_width(&r.name));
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
            CoreEvent::RepoBoardUpdated(report) => {
                self.inner
                    .set_name_width(console::measure_text_width(&report.name));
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
                self.inner
                    .set_name_width(console::measure_text_width(&repo));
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
                    self.inner
                        .set_name_width(console::measure_text_width(&report.name));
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
                    self.inner
                        .set_name_width(console::measure_text_width(&report.name));
                }
                if !self.inner.tty_mode {
                    self.plain_preview_emitted.store(true, Ordering::Relaxed);
                    let layout = self.inner.current_layout();
                    let mut buf = Vec::new();
                    for report in &reports {
                        let _ = format_repo_settled_with_layout(&mut buf, report, layout);
                    }
                    if !buf.is_empty() {
                        self.inner.write_bytes(&buf);
                    }
                    return;
                }

                let merged = reports
                    .iter()
                    .filter(|r| r.action == RepoAction::Merged)
                    .count();
                let skipped = reports
                    .iter()
                    .filter(|r| r.action == RepoAction::Skipped)
                    .count();
                let failed = reports
                    .iter()
                    .filter(|r| matches!(r.action, RepoAction::Failed | RepoAction::Blocked))
                    .count();

                let summary_suffix = if failed > 0 {
                    format!("(local merge: {merged} merged, {skipped} skipped, {failed} failed)")
                } else {
                    format!("(local merge: {merged} merged, {skipped} skipped)")
                };

                if let Ok(mut state) = self.inner.state.lock() {
                    let layout = self.inner.current_layout();
                    for report in reports {
                        let idx = state.ensure_slot(&report.name);
                        self.inner
                            .append_repo_details_locked(&mut state, &report, layout);
                        state.slots[idx].state = SlotState::Settled(Box::new(report));
                    }

                    // Enrich existing `> Plan: src -> dst` line in place.
                    if let Some(pos) = state
                        .log_lines
                        .iter()
                        .rposition(|line| console::strip_ansi_codes(line).starts_with("> Plan: "))
                    {
                        let stripped =
                            console::strip_ansi_codes(&state.log_lines[pos]).into_owned();
                        let base = stripped
                            .split("  (local merge:")
                            .next()
                            .unwrap_or(&stripped)
                            .trim_end();
                        let enriched = if self.inner.use_color {
                            let dim_suffix = Style::new()
                                .dim()
                                .force_styling(true)
                                .apply_to(&summary_suffix);
                            format!("{}  {dim_suffix}", self.inner.style_plan_line(base))
                        } else {
                            format!("{base}  {summary_suffix}")
                        };
                        state.log_lines[pos] = enriched;
                    } else {
                        let line = self.inner.style_plan_line(&format!(
                            "> Local merge: {merged} merged, {skipped} skipped"
                        ));
                        state.log_lines.push(line);
                    }

                    if !state.prompt_active {
                        self.inner.redraw_tty_locked(&mut state);
                    }
                }
            }
            CoreEvent::RepoFinished(report) => {
                self.inner
                    .set_name_width(console::measure_text_width(&report.name));
                if !self.inner.tty_mode {
                    if self.plain_preview_emitted.load(Ordering::Relaxed) {
                        self.write_plain_post_preview_line(&report);
                    } else {
                        let mut buf = Vec::new();
                        if format_repo_settled_with_layout(
                            &mut buf,
                            &report,
                            self.inner.current_layout(),
                        )
                        .is_ok()
                            && !buf.is_empty()
                        {
                            self.inner.write_bytes(&buf);
                        }
                    }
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
                    if msg.starts_with("> Plan: ") {
                        let already_same = state.log_lines.iter().any(|l| {
                            let plain = console::strip_ansi_codes(l);
                            plain == msg || plain.starts_with(&format!("{msg}  "))
                        });
                        if !already_same {
                            let styled = self.inner.style_plan_line(&msg);
                            state.upsert_plan_line(styled);
                            if !state.prompt_active {
                                self.inner.redraw_tty_locked(&mut state);
                            }
                        }
                    } else {
                        state.log_lines.push(self.inner.style_plan_line(&msg));
                        if !state.prompt_active {
                            self.inner.redraw_tty_locked(&mut state);
                        }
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
                if !self.inner.tty_mode {
                    let mut buf = Vec::new();
                    if format_run_summary(
                        &mut buf,
                        &report,
                        self.active_elapsed(),
                        self.inner.use_color,
                    )
                    .is_ok()
                    {
                        self.inner.write_bytes(&buf);
                    }
                    return;
                }

                let summary_lines =
                    format_run_summary_lines(&report, self.active_elapsed(), self.inner.use_color);
                let resumable_hint = if report.status == OverallStatus::PausedForIntervention
                    && report.checkpoint.as_ref().is_some_and(|cp| cp.resumable)
                {
                    let text = "  hint: resolve conflicts & git add, then run `mgit resume` (or `mgit abort`)";
                    Some(if self.inner.use_color {
                        Style::new()
                            .dim()
                            .force_styling(true)
                            .apply_to(text)
                            .to_string()
                    } else {
                        text.to_string()
                    })
                } else {
                    None
                };
                if let Ok(mut state) = self.inner.state.lock() {
                    state.finished = true;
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
    use super::{DualZoneEventSink, PromptRecord};
    use git_wrapper::DiffStat;
    use mgit_core::{
        CoreEvent, EventSink, ExecutionReport, MergeMode, OverallStatus, PushStatus, RepoAction,
        RepoInitialSnap, RepoReport, RepoSnap, SummaryCounts, WorkspaceSummary,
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

    fn snapshot_frame(sink: &DualZoneEventSink) -> Vec<String> {
        let state = sink.inner.state.lock().expect("lock state");
        let layout = sink.inner.current_layout();
        sink.inner.render_tty_frame(&state, layout, None)
    }

    #[test]
    fn non_tty_plain_sink_emits_only_clean_fact_stream_without_ansi() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink =
            DualZoneEventSink::new_plain(false, Box::new(SharedBuffer(Arc::clone(&storage))));

        sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![RepoInitialSnap {
                name: "alpha".to_string(),
                snap: Some(RepoSnap {
                    branch: Some("main".to_string()),
                    ..Default::default()
                }),
            }],
        });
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
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts::from_repos(&[r]),
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: None,
        })));

        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        assert!(out.contains("✓ alpha  fetched\n"), "output:\n{out}");
        assert!(out.contains("Done in "), "output:\n{out}");
        assert!(out.contains("1 fetched"), "output:\n{out}");
        assert!(!out.contains("0 skipped"), "output:\n{out}");
        assert!(!out.contains("fetching origin"));
    }

    #[test]
    fn plain_stdout_sink_disables_color_and_tty_mode() {
        let sink = DualZoneEventSink::new_plain_stdout(false);
        assert!(!sink.use_color());
        assert!(!sink.inner.tty_mode);
    }

    #[test]
    fn pause_and_resume_timer_excludes_interactive_wait_time() {
        let sink = DualZoneEventSink::new_plain_stdout(false);
        let paused = sink.pause_timer();
        std::thread::sleep(std::time::Duration::from_millis(25));
        sink.resume_timer(paused);
        assert!(
            sink.active_elapsed() < std::time::Duration::from_millis(20),
            "active elapsed should exclude prompt wait time, got {:?}",
            sink.active_elapsed()
        );
    }

    #[test]
    fn tty_top_board_locks_repo_rows_at_indices_0_to_n_across_entire_deploy_lifecycle() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let term_rows = 26;
        let term_cols = 140;
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            term_rows,
            term_cols,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

        // Frame 0: WorkspaceReady locks 4 repos at indices 0..4 + divider at index 4.
        sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![
                RepoInitialSnap {
                    name: "core".to_string(),
                    snap: Some(RepoSnap {
                        branch: Some("feature/auth".to_string()),
                        ..Default::default()
                    }),
                },
                RepoInitialSnap {
                    name: "api".to_string(),
                    snap: Some(RepoSnap {
                        branch: Some("feature/auth".to_string()),
                        ..Default::default()
                    }),
                },
                RepoInitialSnap {
                    name: "gateway".to_string(),
                    snap: Some(RepoSnap {
                        branch: Some("master".to_string()),
                        dirty: true,
                        dirty_files: vec!["notes.md".to_string()],
                        ..Default::default()
                    }),
                },
                RepoInitialSnap {
                    name: "admin".to_string(),
                    snap: Some(RepoSnap {
                        branch: Some("master".to_string()),
                        ..Default::default()
                    }),
                },
            ],
        });

        let frame0 = snapshot_frame(&sink);
        assert_eq!(frame0.len(), 5);
        assert!(frame0[0].starts_with("● core     on feature/auth  clean"));
        assert!(frame0[1].starts_with("● api      on feature/auth  clean"));
        assert!(frame0[2].starts_with("● gateway  on master  dirty (1): notes.md"));
        assert!(frame0[3].starts_with("● admin    on master  clean"));
        assert!(frame0[4].starts_with("────"));

        // Interactive source & target selection fold into single `> Plan: feature/auth -> test`
        let (t1, page1) = sink.begin_prompt();
        assert!((3..=10).contains(&page1));
        sink.end_prompt(t1, PromptRecord::SourceBranch("feature/auth".to_string()));
        let (t2, page2) = sink.begin_prompt();
        assert!((3..=10).contains(&page2));
        sink.end_prompt(t2, PromptRecord::TargetBranch("test".to_string()));

        // RunStarted + deduplicated CoreEvent::Log
        sink.emit(CoreEvent::RunStarted {
            command: "merge".to_string(),
            run_id: "r1".to_string(),
            total_repos: 4,
        });
        sink.emit(CoreEvent::Log("> Plan: feature/auth -> test".to_string()));

        // Frame 1: PrePushPreview updates Top Board rows in place to [local] + enriches Plan line
        let mut core_local =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        core_local.merge_mode = Some(MergeMode::NoWorktree);
        core_local.prev_target_oid = Some("d784804aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        core_local.new_target_oid = Some("444d3a7bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        core_local.diff_stat = Some(DiffStat {
            files: 3,
            insertions: 3,
            deletions: 0,
        });
        core_local.changed_files = vec![
            "src/jwt.rs".to_string(),
            "src/oauth2.rs".to_string(),
            "src/verify.rs".to_string(),
        ];
        core_local.detail = Some("merged `feature/auth` into `test`".to_string());

        let mut api_local = RepoReport::new("api", PathBuf::from("/ws/api"), 1, RepoAction::Merged);
        api_local.merge_mode = Some(MergeMode::NoWorktree);
        api_local.prev_target_oid = Some("65b9b42aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        api_local.new_target_oid = Some("116e6c9bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        api_local.diff_stat = Some(DiffStat {
            files: 2,
            insertions: 2,
            deletions: 0,
        });
        api_local.changed_files = vec!["src/login.rs".to_string(), "src/router.rs".to_string()];
        api_local.detail = Some("merged `feature/auth` into `test`".to_string());

        let mut gw_local = RepoReport::new(
            "gateway",
            PathBuf::from("/ws/gateway"),
            2,
            RepoAction::Merged,
        );
        gw_local.merge_mode = Some(MergeMode::Worktree);
        gw_local.prev_target_oid = Some("b2038b3aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        gw_local.new_target_oid = Some("d5e1f53bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        gw_local.diff_stat = Some(DiffStat {
            files: 2,
            insertions: 2,
            deletions: 0,
        });
        gw_local.changed_files = vec![
            "src/callback.rs".to_string(),
            "src/middleware.rs".to_string(),
        ];
        gw_local.detail = Some("merged `feature/auth` into `test`".to_string());

        let admin_skip =
            RepoReport::new("admin", PathBuf::from("/ws/admin"), 1, RepoAction::Skipped);

        sink.emit(CoreEvent::PrePushPreview(vec![
            core_local.clone(),
            api_local.clone(),
            gw_local.clone(),
            admin_skip.clone(),
        ]));

        let frame1 = snapshot_frame(&sink);
        assert!(
            frame1[0].contains("core")
                && frame1[0].contains("merged")
                && frame1[0].contains("src/jwt.rs"),
            "frame1[0]: {}",
            frame1[0]
        );
        assert!(frame1[1].contains("api") && frame1[1].contains("merged"));
        assert!(frame1[2].contains("gateway") && frame1[2].contains("merged"));
        assert!(frame1[3].contains("admin") && frame1[3].contains("skipped"));
        assert!(frame1[4].starts_with("────"));
        assert_eq!(
            frame1[5],
            "> Plan: feature/auth -> test  (local merge: 3 merged, 1 skipped)"
        );

        // User confirms push
        let (t3, _) = sink.begin_prompt();
        sink.end_prompt(
            t3,
            PromptRecord::Confirm {
                prompt: "Push 3 merged `test` branches?".to_string(),
                answer: true,
            },
        );

        // Frame 2: Pushing in progress preserves merge metadata on row 0 with fixed column
        sink.emit(CoreEvent::RepoProgress {
            repo: "core".to_string(),
            phase: "pushing test".to_string(),
        });
        let frame2 = snapshot_frame(&sink);
        assert!(
            frame2[0].contains("pushing") && frame2[0].contains("d784804..444d3a7"),
            "row 0 during push: {}",
            frame2[0]
        );
        assert_eq!(
            frame1[0].find("d784804..444d3a7"),
            frame2[0].find("d784804..444d3a7")
        );

        // Frame 3: All repos finish pushing & RunFinished appends summary
        let mut core_pushed = core_local;
        core_pushed.push_status = PushStatus::Pushed;
        let mut api_pushed = api_local;
        api_pushed.push_status = PushStatus::Pushed;
        let mut gw_pushed = gw_local;
        gw_pushed.push_status = PushStatus::Pushed;

        sink.emit(CoreEvent::RepoFinished(Box::new(core_pushed.clone())));
        sink.emit(CoreEvent::RepoFinished(Box::new(api_pushed.clone())));
        sink.emit(CoreEvent::RepoFinished(Box::new(gw_pushed.clone())));
        sink.emit(CoreEvent::RepoFinished(Box::new(admin_skip.clone())));

        let final_repos = vec![core_pushed, api_pushed, gw_pushed, admin_skip];
        sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "deploy".to_string(),
            run_id: "r1".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts::from_repos(&final_repos),
            repos: final_repos,
            issues: Vec::new(),
            checkpoint: None,
        })));

        let frame3 = snapshot_frame(&sink);
        // Top 4 repo rows stayed pinned at EXACT indices 0..4 and divider at 4 across every frame!
        assert!(frame3[0].contains("✓ core") && frame3[0].contains("pushed"));
        assert_eq!(
            frame1[0].find("d784804..444d3a7"),
            frame3[0].find("d784804..444d3a7")
        );
        assert!(frame3[1].contains("✓ api") && frame3[1].contains("pushed"));
        assert!(frame3[2].contains("✓ gateway") && frame3[2].contains("pushed"));
        assert!(frame3[3].contains("· admin") && frame3[3].contains("skipped"));
        assert!(frame3[4].starts_with("────"));
        assert_eq!(
            frame3[5],
            "> Plan: feature/auth -> test  (local merge: 3 merged, 1 skipped)"
        );
        assert_eq!(frame3[6], "> Push 3 merged `test` branches? Yes");
        assert!(
            frame3[7].starts_with("Done in ")
                && frame3[7].contains("3 merged & pushed, 1 skipped")
                && !frame3[7].contains("0 conflicts"),
            "summary line: {}",
            frame3[7]
        );

        // Every single line across all frames fits strictly within `term_cols - 1`
        for frame in [&frame0, &frame1, &frame2, &frame3] {
            for line in frame {
                assert!(
                    console::measure_text_width(line) < term_cols,
                    "line exceeded term_cols - 1 ({}): {line}",
                    term_cols - 1
                );
            }
        }
    }

    #[test]
    fn pre_push_preview_in_plain_mode_avoids_duplicating_file_lists_after_confirm() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink =
            DualZoneEventSink::new_plain(false, Box::new(SharedBuffer(Arc::clone(&storage))));

        let mut merged_preview =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        merged_preview.merge_mode = Some(MergeMode::NoWorktree);
        merged_preview.push_status = PushStatus::NotRequested;
        merged_preview.prev_target_oid =
            Some("1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        merged_preview.new_target_oid =
            Some("2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        merged_preview.diff_stat = Some(DiffStat {
            files: 2,
            insertions: 10,
            deletions: 1,
        });
        merged_preview.changed_files = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        merged_preview.detail = Some("merged `feature/auth` into `test`".to_string());

        let skipped = RepoReport::new("admin", PathBuf::from("/ws/admin"), 1, RepoAction::Skipped);

        sink.emit(CoreEvent::PrePushPreview(vec![
            merged_preview.clone(),
            skipped.clone(),
        ]));

        let mut pushed_final = merged_preview.clone();
        pushed_final.push_status = PushStatus::Pushed;
        sink.emit(CoreEvent::RepoFinished(Box::new(pushed_final)));
        sink.emit(CoreEvent::RepoFinished(Box::new(skipped)));

        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        assert_eq!(out.matches("src/a.rs  src/b.rs").count(), 1, "out:\n{out}");
        assert_eq!(out.matches("admin").count(), 1, "out:\n{out}");
        assert!(
            out.contains("↑ core   pushed  1111111..2222222\n"),
            "out:\n{out}"
        );
    }

    #[test]
    fn tty_conflict_preview_settles_board_before_prompt_without_duplicate_details() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            26,
            140,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

        sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![
                RepoInitialSnap {
                    name: "core".to_string(),
                    snap: None,
                },
                RepoInitialSnap {
                    name: "api".to_string(),
                    snap: None,
                },
            ],
        });
        sink.emit(CoreEvent::RunStarted {
            command: "merge".to_string(),
            run_id: "r-conflict".to_string(),
            total_repos: 2,
        });
        sink.emit(CoreEvent::Log(
            "> Plan: feature/conflict-demo -> test".to_string(),
        ));

        let mut core_planned =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Planned);
        core_planned.detail = Some("ready to merge (no-worktree)".to_string());
        let mut api_conflict = RepoReport::new(
            "api",
            PathBuf::from("/ws/api"),
            1,
            RepoAction::ConflictPredicted,
        );
        api_conflict.conflict_files = vec!["README.md".to_string()];

        sink.emit(CoreEvent::PreConflictPreview(vec![
            core_planned,
            api_conflict,
        ]));

        let frame_before_prompt = snapshot_frame(&sink);
        assert!(
            frame_before_prompt[0].contains("planned   ready to merge (no-worktree)"),
            "row 0: {}",
            frame_before_prompt[0]
        );
        assert!(
            frame_before_prompt[1].contains("! api")
                && frame_before_prompt[1].contains("conflict  1 file"),
            "row 1: {}",
            frame_before_prompt[1]
        );
        assert!(frame_before_prompt.iter().any(|l| l == "! api conflict:"));
        assert!(
            frame_before_prompt
                .iter()
                .any(|l| l == "    /ws/api/README.md"),
            "frame:\n{}",
            frame_before_prompt.join("\n")
        );

        let (t, _) = sink.begin_prompt();
        sink.end_prompt(
            t,
            PromptRecord::Confirm {
                prompt: "Materialize predicted conflicts into conflicted repo worktrees?"
                    .to_string(),
                answer: true,
            },
        );

        let mut core_pending =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Skipped);
        core_pending.detail = Some("pending (waiting for conflict resolution)".to_string());
        let mut api_paused = RepoReport::new(
            "api",
            PathBuf::from("/ws/api"),
            1,
            RepoAction::PausedConflict,
        );
        api_paused.conflict_files = vec!["README.md".to_string()];

        sink.emit(CoreEvent::RepoFinished(Box::new(core_pending.clone())));
        sink.emit(CoreEvent::RepoFinished(Box::new(api_paused.clone())));
        let final_repos = vec![core_pending, api_paused];
        sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "merge".to_string(),
            run_id: "r-conflict".to_string(),
            status: OverallStatus::PausedForIntervention,
            exit_code: 2,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts::from_repos(&final_repos),
            repos: final_repos,
            issues: Vec::new(),
            checkpoint: Some(mgit_core::CheckpointMeta {
                path: PathBuf::from(".mgit/runs/r-conflict.json"),
                resumable: true,
            }),
        })));

        let frame_final = snapshot_frame(&sink);
        let readme_count = frame_final
            .iter()
            .filter(|l| l.as_str() == "    /ws/api/README.md")
            .count();
        assert_eq!(readme_count, 1, "frame:\n{}", frame_final.join("\n"));
        assert!(
            frame_final
                .iter()
                .any(|l| l.contains("mgit resume") && l.contains("mgit abort")),
            "expected resume/abort hint in:\n{}",
            frame_final.join("\n")
        );
    }

    #[test]
    fn pre_push_preview_dedup_does_not_swallow_subsequent_push_errors_or_verbose_output() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink = DualZoneEventSink::new_tty_for_test(
            true,
            false,
            26,
            140,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

        let mut preview = RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        preview.raw_outputs.push(mgit_core::RawCommandOutput {
            label: "fetch".to_string(),
            command: "git fetch --prune origin".to_string(),
            exit_code: Some(0),
            stdout: "From origin".to_string(),
            stderr: String::new(),
        });
        sink.emit(CoreEvent::PrePushPreview(vec![preview.clone()]));

        // After push fails, RepoFinished carries both old fetch output AND new push error + raw push stderr.
        let mut failed_final = preview;
        failed_final.push_status = PushStatus::Failed;
        failed_final.issues.push(mgit_core::Issue::error(
            mgit_core::IssueCode::CommandFailed,
            "network timeout pushing origin",
        ));
        failed_final.raw_outputs.push(mgit_core::RawCommandOutput {
            label: "push".to_string(),
            command: "git push origin test".to_string(),
            exit_code: Some(128),
            stdout: String::new(),
            stderr: "fatal: could not read from remote".to_string(),
        });
        sink.emit(CoreEvent::RepoFinished(Box::new(failed_final)));

        let frame = snapshot_frame(&sink);
        let joined = frame.join("\n");
        assert_eq!(joined.matches("[raw:fetch]").count(), 1, "frame:\n{joined}");
        assert!(
            joined.contains("network timeout pushing origin"),
            "subsequent push error must not be swallowed:\n{joined}"
        );
        assert!(
            joined.contains("[raw:push]") && joined.contains("fatal: could not read from remote"),
            "subsequent verbose push output must not be swallowed:\n{joined}"
        );
    }

    #[test]
    fn conflict_file_paths_use_actual_repo_directory_not_display_name() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            26,
            140,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

        let cwd = std::env::current_dir().expect("cwd");
        let mut conflict =
            RepoReport::new("billing", cwd.join("r"), 0, RepoAction::ConflictPredicted);
        conflict.conflict_files = vec!["base.txt".to_string()];

        sink.emit(CoreEvent::PreConflictPreview(vec![conflict]));
        let frame = snapshot_frame(&sink);
        assert!(
            frame.iter().any(|l| l == "    r/base.txt"),
            "expected actual repo dir `r/base.txt`, got:\n{}",
            frame.join("\n")
        );
        assert!(
            !frame.iter().any(|l| l.contains("billing/base.txt")),
            "must not fabricate path from display name:\n{}",
            frame.join("\n")
        );
    }

    #[test]
    fn tall_output_on_short_terminal_does_not_duplicate_board_or_lines_in_scrollback() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let rows = 12usize;
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            rows,
            100,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

        sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![RepoInitialSnap {
                name: "solo".to_string(),
                snap: None,
            }],
        });
        sink.emit(CoreEvent::RunStarted {
            command: "exec".to_string(),
            run_id: "r-tall".to_string(),
            total_repos: 1,
        });
        sink.emit(CoreEvent::RepoProgress {
            repo: "solo".to_string(),
            phase: "running `seq 1 22`".to_string(),
        });

        let mut exec_rep =
            RepoReport::new("solo", PathBuf::from("/ws/solo"), 0, RepoAction::Executed);
        exec_rep.detail = Some("exited with code 0".to_string());
        exec_rep.raw_outputs.push(mgit_core::RawCommandOutput {
            label: "exec".to_string(),
            command: "seq 1 22".to_string(),
            exit_code: Some(0),
            stdout: (1..=22)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            stderr: String::new(),
        });
        sink.emit(CoreEvent::RepoFinished(Box::new(exec_rep.clone())));
        sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "exec".to_string(),
            run_id: "r-tall".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts::from_repos(&[exec_rep.clone()]),
            repos: vec![exec_rep],
            issues: Vec::new(),
            checkpoint: None,
        })));

        // Emulate 12-row terminal viewport + scrollback history.
        let raw = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        let mut scrollback: Vec<String> = Vec::new();
        let mut screen: Vec<String> = vec![String::new(); rows];
        let mut r = 0usize;
        let mut c = 0usize;
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\x1b' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && !bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let param = std::str::from_utf8(&bytes[i + 2..j]).unwrap_or("");
                let cmd = bytes.get(j).copied().unwrap_or(0) as char;
                i = j + 1;
                let n: usize = param.parse().unwrap_or(1);
                match cmd {
                    'A' => r = r.saturating_sub(n),
                    'K' => {
                        let keep: String = screen[r].chars().take(c).collect();
                        screen[r] = keep;
                    }
                    _ => {}
                }
                continue;
            }
            let ch = raw[i..].chars().next().expect("char");
            i += ch.len_utf8();
            match ch {
                '\r' => c = 0,
                '\n' => {
                    if r + 1 >= rows {
                        scrollback.push(screen.remove(0));
                        screen.push(String::new());
                    } else {
                        r += 1;
                    }
                    c = 0;
                }
                _ => {
                    while screen[r].chars().count() < c {
                        screen[r].push(' ');
                    }
                    let mut chars: Vec<char> = screen[r].chars().collect();
                    if c < chars.len() {
                        chars[c] = ch;
                    } else {
                        chars.push(ch);
                    }
                    screen[r] = chars.into_iter().collect();
                    c += 1;
                }
            }
        }

        let mut history = scrollback;
        history.extend(screen.into_iter().filter(|l| !l.is_empty()));
        let full = history.join("\n");
        assert_eq!(
            history.iter().filter(|l| l.starts_with("✓ solo")).count(),
            1,
            "repo row must appear strictly once in terminal history:\n{full}"
        );
        assert_eq!(
            history.iter().filter(|l| l.as_str() == "    1").count(),
            1,
            "first exec output line must appear strictly once:\n{full}"
        );
        assert_eq!(
            history.iter().filter(|l| l.as_str() == "    22").count(),
            1,
            "last exec output line must appear strictly once:\n{full}"
        );
    }

    #[test]
    fn exec_preserves_duplicate_and_blank_lines_in_tty_and_plain_mode() {
        let mut exec_rep =
            RepoReport::new("solo", PathBuf::from("/ws/solo"), 0, RepoAction::Executed);
        exec_rep.raw_outputs.push(mgit_core::RawCommandOutput {
            label: "exec".to_string(),
            command: "printf 'hi\\nhi\\n\\ndone\\n'".to_string(),
            exit_code: Some(0),
            stdout: "hi\nhi\n\ndone\n".to_string(),
            stderr: String::new(),
        });

        // TTY mode
        let tty_buf = Arc::new(Mutex::new(Vec::new()));
        let tty_sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            24,
            100,
            Box::new(SharedBuffer(Arc::clone(&tty_buf))),
        );
        tty_sink.emit(CoreEvent::RunStarted {
            command: "exec".to_string(),
            run_id: "r-exec".to_string(),
            total_repos: 1,
        });
        tty_sink.emit(CoreEvent::RepoFinished(Box::new(exec_rep.clone())));
        let frame = snapshot_frame(&tty_sink);
        let tail: Vec<&str> = frame.iter().skip(3).map(String::as_str).collect();
        assert_eq!(
            tail,
            vec!["    hi", "    hi", "", "    done"],
            "TTY frame:\n{}",
            frame.join("\n")
        );

        // Plain mode
        let plain_buf = Arc::new(Mutex::new(Vec::new()));
        let plain_sink =
            DualZoneEventSink::new_plain(false, Box::new(SharedBuffer(Arc::clone(&plain_buf))));
        plain_sink.emit(CoreEvent::RepoFinished(Box::new(exec_rep)));
        let plain = String::from_utf8(plain_buf.lock().expect("lock").clone()).expect("utf8");
        assert_eq!(plain, "✓ solo  executed\n    hi\n    hi\n\n    done\n");
    }

    #[test]
    fn cancelled_prompt_does_not_duplicate_top_board_row_zero() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let rows = 14usize;
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            rows,
            100,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

        sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![
                RepoInitialSnap {
                    name: "core".to_string(),
                    snap: Some(RepoSnap {
                        branch: Some("master".to_string()),
                        ..Default::default()
                    }),
                },
                RepoInitialSnap {
                    name: "api".to_string(),
                    snap: Some(RepoSnap {
                        branch: Some("master".to_string()),
                        ..Default::default()
                    }),
                },
            ],
        });

        let (t, _) = sink.begin_prompt();
        // Simulate inquire printing the cancelled prompt line ending with `\n`.
        sink.inner.write_bytes(b"? Push 2 merged branches? (Y/n)\n");
        sink.end_prompt(t, PromptRecord::Cancelled);

        let raw = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        let mut screen: Vec<String> = vec![String::new(); rows];
        let mut r = 0usize;
        let mut c = 0usize;
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\x1b' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && !bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let param = std::str::from_utf8(&bytes[i + 2..j]).unwrap_or("");
                let cmd = bytes.get(j).copied().unwrap_or(0) as char;
                i = j + 1;
                let n: usize = param.parse().unwrap_or(1);
                match cmd {
                    'A' => r = r.saturating_sub(n),
                    'K' => {
                        let keep: String = screen[r].chars().take(c).collect();
                        screen[r] = keep;
                    }
                    _ => {}
                }
                continue;
            }
            let ch = raw[i..].chars().next().expect("char");
            i += ch.len_utf8();
            match ch {
                '\r' => c = 0,
                '\n' => {
                    if r + 1 < rows {
                        r += 1;
                    }
                    c = 0;
                }
                _ => {
                    while screen[r].chars().count() < c {
                        screen[r].push(' ');
                    }
                    let mut chars: Vec<char> = screen[r].chars().collect();
                    if c < chars.len() {
                        chars[c] = ch;
                    } else {
                        chars.push(ch);
                    }
                    screen[r] = chars.into_iter().collect();
                    c += 1;
                }
            }
        }

        let core_rows = screen
            .iter()
            .filter(|line| line.starts_with("● core"))
            .count();
        assert_eq!(
            core_rows,
            1,
            "Top Board row 0 must appear strictly once after Esc cancel:\n{}",
            screen.join("\n")
        );
    }

    #[test]
    fn tty_conflict_details_include_diff_check_marker_reason() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            24,
            100,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );
        sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![RepoInitialSnap {
                name: "a".to_string(),
                snap: Some(RepoSnap {
                    branch: Some("main".to_string()),
                    ..Default::default()
                }),
            }],
        });
        let mut rep = RepoReport::new("a", PathBuf::from("/ws/a"), 0, RepoAction::PausedConflict);
        rep.conflict_files = vec!["f".to_string()];
        rep.issues.push(
            mgit_core::Issue::error(
                mgit_core::IssueCode::DiffCheckFailed,
                "conflict markers remain in `a`: f:1",
            )
            .with_files(vec!["f".to_string()]),
        );
        sink.emit(CoreEvent::RepoFinished(Box::new(rep)));
        let rendered = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(
            rendered.contains("conflict markers remain in `a`: f:1"),
            "TTY conflict details must include DiffCheckFailed reason:\n{rendered}"
        );
    }

    #[test]
    fn plain_sink_strips_osc_hyperlinks_charset_escapes_and_raw_esc() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink =
            DualZoneEventSink::new_plain(false, Box::new(SharedBuffer(Arc::clone(&storage))));
        sink.emit(CoreEvent::Warning(
            "link \x1b]8;;https://example.test\x1b\\click\x1b]8;;\x1b\\ reset\x1b(B ok".to_string(),
        ));
        let rendered = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(
            !rendered.contains('\x1b'),
            "plain sink must never emit ESC bytes: {rendered:?}"
        );
        assert!(
            rendered.contains("link click reset ok"),
            "rendered: {rendered:?}"
        );
    }
}
