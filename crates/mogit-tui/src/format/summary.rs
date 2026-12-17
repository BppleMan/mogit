use super::styled;
use crate::TuiError;
use console::Style;
use mogit_core::{
    ExecutionReport, IssueSeverity, OverallStatus, PushStatus, RepoAction, RepoBoardHint,
    RepoReport,
};
use std::io::Write;
use std::time::Duration;

fn format_succeeded_verb(report: &ExecutionReport, pushed_count: usize) -> String {
    let s = &report.summary;
    if report.status == OverallStatus::Planned
        && matches!(report.command.as_str(), "merge" | "deploy")
    {
        let to_merge = report
            .repos
            .iter()
            .filter(|r| {
                r.action == RepoAction::Planned
                    && r.display_meta.board_hint == Some(RepoBoardHint::PlannedMerge)
            })
            .count();
        let to_push = report
            .repos
            .iter()
            .filter(|r| {
                r.action == RepoAction::Planned
                    && r.display_meta.board_hint == Some(RepoBoardHint::PlannedPush)
            })
            .count();
        return match (to_merge, to_push) {
            (m, 0) => format!("{m} to merge"),
            (0, p) => format!("{p} to push"),
            (m, p) => format!("{m} to merge, {p} to push"),
        };
    }

    let all_succeeded_are_plain_ok = !report.repos.is_empty()
        && s.succeeded > 0
        && report
            .repos
            .iter()
            .filter(|r| {
                matches!(
                    r.action,
                    RepoAction::Ok
                        | RepoAction::Fetched
                        | RepoAction::Switched
                        | RepoAction::Committed
                        | RepoAction::Merged
                        | RepoAction::Pushed
                )
            })
            .all(|r| r.action == RepoAction::Ok);

    match report.command.as_str() {
        "merge" | "deploy" | "resume" => {
            if report.command == "merge"
                && report.checkpoint.is_none()
                && all_succeeded_are_plain_ok
            {
                format!("{} succeeded", s.succeeded)
            } else if pushed_count == 0 {
                format!("{} merged", s.succeeded)
            } else if pushed_count == s.succeeded {
                format!("{} merged & pushed", s.succeeded)
            } else {
                format!("{} merged ({pushed_count} pushed)", s.succeeded)
            }
        }
        "push" => {
            if all_succeeded_are_plain_ok {
                format!("{} succeeded", s.succeeded)
            } else {
                format!("{} pushed", s.succeeded)
            }
        }
        "fetch" => {
            if all_succeeded_are_plain_ok {
                format!("{} succeeded", s.succeeded)
            } else {
                format!("{} fetched", s.succeeded)
            }
        }
        "switch" | "checkout" => {
            if report.repos.is_empty() {
                format!("{} switched", s.succeeded)
            } else {
                let switched_count = report
                    .repos
                    .iter()
                    .filter(|r| r.action == RepoAction::Switched)
                    .count();
                if switched_count == s.succeeded {
                    format!("{} switched", s.succeeded)
                } else if switched_count == 0 {
                    format!("{} succeeded", s.succeeded)
                } else {
                    format!("{} succeeded ({switched_count} switched)", s.succeeded)
                }
            }
        }
        "commit" => {
            if all_succeeded_are_plain_ok {
                format!("{} succeeded", s.succeeded)
            } else {
                format!("{} committed", s.succeeded)
            }
        }
        "rename" => format!("{} renamed", s.succeeded),
        "exec" => format!("{} executed", s.succeeded),
        "abort" => format!("{} aborted", s.succeeded),
        "status" => format!("{} checked", s.succeeded),
        "setup" => format!("{} initialized", s.succeeded),
        _ => format!("{} succeeded", s.succeeded),
    }
}

fn format_unpushed_deploy_hint(report: &ExecutionReport, use_color: bool) -> Option<String> {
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
        Some(names) if names.is_empty() => Vec::new(),
        Some(names) => unpushed_merged
            .into_iter()
            .filter(|r| names.iter().any(|n| n == &r.name))
            .collect(),
        None => unpushed_merged,
    };
    if hinted_targets.is_empty() {
        return None;
    }

    let target_branch = hinted_targets
        .iter()
        .find_map(|r| r.display_meta.target_branch.as_deref())
        .filter(|t| !t.is_empty());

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
        Some(t) => format!("Not pushed. Run: mogit{scope_flags} push origin {t}"),
        None => format!("Not pushed. Run: mogit{scope_flags} push"),
    };
    Some(styled(&next_cmd, Style::new().dim(), use_color))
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
    let succeeded_part = format_succeeded_verb(report, pushed_count);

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
        && let Some(hint) = format_unpushed_deploy_hint(report, use_color)
    {
        out.push(hint);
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

/// Formats a single crisp summary block for a completed multi-repo run.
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
    use super::{format_error_line, format_run_summary, format_run_summary_lines};
    use mogit_core::{
        ExecutionReport, OverallStatus, PushStatus, RepoAction, RepoBoardHint, RepoReport,
        SummaryCounts, WorkspaceSummary,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn formats_run_summary_pushed_partial_push_and_error_line_cleanly() {
        let mut pushed_repo =
            RepoReport::new("core", PathBuf::from("/ws/core"), 0, RepoAction::Merged);
        pushed_repo.push_status = PushStatus::Pushed;

        let report = ExecutionReport {
            command: "deploy".to_string(),
            run_id: "20261210-120000-0001".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mogit/config.toml".to_string(),
                profile: "default".to_string(),
                ..Default::default()
            },
            summary: SummaryCounts {
                total: 5,
                succeeded: 1,
                skipped: 2,
                conflicted: 0,
                failed: 0,
            },
            repos: vec![pushed_repo.clone()],
            issues: Vec::new(),
            checkpoint: None,
        };

        let mut buf = Vec::new();
        format_run_summary(&mut buf, &report, Duration::from_millis(420), false)
            .expect("format summary");
        assert_eq!(
            String::from_utf8(buf).expect("utf-8"),
            "Done in 0.4s: 1 merged & pushed, 2 skipped\n"
        );

        let mut local_only_repo =
            RepoReport::new("local", PathBuf::from("/ws/local"), 0, RepoAction::Merged);
        local_only_repo.push_status = PushStatus::NotRequested;
        local_only_repo.display_meta.target_branch = Some("test".to_string());

        let repos = vec![pushed_repo, local_only_repo];
        let partial_report = ExecutionReport {
            command: "deploy".to_string(),
            run_id: "r-partial".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mogit/config.toml".to_string(),
                profile: "default".to_string(),
                ..Default::default()
            },
            summary: SummaryCounts::from_repos(&repos),
            repos,
            issues: Vec::new(),
            checkpoint: None,
        };
        let mut buf = Vec::new();
        format_run_summary(&mut buf, &partial_report, Duration::from_millis(500), false)
            .expect("format partial summary");
        assert_eq!(
            String::from_utf8(buf).expect("utf-8"),
            "Done in 0.5s: 2 merged (1 pushed)\nNot pushed. Run: mogit push origin test\n"
        );

        let mut err_buf = Vec::new();
        format_error_line(&mut err_buf, "workspace locked", false).expect("format error");
        assert_eq!(
            String::from_utf8(err_buf).expect("utf-8"),
            "✗ error: workspace locked\n"
        );
    }

    #[test]
    fn push_hint_preserves_scope_flags_from_typed_target_branch_metadata() {
        let make_report = |workspace: WorkspaceSummary, target_branch: Option<&str>| {
            let mut merged = RepoReport::new("a", PathBuf::from("/ws/a"), 0, RepoAction::Merged);
            merged.push_status = PushStatus::NotRequested;
            merged.display_meta.target_branch = target_branch.map(ToString::to_string);
            let repos = vec![merged];
            ExecutionReport {
                command: "deploy".to_string(),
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

        let combined_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mogit/config.toml".to_string(),
                profile: "custom".to_string(),
                repos: vec!["a".to_string()],
                exclude: vec!["b".to_string()],
                push_hint_repos: None,
            },
            Some("main"),
        );
        let lines = format_run_summary_lines(&combined_rep, Duration::from_millis(100), false);
        assert_eq!(
            lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mogit --profile custom --repos a --exclude b push origin main")
        );

        let no_target_rep = make_report(
            WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mogit/config.toml".to_string(),
                profile: "custom".to_string(),
                repos: vec!["a".to_string(), "c".to_string()],
                exclude: vec!["b".to_string()],
                push_hint_repos: None,
            },
            None,
        );
        let no_target_lines =
            format_run_summary_lines(&no_target_rep, Duration::from_millis(100), false);
        assert_eq!(
            no_target_lines.get(1).map(String::as_str),
            Some("Not pushed. Run: mogit --profile custom --repos a,c --exclude b push")
        );
    }

    #[test]
    fn passthrough_init_and_checkout_restore_are_never_misformatted_and_planned_uses_typed_hints() {
        let ok_repo = RepoReport::new("r1", PathBuf::from("/ws/r1"), 0, RepoAction::Ok);
        let init_rep = ExecutionReport {
            command: "init".to_string(),
            run_id: "r-init".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary::default(),
            summary: SummaryCounts::from_repos(std::slice::from_ref(&ok_repo)),
            repos: vec![ok_repo.clone()],
            issues: Vec::new(),
            checkpoint: None,
        };
        assert_eq!(
            format_run_summary_lines(&init_rep, Duration::from_millis(100), false),
            vec!["Done in 0.1s: 1 succeeded"]
        );

        let setup_rep = ExecutionReport {
            command: "setup".to_string(),
            ..init_rep.clone()
        };
        assert_eq!(
            format_run_summary_lines(&setup_rep, Duration::from_millis(100), false),
            vec!["Done in 0.1s: 1 initialized"]
        );

        let checkout_rep = ExecutionReport {
            command: "checkout".to_string(),
            ..init_rep
        };
        assert_eq!(
            format_run_summary_lines(&checkout_rep, Duration::from_millis(100), false),
            vec!["Done in 0.1s: 1 succeeded"]
        );

        let mut p_merge = RepoReport::new("a", PathBuf::from("/ws/a"), 0, RepoAction::Planned);
        p_merge.display_meta.board_hint = Some(RepoBoardHint::PlannedMerge);
        let mut p_push = RepoReport::new("b", PathBuf::from("/ws/b"), 0, RepoAction::Planned);
        p_push.display_meta.board_hint = Some(RepoBoardHint::PlannedPush);
        let planned_repos = vec![p_merge, p_push];
        let planned_rep = ExecutionReport {
            command: "deploy".to_string(),
            run_id: "r-plan".to_string(),
            status: OverallStatus::Planned,
            exit_code: 0,
            workspace: WorkspaceSummary::default(),
            summary: SummaryCounts::from_repos(&planned_repos),
            repos: planned_repos,
            issues: Vec::new(),
            checkpoint: None,
        };
        assert_eq!(
            format_run_summary_lines(&planned_rep, Duration::from_millis(100), false),
            vec!["Planned in 0.1s: 1 to merge, 1 to push"]
        );
    }
}
