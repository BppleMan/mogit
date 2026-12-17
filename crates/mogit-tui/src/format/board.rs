use super::ansi::{clamp_single_line, display_width, format_inline_files};
use super::{LayoutOpts, format_oid_range, format_padded_name, short_oid, styled};
use console::Style;
use mogit_core::{
    CompareInfo, IssueCode, IssueSeverity, PushStatus, RepoAction, RepoBoardHint, RepoReport,
    RepoSnap,
};
use mogit_git::{MergePreview, RefRelation};

fn format_in_progress_op(op: mogit_git::InProgressOp) -> &'static str {
    match op {
        mogit_git::InProgressOp::Merging => "merging",
        mogit_git::InProgressOp::Rebasing => "rebasing",
        mogit_git::InProgressOp::CherryPicking => "cherry-picking",
        mogit_git::InProgressOp::Reverting => "reverting",
        mogit_git::InProgressOp::Bisecting => "bisecting",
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
            IssueCode::MissingSourceBranch => report
                .display_meta
                .missing_source_branch
                .as_deref()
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
        if !trimmed.is_empty() && trimmed != "skipped" {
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
        let left_w = display_width(&line);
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
        let left_w = display_width(&line);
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

fn format_skipped_board_row(
    report: &RepoReport,
    name: &str,
    max_cols: usize,
    use_color: bool,
) -> String {
    match report.display_meta.board_hint {
        Some(RepoBoardHint::ReadyToPush { ahead_commits }) => {
            let sym = styled("●", Style::new().cyan().bold(), use_color);
            let tag = styled(&format!("{:<8}", "ready"), Style::new().cyan(), use_color);
            let mut line = if ahead_commits == 0 {
                format!("{sym} {name}  {tag}")
            } else {
                let noun = if ahead_commits == 1 {
                    "commit"
                } else {
                    "commits"
                };
                format!("{sym} {name}  {tag}  {ahead_commits} {noun} to push")
            };
            if !report.changed_files.is_empty() {
                let left_w = display_width(&line);
                let avail = max_cols.saturating_sub(left_w + 3);
                let inline = format_inline_files(&report.changed_files, avail);
                if !inline.is_empty() {
                    line.push_str("   ");
                    line.push_str(&styled(&inline, Style::new().dim(), use_color));
                }
            }
            line
        }
        Some(RepoBoardHint::NotStarted) => {
            let sym = styled("·", Style::new().dim(), use_color);
            let tag = styled(&format!("{:<8}", "waiting"), Style::new().dim(), use_color);
            let note = styled("not started", Style::new().dim(), use_color);
            format!("{sym} {name}  {tag}  {note}")
        }
        Some(RepoBoardHint::Waiting) => {
            let sym = styled("·", Style::new().dim(), use_color);
            let tag = styled(&format!("{:<8}", "waiting"), Style::new().dim(), use_color);
            format!("{sym} {name}  {tag}")
        }
        other_hint => {
            let sym = styled("·", Style::new().dim(), use_color);
            let reason = if other_hint == Some(RepoBoardHint::AlreadyPushed) {
                "already pushed".to_string()
            } else {
                format_skip_reason(report)
            };
            let is_warning = report
                .issues
                .iter()
                .any(|i| i.code == IssueCode::NoTreeChange || i.severity == IssueSeverity::Warning);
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
        RepoAction::Skipped => format_skipped_board_row(report, &name, max_cols, use_color),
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
        RepoAction::Ok => format_ok_board_row(report, &name, max_cols, use_color),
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
                let left_w = display_width(&line);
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

fn format_ok_board_row(
    report: &RepoReport,
    name: &str,
    max_cols: usize,
    use_color: bool,
) -> String {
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
            let left_w = display_width(&line);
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

#[cfg(test)]
mod tests {
    use super::{format_board_active_line, format_board_initial_line, format_board_settled_line};
    use crate::format::{LayoutOpts, display_width};
    use mogit_core::{
        Issue, IssueCode, MergeMode, PushStatus, RepoAction, RepoBoardHint, RepoReport, RepoSnap,
    };
    use mogit_git::DiffStat;
    use std::path::PathBuf;

    #[test]
    fn board_initial_active_and_settled_lines_stay_strictly_single_row() {
        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 120,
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
        assert!(display_width(&init_clean) < layout.term_cols);
        assert!(display_width(&init_dirty) < layout.term_cols);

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

        let settled_local = format_board_settled_line(&local_merged, layout);
        assert_eq!(
            settled_local,
            "✓ core     merged    d784804..444d3a7  +28 -5   src/jwt.rs  src/oauth2.rs  src/verify.rs"
        );

        let pushing =
            format_board_active_line("core", "⠋", "pushing test", Some(&local_merged), layout);
        assert_eq!(
            pushing,
            "⠋ core     pushing   d784804..444d3a7  +28 -5   src/jwt.rs  src/oauth2.rs  src/verify.rs"
        );

        let mut pushed = local_merged.clone();
        pushed.push_status = PushStatus::Pushed;
        let settled_pushed = format_board_settled_line(&pushed, layout);
        assert_eq!(
            settled_pushed,
            "✓ core     pushed    d784804..444d3a7  +28 -5   src/jwt.rs  src/oauth2.rs  src/verify.rs"
        );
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
    fn status_and_typed_board_hints_render_without_string_scraping() {
        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 120,
            verbose: false,
            use_color: false,
        };

        let mut merging_repo =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Ok);
        merging_repo.after = Some(RepoSnap {
            branch: Some("test".to_string()),
            dirty: true,
            dirty_files: vec!["src/lib.rs".to_string()],
            in_progress: Some(mogit_git::InProgressOp::Merging),
            ahead: 3,
            behind: 1,
            ..Default::default()
        });
        let merging_line = format_board_settled_line(&merging_repo, layout);
        assert!(
            merging_line.starts_with("! core     test  merging  dirty (1)  ahead 3, behind 1"),
            "merging line: {merging_line}"
        );

        let mut ready = RepoReport::new("api", PathBuf::from("/ws/api"), 0, RepoAction::Skipped);
        ready.display_meta.board_hint = Some(RepoBoardHint::ReadyToPush { ahead_commits: 2 });
        ready.changed_files = vec!["feature.txt".to_string(), "extra.txt".to_string()];
        assert_eq!(
            format_board_settled_line(&ready, layout),
            "● api      ready     2 commits to push   feature.txt  extra.txt"
        );
        ready.changed_files.clear();
        assert_eq!(
            format_board_settled_line(&ready, layout),
            "● api      ready     2 commits to push"
        );

        let mut missing_src =
            RepoReport::new("web", PathBuf::from("/ws/web"), 0, RepoAction::Skipped);
        missing_src.issues.push(Issue::info(
            IssueCode::MissingSourceBranch,
            "arbitrary non-backticked diagnostic",
        ));
        missing_src.display_meta.missing_source_branch = Some("feature/x".to_string());
        assert_eq!(
            format_board_settled_line(&missing_src, layout),
            "· web      skipped   no feature/x"
        );
    }
}
