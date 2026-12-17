use super::state::{
    ActivePlanLine, BoardState, LocalMergeCounts, SPINNER_FRAMES, SinkInner, SlotState,
};
use crate::format::{
    LayoutOpts, clamp_single_line, extract_bottom_details, format_board_active_line,
    format_board_initial_line, format_board_settled_line, strip_ansi,
};
use console::Style;
use mogit_core::{IssueCode, RepoAction, RepoReport};
use std::fmt::Write as FmtWrite;
use std::path::Path;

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

impl SinkInner {
    pub(super) fn style_plan_line(&self, text: &str) -> String {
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

    pub(super) fn format_active_plan_line(&self, plan: &ActivePlanLine) -> String {
        let base = match (plan.step, plan.target.as_deref()) {
            (Some((idx, total)), Some(dst)) => {
                format!("> Step {idx}/{total}: {} -> {dst}", plan.source)
            }
            (Some((idx, total)), None) => format!("> Step {idx}/{total}: {} -> ...", plan.source),
            (None, Some(dst)) => format!("> Plan: {} -> {dst}", plan.source),
            (None, None) => format!("> Plan: {} -> ...", plan.source),
        };
        let styled_base = self.style_plan_line(&base);
        let Some(counts) = plan.local_summary else {
            return styled_base;
        };
        let suffix = if counts.failed > 0 {
            format!(
                "(local merge: {} merged, {} skipped, {} failed)",
                counts.merged, counts.skipped, counts.failed
            )
        } else {
            format!(
                "(local merge: {} merged, {} skipped)",
                counts.merged, counts.skipped
            )
        };
        if self.use_color {
            let dim_suffix = Style::new().dim().force_styling(true).apply_to(&suffix);
            format!("{styled_base}  {dim_suffix}")
        } else {
            format!("{styled_base}  {suffix}")
        }
    }

    pub(super) fn set_plan_source_locked(&self, state: &mut BoardState, source: String) {
        if let Some(plan) = state.active_plan.as_mut()
            && plan.step.is_none()
            && plan.log_index < state.log_lines.len()
        {
            plan.source = source;
            plan.target = None;
            plan.local_summary = None;
            let idx = plan.log_index;
            let rendered = self.format_active_plan_line(plan);
            state.log_lines[idx] = rendered;
        } else {
            let idx = state.log_lines.len();
            let plan = ActivePlanLine {
                log_index: idx,
                source,
                target: None,
                step: None,
                local_summary: None,
            };
            state.log_lines.push(self.format_active_plan_line(&plan));
            state.active_plan = Some(plan);
        }
    }

    pub(super) fn set_plan_target_locked(&self, state: &mut BoardState, target: String) {
        if let Some(plan) = state.active_plan.as_mut()
            && plan.step.is_none()
            && plan.log_index < state.log_lines.len()
        {
            plan.target = Some(target);
            let idx = plan.log_index;
            let rendered = self.format_active_plan_line(plan);
            state.log_lines[idx] = rendered;
        } else {
            let idx = state.log_lines.len();
            let plan = ActivePlanLine {
                log_index: idx,
                source: "?".to_string(),
                target: Some(target),
                step: None,
                local_summary: None,
            };
            state.log_lines.push(self.format_active_plan_line(&plan));
            state.active_plan = Some(plan);
        }
    }

    pub(super) fn apply_plan_announced_locked(
        &self,
        state: &mut BoardState,
        source: String,
        target: String,
        step: Option<(usize, usize)>,
    ) -> bool {
        if step.is_none()
            && let Some(plan) = state.active_plan.as_mut()
            && plan.step.is_none()
            && plan.log_index < state.log_lines.len()
        {
            if plan.source == source && plan.target.as_deref() == Some(target.as_str()) {
                return false;
            }
            plan.source = source;
            plan.target = Some(target);
            plan.local_summary = None;
            let idx = plan.log_index;
            state.log_lines[idx] = self.format_active_plan_line(plan);
            return true;
        }
        let idx = state.log_lines.len();
        let plan = ActivePlanLine {
            log_index: idx,
            source,
            target: Some(target),
            step,
            local_summary: None,
        };
        state.log_lines.push(self.format_active_plan_line(&plan));
        state.active_plan = Some(plan);
        true
    }

    pub(super) fn apply_local_merge_summary_locked(
        &self,
        state: &mut BoardState,
        counts: LocalMergeCounts,
    ) {
        if let Some(plan) = state.active_plan.as_mut()
            && plan.step.is_none()
            && plan.log_index < state.log_lines.len()
        {
            plan.local_summary = Some(counts);
            let idx = plan.log_index;
            state.log_lines[idx] = self.format_active_plan_line(plan);
        } else {
            let line = self.style_plan_line(&format!(
                "> Local merge: {} merged, {} skipped",
                counts.merged, counts.skipped
            ));
            state.log_lines.push(line);
        }
    }

    pub(super) fn style_confirm_line(&self, prompt: &str, answer: bool) -> String {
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

    pub(super) fn style_selection_line(&self, prompt: &str, answer: &str) -> String {
        if !self.use_color {
            return format!("> {prompt} {answer}");
        }
        let arrow = Style::new().dim().force_styling(true).apply_to(">");
        let styled_ans = Style::new().cyan().force_styling(true).apply_to(answer);
        format!("{arrow} {prompt} {styled_ans}")
    }

    pub(super) fn render_tty_frame(
        &self,
        state: &BoardState,
        layout: LayoutOpts,
        max_rows: Option<usize>,
    ) -> Vec<String> {
        let max_cols = layout.term_cols.saturating_sub(1).max(20);
        let spinner = SPINNER_FRAMES[state.spinner_idx % SPINNER_FRAMES.len()];
        let mut board_lines = Vec::with_capacity(state.slots.len() + 1);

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

        let log_lines: Vec<String> = state
            .log_lines
            .iter()
            .map(|log_line| clamp_single_line(log_line, max_cols, self.use_color))
            .collect();

        if let Some(cap) = max_rows
            && board_lines.len() + log_lines.len() > cap
        {
            return self.cap_tty_frame_rows(board_lines, log_lines, cap, max_cols);
        }

        board_lines.extend(log_lines);
        board_lines
    }

    fn cap_tty_frame_rows(
        &self,
        board_lines: Vec<String>,
        log_lines: Vec<String>,
        cap: usize,
        max_cols: usize,
    ) -> Vec<String> {
        let style_dim = |marker: String| -> String {
            let s = if self.use_color {
                Style::new()
                    .dim()
                    .force_styling(true)
                    .apply_to(&marker)
                    .to_string()
            } else {
                marker
            };
            clamp_single_line(&s, max_cols, self.use_color)
        };

        let mut out = Vec::with_capacity(cap);
        if board_lines.len() < cap {
            out.extend(board_lines);
            let avail_log = cap - out.len();
            if avail_log == 1 {
                out.push(style_dim(format!("  … (+{} log lines)", log_lines.len())));
            } else {
                let tail_count = avail_log - 1;
                let hidden = log_lines.len().saturating_sub(tail_count);
                out.push(style_dim(format!("  … (+{hidden} earlier lines)")));
                out.extend(log_lines.into_iter().skip(hidden));
            }
        } else {
            let keep = cap.saturating_sub(1);
            let hidden = board_lines.len() + log_lines.len() - keep;
            out.extend(board_lines.into_iter().take(keep));
            out.push(style_dim(format!("  … (+{hidden} more rows)")));
        }
        out
    }

    pub(super) fn redraw_tty_locked(&self, state: &mut BoardState) {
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
            state.drawn_lines = 0;
            state.log_lines.clear();
            state.active_plan = None;
        } else {
            state.drawn_lines = new_h;
        }
    }

    pub(super) fn append_repo_details_locked(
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
            self.extract_operator_conflict_details(report, layout)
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
            let key = strip_ansi(&line);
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

    fn extract_operator_conflict_details(
        &self,
        report: &RepoReport,
        layout: LayoutOpts,
    ) -> Vec<String> {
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
            if issue.code == IssueCode::DiffCheckFailed {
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
                        strip_ansi(trimmed)
                    };
                    prefixed.push(format!("    {clean}"));
                }
            }
        }
        if layout.verbose && !report.raw_outputs.is_empty() {
            for line in extract_bottom_details(report, layout) {
                let stripped = strip_ansi(&line);
                if stripped.trim_start().starts_with("[raw:") || stripped.starts_with("      ") {
                    prefixed.push(line);
                }
            }
        }
        prefixed
    }
}

#[cfg(test)]
mod tests {
    use crate::format::display_width;
    use crate::sink::{DualZoneEventSink, PromptRecord};
    use mogit_core::{
        CoreEvent, EventSink, ExecutionReport, MergeMode, OverallStatus, PushStatus, RepoAction,
        RepoBoardHint, RepoInitialSnap, RepoReport, RepoSnap, SummaryCounts, WorkspaceSummary,
    };
    use mogit_git::DiffStat;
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

    fn emulate_viewport(raw: &str, rows: usize, capture_scrollback: bool) -> Vec<String> {
        let mut scrollback: Vec<String> = Vec::new();
        let mut screen: Vec<String> = vec![String::new(); rows];
        let (mut r, mut c, mut i) = (0usize, 0usize, 0usize);
        let bytes = raw.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'\x1b' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && !bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let n: usize = std::str::from_utf8(&bytes[i + 2..j])
                    .unwrap_or("")
                    .parse()
                    .unwrap_or(1);
                let cmd = bytes.get(j).copied().unwrap_or(0) as char;
                i = j + 1;
                match cmd {
                    'A' => r = r.saturating_sub(n),
                    'K' => screen[r] = screen[r].chars().take(c).collect(),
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
                        if capture_scrollback {
                            scrollback.push(screen.remove(0));
                            screen.push(String::new());
                        }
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
        if capture_scrollback {
            scrollback.extend(screen.into_iter().filter(|l| !l.is_empty()));
            scrollback
        } else {
            screen
        }
    }

    #[test]
    fn tty_top_board_locks_repo_rows_across_entire_deploy_lifecycle_with_typed_plan_events() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let (term_rows, term_cols) = (26, 140);
        let sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            term_rows,
            term_cols,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );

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

        let (t1, _) = sink.begin_prompt();
        sink.end_prompt(t1, PromptRecord::SourceBranch("feature/auth".to_string()));
        let (t2, _) = sink.begin_prompt();
        sink.end_prompt(t2, PromptRecord::TargetBranch("test".to_string()));

        sink.emit(CoreEvent::RunStarted {
            command: "deploy".to_string(),
            run_id: "r1".to_string(),
            total_repos: 4,
        });
        sink.emit(CoreEvent::PlanAnnounced {
            source: "feature/auth".to_string(),
            target: "test".to_string(),
            step: None,
        });

        let make_merged = |name: &str, tier: u32, prev: &str, new: &str, file: &str| {
            let mut r = RepoReport::new(
                name,
                PathBuf::from(format!("/ws/{name}")),
                tier,
                RepoAction::Merged,
            );
            r.merge_mode = Some(MergeMode::NoWorktree);
            r.prev_target_oid = Some(prev.to_string());
            r.new_target_oid = Some(new.to_string());
            r.diff_stat = Some(DiffStat {
                files: 1,
                insertions: 2,
                deletions: 0,
            });
            r.changed_files = vec![file.to_string()];
            r.display_meta.target_branch = Some("test".to_string());
            r
        };
        let core_local = make_merged(
            "core",
            0,
            "d784804aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "444d3a7bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "src/jwt.rs",
        );
        let api_local = make_merged(
            "api",
            1,
            "65b9b42aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "116e6c9bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "src/login.rs",
        );
        let gw_local = make_merged(
            "gateway",
            2,
            "b2038b3aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "d5e1f53bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "src/callback.rs",
        );
        let admin_skip =
            RepoReport::new("admin", PathBuf::from("/ws/admin"), 1, RepoAction::Skipped);

        sink.emit(CoreEvent::PrePushPreview(vec![
            core_local.clone(),
            api_local.clone(),
            gw_local.clone(),
            admin_skip.clone(),
        ]));

        let frame1 = snapshot_frame(&sink);
        assert_eq!(
            frame1[5],
            "> Plan: feature/auth -> test  (local merge: 3 merged, 1 skipped)"
        );

        let (t3, _) = sink.begin_prompt();
        sink.end_prompt(
            t3,
            PromptRecord::Confirm {
                prompt: "Push 3 merged `test` branches?".to_string(),
                answer: true,
            },
        );
        sink.emit(CoreEvent::RepoProgress {
            repo: "core".to_string(),
            phase: "pushing test".to_string(),
        });
        let frame2 = snapshot_frame(&sink);
        assert_eq!(
            frame1[0].find("d784804..444d3a7"),
            frame2[0].find("d784804..444d3a7")
        );

        let mut core_pushed = core_local;
        core_pushed.push_status = PushStatus::Pushed;
        let mut api_pushed = api_local;
        api_pushed.push_status = PushStatus::Pushed;
        let mut gw_pushed = gw_local;
        gw_pushed.push_status = PushStatus::Pushed;

        for rep in [&core_pushed, &api_pushed, &gw_pushed, &admin_skip] {
            sink.emit(CoreEvent::RepoFinished(Box::new(rep.clone())));
        }
        let final_repos = vec![core_pushed, api_pushed, gw_pushed, admin_skip];
        sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "deploy".to_string(),
            run_id: "r1".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary::default(),
            summary: SummaryCounts::from_repos(&final_repos),
            repos: final_repos,
            issues: Vec::new(),
            checkpoint: None,
        })));

        let frame3 = snapshot_frame(&sink);
        assert!(frame3[0].contains("✓ core") && frame3[0].contains("pushed"));
        assert!(frame3[7].contains("3 merged & pushed, 1 skipped"));
        for line in &frame3 {
            assert!(display_width(line) < term_cols);
        }
    }

    #[test]
    fn tty_conflict_preview_dedup_operator_paths_scrollback_and_cancelled_prompt() {
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink = DualZoneEventSink::new_tty_for_test(
            true,
            false,
            26,
            140,
            Box::new(SharedBuffer(Arc::clone(&storage))),
        );
        let cwd = std::env::current_dir().expect("cwd");
        let mut conflict = RepoReport::new("billing", cwd.join("r"), 0, RepoAction::PausedConflict);
        conflict.conflict_files = vec!["base.txt".to_string()];
        conflict.issues.push(
            mogit_core::Issue::error(
                mogit_core::IssueCode::DiffCheckFailed,
                "conflict markers remain in `billing`: base.txt:1",
            )
            .with_files(vec!["base.txt".to_string()]),
        );
        sink.emit(CoreEvent::PreConflictPreview(vec![conflict.clone()]));
        sink.emit(CoreEvent::RepoFinished(Box::new(conflict)));

        let mut core_pending =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Skipped);
        core_pending.display_meta.board_hint = Some(RepoBoardHint::NotStarted);
        sink.emit(CoreEvent::RepoFinished(Box::new(core_pending)));

        let frame = snapshot_frame(&sink);
        assert_eq!(
            frame
                .iter()
                .filter(|l| l.as_str() == "    r/base.txt")
                .count(),
            1
        );
        assert!(frame.iter().any(|l| l.contains("conflict markers remain")));
        assert!(frame.iter().any(|l| l.contains("waiting   not started")));

        // Tall output on short 12-row terminal never duplicates rows in scrollback
        let tall_buf = Arc::new(Mutex::new(Vec::new()));
        let tall_sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            12,
            100,
            Box::new(SharedBuffer(Arc::clone(&tall_buf))),
        );
        tall_sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![RepoInitialSnap {
                name: "solo".to_string(),
                snap: None,
            }],
        });
        let mut exec_rep =
            RepoReport::new("solo", PathBuf::from("/ws/solo"), 0, RepoAction::Executed);
        exec_rep.raw_outputs.push(mogit_core::RawCommandOutput {
            label: "exec".to_string(),
            command: "seq 1 22".to_string(),
            exit_code: Some(0),
            stdout: (1..=22)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
            stderr: String::new(),
        });
        tall_sink.emit(CoreEvent::RepoFinished(Box::new(exec_rep.clone())));
        tall_sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "exec".to_string(),
            run_id: "r-tall".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary::default(),
            summary: SummaryCounts::from_repos(std::slice::from_ref(&exec_rep)),
            repos: vec![exec_rep],
            issues: Vec::new(),
            checkpoint: None,
        })));
        let raw_tall = String::from_utf8(tall_buf.lock().expect("lock").clone()).expect("utf8");
        let history = emulate_viewport(&raw_tall, 12, true);
        assert_eq!(
            history.iter().filter(|l| l.starts_with("✓ solo")).count(),
            1
        );
        assert_eq!(history.iter().filter(|l| l.as_str() == "    22").count(), 1);

        // Cancelled prompt does not duplicate row 0
        let cancel_buf = Arc::new(Mutex::new(Vec::new()));
        let cancel_sink = DualZoneEventSink::new_tty_for_test(
            false,
            false,
            14,
            100,
            Box::new(SharedBuffer(Arc::clone(&cancel_buf))),
        );
        cancel_sink.emit(CoreEvent::WorkspaceReady {
            repos: vec![RepoInitialSnap {
                name: "core".to_string(),
                snap: Some(RepoSnap {
                    branch: Some("master".to_string()),
                    ..Default::default()
                }),
            }],
        });
        let (t, _) = cancel_sink.begin_prompt();
        cancel_sink.inner.write_bytes(b"? Push? (Y/n)\n");
        cancel_sink.end_prompt(t, PromptRecord::Cancelled);
        let raw_cancel = String::from_utf8(cancel_buf.lock().expect("lock").clone()).expect("utf8");
        let screen = emulate_viewport(&raw_cancel, 14, false);
        assert_eq!(screen.iter().filter(|l| l.starts_with("● core")).count(), 1);
    }
}
