use crate::TuiError;
use console::Style;
use git_wrapper::{MergePreview, RefRelation};
use mgit_core::{
    CompareInfo, ExecutionReport, IssueCode, IssueSeverity, OverallStatus, PushStatus, RepoAction,
    RepoReport, RepoSnap,
};
use std::io::Write;
use std::time::Duration;

/// Terminal layout parameters controlling repo column alignment and single-row clamping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOpts {
    pub name_width: usize,
    pub term_cols: usize,
    pub max_file_lines: usize,
    pub verbose: bool,
    pub use_color: bool,
}

impl LayoutOpts {
    pub fn default_for(verbose: bool, use_color: bool) -> Self {
        Self {
            name_width: 0,
            term_cols: 120,
            max_file_lines: 1,
            verbose,
            use_color,
        }
    }
}

fn styled(text: &str, style: Style, use_color: bool) -> String {
    if use_color {
        style.force_styling(true).apply_to(text).to_string()
    } else {
        text.to_string()
    }
}

fn format_padded_name(name: &str, width: usize, use_color: bool) -> String {
    let disp_w = console::measure_text_width(name);
    let pad = width.saturating_sub(disp_w);
    let styled_name = styled(name, Style::new().bold(), use_color);
    if pad == 0 {
        styled_name
    } else {
        format!("{styled_name}{}", " ".repeat(pad))
    }
}

fn short_oid(oid: &str) -> &str {
    match oid.char_indices().nth(7) {
        Some((idx, _)) => &oid[..idx],
        None => oid,
    }
}

fn format_oid_range(prev: Option<&str>, new: Option<&str>) -> Option<String> {
    match (prev, new) {
        (Some(p), Some(n)) => Some(format!("{}..{}", short_oid(p), short_oid(n))),
        (None, Some(n)) => Some(short_oid(n).to_string()),
        _ => None,
    }
}

/// Strips ANSI CSI (`\x1b[...`), OSC (`\x1b]...(\x07|\x1b\\)`), 3-byte charset designator
/// (`\x1b(B`), 2-byte escapes, and stray `\x1b` bytes so non-interactive / plain stdout is
/// strictly free of terminal escape sequences.
pub fn strip_all_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Returns the terminal display width of `s` (accounting for wide CJK characters).
pub fn display_width(s: &str) -> usize {
    console::measure_text_width(s)
}

/// Guarantees that a rendered terminal line occupies strictly one physical row (display width
/// `<= max_cols.max(20)`) with no embedded newlines, preventing soft-wrapping from shifting
/// cursor row counts in the fixed Top Board.
pub fn clamp_single_line(line: &str, max_cols: usize, use_color: bool) -> String {
    let mut sanitized = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\r' => {}
            '\n' => sanitized.push(' '),
            '\t' => sanitized.push_str("    "),
            _ => sanitized.push(c),
        }
    }
    let limit = max_cols.max(20);
    if console::measure_text_width(&sanitized) <= limit {
        return sanitized;
    }
    let mut truncated = console::truncate_str(&sanitized, limit, "…").into_owned();
    if use_color && !truncated.ends_with("\x1b[0m") {
        truncated.push_str("\x1b[0m");
    }
    truncated
}

/// Packs file paths horizontally separated by two spaces into `avail_cols`, appending
/// `  ... (+K more)` when paths exceed the remaining row budget.
pub fn format_inline_files(files: &[String], avail_cols: usize) -> String {
    if files.is_empty() || avail_cols < 8 {
        return String::new();
    }

    let mut items: Vec<&str> = Vec::new();
    let mut line_len = 0usize;

    for (idx, file) in files.iter().enumerate() {
        let item = file.as_str();
        let item_w = console::measure_text_width(item);
        let sep_w = if items.is_empty() { 0 } else { 2 };
        let next_len = line_len + sep_w + item_w;
        let remaining_after = files.len() - (idx + 1);
        let overflow_w = if remaining_after > 0 {
            format!("  ... (+{remaining_after} more)").len()
        } else {
            0
        };

        if next_len + overflow_w > avail_cols {
            break;
        }

        items.push(item);
        line_len = next_len;
    }

    if items.is_empty() {
        if files.len() == 1 {
            return console::truncate_str(&files[0], avail_cols, "…").into_owned();
        }
        let summary = format!("... (+{} more)", files.len());
        return if summary.len() <= avail_cols {
            summary
        } else {
            String::new()
        };
    }

    let mut rendered = items.join("  ");
    if items.len() < files.len() {
        let overflow = files.len() - items.len();
        rendered.push_str(&format!("  ... (+{overflow} more)"));
    }
    rendered
}

fn extract_merge_target(detail: Option<&str>) -> Option<&str> {
    let text = detail?;
    let marker = " into `";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find('`')?;
    let target = &rest[..end];
    if target.is_empty() {
        None
    } else {
        Some(target)
    }
}

fn extract_backticked_token(text: &str) -> Option<&str> {
    let start = text.find('`')? + 1;
    let rest = &text[start..];
    let end = rest.find('`')?;
    let tok = &rest[..end];
    if tok.is_empty() { None } else { Some(tok) }
}

fn format_in_progress_op(op: git_wrapper::InProgressOp) -> &'static str {
    match op {
        git_wrapper::InProgressOp::Merging => "merging",
        git_wrapper::InProgressOp::Rebasing => "rebasing",
        git_wrapper::InProgressOp::CherryPicking => "cherry-picking",
        git_wrapper::InProgressOp::Reverting => "reverting",
        git_wrapper::InProgressOp::Bisecting => "bisecting",
    }
}

fn format_ahead_behind(ahead: usize, behind: usize) -> Option<String> {
    match (ahead, behind) {
        (0, 0) => None,
        (a, 0) => Some(format!("ahead {a}")),
        (0, b) => Some(format!("behind {b}")),
        (a, b) => Some(format!("ahead {a}, behind {b}")),
    }
}

fn format_skip_reason(report: &RepoReport) -> String {
    if let Some(issue) = report.issues.first() {
        return match issue.code {
            IssueCode::MissingSourceBranch => extract_backticked_token(&issue.message)
                .map(|branch| format!("no {branch}"))
                .unwrap_or_else(|| "missing source branch".to_string()),
            IssueCode::AlreadyMerged => "already merged".to_string(),
            IssueCode::NoTreeChange => "no tree change".to_string(),
            IssueCode::DirtyWorktree => "dirty worktree".to_string(),
            _ => issue.message.clone(),
        };
    }
    if let Some(detail) = &report.detail {
        let trimmed = detail.trim();
        if let Some(inner) = trimmed
            .strip_prefix("skipped (")
            .and_then(|s| s.strip_suffix(')'))
        {
            return inner.to_string();
        }
        if trimmed != "skipped" {
            return trimmed.to_string();
        }
    }
    "up to date".to_string()
}

fn format_compare_tag(compare: &CompareInfo) -> String {
    let rel = match &compare.relation {
        RefRelation::Same { .. } => "same".to_string(),
        RefRelation::AlreadyMerged { .. } => "already-merged".to_string(),
        RefRelation::FastForwardable { ahead, .. } => format!("ff +{ahead}"),
        RefRelation::Diverged { ahead, behind, .. } => format!("diverged +{ahead}/-{behind}"),
        RefRelation::Unrelated { .. } => "unrelated".to_string(),
    };
    let preview = match &compare.preview {
        Some(MergePreview::Clean { .. }) => " [clean]",
        Some(MergePreview::CleanNoTreeChange { .. }) => " [no-tree-change]",
        Some(MergePreview::Conflict { files, .. }) => {
            return format!(
                "vs {}: {} [conflict: {} file(s)]",
                compare.target_ref,
                rel,
                files.len()
            );
        }
        None => "",
    };
    format!("vs {}: {}{}", compare.target_ref, rel, preview)
}

fn board_max_cols(layout: LayoutOpts) -> usize {
    layout.term_cols.saturating_sub(1).max(20)
}

fn format_merged_row_with_status(
    report: &RepoReport,
    sym: &str,
    status_label: &str,
    status_style: Style,
    layout: LayoutOpts,
) -> String {
    let use_color = layout.use_color;
    let name = format_padded_name(&report.name, layout.name_width, use_color);
    let status_col = styled(&format!("{status_label:<8}"), status_style, use_color);

    let mut segments = vec![status_col];
    if let Some(range) = format_oid_range(
        report.prev_target_oid.as_deref(),
        report.new_target_oid.as_deref(),
    ) {
        segments.push(range);
    }
    if let Some(stat) = report.diff_stat {
        let ins = styled(
            &format!("+{}", stat.insertions),
            Style::new().green(),
            use_color,
        );
        let del = styled(
            &format!("-{}", stat.deletions),
            Style::new().red(),
            use_color,
        );
        segments.push(format!("{ins} {del}"));
    }

    let mut line = format!("{sym} {name}  {}", segments.join("  "));
    let max_cols = board_max_cols(layout);
    if !report.changed_files.is_empty() {
        let left_w = console::measure_text_width(&line);
        let avail = max_cols.saturating_sub(left_w + 3);
        let inline = format_inline_files(&report.changed_files, avail);
        if !inline.is_empty() {
            line.push_str("   ");
            line.push_str(&styled(&inline, Style::new().dim(), use_color));
        }
    }
    clamp_single_line(&line, max_cols, use_color)
}

/// Formats Frame 0 of a repository slot in the fixed Top Board (`1 repo = 1 row`).
pub fn format_board_initial_line(
    name: &str,
    snap: Option<&RepoSnap>,
    layout: LayoutOpts,
) -> String {
    let use_color = layout.use_color;
    let max_cols = board_max_cols(layout);
    let sym = styled("●", Style::new().dim(), use_color);
    let padded_name = format_padded_name(name, layout.name_width, use_color);

    let Some(snap) = snap else {
        let ready = styled("ready", Style::new().dim(), use_color);
        return clamp_single_line(
            &format!("{sym} {padded_name}  {ready}"),
            max_cols,
            use_color,
        );
    };

    let branch = snap.branch.as_deref().unwrap_or(if snap.detached {
        "(detached)"
    } else {
        "(unknown)"
    });
    let branch_styled = styled(branch, Style::new().cyan(), use_color);

    let mut segments = vec![format!("on {branch_styled}")];
    if snap.dirty {
        segments.push(styled(
            &format!("dirty ({})", snap.dirty_files.len()),
            Style::new().yellow(),
            use_color,
        ));
    } else {
        segments.push(styled("clean", Style::new().green(), use_color));
    }
    if let Some(ab) = format_ahead_behind(snap.ahead, snap.behind) {
        segments.push(ab);
    }
    if let Some(in_prog) = snap.in_progress {
        segments.push(styled(
            format_in_progress_op(in_prog),
            Style::new().yellow(),
            use_color,
        ));
    }

    let mut line = format!("{sym} {padded_name}  {}", segments.join("  "));
    if snap.dirty && !snap.dirty_files.is_empty() {
        let left_w = console::measure_text_width(&line);
        let avail = max_cols.saturating_sub(left_w + 2);
        let inline = format_inline_files(&snap.dirty_files, avail);
        if !inline.is_empty() {
            line.push_str(": ");
            line.push_str(&styled(&inline, Style::new().dim(), use_color));
        }
    }

    clamp_single_line(&line, max_cols, use_color)
}

/// Formats an in-progress repository slot in the fixed Top Board (`1 repo = 1 row`).
///
/// If the slot already settled as `RepoAction::Merged` (for example after `PrePushPreview`
/// while pushing in tiers), preserves its merge mode, SHA range, diff stats, and inline file
/// list and updates only the leading spinner and `[<phase>...]` badge in place.
pub fn format_board_active_line(
    name: &str,
    spinner: &str,
    phase: &str,
    prev_settled: Option<&RepoReport>,
    layout: LayoutOpts,
) -> String {
    let use_color = layout.use_color;
    let sym = styled(spinner, Style::new().cyan().bold(), use_color);

    if let Some(prev) = prev_settled
        && prev.action == RepoAction::Merged
    {
        let label = if phase.starts_with("rebasing") {
            "rebasing"
        } else {
            "pushing"
        };
        return format_merged_row_with_status(prev, &sym, label, Style::new().cyan(), layout);
    }

    let max_cols = board_max_cols(layout);
    let padded_name = format_padded_name(name, layout.name_width, use_color);
    let phase_text = styled(&format!("{phase}..."), Style::new().cyan(), use_color);
    clamp_single_line(
        &format!("{sym} {padded_name}  {phase_text}"),
        max_cols,
        use_color,
    )
}

/// Formats a settled repository slot in the fixed Top Board (`1 repo = 1 row`, clamped to
/// `term_cols - 1`).
pub fn format_board_settled_line(report: &RepoReport, layout: LayoutOpts) -> String {
    let use_color = layout.use_color;
    let max_cols = board_max_cols(layout);
    let name = format_padded_name(&report.name, layout.name_width, use_color);

    let line = match report.action {
        RepoAction::Merged => {
            let (sym, label, style) = match report.push_status {
                PushStatus::Pushed => (
                    styled("✓", Style::new().green().bold(), use_color),
                    "pushed",
                    Style::new().cyan(),
                ),
                PushStatus::RebasedAndPushed => (
                    styled("✓", Style::new().green().bold(), use_color),
                    "rebased",
                    Style::new().cyan(),
                ),
                PushStatus::Failed => (
                    styled("✗", Style::new().red().bold(), use_color),
                    "failed",
                    Style::new().red(),
                ),
                _ => (
                    styled("✓", Style::new().green().bold(), use_color),
                    "merged",
                    Style::new().green(),
                ),
            };
            return format_merged_row_with_status(report, &sym, label, style, layout);
        }
        RepoAction::Pushed => {
            let sym = styled("↑", Style::new().cyan().bold(), use_color);
            let status_col = styled(&format!("{:<8}", "pushed"), Style::new().cyan(), use_color);
            let detail = report.detail.as_deref().unwrap_or("");
            if let Some(range) = format_oid_range(
                report.prev_target_oid.as_deref(),
                report.new_target_oid.as_deref(),
            ) {
                if detail.is_empty() {
                    format!("{sym} {name}  {status_col}  {range}")
                } else {
                    format!("{sym} {name}  {status_col}  {range}  {detail}")
                }
            } else if detail.is_empty() {
                format!("{sym} {name}  {status_col}")
            } else {
                format!("{sym} {name}  {status_col}  {detail}")
            }
        }
        RepoAction::Skipped => {
            if let Some(detail) = report.detail.as_deref()
                && let Some(rest) = detail.strip_prefix("ready to push")
            {
                let sym = styled("●", Style::new().cyan().bold(), use_color);
                let tag = styled(&format!("{:<8}", "ready"), Style::new().cyan(), use_color);
                let extra = rest.trim().trim_start_matches('(').trim_end_matches(')');
                let mut line = if extra.is_empty() {
                    format!("{sym} {name}  {tag}")
                } else {
                    format!("{sym} {name}  {tag}  {extra} to push")
                };
                if !report.changed_files.is_empty() {
                    let left_w = console::measure_text_width(&line);
                    let avail = max_cols.saturating_sub(left_w + 3);
                    let inline = format_inline_files(&report.changed_files, avail);
                    if !inline.is_empty() {
                        line.push_str("   ");
                        line.push_str(&styled(&inline, Style::new().dim(), use_color));
                    }
                }
                line
            } else if report.detail.as_deref().is_some_and(|d| d == "not started") {
                let sym = styled("·", Style::new().dim(), use_color);
                let tag = styled(&format!("{:<8}", "waiting"), Style::new().dim(), use_color);
                let note = styled("not started", Style::new().dim(), use_color);
                format!("{sym} {name}  {tag}  {note}")
            } else if report
                .detail
                .as_deref()
                .is_some_and(|d| d == "waiting" || d.starts_with("waiting "))
            {
                let sym = styled("·", Style::new().dim(), use_color);
                let tag = styled(&format!("{:<8}", "waiting"), Style::new().dim(), use_color);
                format!("{sym} {name}  {tag}")
            } else {
                let sym = styled("·", Style::new().dim(), use_color);
                let reason = if report.detail.as_deref() == Some("already pushed") {
                    "already pushed".to_string()
                } else {
                    format_skip_reason(report)
                };
                let is_warning = report.issues.iter().any(|i| {
                    i.code == IssueCode::NoTreeChange || i.severity == IssueSeverity::Warning
                });
                let style = if is_warning {
                    Style::new().yellow()
                } else {
                    Style::new().dim()
                };
                let tag = styled(&format!("{:<8}", "skipped"), style.clone(), use_color);
                let reason_styled = styled(&reason, style, use_color);
                format!("{sym} {name}  {tag}  {reason_styled}")
            }
        }
        RepoAction::ConflictPredicted | RepoAction::PausedConflict => {
            let sym = styled("!", Style::new().yellow().bold(), use_color);
            let tag = styled(
                &format!("{:<8}", "conflict"),
                Style::new().yellow().bold(),
                use_color,
            );
            if report.conflict_files.is_empty() {
                format!("{sym} {name}  {tag}")
            } else {
                let n = report.conflict_files.len();
                let word = if n == 1 { "file" } else { "files" };
                format!(
                    "{sym} {name}  {tag}  {}",
                    styled(&format!("{n} {word}"), Style::new().yellow(), use_color)
                )
            }
        }
        RepoAction::Blocked | RepoAction::Failed => {
            let sym = styled("✗", Style::new().red().bold(), use_color);
            let label = if report.action == RepoAction::Blocked {
                "blocked"
            } else {
                "failed"
            };
            if let Some(detail) = &report.detail
                && !detail.is_empty()
                && report.issues.is_empty()
            {
                let tag = styled(&format!("{label:<8}"), Style::new().red().bold(), use_color);
                format!("{sym} {name}  {tag}  {detail}")
            } else {
                let tag = styled(label, Style::new().red().bold(), use_color);
                format!("{sym} {name}  {tag}")
            }
        }
        RepoAction::Ok => {
            if let Some(detail) = &report.detail {
                let sym = styled("✓", Style::new().green().bold(), use_color);
                format!("{sym} {name}  {detail}")
            } else if let Some(snap) = report.after.as_ref().or(report.before.as_ref()) {
                let has_active_op = snap.in_progress.is_some() || !report.conflict_files.is_empty();
                let sym = if has_active_op {
                    styled("!", Style::new().yellow().bold(), use_color)
                } else if snap.dirty {
                    styled("●", Style::new().yellow(), use_color)
                } else {
                    styled("✓", Style::new().green().bold(), use_color)
                };
                let branch = snap.branch.as_deref().unwrap_or(if snap.detached {
                    "(detached)"
                } else {
                    "(unknown)"
                });
                let mut segments = vec![styled(branch, Style::new().cyan(), use_color)];
                if let Some(in_prog) = snap.in_progress {
                    segments.push(styled(
                        format_in_progress_op(in_prog),
                        Style::new().yellow().bold(),
                        use_color,
                    ));
                }
                if snap.dirty {
                    segments.push(styled(
                        &format!("dirty ({})", snap.dirty_files.len()),
                        Style::new().yellow(),
                        use_color,
                    ));
                } else if !has_active_op {
                    segments.push(styled("clean", Style::new().green(), use_color));
                }
                if let Some(ab) = format_ahead_behind(snap.ahead, snap.behind) {
                    segments.push(ab);
                }
                if let Some(compare) = &report.compare {
                    segments.push(format_compare_tag(compare));
                }
                let mut line = format!("{sym} {name}  {}", segments.join("  "));
                if snap.dirty && !snap.dirty_files.is_empty() {
                    let left_w = console::measure_text_width(&line);
                    let avail = max_cols.saturating_sub(left_w + 3);
                    let inline = format_inline_files(&snap.dirty_files, avail);
                    if !inline.is_empty() {
                        line.push_str("   ");
                        line.push_str(&styled(&inline, Style::new().dim(), use_color));
                    }
                }
                line
            } else {
                let sym = styled("✓", Style::new().green().bold(), use_color);
                format!("{sym} {name}  ok")
            }
        }
        RepoAction::Switched => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            let target = report
                .after
                .as_ref()
                .and_then(|s| s.branch.as_deref())
                .or(report.detail.as_deref())
                .unwrap_or("switched");
            format!("{sym} {name}  switched  {target}")
        }
        RepoAction::Fetched => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            let extra = report.detail.as_deref().map(str::trim).and_then(|d| {
                if let Some((_, rest)) = d.split_once(';') {
                    let trimmed = rest.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed);
                    }
                }
                if let Some(idx) = d.find('(') {
                    Some(d[idx..].trim())
                } else if !d.is_empty() && !d.starts_with("fetched") {
                    Some(d)
                } else {
                    None
                }
            });
            match extra {
                Some(d) if !d.is_empty() => format!("{sym} {name}  fetched   {d}"),
                _ => format!("{sym} {name}  fetched"),
            }
        }
        RepoAction::Committed => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            let oid = report
                .new_target_oid
                .as_deref()
                .or_else(|| report.after.as_ref().and_then(|s| s.oid.as_deref()))
                .map(short_oid);
            let mut segments = vec!["committed".to_string()];
            if let Some(short) = oid {
                segments.push(short.to_string());
            }
            if let Some(detail) = &report.detail {
                segments.push(detail.clone());
            }
            let mut line = format!("{sym} {name}  {}", segments.join("  "));
            if !report.changed_files.is_empty() {
                let left_w = console::measure_text_width(&line);
                let avail = max_cols.saturating_sub(left_w + 3);
                let inline = format_inline_files(&report.changed_files, avail);
                if !inline.is_empty() {
                    line.push_str("   ");
                    line.push_str(&styled(&inline, Style::new().dim(), use_color));
                }
            }
            line
        }
        RepoAction::Renamed => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                format!("{sym} {name}  renamed   {detail}")
            } else {
                format!("{sym} {name}  renamed")
            }
        }
        RepoAction::Executed => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            format!("{sym} {name}  executed")
        }
        RepoAction::Aborted => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                format!("{sym} {name}  aborted   {detail}")
            } else {
                format!("{sym} {name}  aborted")
            }
        }
        RepoAction::AbortedSkippedAlreadyPushed => {
            let sym = styled("!", Style::new().yellow().bold(), use_color);
            format!(
                "{sym} {name}  {}",
                styled(
                    "abort skipped (already pushed)",
                    Style::new().yellow(),
                    use_color
                )
            )
        }
        RepoAction::Planned => {
            let sym = styled("·", Style::new().cyan(), use_color);
            if let Some(detail) = &report.detail {
                format!("{sym} {name}  planned   {detail}")
            } else {
                format!("{sym} {name}  planned")
            }
        }
    };

    clamp_single_line(&line, max_cols, use_color)
}

fn shorten_git_command_header(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("git command `git ")
        && let Some(end_tick) = rest.find('`')
    {
        let subcmd = rest[..end_tick].split_whitespace().next().unwrap_or("git");
        let after = &rest[end_tick + 1..];
        return format!("git {subcmd}{after}");
    }
    line.to_string()
}

fn push_multiline_issue(lines: &mut Vec<String>, message: &str, style: Style, layout: LayoutOpts) {
    let clean_msg = if layout.use_color {
        message.to_string()
    } else {
        console::strip_ansi_codes(message).into_owned()
    };
    let raw_lines: Vec<&str> = clean_msg.lines().collect();
    if raw_lines.is_empty() {
        return;
    }
    if raw_lines.len() == 1 {
        let single = if layout.verbose {
            raw_lines[0].to_string()
        } else {
            shorten_git_command_header(raw_lines[0])
        };
        lines.push(format!("    {}", styled(&single, style, layout.use_color)));
        return;
    }
    let header = if layout.verbose {
        raw_lines[0].to_string()
    } else {
        shorten_git_command_header(raw_lines[0])
    };
    lines.push(format!(
        "    {}",
        styled(&header, style.clone(), layout.use_color)
    ));
    for body_line in &raw_lines[1..] {
        lines.push(format!(
            "      {}",
            styled(body_line, style.clone(), layout.use_color)
        ));
    }
}

/// Extracts multi-line detail lines (1-per-line clickable conflict paths, error/warning messages,
/// `exec` stdout, and `--verbose` raw outputs) for the Bottom Zone or plain-text fallback.
pub fn extract_bottom_details(report: &RepoReport, layout: LayoutOpts) -> Vec<String> {
    let use_color = layout.use_color;
    let mut lines = Vec::new();

    match report.action {
        RepoAction::Merged => {
            if report.push_status == PushStatus::Failed {
                for issue in &report.issues {
                    push_multiline_issue(&mut lines, &issue.message, Style::new().red(), layout);
                }
            }
            for issue in &report.issues {
                if issue.severity == IssueSeverity::Warning {
                    push_multiline_issue(
                        &mut lines,
                        &format!("! {}", issue.message),
                        Style::new().yellow(),
                        layout,
                    );
                }
            }
        }
        RepoAction::ConflictPredicted | RepoAction::PausedConflict => {
            for file in &report.conflict_files {
                lines.push(format!(
                    "    {}",
                    styled(file, Style::new().yellow(), use_color)
                ));
            }
            for issue in &report.issues {
                if report.conflict_files.is_empty() || issue.code == IssueCode::DiffCheckFailed {
                    push_multiline_issue(&mut lines, &issue.message, Style::new().yellow(), layout);
                }
            }
        }
        RepoAction::Blocked | RepoAction::Failed => {
            if !report.issues.is_empty() {
                for issue in &report.issues {
                    push_multiline_issue(&mut lines, &issue.message, Style::new().red(), layout);
                    for file in &issue.files {
                        lines.push(format!(
                            "      {}",
                            styled(file, Style::new().dim(), use_color)
                        ));
                    }
                }
            } else if let Some(detail) = &report.detail {
                push_multiline_issue(&mut lines, detail, Style::new().red(), layout);
            }
            if !layout.verbose {
                for raw in &report.raw_outputs {
                    if raw.label == "exec" && !raw.stdout.is_empty() {
                        let body = raw.stdout.strip_suffix('\n').unwrap_or(&raw.stdout);
                        for line in body.split('\n') {
                            let clean = line.strip_suffix('\r').unwrap_or(line);
                            let clean = if use_color {
                                clean.to_string()
                            } else {
                                console::strip_ansi_codes(clean).into_owned()
                            };
                            if clean.is_empty() {
                                lines.push(String::new());
                            } else {
                                lines.push(format!("    {clean}"));
                            }
                        }
                    }
                }
            }
        }
        RepoAction::Ok => {
            for issue in &report.issues {
                push_multiline_issue(
                    &mut lines,
                    &format!("! {}", issue.message),
                    Style::new().yellow(),
                    layout,
                );
            }
        }
        RepoAction::Executed => {
            if !layout.verbose {
                for raw in &report.raw_outputs {
                    if !raw.stdout.is_empty() {
                        let body = raw.stdout.strip_suffix('\n').unwrap_or(&raw.stdout);
                        for line in body.split('\n') {
                            let clean = line.strip_suffix('\r').unwrap_or(line);
                            let clean = if use_color {
                                clean.to_string()
                            } else {
                                console::strip_ansi_codes(clean).into_owned()
                            };
                            if clean.is_empty() {
                                lines.push(String::new());
                            } else {
                                lines.push(format!("    {clean}"));
                            }
                        }
                    }
                }
            }
        }
        RepoAction::AbortedSkippedAlreadyPushed => {
            for issue in &report.issues {
                lines.push(format!(
                    "    {}",
                    styled(&issue.message, Style::new().yellow(), use_color)
                ));
            }
        }
        RepoAction::Skipped => {
            for issue in report.issues.iter().skip(1) {
                if issue.severity == IssueSeverity::Warning {
                    lines.push(format!(
                        "    {}",
                        styled(
                            &format!("! {}", issue.message),
                            Style::new().yellow(),
                            use_color
                        )
                    ));
                }
            }
        }
        _ => {
            for issue in &report.issues {
                if issue.severity == IssueSeverity::Warning {
                    lines.push(format!(
                        "    {}",
                        styled(
                            &format!("! {}", issue.message),
                            Style::new().yellow(),
                            use_color
                        )
                    ));
                }
            }
        }
    }

    if layout.verbose && !report.raw_outputs.is_empty() {
        for raw in &report.raw_outputs {
            let exit_str = raw
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".to_string());
            let header = format!("[raw:{}] $ {} (exit={})", raw.label, raw.command, exit_str);
            lines.push(format!(
                "    {}",
                styled(&header, Style::new().dim(), use_color)
            ));
            if !raw.stdout.is_empty() {
                let body = raw.stdout.strip_suffix('\n').unwrap_or(&raw.stdout);
                for line in body.split('\n') {
                    let clean = line.strip_suffix('\r').unwrap_or(line);
                    let clean = if use_color {
                        clean.to_string()
                    } else {
                        console::strip_ansi_codes(clean).into_owned()
                    };
                    if clean.is_empty() {
                        lines.push(String::new());
                    } else {
                        lines.push(format!("      {clean}"));
                    }
                }
            }
            for line in raw.stderr.lines() {
                let clean = if use_color {
                    line.to_string()
                } else {
                    console::strip_ansi_codes(line).into_owned()
                };
                lines.push(format!(
                    "      {}",
                    styled(&clean, Style::new().yellow(), use_color)
                ));
            }
        }
    }

    lines
}

/// Formats a settled per-repository fact block directly for plain-text output using default
/// layout options. Never uses heavy box-drawing tables; emits zero ANSI escapes when
/// `use_color == false`.
pub fn format_repo_settled(
    writer: &mut impl Write,
    report: &RepoReport,
    verbose: bool,
    use_color: bool,
) -> Result<(), TuiError> {
    format_repo_settled_with_layout(writer, report, LayoutOpts::default_for(verbose, use_color))
}

/// Formats a settled per-repository fact block (single board row + optional detail lines)
/// for plain-text / non-TTY output.
pub fn format_repo_settled_with_layout(
    writer: &mut impl Write,
    report: &RepoReport,
    layout: LayoutOpts,
) -> Result<(), TuiError> {
    let main_line = format_board_settled_line(report, layout);
    writeln!(writer, "{main_line}")?;
    for detail in extract_bottom_details(report, layout) {
        writeln!(writer, "{detail}")?;
    }
    Ok(())
}

/// Formats a completed multi-repo run summary as lines for either the Bottom Zone or plain output.
pub fn format_run_summary_lines(
    report: &ExecutionReport,
    elapsed: Duration,
    use_color: bool,
) -> Vec<String> {
    let is_cancelled = report.exit_code == 130;
    let is_nothing_changed = report.status == OverallStatus::PausedForIntervention
        && report.checkpoint.as_ref().is_some_and(|c| !c.resumable)
        && !report
            .repos
            .iter()
            .any(|r| r.action == RepoAction::PausedConflict);

    let prefix = if is_cancelled {
        "Cancelled"
    } else if is_nothing_changed {
        "Nothing changed"
    } else {
        match report.status {
            OverallStatus::Planned => "Planned",
            OverallStatus::PausedForIntervention => "Paused",
            OverallStatus::Blocked => "Blocked",
            OverallStatus::Failed => "Failed",
            OverallStatus::Aborted => "Aborted",
            OverallStatus::Succeeded => "Done",
        }
    };

    let pushed_count = report
        .repos
        .iter()
        .filter(|r| {
            matches!(
                r.push_status,
                PushStatus::Pushed | PushStatus::RebasedAndPushed
            )
        })
        .count();

    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let s = &report.summary;

    let succeeded_part = if report.status == OverallStatus::Planned
        && matches!(report.command.as_str(), "merge" | "deploy")
    {
        let to_merge = report
            .repos
            .iter()
            .filter(|r| {
                r.action == RepoAction::Planned
                    && r.detail
                        .as_deref()
                        .is_some_and(|d| d.starts_with("would merge"))
            })
            .count();
        let to_push = report
            .repos
            .iter()
            .filter(|r| {
                r.action == RepoAction::Planned
                    && r.detail
                        .as_deref()
                        .is_some_and(|d| d.starts_with("would push"))
            })
            .count();
        match (to_merge, to_push) {
            (m, 0) => format!("{m} to merge"),
            (0, p) => format!("{p} to push"),
            (m, p) => format!("{m} to merge, {p} to push"),
        }
    } else {
        match report.command.as_str() {
            "merge" | "deploy" | "resume" => {
                if pushed_count == 0 {
                    format!("{} merged", s.succeeded)
                } else if pushed_count == s.succeeded {
                    format!("{} merged & pushed", s.succeeded)
                } else {
                    format!("{} merged ({pushed_count} pushed)", s.succeeded)
                }
            }
            "push" => format!("{} pushed", s.succeeded),
            "fetch" => format!("{} fetched", s.succeeded),
            "switch" | "checkout" => format!("{} switched", s.succeeded),
            "commit" => format!("{} committed", s.succeeded),
            "rename" => format!("{} renamed", s.succeeded),
            "exec" | "manual" => format!("{} executed", s.succeeded),
            "abort" => format!("{} aborted", s.succeeded),
            "status" => format!("{} checked", s.succeeded),
            "init" => format!("{} initialized", s.succeeded),
            "config migrate" => format!("{} migrated", s.succeeded),
            _ => format!("{} succeeded", s.succeeded),
        }
    };

    let mut parts = vec![succeeded_part];
    if s.skipped > 0 {
        parts.push(format!("{} skipped", s.skipped));
    }
    if s.conflicted > 0 {
        let word = if s.conflicted == 1 {
            "conflict"
        } else {
            "conflicts"
        };
        parts.push(format!("{} {word}", s.conflicted));
    }
    if s.failed > 0 {
        parts.push(format!("{} failed", s.failed));
    }

    let line = format!("{prefix} in {secs}: {}", parts.join(", "));
    let style = if is_cancelled {
        Style::new().yellow().bold()
    } else {
        match report.status {
            OverallStatus::Succeeded | OverallStatus::Planned | OverallStatus::Aborted => {
                Style::new().bold()
            }
            OverallStatus::PausedForIntervention => Style::new().yellow().bold(),
            OverallStatus::Blocked | OverallStatus::Failed => Style::new().red().bold(),
        }
    };

    let mut out = vec![styled(&line, style, use_color)];
    if matches!(report.command.as_str(), "merge" | "deploy" | "resume")
        && (report.status == OverallStatus::Succeeded || is_cancelled)
        && !report.checkpoint.as_ref().is_some_and(|c| c.resumable)
    {
        let unpushed_merged: Vec<&RepoReport> = report
            .repos
            .iter()
            .filter(|r| {
                r.action == RepoAction::Merged
                    && !matches!(
                        r.push_status,
                        PushStatus::Pushed
                            | PushStatus::RebasedAndPushed
                            | PushStatus::SkippedNoRemote
                            | PushStatus::SkippedUpToDate
                    )
            })
            .collect();
        let hinted_targets: Vec<&RepoReport> = match &report.workspace.push_hint_repos {
            Some(names) => {
                if names.is_empty() {
                    Vec::new()
                } else {
                    unpushed_merged
                        .iter()
                        .copied()
                        .filter(|r| names.iter().any(|n| n == &r.name))
                        .collect()
                }
            }
            None => unpushed_merged,
        };
        if !hinted_targets.is_empty() {
            let target_branch = hinted_targets
                .iter()
                .find_map(|r| extract_merge_target(r.detail.as_deref()));
            let mut scope_flags = String::new();
            if report.workspace.push_hint_repos.is_some() {
                let names: Vec<&str> = hinted_targets.iter().map(|r| r.name.as_str()).collect();
                scope_flags.push_str(&format!(" --repos {}", names.join(",")));
            } else {
                if !report.workspace.profile.is_empty() && report.workspace.profile != "default" {
                    scope_flags.push_str(&format!(" --profile {}", report.workspace.profile));
                }
                if !report.workspace.repos.is_empty() {
                    scope_flags.push_str(&format!(" --repos {}", report.workspace.repos.join(",")));
                }
                if !report.workspace.exclude.is_empty() {
                    scope_flags.push_str(&format!(
                        " --exclude {}",
                        report.workspace.exclude.join(",")
                    ));
                }
            }
            let next_cmd = match target_branch {
                Some(t) => format!("Not pushed. Run: mgit push --branch {t}{scope_flags}"),
                None => format!("Not pushed. Run: mgit push{scope_flags}"),
            };
            out.push(styled(&next_cmd, Style::new().dim(), use_color));
        }
    }
    for issue in &report.issues {
        let issue_style = match issue.severity {
            IssueSeverity::Error => Style::new().red(),
            IssueSeverity::Warning => Style::new().yellow(),
            IssueSeverity::Info => Style::new().dim(),
        };
        out.push(format!(
            "  {}",
            styled(&issue.message, issue_style, use_color)
        ));
    }
    out
}

/// Formats a single crisp summary line for a completed multi-repo run.
pub fn format_run_summary(
    writer: &mut impl Write,
    report: &ExecutionReport,
    elapsed: Duration,
    use_color: bool,
) -> Result<(), TuiError> {
    for line in format_run_summary_lines(report, elapsed, use_color) {
        writeln!(writer, "{line}")?;
    }
    Ok(())
}

/// Formats a single concise human error line.
pub fn format_error_line(
    writer: &mut impl Write,
    message: &str,
    use_color: bool,
) -> Result<(), TuiError> {
    let prefix = styled("✗ error:", Style::new().red().bold(), use_color);
    writeln!(writer, "{prefix} {message}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        LayoutOpts, clamp_single_line, extract_bottom_details, format_board_active_line,
        format_board_initial_line, format_board_settled_line, format_error_line,
        format_repo_settled, format_repo_settled_with_layout, format_run_summary,
    };
    use git_wrapper::DiffStat;
    use mgit_core::{
        ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus, PushStatus, RawCommandOutput,
        RepoAction, RepoReport, RepoSnap, SummaryCounts, WorkspaceSummary,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    fn assert_no_ansi_or_box_drawing(text: &str) {
        assert!(!text.contains('\x1b'), "unexpected ANSI escape in:\n{text}");
        for ch in ['╔', '═', '╗', '┌', '─', '┐', '│', '║', '└', '┘'] {
            assert!(
                !text.contains(ch),
                "unexpected box-drawing char `{ch}` in:\n{text}"
            );
        }
    }

    #[test]
    fn clamp_single_line_enforces_width_and_resets_color() {
        let plain = clamp_single_line("abcdefghijklmnopqrstuvwxyz0123456789", 24, false);
        assert!(console::measure_text_width(&plain) <= 24);
        assert!(plain.ends_with('…'));
        assert!(!plain.contains('\x1b'));

        let colored = clamp_single_line("\x1b[32mabcdefghijklmnopqrstuvwxyz0123456789", 24, true);
        assert!(console::measure_text_width(&colored) <= 24);
        assert!(colored.ends_with("\x1b[0m"));
    }

    #[test]
    fn board_initial_active_and_settled_lines_stay_strictly_single_row() {
        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 120,
            max_file_lines: 1,
            verbose: false,
            use_color: false,
        };

        let clean_snap = RepoSnap {
            branch: Some("feature/auth".to_string()),
            dirty: false,
            ..Default::default()
        };
        let dirty_snap = RepoSnap {
            branch: Some("master".to_string()),
            dirty: true,
            dirty_files: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
            ..Default::default()
        };

        let init_clean = format_board_initial_line("core", Some(&clean_snap), layout);
        let init_dirty = format_board_initial_line("gateway", Some(&dirty_snap), layout);
        assert_eq!(init_clean, "● core     on feature/auth  clean");
        assert_eq!(
            init_dirty,
            "● gateway  on master  dirty (2): src/a.rs  src/b.rs"
        );
        assert!(console::measure_text_width(&init_clean) < layout.term_cols);
        assert!(console::measure_text_width(&init_dirty) < layout.term_cols);

        let mut local_merged =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        local_merged.merge_mode = Some(MergeMode::NoWorktree);
        local_merged.push_status = PushStatus::NotRequested;
        local_merged.prev_target_oid = Some("d784804aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        local_merged.new_target_oid = Some("444d3a7bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        local_merged.diff_stat = Some(DiffStat {
            files: 3,
            insertions: 28,
            deletions: 5,
        });
        local_merged.changed_files = vec![
            "src/jwt.rs".to_string(),
            "src/oauth2.rs".to_string(),
            "src/verify.rs".to_string(),
        ];
        local_merged.detail = Some("merged `feature/auth` into `test`".to_string());

        let settled_local = format_board_settled_line(&local_merged, layout);
        assert_eq!(
            settled_local,
            "✓ core     merged    d784804..444d3a7  +28 -5   src/jwt.rs  src/oauth2.rs  src/verify.rs"
        );
        assert!(!settled_local.contains('\n'));
        assert!(console::measure_text_width(&settled_local) < layout.term_cols);

        // Active pushing preserves merge metadata and swaps only spinner + status tag
        let pushing =
            format_board_active_line("core", "⠋", "pushing test", Some(&local_merged), layout);
        assert_eq!(
            pushing,
            "⠋ core     pushing   d784804..444d3a7  +28 -5   src/jwt.rs  src/oauth2.rs  src/verify.rs"
        );
        assert!(!pushing.contains('\n'));
        assert!(console::measure_text_width(&pushing) < layout.term_cols);

        let mut pushed = local_merged.clone();
        pushed.push_status = PushStatus::Pushed;
        let settled_pushed = format_board_settled_line(&pushed, layout);
        assert_eq!(
            settled_pushed,
            "✓ core     pushed    d784804..444d3a7  +28 -5   src/jwt.rs  src/oauth2.rs  src/verify.rs"
        );

        // Fixed 8-char status column: OID range starts at the exact same column across all states.
        assert_eq!(
            settled_local.find("d784804..444d3a7"),
            pushing.find("d784804..444d3a7")
        );
        assert_eq!(
            settled_local.find("d784804..444d3a7"),
            settled_pushed.find("d784804..444d3a7")
        );
    }

    #[test]
    fn status_line_uses_trustworthy_icons_and_ahead_behind_wording() {
        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 120,
            max_file_lines: 1,
            verbose: false,
            use_color: false,
        };

        let mut merging_repo =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Ok);
        merging_repo.after = Some(RepoSnap {
            branch: Some("test".to_string()),
            dirty: true,
            dirty_files: vec!["src/lib.rs".to_string()],
            in_progress: Some(git_wrapper::InProgressOp::Merging),
            ahead: 3,
            behind: 1,
            ..Default::default()
        });
        let merging_line = format_board_settled_line(&merging_repo, layout);
        assert!(
            merging_line.starts_with("! core     test  merging  dirty (1)  ahead 3, behind 1"),
            "merging line: {merging_line}"
        );
        assert!(!merging_line.contains("✓"));
        assert!(!merging_line.contains("+3/-1"));

        let mut dirty_repo = RepoReport::new("api", PathBuf::from("/ws/api"), 0, RepoAction::Ok);
        dirty_repo.after = Some(RepoSnap {
            branch: Some("master".to_string()),
            dirty: true,
            dirty_files: vec!["a.rs".to_string()],
            ..Default::default()
        });
        let dirty_line = format_board_settled_line(&dirty_repo, layout);
        assert!(
            dirty_line.starts_with("● api      master  dirty (1)"),
            "dirty line: {dirty_line}"
        );

        let mut clean_repo = RepoReport::new("web", PathBuf::from("/ws/web"), 0, RepoAction::Ok);
        clean_repo.after = Some(RepoSnap {
            branch: Some("master".to_string()),
            dirty: false,
            ahead: 2,
            ..Default::default()
        });
        let clean_line = format_board_settled_line(&clean_repo, layout);
        assert_eq!(clean_line, "✓ web      master  clean  ahead 2");
    }

    #[test]
    fn formats_merged_repo_inline_with_overflow_files_within_term_cols() {
        let mut r = RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        r.merge_mode = Some(MergeMode::NoWorktree);
        r.push_status = PushStatus::Pushed;
        r.prev_target_oid = Some("1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        r.new_target_oid = Some("2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        r.diff_stat = Some(DiffStat {
            files: 12,
            insertions: 184,
            deletions: 42,
        });
        r.changed_files = (1..=12).map(|i| format!("src/file_{i}.rs")).collect();
        r.detail = Some("merged `master` into `prod`".to_string());

        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 140,
            max_file_lines: 1,
            verbose: false,
            use_color: false,
        };
        let mut buf = Vec::new();
        format_repo_settled_with_layout(&mut buf, &r, layout).expect("format merged");
        let text = String::from_utf8(buf).expect("utf-8");

        assert_no_ansi_or_box_drawing(&text);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "merged repo must occupy strictly 1 row:\n{text}"
        );
        assert!(
            lines[0].starts_with("✓ core     pushed    1111111..2222222  +184 -42   src/file_1.rs"),
            "line:\n{}",
            lines[0]
        );
        assert!(lines[0].contains("... (+"));
        assert!(lines[0].ends_with(" more)"));
        assert!(
            console::measure_text_width(lines[0]) < layout.term_cols,
            "line width {} exceeded term_cols - 1 ({})",
            console::measure_text_width(lines[0]),
            layout.term_cols - 1
        );
    }

    #[test]
    fn formats_skipped_conflicted_failed_and_verbose_outputs() {
        // Skipped (NoTreeChange warning)
        let mut skipped = RepoReport::new("api", PathBuf::from("/ws/api"), 0, RepoAction::Skipped);
        skipped.issues.push(Issue::warning(
            IssueCode::NoTreeChange,
            "identical tree after merge",
        ));
        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &skipped, false, false).expect("format skipped");
        let skip_text = String::from_utf8(buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&skip_text);
        assert_eq!(skip_text, "· api  skipped   no tree change\n");

        // Conflicted with exact clickable paths in bottom details
        let mut conflict = RepoReport::new(
            "web",
            PathBuf::from("/ws/web"),
            0,
            RepoAction::ConflictPredicted,
        );
        conflict.conflict_files = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        let details = extract_bottom_details(&conflict, LayoutOpts::default_for(false, false));
        assert_eq!(details, vec!["    src/a.rs", "    src/b.rs"]);

        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &conflict, false, false).expect("format conflict");
        let conflict_text = String::from_utf8(buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&conflict_text);
        assert_eq!(
            conflict_text,
            "! web  conflict  2 files\n    src/a.rs\n    src/b.rs\n"
        );

        // Failed with error issue + verbose raw output
        let mut failed = RepoReport::new("svc", PathBuf::from("/ws/svc"), 0, RepoAction::Failed);
        failed.issues.push(Issue::error(
            IssueCode::CommandFailed,
            "push rejected by remote",
        ));
        failed.raw_outputs.push(RawCommandOutput {
            label: "push".to_string(),
            command: "git push origin prod".to_string(),
            exit_code: Some(1),
            stdout: String::new(),
            stderr: "remote: rejected".to_string(),
        });
        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &failed, true, false).expect("format failed");
        let failed_text = String::from_utf8(buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&failed_text);
        assert_eq!(
            failed_text,
            "\
✗ svc  failed
    push rejected by remote
    [raw:push] $ git push origin prod (exit=1)
      remote: rejected
"
        );
    }

    #[test]
    fn formats_run_summary_with_pushed_verb_and_error_line_cleanly() {
        let mut pushed_repo =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        pushed_repo.push_status = PushStatus::Pushed;

        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: "20261210-120000-0001".to_string(),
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
            summary: SummaryCounts {
                total: 5,
                succeeded: 1,
                skipped: 2,
                conflicted: 0,
                failed: 0,
            },
            repos: vec![pushed_repo],
            issues: Vec::new(),
            checkpoint: None,
        };

        let mut buf = Vec::new();
        format_run_summary(&mut buf, &report, Duration::from_millis(420), false)
            .expect("format summary");
        let text = String::from_utf8(buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&text);
        assert_eq!(text, "Done in 0.4s: 1 merged & pushed, 2 skipped\n");

        let mut err_buf = Vec::new();
        format_error_line(&mut err_buf, "workspace locked", false).expect("format error");
        let err_text = String::from_utf8(err_buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&err_text);
        assert_eq!(err_text, "✗ error: workspace locked\n");
    }

    #[test]
    fn formats_partial_push_count_separately_from_merged_count() {
        let mut pushed_repo =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        pushed_repo.push_status = PushStatus::Pushed;

        let mut local_only_repo =
            RepoReport::new("local", PathBuf::from("/ws/local"), 0, RepoAction::Merged);
        local_only_repo.push_status = PushStatus::NotRequested;
        local_only_repo.detail = Some("merged `feature/auth` into `test`".to_string());

        let repos = vec![pushed_repo, local_only_repo];
        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: "r-partial".to_string(),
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
            summary: SummaryCounts::from_repos(&repos),
            repos,
            issues: Vec::new(),
            checkpoint: None,
        };

        let mut buf = Vec::new();
        format_run_summary(&mut buf, &report, Duration::from_millis(500), false)
            .expect("format partial summary");
        let text = String::from_utf8(buf).expect("utf-8");
        assert_eq!(
            text,
            "Done in 0.5s: 2 merged (1 pushed)\nNot pushed. Run: mgit push --branch test\n"
        );
    }

    #[test]
    fn fetched_line_displays_fast_forwarded_branches_after_semicolon() {
        let mut rep = RepoReport::new("a", PathBuf::from("/ws/a"), 0, RepoAction::Fetched);
        rep.detail = Some("fetched origin; fast-forwarded: main, test".to_string());
        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &rep, false, false).expect("format fetched");
        let text = String::from_utf8(buf).expect("utf-8");
        assert!(
            text.contains("fast-forwarded: main, test"),
            "expected fast-forwarded branches in fetched line, got:\n{text}"
        );
    }

    #[test]
    fn push_hint_preserves_profile_repos_and_exclude_scope_flags() {
        let make_report = |workspace: WorkspaceSummary, detail: Option<&str>| {
            let mut merged = RepoReport::new("a", PathBuf::from("/ws/a"), 0, RepoAction::Merged);
            merged.push_status = PushStatus::NotRequested;
            merged.detail = detail.map(ToString::to_string);
            let repos = vec![merged];
            ExecutionReport {
                command: "merge".to_string(),
                run_id: "r-scope".to_string(),
                status: OverallStatus::Succeeded,
                exit_code: 0,
                workspace,
                summary: SummaryCounts::from_repos(&repos),
                repos,
                issues: Vec::new(),
                checkpoint: None,
            }
        };

        // Default unfiltered run emits plain `mgit push --branch main`
        let default_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            Some("merged `feature` into `main`"),
        );
        let default_lines =
            super::format_run_summary_lines(&default_rep, Duration::from_millis(100), false);
        assert_eq!(
            default_lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mgit push --branch main")
        );

        // `--repos a` only
        let repos_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: vec!["a".to_string()],
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            Some("merged `feature` into `main`"),
        );
        let repos_lines =
            super::format_run_summary_lines(&repos_rep, Duration::from_millis(100), false);
        assert_eq!(
            repos_lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mgit push --branch main --repos a")
        );

        // `--exclude b` only
        let exclude_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: vec!["b".to_string()],
                push_hint_repos: None,
            },
            Some("merged `feature` into `main`"),
        );
        let exclude_lines =
            super::format_run_summary_lines(&exclude_rep, Duration::from_millis(100), false);
        assert_eq!(
            exclude_lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mgit push --branch main --exclude b")
        );

        // Combined `--profile custom --repos a --exclude b`
        let combined_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "custom".to_string(),
                repos: vec!["a".to_string()],
                exclude: vec!["b".to_string()],
                push_hint_repos: None,
            },
            Some("merged `feature` into `main`"),
        );
        let combined_lines =
            super::format_run_summary_lines(&combined_rep, Duration::from_millis(100), false);
        assert_eq!(
            combined_lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mgit push --branch main --profile custom --repos a --exclude b")
        );

        // No extractable target branch still preserves scope flags
        let no_target_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "custom".to_string(),
                repos: vec!["a".to_string(), "c".to_string()],
                exclude: vec!["b".to_string()],
                push_hint_repos: None,
            },
            None,
        );
        let no_target_lines =
            super::format_run_summary_lines(&no_target_rep, Duration::from_millis(100), false);
        assert_eq!(
            no_target_lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mgit push --profile custom --repos a,c --exclude b")
        );
    }

    #[test]
    fn ready_to_push_board_row_appends_inline_changed_files() {
        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 120,
            max_file_lines: 1,
            verbose: false,
            use_color: false,
        };

        let mut rep = RepoReport::new("api", PathBuf::from("/ws/api"), 0, RepoAction::Skipped);
        rep.detail = Some("ready to push (2 commits)".to_string());
        rep.changed_files = vec!["feature.txt".to_string(), "extra.txt".to_string()];

        let line = format_board_settled_line(&rep, layout);
        assert_eq!(
            line,
            "● api      ready     2 commits to push   feature.txt  extra.txt"
        );
        assert!(console::measure_text_width(&line) < layout.term_cols);

        // Without changed files, no trailing separator is appended.
        let mut no_files = rep.clone();
        no_files.changed_files.clear();
        assert_eq!(
            format_board_settled_line(&no_files, layout),
            "● api      ready     2 commits to push"
        );
    }
}
