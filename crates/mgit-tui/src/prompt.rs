use crate::sink::DualZoneEventSink;
use inquire::{Confirm, InquireError, MultiSelect, Select, Text};
use mgit_core::{BranchChoice, InteractionError, InteractionProvider};
use std::fmt;
use std::sync::Arc;

struct DisplayBranchChoice<'a>(&'a BranchChoice);

impl fmt::Display for DisplayBranchChoice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}  [{}/{}]",
            self.0.name, self.0.coverage, self.0.total_repos
        )
    }
}

fn map_inquire_error(err: InquireError) -> InteractionError {
    match err {
        InquireError::OperationCanceled | InquireError::OperationInterrupted => {
            InteractionError::Cancelled
        }
        other => InteractionError::Failed(other.to_string()),
    }
}

/// Interactive terminal prompt provider backed by `inquire`.
///
/// Clears any attached `DualZoneEventSink` live-status zone prior to every prompt so
/// concurrent progress spinners never collide with interactive menus.
#[derive(Default)]
pub struct InquireProvider {
    sink: Option<Arc<DualZoneEventSink>>,
}

impl InquireProvider {
    pub fn new() -> Self {
        Self { sink: None }
    }

    pub fn with_sink(sink: Arc<DualZoneEventSink>) -> Self {
        Self { sink: Some(sink) }
    }

    fn prepare_prompt(&self) {
        if let Some(sink) = &self.sink {
            sink.clear_live_zone();
        }
    }
}

impl InteractionProvider for InquireProvider {
    fn select_branch(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
    ) -> Result<String, InteractionError> {
        self.prepare_prompt();
        if choices.is_empty() {
            return self.input_text(prompt, default);
        }

        let items: Vec<DisplayBranchChoice<'_>> = choices.iter().map(DisplayBranchChoice).collect();
        let starting_cursor = default
            .and_then(|def| choices.iter().position(|c| c.name == def))
            .unwrap_or(0);

        let selected = Select::new(prompt, items)
            .with_vim_mode(true)
            .with_page_size(10)
            .with_starting_cursor(starting_cursor)
            .prompt()
            .map_err(map_inquire_error)?;

        Ok(selected.0.name.clone())
    }

    fn multi_select_branches(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
    ) -> Result<Vec<String>, InteractionError> {
        self.prepare_prompt();
        if choices.is_empty() {
            return Ok(Vec::new());
        }

        let items: Vec<DisplayBranchChoice<'_>> = choices.iter().map(DisplayBranchChoice).collect();
        let selected = MultiSelect::new(prompt, items)
            .with_vim_mode(true)
            .with_page_size(10)
            .prompt()
            .map_err(map_inquire_error)?;

        Ok(selected.into_iter().map(|c| c.0.name.clone()).collect())
    }

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool, InteractionError> {
        self.prepare_prompt();
        Confirm::new(prompt)
            .with_default(default)
            .prompt()
            .map_err(map_inquire_error)
    }

    fn input_text(&self, prompt: &str, default: Option<&str>) -> Result<String, InteractionError> {
        self.prepare_prompt();
        let mut text = Text::new(prompt);
        if let Some(def) = default {
            text = text.with_default(def);
        }
        text.prompt().map_err(map_inquire_error)
    }

    fn edit_message(&self, prompt: &str, initial: &str) -> Result<String, InteractionError> {
        self.prepare_prompt();
        Text::new(prompt)
            .with_initial_value(initial)
            .prompt()
            .map_err(map_inquire_error)
    }
}

#[cfg(test)]
mod tests {
    use super::DisplayBranchChoice;
    use mgit_core::BranchChoice;

    #[test]
    fn formats_branch_choice_with_repo_coverage() {
        let choice = BranchChoice {
            name: "feature/foo".to_string(),
            coverage: 3,
            total_repos: 5,
        };
        assert_eq!(
            DisplayBranchChoice(&choice).to_string(),
            "feature/foo  [3/5]"
        );
    }
}
