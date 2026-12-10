use crate::report::{ExecutionReport, RepoReport};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub enum CoreEvent {
    RunStarted {
        command: String,
        run_id: String,
        total_repos: usize,
    },
    RepoProgress {
        repo: String,
        phase: String,
    },
    RepoFinished(Box<RepoReport>),
    Warning(String),
    RunFinished(Box<ExecutionReport>),
}

pub trait EventSink: Send + Sync {
    fn emit(&self, event: CoreEvent);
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
    #[error("interaction failed: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchChoice {
    pub name: String,
    pub coverage: usize,
    pub total_repos: usize,
}

pub trait InteractionProvider: Send + Sync {
    fn select_branch(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
    ) -> Result<String, InteractionError>;

    fn multi_select_branches(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
    ) -> Result<Vec<String>, InteractionError>;

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool, InteractionError>;

    fn input_text(&self, prompt: &str, default: Option<&str>) -> Result<String, InteractionError>;

    fn edit_message(&self, prompt: &str, initial: &str) -> Result<String, InteractionError>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NonInteractiveProvider;

impl InteractionProvider for NonInteractiveProvider {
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

    fn edit_message(&self, prompt: &str, _initial: &str) -> Result<String, InteractionError> {
        Err(InteractionError::NonInteractiveRequired {
            prompt: prompt.to_string(),
        })
    }
}
