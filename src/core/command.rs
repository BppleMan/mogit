use clap_derive::{Args, Subcommand};
use std::fmt::{Display, Formatter};

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    Init,
    Manual(ManualArg),
    Deploy(DeployArg),
    Checkout(CheckoutArg),
    Fetch(FetchArg),
    Squash(SquashArg),
    Rename(RenameArg),
}

impl Command {
    pub fn is_init(&self) -> bool {
        matches!(self, Command::Init)
    }
}

#[derive(Default, Debug, Clone, Args)]
pub struct DeployArg {
    #[arg(long, default_value = "false")]
    pub prod: bool,
}

#[derive(Default, Debug, Clone, Args)]
pub struct CheckoutArg {}

#[derive(Debug, Clone, Args)]
pub struct FetchArg {}

#[derive(Debug, Clone, Args)]
pub struct ManualArg {
    pub args: Vec<String>,
}

impl ManualArg {
    pub fn new(args: Vec<String>) -> Self {
        Self { args }
    }
}

#[derive(Default, Debug, Clone, Args)]
pub struct RenameArg {}

#[derive(Debug, Clone, Args)]
pub struct SquashArg {
    #[arg(short, long, default_value = "20")]
    pub max_lines: Option<usize>,
}

#[derive(Debug, Clone, Args)]
pub struct FeatureArg {}

#[derive(Debug, Clone)]
pub enum CommandStatus {
    Success,
    Interrupted(InterruptedReason),
    Skipped(Vec<String>),
}

#[derive(Debug, Clone)]
pub enum InterruptedReason {
    MergeConflict,
    RebaseConflict,
    CherryPickConflict,
    RevertConflict,
    ApplyConflict,
    AmConflict,
    Other(Option<String>),
}

impl Display for InterruptedReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            InterruptedReason::MergeConflict => write!(f, "发生合并冲突"),
            InterruptedReason::RebaseConflict => write!(f, "发生变基冲突"),
            InterruptedReason::CherryPickConflict => write!(f, "发生 cherry-pick 冲突"),
            InterruptedReason::RevertConflict => write!(f, "发生 revert 冲突"),
            InterruptedReason::ApplyConflict => write!(f, "发生 apply 冲突"),
            InterruptedReason::AmConflict => write!(f, "发生 am 冲突"),
            InterruptedReason::Other(reason) => {
                if let Some(reason) = reason {
                    write!(f, "其他中断: {}", reason)
                } else {
                    write!(f, "其他中断")
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum TargetSyncStatus {
    Updated,
    UpToDate,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct MergeSummary {
    pub files_changed: Option<usize>,
    pub insertions: Option<usize>,
    pub deletions: Option<usize>,
    pub conflict_files: Vec<String>,
}

impl MergeSummary {
    pub fn from_git_output(output: &str) -> Self {
        let mut summary = Self::default();
        for line in output.lines().map(str::trim) {
            if line.contains(" file changed") || line.contains(" files changed") {
                for part in line.split(',').map(str::trim) {
                    if part.contains(" file changed") || part.contains(" files changed") {
                        summary.files_changed = first_number(part);
                    } else if part.contains(" insertion") || part.contains(" insertions") {
                        summary.insertions = first_number(part);
                    } else if part.contains(" deletion") || part.contains(" deletions") {
                        summary.deletions = first_number(part);
                    }
                }
            }
        }
        summary
    }

    pub fn is_empty(&self) -> bool {
        self.files_changed.is_none()
            && self.insertions.is_none()
            && self.deletions.is_none()
            && self.conflict_files.is_empty()
    }
}

fn first_number(text: &str) -> Option<usize> {
    text.split_whitespace().next()?.parse().ok()
}

#[derive(Debug, Clone)]
pub struct GitStepOutput {
    pub title: String,
    pub stdout: String,
    pub stderr: String,
}

impl GitStepOutput {
    pub fn new(title: impl Into<String>, output: &git_wrapper::GitCommandOutput) -> Self {
        Self {
            title: title.into(),
            stdout: output.stdout.clone(),
            stderr: output.stderr.clone(),
        }
    }

    pub fn has_output(&self) -> bool {
        !self.stdout.trim().is_empty() || !self.stderr.trim().is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct DeployOutcome {
    pub status: CommandStatus,
    pub target_sync: TargetSyncStatus,
    pub merge_summary: MergeSummary,
    pub raw_outputs: Vec<GitStepOutput>,
}

#[derive(Debug, Clone)]
pub struct FetchOutcome {
    pub current_branch: String,
    pub pulled_branch: Option<String>,
    pub fetched_branches: Vec<String>,
    pub raw_outputs: Vec<GitStepOutput>,
}

#[derive(Debug, Clone, Default)]
pub struct RenameOutcome {
    pub renamed: Vec<String>,
    pub skipped: Vec<String>,
    pub remote_deleted: Vec<String>,
    pub failures: Vec<String>,
    pub raw_outputs: Vec<GitStepOutput>,
}

#[cfg(test)]
mod tests {
    use super::MergeSummary;

    #[test]
    fn parses_merge_stat_summary() {
        let summary = MergeSummary::from_git_output(
            "Merge made by the 'ort' strategy.\n 4 files changed, 20 insertions(+), 52 deletions(-)",
        );

        assert_eq!(summary.files_changed, Some(4));
        assert_eq!(summary.insertions, Some(20));
        assert_eq!(summary.deletions, Some(52));
    }

    #[test]
    fn parses_singular_merge_stat_summary() {
        let summary = MergeSummary::from_git_output(" 1 file changed, 1 insertion(+)");

        assert_eq!(summary.files_changed, Some(1));
        assert_eq!(summary.insertions, Some(1));
        assert_eq!(summary.deletions, None);
    }
}
