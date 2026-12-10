use crate::TuiError;
use console::Style;
use git_wrapper::{MergePreview, RefRelation};
use mgit_core::{
    CompareInfo, ExecutionReport, IssueCode, IssueSeverity, MergeMode, OverallStatus, PushStatus,
    RepoAction, RepoReport,
};
use std::io::Write;
use std::time::Duration;

const MAX_DISPLAY_FILES: usize = 8;

fn styled(text: &str, style: Style, use_color: bool) -> String {
    if use_color {
        style.force_styling(true).apply_to(text).to_string()
    } else {
        text.to_string()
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

fn write_file_list(
    writer: &mut impl Write,
    files: &[String],
    use_color: bool,
) -> Result<(), TuiError> {
    let shown = files.len().min(MAX_DISPLAY_FILES);
    for file in &files[..shown] {
        writeln!(
            writer,
            "    {}",
            styled(file, Style::new().dim(), use_color)
        )?;
    }
    if files.len() > MAX_DISPLAY_FILES {
        let overflow = files.len() - MAX_DISPLAY_FILES;
        writeln!(
            writer,
            "    {}",
            styled(
                &format!("... (+{overflow} more)"),
                Style::new().dim(),
                use_color
            )
        )?;
    }
    Ok(())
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

fn format_skip_reason(report: &RepoReport) -> String {
    if let Some(issue) = report.issues.first() {
        return match issue.code {
            IssueCode::MissingSourceBranch => "missing source branch".to_string(),
            IssueCode::AlreadyMerged => "already merged".to_string(),
            IssueCode::NoTreeChange => format!("no tree change: {}", issue.message),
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

fn write_raw_outputs(
    writer: &mut impl Write,
    report: &RepoReport,
    use_color: bool,
) -> Result<(), TuiError> {
    for raw in &report.raw_outputs {
        let exit_str = raw
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "none".to_string());
        let header = format!("[raw:{}] $ {} (exit={})", raw.label, raw.command, exit_str);
        writeln!(
            writer,
            "    {}",
            styled(&header, Style::new().dim(), use_color)
        )?;
        for line in raw.stdout.lines() {
            writeln!(writer, "      {line}")?;
        }
        for line in raw.stderr.lines() {
            writeln!(
                writer,
                "      {}",
                styled(line, Style::new().yellow(), use_color)
            )?;
        }
    }
    Ok(())
}

/// Formats a settled per-repository fact block directly for upper scrollback or plain-text output.
///
/// Never uses heavy box-drawing tables; emits zero ANSI escapes when `use_color == false`.
pub fn format_repo_settled(
    writer: &mut impl Write,
    report: &RepoReport,
    verbose: bool,
    use_color: bool,
) -> Result<(), TuiError> {
    let name = styled(&report.name, Style::new().bold(), use_color);

    match report.action {
        RepoAction::Merged => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            let mode = match report.merge_mode {
                Some(MergeMode::NoWorktree) => "no-worktree",
                Some(MergeMode::Worktree) => "worktree",
                None => "merge",
            };
            let mut segments = vec![format!("merged ({mode})")];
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
            writeln!(writer, "{sym} {name}  {}", segments.join("  "))?;

            if !report.changed_files.is_empty() {
                write_file_list(writer, &report.changed_files, use_color)?;
            }

            match report.push_status {
                PushStatus::Pushed | PushStatus::RebasedAndPushed => {
                    let up = styled("↑", Style::new().cyan().bold(), use_color);
                    let target = extract_merge_target(report.detail.as_deref())
                        .or_else(|| report.after.as_ref().and_then(|s| s.upstream.as_deref()))
                        .unwrap_or("remote");
                    let suffix = if report.push_status == PushStatus::RebasedAndPushed {
                        " (rebased)"
                    } else {
                        ""
                    };
                    if let Some(range) = format_oid_range(
                        report.prev_target_oid.as_deref(),
                        report.new_target_oid.as_deref(),
                    ) {
                        writeln!(writer, "{up} {name}  {range} -> {target}{suffix}")?;
                    } else {
                        writeln!(writer, "{up} {name}  pushed -> {target}{suffix}")?;
                    }
                }
                PushStatus::Failed => {
                    for issue in &report.issues {
                        writeln!(
                            writer,
                            "    {}",
                            styled(&issue.message, Style::new().red(), use_color)
                        )?;
                    }
                }
                _ => {}
            }

            for issue in &report.issues {
                if issue.severity == IssueSeverity::Warning {
                    writeln!(
                        writer,
                        "    {}",
                        styled(
                            &format!("! {}", issue.message),
                            Style::new().yellow(),
                            use_color
                        )
                    )?;
                }
            }
        }
        RepoAction::Pushed => {
            let sym = styled("↑", Style::new().cyan().bold(), use_color);
            let detail = report.detail.as_deref().unwrap_or("pushed");
            if let Some(range) = format_oid_range(
                report.prev_target_oid.as_deref(),
                report.new_target_oid.as_deref(),
            ) {
                writeln!(writer, "{sym} {name}  {range} -> {detail}")?;
            } else {
                writeln!(writer, "{sym} {name}  {detail}")?;
            }
        }
        RepoAction::Skipped => {
            let sym = styled("·", Style::new().dim(), use_color);
            let reason = format_skip_reason(report);
            let is_warning = report
                .issues
                .iter()
                .any(|i| i.code == IssueCode::NoTreeChange || i.severity == IssueSeverity::Warning);
            let reason_text = if is_warning {
                styled(
                    &format!("skipped ({reason})"),
                    Style::new().yellow(),
                    use_color,
                )
            } else {
                styled(
                    &format!("skipped ({reason})"),
                    Style::new().dim(),
                    use_color,
                )
            };
            writeln!(writer, "{sym} {name}  {reason_text}")?;
        }
        RepoAction::ConflictPredicted | RepoAction::PausedConflict => {
            let sym = styled("!", Style::new().yellow().bold(), use_color);
            let tag = styled("conflict", Style::new().yellow().bold(), use_color);
            writeln!(writer, "{sym} {name}  {tag}")?;
            for file in &report.conflict_files {
                writeln!(
                    writer,
                    "    {}",
                    styled(file, Style::new().yellow(), use_color)
                )?;
            }
            if report.conflict_files.is_empty() {
                for issue in &report.issues {
                    writeln!(
                        writer,
                        "    {}",
                        styled(&issue.message, Style::new().yellow(), use_color)
                    )?;
                }
            }
        }
        RepoAction::Blocked | RepoAction::Failed => {
            let sym = styled("✗", Style::new().red().bold(), use_color);
            let label = if report.action == RepoAction::Blocked {
                "blocked"
            } else {
                "failed"
            };
            writeln!(
                writer,
                "{sym} {name}  {}",
                styled(label, Style::new().red().bold(), use_color)
            )?;
            if !report.issues.is_empty() {
                for issue in &report.issues {
                    writeln!(
                        writer,
                        "    {}",
                        styled(&issue.message, Style::new().red(), use_color)
                    )?;
                    for file in &issue.files {
                        writeln!(
                            writer,
                            "      {}",
                            styled(file, Style::new().dim(), use_color)
                        )?;
                    }
                }
            } else if let Some(detail) = &report.detail {
                writeln!(
                    writer,
                    "    {}",
                    styled(detail, Style::new().red(), use_color)
                )?;
            }
        }
        RepoAction::Ok => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                writeln!(writer, "{sym} {name}  {detail}")?;
            } else if let Some(snap) = report.after.as_ref().or(report.before.as_ref()) {
                let branch = snap.branch.as_deref().unwrap_or(if snap.detached {
                    "(detached)"
                } else {
                    "(unknown)"
                });
                let mut segments = vec![styled(branch, Style::new().cyan(), use_color)];
                if snap.dirty {
                    segments.push(styled(
                        &format!("dirty ({})", snap.dirty_files.len()),
                        Style::new().yellow(),
                        use_color,
                    ));
                } else {
                    segments.push(styled("clean", Style::new().green(), use_color));
                }
                if snap.ahead > 0 || snap.behind > 0 {
                    segments.push(format!("+{}/-{}", snap.ahead, snap.behind));
                }
                if let Some(in_prog) = snap.in_progress {
                    segments.push(styled(
                        &format!("in-progress({in_prog:?})"),
                        Style::new().yellow(),
                        use_color,
                    ));
                }
                if let Some(compare) = &report.compare {
                    segments.push(format_compare_tag(compare));
                }
                writeln!(writer, "{sym} {name}  {}", segments.join("  "))?;
                if snap.dirty && !snap.dirty_files.is_empty() {
                    write_file_list(writer, &snap.dirty_files, use_color)?;
                }
            } else {
                writeln!(writer, "{sym} {name}  ok")?;
            }
            for issue in &report.issues {
                writeln!(
                    writer,
                    "    {}",
                    styled(
                        &format!("! {}", issue.message),
                        Style::new().yellow(),
                        use_color
                    )
                )?;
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
            writeln!(writer, "{sym} {name}  switched -> {target}")?;
        }
        RepoAction::Fetched => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                writeln!(writer, "{sym} {name}  fetched ({detail})")?;
            } else {
                writeln!(writer, "{sym} {name}  fetched")?;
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
            writeln!(writer, "{sym} {name}  {}", segments.join("  "))?;
            if !report.changed_files.is_empty() {
                write_file_list(writer, &report.changed_files, use_color)?;
            }
        }
        RepoAction::Renamed => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                writeln!(writer, "{sym} {name}  renamed ({detail})")?;
            } else {
                writeln!(writer, "{sym} {name}  renamed")?;
            }
        }
        RepoAction::Executed => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                writeln!(writer, "{sym} {name}  executed ({detail})")?;
            } else {
                writeln!(writer, "{sym} {name}  executed")?;
            }
            if !verbose {
                for raw in &report.raw_outputs {
                    for line in raw.stdout.lines() {
                        if !line.is_empty() {
                            writeln!(writer, "    {line}")?;
                        }
                    }
                }
            }
        }
        RepoAction::Aborted => {
            let sym = styled("✓", Style::new().green().bold(), use_color);
            if let Some(detail) = &report.detail {
                writeln!(writer, "{sym} {name}  aborted ({detail})")?;
            } else {
                writeln!(writer, "{sym} {name}  aborted")?;
            }
        }
        RepoAction::AbortedSkippedAlreadyPushed => {
            let sym = styled("!", Style::new().yellow().bold(), use_color);
            writeln!(
                writer,
                "{sym} {name}  {}",
                styled(
                    "abort skipped (already pushed)",
                    Style::new().yellow(),
                    use_color
                )
            )?;
            for issue in &report.issues {
                writeln!(
                    writer,
                    "    {}",
                    styled(&issue.message, Style::new().yellow(), use_color)
                )?;
            }
        }
        RepoAction::Planned => {
            let sym = styled("·", Style::new().cyan(), use_color);
            if let Some(detail) = &report.detail {
                writeln!(writer, "{sym} {name}  planned ({detail})")?;
            } else {
                writeln!(writer, "{sym} {name}  planned")?;
            }
        }
    }

    if verbose && !report.raw_outputs.is_empty() {
        write_raw_outputs(writer, report, use_color)?;
    }

    Ok(())
}

/// Formats a single crisp summary line for a completed multi-repo run.
pub fn format_run_summary(
    writer: &mut impl Write,
    report: &ExecutionReport,
    elapsed: Duration,
    use_color: bool,
) -> Result<(), TuiError> {
    let prefix = match report.status {
        OverallStatus::Planned => "Planned",
        OverallStatus::PausedForIntervention => "Paused",
        OverallStatus::Blocked => "Blocked",
        OverallStatus::Failed => "Failed",
        OverallStatus::Aborted => "Aborted",
        OverallStatus::Succeeded => "Done",
    };

    let verb = match report.command.as_str() {
        "merge" | "deploy" | "resume" => "merged",
        "push" => "pushed",
        "fetch" => "fetched",
        "switch" | "checkout" => "switched",
        "commit" => "committed",
        "rename" => "renamed",
        "exec" | "manual" => "executed",
        "abort" => "aborted",
        "status" => "checked",
        "init" => "initialized",
        "config migrate" => "migrated",
        _ => "succeeded",
    };

    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let s = &report.summary;

    let mut parts = vec![
        format!("{} {verb}", s.succeeded),
        format!("{} skipped", s.skipped),
    ];
    let show_conflicts = matches!(
        report.command.as_str(),
        "merge" | "deploy" | "resume" | "push"
    ) || s.conflicted > 0;
    if show_conflicts {
        parts.push(format!("{} conflicts", s.conflicted));
    }
    if s.failed > 0 {
        parts.push(format!("{} failed", s.failed));
    }

    let line = format!("{prefix} in {secs}: {}", parts.join(", "));
    let style = match report.status {
        OverallStatus::Succeeded | OverallStatus::Planned | OverallStatus::Aborted => {
            Style::new().bold()
        }
        OverallStatus::PausedForIntervention => Style::new().yellow().bold(),
        OverallStatus::Blocked | OverallStatus::Failed => Style::new().red().bold(),
    };

    writeln!(writer, "{}", styled(&line, style, use_color))?;

    for issue in &report.issues {
        let issue_style = match issue.severity {
            IssueSeverity::Error => Style::new().red(),
            IssueSeverity::Warning => Style::new().yellow(),
            IssueSeverity::Info => Style::new().dim(),
        };
        writeln!(
            writer,
            "  {}",
            styled(&issue.message, issue_style, use_color)
        )?;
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
    use super::{format_error_line, format_repo_settled, format_run_summary};
    use git_wrapper::DiffStat;
    use mgit_core::{
        ExecutionReport, Issue, IssueCode, MergeMode, OverallStatus, PushStatus, RawCommandOutput,
        RepoAction, RepoReport, SummaryCounts, WorkspaceSummary,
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
    fn formats_merged_repo_with_overflow_files_and_push_line() {
        let mut r = RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        r.merge_mode = Some(MergeMode::NoWorktree);
        r.push_status = PushStatus::Pushed;
        r.prev_target_oid = Some("1111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string());
        r.new_target_oid = Some("2222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string());
        r.diff_stat = Some(DiffStat {
            files: 10,
            insertions: 42,
            deletions: 7,
        });
        r.changed_files = (1..=10).map(|i| format!("src/file_{i}.rs")).collect();
        r.detail = Some("merged `master` into `prod`".to_string());

        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &r, false, false).expect("format merged");
        let text = String::from_utf8(buf).expect("utf-8");

        assert_no_ansi_or_box_drawing(&text);
        let expected = "\
✓ core  merged (no-worktree)  1111111..2222222  +42 -7
    src/file_1.rs
    src/file_2.rs
    src/file_3.rs
    src/file_4.rs
    src/file_5.rs
    src/file_6.rs
    src/file_7.rs
    src/file_8.rs
    ... (+2 more)
↑ core  1111111..2222222 -> prod
";
        assert_eq!(text, expected);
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
        assert_eq!(
            skip_text,
            "· api  skipped (no tree change: identical tree after merge)\n"
        );

        // Conflicted with exact paths
        let mut conflict = RepoReport::new(
            "web",
            PathBuf::from("/ws/web"),
            0,
            RepoAction::ConflictPredicted,
        );
        conflict.conflict_files = vec!["src/a.rs".to_string(), "src/b.rs".to_string()];
        let mut buf = Vec::new();
        format_repo_settled(&mut buf, &conflict, false, false).expect("format conflict");
        let conflict_text = String::from_utf8(buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&conflict_text);
        assert_eq!(
            conflict_text,
            "! web  conflict\n    src/a.rs\n    src/b.rs\n"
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
    fn formats_run_summary_and_error_line_cleanly() {
        let report = ExecutionReport {
            command: "merge".to_string(),
            run_id: "20261210-120000-0001".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
            },
            summary: SummaryCounts {
                total: 5,
                succeeded: 3,
                skipped: 2,
                conflicted: 0,
                failed: 0,
            },
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: None,
        };

        let mut buf = Vec::new();
        format_run_summary(&mut buf, &report, Duration::from_millis(420), false)
            .expect("format summary");
        let text = String::from_utf8(buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&text);
        assert_eq!(text, "Done in 0.4s: 3 merged, 2 skipped, 0 conflicts\n");

        let mut err_buf = Vec::new();
        format_error_line(&mut err_buf, "workspace locked", false).expect("format error");
        let err_text = String::from_utf8(err_buf).expect("utf-8");
        assert_no_ansi_or_box_drawing(&err_text);
        assert_eq!(err_text, "✗ error: workspace locked\n");
    }
}
