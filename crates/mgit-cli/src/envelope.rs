use mgit_core::{
    CheckpointMeta, CoreEvent, EventSink, ExecutionReport, Issue, OverallStatus, RepoReport,
    SummaryCounts, WorkspaceSummary, generate_run_id,
};
use serde::{Deserialize, Serialize};
use std::io::Write;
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
/// with zero ANSI escape sequences.
pub struct JsonlEventSink {
    writer: Option<Mutex<Box<dyn Write + Send>>>,
}

impl Default for JsonlEventSink {
    fn default() -> Self {
        Self::new_stdout()
    }
}

impl JsonlEventSink {
    pub fn new_stdout() -> Self {
        Self { writer: None }
    }

    pub fn new_writer(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Some(Mutex::new(writer)),
        }
    }

    fn write_json_line<T: Serialize>(&self, payload: &T) {
        let Ok(mut line) = serde_json::to_string(payload) else {
            return;
        };
        line.push('\n');
        if let Some(writer_lock) = &self.writer {
            if let Ok(mut w) = writer_lock.lock() {
                let _ = w.write_all(line.as_bytes());
                let _ = w.flush();
            }
        } else {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(line.as_bytes());
            let _ = out.flush();
        }
    }

    pub fn emit_error_envelope(&self, envelope: JsonEnvelope) {
        let record = JsonlRecord::RunFinished {
            schema_version: SCHEMA_VERSION,
            envelope: &envelope,
        };
        self.write_json_line(&record);
    }
}

impl EventSink for JsonlEventSink {
    fn emit(&self, event: CoreEvent) {
        match event {
            CoreEvent::WorkspaceReady { .. }
            | CoreEvent::RunStarted { .. }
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
                self.write_json_line(&record);
            }
            CoreEvent::Warning(message) => {
                let record = JsonlRecord::Warning {
                    schema_version: SCHEMA_VERSION,
                    message: &message,
                };
                self.write_json_line(&record);
            }
            CoreEvent::RunFinished(report) => {
                let envelope = JsonEnvelope::from_report(*report);
                let record = JsonlRecord::RunFinished {
                    schema_version: SCHEMA_VERSION,
                    envelope: &envelope,
                };
                self.write_json_line(&record);
            }
        }
    }
}

/// Strips ANSI CSI/OSC escape sequences defensively so machine-mode JSON output
/// never contains `\x1b` bytes.
pub fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }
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

#[cfg(test)]
mod tests {
    use super::{JsonEnvelope, JsonlEventSink, SCHEMA_VERSION, strip_ansi};
    use mgit_core::{
        CoreEvent, EventSink, ExecutionReport, Issue, IssueCode, OverallStatus, RepoAction,
        RepoReport, SummaryCounts, WorkspaceSummary,
    };
    use std::io::{self, Write};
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

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        assert_eq!(
            strip_ansi("\x1b[31merror\x1b[0m: bad flag"),
            "error: bad flag"
        );
        assert_eq!(strip_ansi("plain text"), "plain text");
    }

    #[test]
    fn jsonl_sink_emits_one_valid_json_object_per_line_with_zero_ansi() {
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
            workspace: WorkspaceSummary {
                root: PathBuf::from("/ws"),
                config_source: ".mgit/config.toml".to_string(),
                profile: "default".to_string(),
                repos: Vec::new(),
                exclude: Vec::new(),
                push_hint_repos: None,
            },
            summary: SummaryCounts::from_repos(&[repo]),
            repos: Vec::new(),
            issues: Vec::new(),
            checkpoint: None,
        })));

        let out = String::from_utf8(storage.lock().expect("lock").clone()).expect("utf8");
        assert!(!out.contains('\x1b'));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        for line in lines {
            let v: serde_json::Value = serde_json::from_str(line).expect("valid json line");
            assert_eq!(v["schema_version"], SCHEMA_VERSION);
        }
    }

    #[test]
    fn error_envelope_has_required_v1_schema_fields() {
        let env = JsonEnvelope::from_error(
            "merge",
            PathBuf::from("/ws"),
            None,
            5,
            Issue::error(IssueCode::WorkspaceLocked, "locked"),
        );
        let json = serde_json::to_value(&env).expect("serialize envelope");
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["command"], "merge");
        assert_eq!(json["status"], "failed");
        assert_eq!(json["exit_code"], 5);
        assert_eq!(json["repos"].as_array().map(Vec::len), Some(0));
        assert_eq!(json["issues"].as_array().map(Vec::len), Some(1));
    }
}
