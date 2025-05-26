use crate::commands::deploy_command::DeployArgument;
use crate::commands::fetch_command::FetchArgument;
use crate::commands::manual_command::ManualArgument;
use crate::commands::squash_command::SquashArgument;
use std::fmt::{Display, Formatter};

#[derive(Debug)]
pub enum Command {
    Manual(ManualArgument),
    Deploy(DeployArgument),
    Fetch(FetchArgument),
    Squash(SquashArgument),
}

#[derive(Debug)]
pub enum CommandStatus {
    Success,
    Interrupted(InterruptedReason),
    Skipped(Vec<String>),
}

#[derive(Debug)]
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
            InterruptedReason::MergeConflict => write!(f, "Merge conflict occurred"),
            InterruptedReason::RebaseConflict => write!(f, "Rebase conflict occurred"),
            InterruptedReason::CherryPickConflict => write!(f, "Cherry-pick conflict occurred"),
            InterruptedReason::RevertConflict => write!(f, "Revert conflict occurred"),
            InterruptedReason::ApplyConflict => write!(f, "Apply conflict occurred"),
            InterruptedReason::AmConflict => write!(f, "Am conflict occurred"),
            InterruptedReason::Other(reason) => {
                if let Some(reason) = reason {
                    write!(f, "Other: {}", reason)
                } else {
                    write!(f, "Other")
                }
            }
        }
    }
}
