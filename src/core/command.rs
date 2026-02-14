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
