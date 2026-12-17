use crate::report::{ExecutionReport, RepoReport, RepoSnap};
use serde::{Deserialize, Serialize};

/// Lightweight per-repository snapshot emitted at Frame 0 before interactive prompts
/// or mutations begin, so the Top Board can lock all repository rows immediately.
#[derive(Debug, Clone)]
pub struct RepoInitialSnap {
    pub name: String,
    pub snap: Option<RepoSnap>,
}

#[derive(Debug, Clone)]
pub enum CoreEvent {
    /// Emitted once at command startup (before interactive prompts) to paint Frame 0.
    WorkspaceReady {
        repos: Vec<RepoInitialSnap>,
    },
    RunStarted {
        command: String,
        run_id: String,
        total_repos: usize,
    },
    /// Typed deploy route plan announcement (`source -> target`, with optional `(step, total)`).
    PlanAnnounced {
        source: String,
        target: String,
        step: Option<(usize, usize)>,
    },
    RepoProgress {
        repo: String,
        phase: String,
    },
    /// Emitted in interactive `merge` / `deploy` / `push` to immediately settle a single
    /// repository row on the TTY Top Board without emitting a duplicate final event in JSONL.
    RepoBoardUpdated(Box<RepoReport>),
    /// Emitted in interactive `merge` when pre-mutation `merge-tree` predicts conflicts,
    /// allowing the TUI Top Board to settle repo states before prompting to materialize.
    PreConflictPreview(Vec<RepoReport>),
    /// Emitted in interactive `merge` after local merges settle and before prompting to push.
    PrePushPreview(Vec<RepoReport>),
    RepoFinished(Box<RepoReport>),
    /// Concise bottom-zone log line (plan decisions, milestones, etc.).
    Log(String),
    Warning(String),
    RunFinished(Box<ExecutionReport>),
}

pub trait EventSink: Send + Sync {
    fn emit(&self, event: CoreEvent);

    /// Returns `true` only when the sink renders Frame-0 `WorkspaceReady` snapshots
    /// (e.g. interactive TTY Top-Board). Machine/JSON/plain sinks return `false` by default
    /// to avoid redundant pre-command repository scans.
    fn wants_workspace_ready(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn emit(&self, _event: CoreEvent) {}
}

#[derive(Debug, thiserror::Error)]
pub enum InteractionError {
    #[error("interactive input required in non-interactive mode: {prompt}")]
    NonInteractiveRequired { prompt: String },
    #[error("operation cancelled by user")]
    Cancelled,
    #[error("operation interrupted")]
    Interrupted,
    #[error("interaction failed: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchPromptRole {
    Source,
    Target,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchChoice {
    pub name: String,
    pub coverage: usize,
    pub total_repos: usize,
}

pub trait InteractionProvider: Send + Sync {
    /// Returns `false` when interactive prompts are disabled (e.g. [`NonInteractiveProvider`]).
    fn is_interactive(&self) -> bool {
        true
    }

    fn select_branch(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
    ) -> Result<String, InteractionError>;

    /// Selects a role-tagged branch (`Source` vs `Target`) so terminal UIs never scrape prompt text.
    fn select_branch_with_role(
        &self,
        role: BranchPromptRole,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
    ) -> Result<String, InteractionError> {
        let _ = role;
        self.select_branch(prompt, choices, default)
    }

    fn multi_select_branches(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
    ) -> Result<Vec<String>, InteractionError>;

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool, InteractionError>;

    fn input_text(&self, prompt: &str, default: Option<&str>) -> Result<String, InteractionError>;

    fn select_option(
        &self,
        prompt: &str,
        _options: &[String],
        _default_idx: usize,
    ) -> Result<usize, InteractionError> {
        Err(InteractionError::NonInteractiveRequired {
            prompt: prompt.to_string(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NonInteractiveProvider;

impl InteractionProvider for NonInteractiveProvider {
    fn is_interactive(&self) -> bool {
        false
    }

    fn select_branch(
        &self,
        prompt: &str,
        _choices: &[BranchChoice],
        _default: Option<&str>,
    ) -> Result<String, InteractionError> {
        Err(InteractionError::NonInteractiveRequired {
            prompt: prompt.to_string(),
        })
    }

    fn multi_select_branches(
        &self,
        prompt: &str,
        _choices: &[BranchChoice],
    ) -> Result<Vec<String>, InteractionError> {
        Err(InteractionError::NonInteractiveRequired {
            prompt: prompt.to_string(),
        })
    }

    fn confirm(&self, prompt: &str, _default: bool) -> Result<bool, InteractionError> {
        Err(InteractionError::NonInteractiveRequired {
            prompt: prompt.to_string(),
        })
    }

    fn input_text(&self, prompt: &str, _default: Option<&str>) -> Result<String, InteractionError> {
        Err(InteractionError::NonInteractiveRequired {
            prompt: prompt.to_string(),
        })
    }
}
