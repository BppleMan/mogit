mod commands;
mod config;
mod git_wrapper;
mod print;

use crate::commands::Command;
use crate::commands::deploy_command::DeployCommand;
use crate::commands::manual_command::ManualCommand;
use crate::commands::squash_command::SquashCommand;
use crate::config::Config;
use clap::{Parser, Subcommand};
use color_eyre::eyre::eyre;
use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
pub struct AllCli {
    #[clap(subcommand)]
    pub command: Option<Commands>,

    #[arg(long, short)]
    pub cwd: Option<PathBuf>,
    pub args: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    // Git(GitCommand),
    Deploy(DeployCommand),
    Squash(SquashCommand),
}

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = AllCli::parse();
    let cwd = cli.cwd.map_or_else(env::current_dir, Ok)?;
    println!("{}", cwd.display());
    let mut config = Config::from_config_path(search_project_dir(&cwd)?)?;
    println!("{:#?}", config);

    match cli.command {
        None => ManualCommand::new(cli.args).run(&mut config),
        Some(Commands::Deploy(deploy_command)) => deploy_command.run(&mut config),
        Some(Commands::Squash(squash_command)) => squash_command.run(&mut config),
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
