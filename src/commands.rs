pub mod deploy_command;
pub mod manual_command;

use crate::config::Config;
use clap_derive::{Args, ValueEnum};
use std::fmt::{Display, Formatter};

#[derive(Debug, Clone, Args)]
pub struct CommonArgs {
    pub command: GitCommand,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum GitCommand {
    Checkout,
    Push,
    Pull,
    Merge,
}

impl Display for GitCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            GitCommand::Checkout => write!(f, "checkout"),
            GitCommand::Push => write!(f, "push"),
            GitCommand::Pull => write!(f, "pull"),
            GitCommand::Merge => write!(f, "merge"),
        }
    }
}

pub trait Command {
    fn run(self, config: &Config) -> color_eyre::Result<()>;
}
