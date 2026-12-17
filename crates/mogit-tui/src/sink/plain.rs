use super::state::SinkInner;
use crate::format::{
    display_width, extract_bottom_details, format_repo_settled_with_layout, format_run_summary,
};
use mogit_core::{ExecutionReport, PushStatus, RepoAction, RepoReport};
use std::io::Write;
use std::time::Duration;

impl SinkInner {
    pub(super) fn write_plain_pre_push_preview(&self, reports: &[RepoReport]) {
        let layout = self.current_layout();
        let mut buf = Vec::new();
        for report in reports {
            let _ = format_repo_settled_with_layout(&mut buf, report, layout);
        }
        if !buf.is_empty() {
            self.write_bytes(&buf);
        }
    }

    pub(super) fn write_plain_repo_finished(&self, report: &RepoReport, post_preview: bool) {
        if post_preview {
            self.write_plain_post_preview_line(report);
        } else {
            let mut buf = Vec::new();
            if format_repo_settled_with_layout(&mut buf, report, self.current_layout()).is_ok()
                && !buf.is_empty()
            {
                self.write_bytes(&buf);
            }
        }
    }

    pub(super) fn write_plain_post_preview_line(&self, report: &RepoReport) {
        let layout = self.current_layout();
        let name = {
            let disp_w = display_width(&report.name);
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
            self.write_bytes(&buf);
        }
    }

    pub(super) fn write_plain_run_finished(&self, report: &ExecutionReport, elapsed: Duration) {
        let mut buf = Vec::new();
        if format_run_summary(&mut buf, report, elapsed, self.use_color).is_ok() && !buf.is_empty()
        {
            self.write_bytes(&buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::sink::DualZoneEventSink;
    use mogit_core::{
        CoreEvent, EventSink, ExecutionReport, MergeMode, OverallStatus, PushStatus,
        RawCommandOutput, RepoAction, RepoInitialSnap, RepoReport, RepoSnap, SummaryCounts,
        WorkspaceSummary,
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
            workspace: WorkspaceSummary::default(),
            summary: SummaryCounts::from_repos(&[r]),
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: None,
        })));

        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        assert!(out.contains("✓ alpha  fetched\n"));
        assert!(out.contains("1 fetched"));
        assert!(!out.contains("fetching origin"));
    }

    #[test]
    fn plain_mode_deduplicates_pre_push_preview_preserves_exec_blank_lines_and_strips_osc() {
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

        let skipped = RepoReport::new("admin", PathBuf::from("/ws/admin"), 1, RepoAction::Skipped);
        sink.emit(CoreEvent::PrePushPreview(vec![
            merged_preview.clone(),
            skipped.clone(),
        ]));

        let mut pushed_final = merged_preview;
        pushed_final.push_status = PushStatus::Pushed;
        sink.emit(CoreEvent::RepoFinished(Box::new(pushed_final)));
        sink.emit(CoreEvent::RepoFinished(Box::new(skipped)));

        sink.emit(CoreEvent::Warning(
            "link \x1b]8;;https://example.test\x1b\\click\x1b]8;;\x1b\\ reset\x1b(B ok".to_string(),
        ));

        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        assert_eq!(out.matches("src/a.rs  src/b.rs").count(), 1);
        assert!(out.contains("↑ core   pushed  1111111..2222222\n"));
        assert!(out.contains("link click reset ok"));

        let exec_buf = Arc::new(Mutex::new(Vec::new()));
        let exec_sink =
            DualZoneEventSink::new_plain(false, Box::new(SharedBuffer(Arc::clone(&exec_buf))));
        let mut exec_rep =
            RepoReport::new("solo", PathBuf::from("/ws/solo"), 0, RepoAction::Executed);
        exec_rep.raw_outputs.push(RawCommandOutput {
            label: "exec".to_string(),
            command: "printf".to_string(),
            exit_code: Some(0),
            stdout: "hi\nhi\n\ndone\n".to_string(),
            stderr: String::new(),
        });
        exec_sink.emit(CoreEvent::RepoFinished(Box::new(exec_rep)));
        assert_eq!(
            String::from_utf8(exec_buf.lock().expect("lock").clone()).expect("utf8"),
            "✓ solo  executed\n    hi\n    hi\n\n    done\n"
        );
    }
}
