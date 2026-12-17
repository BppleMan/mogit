use crate::format::{LayoutOpts, strip_ansi};
use console::Term;
use mogit_core::{RepoReport, RepoSnap};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub(super) const MAX_ALIGNED_NAME_WIDTH: usize = 28;
pub(super) const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub(super) const SPINNER_TICK: Duration = Duration::from_millis(80);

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

pub(super) enum SlotState {
    Initial(Option<RepoSnap>),
    Active {
        phase: String,
        prev_settled: Option<Box<RepoReport>>,
    },
    Settled(Box<RepoReport>),
}

pub(super) struct RepoSlot {
    pub name: String,
    pub state: SlotState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalMergeCounts {
    pub merged: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActivePlanLine {
    pub log_index: usize,
    pub source: String,
    pub target: Option<String>,
    pub step: Option<(usize, usize)>,
    pub local_summary: Option<LocalMergeCounts>,
}

#[derive(Default)]
pub(super) struct BoardState {
    pub slots: Vec<RepoSlot>,
    pub slot_index: HashMap<String, usize>,
    pub log_lines: Vec<String>,
    pub emitted_detail_counts: HashMap<String, HashMap<String, usize>>,
    pub active_plan: Option<ActivePlanLine>,
    pub drawn_lines: usize,
    pub prompt_active: bool,
    pub spinner_idx: usize,
    pub finished: bool,
}

impl BoardState {
    pub fn ensure_slot(&mut self, name: &str) -> usize {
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

    pub fn has_active_slot(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot.state, SlotState::Active { .. }))
    }
}

pub(super) struct SinkInner {
    pub tty_mode: bool,
    pub spawn_spinner: bool,
    pub use_color: bool,
    pub verbose: bool,
    pub forced_size: Option<(usize, usize)>,
    pub name_width: AtomicUsize,
    pub state: Mutex<BoardState>,
    pub spinner_cv: Condvar,
    pub writer: Option<Mutex<Box<dyn Write + Send>>>,
}

impl SinkInner {
    pub fn set_name_width(&self, width: usize) {
        self.name_width
            .fetch_max(width.min(MAX_ALIGNED_NAME_WIDTH), Ordering::Relaxed);
    }

    pub fn terminal_size(&self) -> (usize, usize) {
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

    pub fn current_layout(&self) -> LayoutOpts {
        let (_rows, cols) = self.terminal_size();
        LayoutOpts {
            name_width: self.name_width.load(Ordering::Relaxed),
            term_cols: cols,
            verbose: self.verbose,
            use_color: self.use_color,
        }
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        let cleaned_buf: Option<Vec<u8>> =
            if !self.tty_mode && !self.use_color && bytes.contains(&0x1b) {
                let text = String::from_utf8_lossy(bytes);
                Some(strip_ansi(&text).into_bytes())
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
}
