use crate::sink::{DualZoneEventSink, PromptRecord};
use inquire::{Confirm, InquireError, MultiSelect, Select, Text};
use mogit_core::{BranchChoice, BranchPromptRole, InteractionError, InteractionProvider};
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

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

struct IndexedOption<'a> {
    idx: usize,
    label: &'a str,
}

impl fmt::Display for IndexedOption<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label)
    }
}

fn map_inquire_error(err: InquireError) -> InteractionError {
    match err {
        InquireError::OperationCanceled => InteractionError::Cancelled,
        InquireError::OperationInterrupted => {
            mogit_git::mark_tty_raw_interrupted(mogit_git::SIGINT);
            InteractionError::Interrupted
        }
        other => InteractionError::Failed(other.to_string()),
    }
}

fn role_to_prompt_record(role: BranchPromptRole, selected: String) -> PromptRecord {
    match role {
        BranchPromptRole::Source => PromptRecord::SourceBranch(selected),
        BranchPromptRole::Target => PromptRecord::TargetBranch(selected),
    }
}

/// Interactive terminal prompt provider backed by `inquire`.
///
/// Coordinates with `DualZoneEventSink` so every prompt opens cleanly in the Bottom Zone
/// below the fixed Top Board with an adaptive `page_size`, freezes spinners while typing,
/// excludes wait time from `Done in ...`, and folds settled prompt choices back into the
/// Bottom Zone log.
#[derive(Default)]
pub struct InquireProvider {
    sink: Option<Arc<DualZoneEventSink>>,
}

struct PromptGuard<'a> {
    sink: Option<&'a DualZoneEventSink>,
    paused_since: Option<Instant>,
    page_size: usize,
    completed: bool,
}

impl PromptGuard<'_> {
    fn page_size(&self) -> usize {
        self.page_size
    }

    fn finish(mut self, record: PromptRecord) {
        self.completed = true;
        if let (Some(sink), Some(since)) = (self.sink, self.paused_since) {
            sink.end_prompt(since, record);
        }
    }
}

impl Drop for PromptGuard<'_> {
    fn drop(&mut self) {
        if !self.completed
            && let (Some(sink), Some(since)) = (self.sink, self.paused_since)
        {
            let rec = if mogit_git::is_interrupted() {
                PromptRecord::Interrupted
            } else {
                PromptRecord::Cancelled
            };
            sink.end_prompt(since, rec);
        }
    }
}

impl InquireProvider {
    pub fn new() -> Self {
        Self { sink: None }
    }

    pub fn with_sink(sink: Arc<DualZoneEventSink>) -> Self {
        Self { sink: Some(sink) }
    }

    fn begin(&self) -> PromptGuard<'_> {
        let sink = self.sink.as_deref();
        if let Some(s) = sink {
            let (since, page_size) = s.begin_prompt();
            PromptGuard {
                sink: Some(s),
                paused_since: Some(since),
                page_size,
                completed: false,
            }
        } else {
            PromptGuard {
                sink: None,
                paused_since: None,
                page_size: 10,
                completed: false,
            }
        }
    }

    fn prompt_branch_choice(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
        role: Option<BranchPromptRole>,
    ) -> Result<String, InteractionError> {
        let guard = self.begin();
        let selected_name = if choices.is_empty() {
            let mut text = Text::new(prompt);
            if let Some(def) = default {
                text = text.with_default(def);
            }
            text.prompt().map_err(map_inquire_error)?
        } else {
            let items: Vec<DisplayBranchChoice<'_>> =
                choices.iter().map(DisplayBranchChoice).collect();
            let starting_cursor = default
                .and_then(|def| choices.iter().position(|c| c.name == def))
                .unwrap_or(0);
            let selected = Select::new(prompt, items)
                .with_vim_mode(false)
                .with_page_size(guard.page_size())
                .with_starting_cursor(starting_cursor)
                .prompt()
                .map_err(map_inquire_error)?;
            selected.0.name.clone()
        };

        let record = match role {
            Some(r) => role_to_prompt_record(r, selected_name.clone()),
            None => PromptRecord::Selection {
                prompt: prompt.to_string(),
                answer: selected_name.clone(),
            },
        };
        guard.finish(record);
        Ok(selected_name)
    }
}

impl InteractionProvider for InquireProvider {
    fn select_branch(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
    ) -> Result<String, InteractionError> {
        self.prompt_branch_choice(prompt, choices, default, None)
    }

    fn select_branch_with_role(
        &self,
        role: BranchPromptRole,
        prompt: &str,
        choices: &[BranchChoice],
        default: Option<&str>,
    ) -> Result<String, InteractionError> {
        self.prompt_branch_choice(prompt, choices, default, Some(role))
    }

    fn multi_select_branches(
        &self,
        prompt: &str,
        choices: &[BranchChoice],
    ) -> Result<Vec<String>, InteractionError> {
        if choices.is_empty() {
            return Ok(Vec::new());
        }
        let guard = self.begin();

        let items: Vec<DisplayBranchChoice<'_>> = choices.iter().map(DisplayBranchChoice).collect();
        let selected = MultiSelect::new(prompt, items)
            .with_vim_mode(false)
            .with_page_size(guard.page_size())
            .prompt()
            .map_err(map_inquire_error)?;

        let names: Vec<String> = selected.into_iter().map(|c| c.0.name.clone()).collect();
        guard.finish(PromptRecord::Selection {
            prompt: prompt.to_string(),
            answer: names.join(", "),
        });
        Ok(names)
    }

    fn confirm(&self, prompt: &str, default: bool) -> Result<bool, InteractionError> {
        let guard = self.begin();
        let answer = Confirm::new(prompt)
            .with_default(default)
            .prompt()
            .map_err(map_inquire_error)?;
        guard.finish(PromptRecord::Confirm {
            prompt: prompt.to_string(),
            answer,
        });
        Ok(answer)
    }

    fn input_text(&self, prompt: &str, default: Option<&str>) -> Result<String, InteractionError> {
        let guard = self.begin();
        let mut text = Text::new(prompt);
        if let Some(def) = default {
            text = text.with_default(def);
        }
        let answer = text.prompt().map_err(map_inquire_error)?;
        guard.finish(PromptRecord::Selection {
            prompt: prompt.to_string(),
            answer: answer.clone(),
        });
        Ok(answer)
    }

    fn select_option(
        &self,
        prompt: &str,
        options: &[String],
        default_idx: usize,
    ) -> Result<usize, InteractionError> {
        if options.is_empty() {
            return Err(InteractionError::Failed(
                "no options available for selection".to_string(),
            ));
        }
        let guard = self.begin();
        let items: Vec<IndexedOption<'_>> = options
            .iter()
            .enumerate()
            .map(|(idx, s)| IndexedOption {
                idx,
                label: s.as_str(),
            })
            .collect();
        let cursor = default_idx.min(items.len().saturating_sub(1));
        let selected = Select::new(prompt, items)
            .with_vim_mode(false)
            .with_page_size(guard.page_size())
            .with_starting_cursor(cursor)
            .prompt()
            .map_err(map_inquire_error)?;
        let chosen_idx = selected.idx;
        let chosen_label = selected.label.to_string();
        guard.finish(PromptRecord::Selection {
            prompt: prompt.to_string(),
            answer: chosen_label,
        });
        Ok(chosen_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::{DisplayBranchChoice, role_to_prompt_record};
    use crate::sink::PromptRecord;
    use mogit_core::{BranchChoice, BranchPromptRole};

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

    #[test]
    fn maps_typed_branch_prompt_roles_without_scraping_english_strings() {
        assert_eq!(
            role_to_prompt_record(BranchPromptRole::Source, "feat/a".to_string()),
            PromptRecord::SourceBranch("feat/a".to_string())
        );
        assert_eq!(
            role_to_prompt_record(BranchPromptRole::Target, "test".to_string()),
            PromptRecord::TargetBranch("test".to_string())
        );
    }
}
