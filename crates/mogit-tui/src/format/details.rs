use super::ansi::strip_ansi;
use super::board::format_board_settled_line;
use super::{LayoutOpts, styled};
use crate::TuiError;
use console::Style;
use mogit_core::{IssueCode, IssueSeverity, PushStatus, RepoAction, RepoReport};
use std::io::Write;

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
        strip_ansi(message)
    };
    let raw_lines: Vec<&str> = clean_msg.lines().collect();
    if raw_lines.is_empty() {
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

fn push_raw_body_lines(lines: &mut Vec<String>, src: &str, indent: &str, use_color: bool) {
    let body = src.strip_suffix('\n').unwrap_or(src);
    for line in body.split('\n') {
        let clean = line.strip_suffix('\r').unwrap_or(line);
        let clean = if use_color {
            clean.to_string()
        } else {
            strip_ansi(clean)
        };
        if clean.is_empty() {
            lines.push(String::new());
        } else {
            lines.push(format!("{indent}{clean}"));
        }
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
                        push_raw_body_lines(&mut lines, &raw.stdout, "    ", use_color);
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
            if !layout.verbose && report.after.is_none() && report.detail.is_none() {
                for raw in &report.raw_outputs {
                    let body_src = if !raw.stdout.is_empty() {
                        Some(&raw.stdout)
                    } else if !raw.stderr.is_empty() {
                        Some(&raw.stderr)
                    } else {
                        None
                    };
                    if let Some(src) = body_src {
                        push_raw_body_lines(&mut lines, src, "    ", use_color);
                    }
                }
            }
        }
        RepoAction::Executed => {
            if !layout.verbose {
                for raw in &report.raw_outputs {
                    if !raw.stdout.is_empty() {
                        push_raw_body_lines(&mut lines, &raw.stdout, "    ", use_color);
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
                push_raw_body_lines(&mut lines, &raw.stdout, "      ", use_color);
            }
            for line in raw.stderr.lines() {
                let clean = if use_color {
                    line.to_string()
                } else {
                    strip_ansi(line)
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
/// layout options. Emits zero ANSI escapes when `use_color == false`.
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

#[cfg(test)]
mod tests {
    use super::{extract_bottom_details, format_repo_settled, format_repo_settled_with_layout};
    use crate::format::{LayoutOpts, display_width};
    use mogit_core::{
        Issue, IssueCode, MergeMode, PushStatus, RawCommandOutput, RepoAction, RepoReport,
    };
    use mogit_git::DiffStat;
    use std::path::PathBuf;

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

        let layout = LayoutOpts {
            name_width: 7,
            term_cols: 140,
            verbose: false,
            use_color: false,
        };
        let mut buf = Vec::new();
        format_repo_settled_with_layout(&mut buf, &r, layout).expect("format merged");
        let text = String::from_utf8(buf).expect("utf-8");

        assert_no_ansi_or_box_drawing(&text);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("✓ core     pushed    1111111..2222222  +184 -42   src/file_1.rs"),
        );
        assert!(lines[0].contains("... (+") && lines[0].ends_with(" more)"));
        assert!(display_width(lines[0]) < layout.term_cols);
    }

    #[test]
    fn formats_skipped_conflicted_failed_fetched_and_verbose_outputs() {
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

        let mut conflict = RepoReport::new(
            "web",
            PathBuf::from("/ws/web"),
            0,
            RepoAction::ConflictPredicted,
        );
        conflict.conflict_files = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        let details = extract_bottom_details(&conflict, LayoutOpts::default_for(false, false));
        assert_eq!(details, vec!["    src/a.rs", "    src/b.rs"]);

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
            stderr: "\x1b[31mremote: rejected\x1b[0m".to_string(),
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

        let mut fetched = RepoReport::new("a", PathBuf::from("/ws/a"), 0, RepoAction::Fetched);
        fetched.detail = Some("fetched origin; fast-forwarded: main, test".to_string());
        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &fetched, false, false).expect("format fetched");
        assert!(
            String::from_utf8(buf)
                .expect("utf-8")
                .contains("fast-forwarded: main, test")
        );
    }
}
