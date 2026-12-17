use mogit_core::{
    CheckpointMeta, CoreEvent, EventSink, ExecutionReport, Issue, OverallStatus, RepoReport,
    SummaryCounts, WorkspaceSummary, generate_run_id,
};
pub use mogit_tui::strip_ansi;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;
use std::sync::Mutex;

pub const SCHEMA_VERSION: u8 = 1;

/// Unified machine-readable JSON output envelope (`schema_version = 1`)
/// defined in `docs/spec/architecture.md` §5.4.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonEnvelope {
    pub schema_version: u8,
    pub command: String,
    pub run_id: String,
    pub status: OverallStatus,
    pub exit_code: u8,
    pub workspace: WorkspaceSummary,
    pub summary: SummaryCounts,
    pub repos: Vec<RepoReport>,
    pub issues: Vec<Issue>,
    pub checkpoint: Option<CheckpointMeta>,
}

impl JsonEnvelope {
    pub fn from_report(report: ExecutionReport) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: report.command,
            run_id: report.run_id,
            status: report.status,
            exit_code: report.exit_code,
            workspace: report.workspace,
            summary: report.summary,
            repos: report.repos,
            issues: report.issues,
            checkpoint: report.checkpoint,
        }
    }

    pub fn from_error(
        command: impl Into<String>,
        workspace_root: PathBuf,
        profile: Option<String>,
        exit_code: u8,
        issue: Issue,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: command.into(),
            run_id: generate_run_id(),
            status: OverallStatus::Failed,
            exit_code,
            workspace: WorkspaceSummary {
                root: workspace_root,
                config_source: String::new(),
                profile: profile.unwrap_or_else(|| "default".to_string()),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts::default(),
            repos: Vec::new(),
            issues: vec![issue],
            checkpoint: None,
        }
    }
}

fn write_all_and_flush_ignoring_epipe(writer: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    match writer.write_all(bytes) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::BrokenPipe => return Ok(()),
        Err(err) => return Err(err),
    }
    match writer.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

/// Serializes `envelope` as pretty JSON to `writer`, tolerating `BrokenPipe` while propagating
/// real I/O write errors (`ENOSPC`, `EIO`, `EBADF`, etc.).
pub fn write_json_envelope(writer: &mut dyn Write, envelope: &JsonEnvelope) -> io::Result<()> {
    let mut serialized = serde_json::to_string_pretty(envelope).map_err(io::Error::other)?;
    serialized.push('\n');
    write_all_and_flush_ignoring_epipe(writer, serialized.as_bytes())
}

/// Writes `envelope` as pretty JSON to `stdout`, propagating non-`BrokenPipe` write failures.
pub fn write_json_envelope_stdout(envelope: &JsonEnvelope) -> io::Result<()> {
    let mut out = io::stdout().lock();
    write_json_envelope(&mut out, envelope)
}

#[derive(Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum JsonlRecord<'a> {
    RepoFinished {
        schema_version: u8,
        repo: &'a RepoReport,
    },
    Warning {
        schema_version: u8,
        message: &'a str,
    },
    RunFinished {
        schema_version: u8,
        envelope: &'a JsonEnvelope,
    },
}

/// Streaming NDJSON (`--jsonl`) event sink emitting one compact JSON object per line
/// with zero ANSI escape sequences and tracking non-`BrokenPipe` write failures.
pub struct JsonlEventSink {
    writer: Option<Mutex<Box<dyn Write + Send>>>,
    io_error: Mutex<Option<io::Error>>,
}

impl Default for JsonlEventSink {
    fn default() -> Self {
        Self::new_stdout()
    }
}

impl JsonlEventSink {
    pub fn new_stdout() -> Self {
        Self {
            writer: None,
            io_error: Mutex::new(None),
        }
    }

    pub fn new_writer(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Some(Mutex::new(writer)),
            io_error: Mutex::new(None),
        }
    }

    fn record_error(&self, err: io::Error) -> io::Error {
        let kind = err.kind();
        let msg = err.to_string();
        if let Ok(mut slot) = self.io_error.lock()
            && slot.is_none()
        {
            *slot = Some(io::Error::new(kind, msg.clone()));
        }
        io::Error::new(kind, msg)
    }

    fn write_json_line<T: Serialize>(&self, payload: &T) -> io::Result<()> {
        let mut line =
            serde_json::to_string(payload).map_err(|e| self.record_error(io::Error::other(e)))?;
        line.push('\n');
        let res = if let Some(writer_lock) = &self.writer {
            match writer_lock.lock() {
                Ok(mut w) => write_all_and_flush_ignoring_epipe(&mut *w, line.as_bytes()),
                Err(_) => Err(io::Error::other("JSONL writer lock poisoned")),
            }
        } else {
            let mut out = io::stdout().lock();
            write_all_and_flush_ignoring_epipe(&mut out, line.as_bytes())
        };
        res.map_err(|err| self.record_error(err))
    }

    pub fn emit_error_envelope(&self, envelope: JsonEnvelope) -> io::Result<()> {
        let record = JsonlRecord::RunFinished {
            schema_version: SCHEMA_VERSION,
            envelope: &envelope,
        };
        self.write_json_line(&record)
    }

    /// Returns the first non-`BrokenPipe` write error encountered during NDJSON streaming, if any.
    pub fn take_io_error(&self) -> Option<io::Error> {
        self.io_error.lock().ok().and_then(|mut slot| slot.take())
    }
}

impl EventSink for JsonlEventSink {
    fn emit(&self, event: CoreEvent) {
        match event {
            CoreEvent::WorkspaceReady { .. }
            | CoreEvent::RunStarted { .. }
            | CoreEvent::PlanAnnounced { .. }
            | CoreEvent::RepoProgress { .. }
            | CoreEvent::RepoBoardUpdated(_)
            | CoreEvent::PreConflictPreview(_)
            | CoreEvent::PrePushPreview(_)
            | CoreEvent::Log(_) => {}
            CoreEvent::RepoFinished(report) => {
                let record = JsonlRecord::RepoFinished {
                    schema_version: SCHEMA_VERSION,
                    repo: &report,
                };
                let _ = self.write_json_line(&record);
            }
            CoreEvent::Warning(message) => {
                let record = JsonlRecord::Warning {
                    schema_version: SCHEMA_VERSION,
                    message: &message,
                };
                let _ = self.write_json_line(&record);
            }
            CoreEvent::RunFinished(report) => {
                let envelope = JsonEnvelope::from_report(*report);
                let record = JsonlRecord::RunFinished {
                    schema_version: SCHEMA_VERSION,
                    envelope: &envelope,
                };
                let _ = self.write_json_line(&record);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{JsonEnvelope, JsonlEventSink, SCHEMA_VERSION, strip_ansi, write_json_envelope};
    use mogit_core::{
        CoreEvent, EventSink, ExecutionReport, Issue, IssueCode, OverallStatus, RepoAction,
        RepoReport, SummaryCounts, WorkspaceSummary,
    };
    use std::io::{self, ErrorKind, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingWriter(ErrorKind);
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "simulated write failure"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.0, "simulated flush failure"))
        }
    }

    #[test]
    fn strip_ansi_reexport_and_jsonl_valid_lines_work() {
        assert_eq!(
            strip_ansi("\x1b[31merror\x1b[0m: bad flag"),
            "error: bad flag"
        );
        let storage = Arc::new(Mutex::new(Vec::new()));
        let sink = JsonlEventSink::new_writer(Box::new(SharedBuffer(Arc::clone(&storage))));
        let repo = RepoReport::new("alpha", PathBuf::from("/ws/alpha"), 0, RepoAction::Ok);
        sink.emit(CoreEvent::RepoFinished(Box::new(repo.clone())));
        sink.emit(CoreEvent::Warning("minor notice".to_string()));
        sink.emit(CoreEvent::RunFinished(Box::new(ExecutionReport {
            command: "status".to_string(),
            run_id: "r1".to_string(),
            status: OverallStatus::Succeeded,
            exit_code: 0,
            workspace: WorkspaceSummary::default(),
            summary: SummaryCounts::from_repos(&[repo]),
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: None,
        })));
        assert!(sink.take_io_error().is_none());
        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        for line in out.lines() {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid json line");
            assert_eq!(v["schema_version"], SCHEMA_VERSION);
        }
    }

    #[test]
    fn json_and_jsonl_writers_tolerate_broken_pipe_but_propagate_enospc_and_eio() {
        let env = JsonEnvelope::from_error(
            "deploy",
            PathBuf::from("/ws"),
            None,
            5,
            Issue::error(IssueCode::WorkspaceLocked, "locked"),
        );
        assert!(write_json_envelope(&mut FailingWriter(ErrorKind::BrokenPipe), &env).is_ok());
        assert_eq!(
            write_json_envelope(&mut FailingWriter(ErrorKind::StorageFull), &env)
                .unwrap_err()
                .kind(),
            ErrorKind::StorageFull
        );

        let epipe_sink = JsonlEventSink::new_writer(Box::new(FailingWriter(ErrorKind::BrokenPipe)));
        assert!(epipe_sink.emit_error_envelope(env.clone()).is_ok());
        assert!(epipe_sink.take_io_error().is_none());

        let eio_sink = JsonlEventSink::new_writer(Box::new(FailingWriter(ErrorKind::StorageFull)));
        eio_sink.emit(CoreEvent::Warning("disk full".to_string()));
        assert_eq!(
            eio_sink.take_io_error().expect("captured ENOSPC").kind(),
            ErrorKind::StorageFull
        );
    }
}
