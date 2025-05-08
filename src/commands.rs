pub mod deploy_command;
pub mod fetch_command;
pub mod manual_command;
pub mod squash_command;

use crate::config::Config;
use clap_derive::Args;

#[derive(Debug, Clone, Args)]
pub struct CommonArgs {
    pub from: String,
    pub to: String,
}

pub trait Command {
    fn run(self, config: &mut Config) -> color_eyre::Result<()>;
}
