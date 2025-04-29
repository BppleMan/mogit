mod commands;
mod config;
mod git_wrapper;
mod print;

use crate::commands::Command;
use crate::commands::deploy_command::DeployCommand;
use crate::commands::manual_command::ManualCommand;
use crate::config::Config;
use clap::{Parser, Subcommand};
use color_eyre::eyre::{Context, eyre};
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
pub struct AllCli {
    #[clap(subcommand)]
    pub command: Option<Commands>,

    pub args: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    // Git(GitCommand),
    Deploy(DeployCommand),
}

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = AllCli::parse();

    let cwd = std::env::current_dir()
        .with_context(|| eyre!("failed to get current working directory"))?;
    let config = Config::from_config_path(search_project_dir(&cwd)?)?;
    println!("{:#?}", config);

    match cli.command {
        None => ManualCommand::new(cli.args).run(&config),
        Some(Commands::Deploy(deploy_command)) => deploy_command.run(&config),
    }?;

    Ok(())
}

pub fn search_project_dir(cwd: impl AsRef<Path>) -> color_eyre::Result<PathBuf> {
    if !cwd.as_ref().is_dir() {
        return Err(eyre!("{} is not a directory", cwd.as_ref().display()));
    }
    for ancestor in cwd.as_ref().canonicalize()?.ancestors() {
        let config_path = ancestor.join(Config::file_name());
        if config_path.is_file() {
            // 明确检查是否为文件
            return Ok(config_path);
        }
    }

    Err(eyre!(
        "Config file '{}' not found in any parent directory of '{}'",
        Config::file_name(),
        cwd.as_ref().display()
    ))
}
