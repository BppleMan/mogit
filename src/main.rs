mod commands;
mod config;
mod git_wrapper;
mod print;

use crate::commands::Command;
use crate::commands::deploy_command::DeployCommand;
use crate::commands::fetch_command::FetchCommand;
use crate::commands::manual_command::ManualCommand;
use crate::commands::squash_command::SquashCommand;
use crate::config::config_v1::ConfigV1;
use crate::config::{Config, ConfigProtocol};
use crate::git_wrapper::list_branches;
use clap::{Parser, Subcommand};
use color_eyre::eyre::eyre;
use inquire::{MultiSelect, Select};
use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
pub struct AllCli {
    #[clap(subcommand)]
    pub command: Option<Commands>,

    #[arg(long, short)]
    pub cwd: Option<PathBuf>,
    pub args: Vec<String>,
    #[arg(long)]
    pub init: bool,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    // Git(GitCommand),
    Deploy(DeployCommand),
    Squash(SquashCommand),
    Fetch(FetchCommand),
}

fn main() -> color_eyre::Result<()> {
    color_eyre::install()?;

    let cli = AllCli::parse();
    let cwd = cli.cwd.map_or_else(env::current_dir, Ok)?;
    println!("{}", cwd.display());
    if cli.init {
        return init_config(&cwd);
    }
    let mut config = Config::from_project_dir(search_project_dir(&cwd)?)?;
    println!("{:#?}", config);

    match cli.command {
        None => ManualCommand::new(cli.args).run(&mut config),
        Some(Commands::Deploy(deploy_command)) => deploy_command.run(&mut config),
        Some(Commands::Squash(squash_command)) => squash_command.run(&mut config),
        Some(Commands::Fetch(fetch_command)) => fetch_command.run(&mut config),
    }?;

    Ok(())
}

pub fn search_project_dir(cwd: impl AsRef<Path>) -> color_eyre::Result<PathBuf> {
    if !cwd.as_ref().is_dir() {
        return Err(eyre!("{} is not a directory", cwd.as_ref().display()));
    }
    for ancestor in cwd.as_ref().canonicalize()?.ancestors() {
        let config_path = ancestor.join(ConfigV1::file_name());
        if config_path.is_file() {
            // 明确检查是否为文件
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(eyre!(
        "Config file '{}' not found in any parent directory of '{}'",
        Config::file_name(),
        cwd.as_ref().display()
    ))
}

pub fn init_config(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let cwd = cwd.as_ref().canonicalize()?;
    let config_path = cwd.join(Config::file_name());
    if config_path.exists() {
        return Err(eyre!(
            "Config file '{}' already exists in '{}'",
            Config::file_name(),
            cwd.display()
        ));
    }
    let mut modules = std::fs::read_dir(&cwd)?
        .flatten()
        .flat_map(|m| m.path().strip_prefix(&cwd).map(|p| p.to_owned()))
        .map(|m| m.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    modules.insert(0, PathBuf::from(".").to_string_lossy().to_string());
    let selected_modules = MultiSelect::new(&format!("选择模块 [{}]", cwd.display()), modules)
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?
        .into_iter()
        .map(|m| PathBuf::from(m.trim().to_string()))
        .collect::<Vec<_>>();
    let branches = list_branches(&cwd)?;
    let main_branch = Select::new("选择主分支", branches.clone())
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    let prod_branch = Select::new("选择生产分支", branches.clone())
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    let need_fetch_branches = MultiSelect::new("选择需要批量 fetch 的分支", branches)
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    let config = Config {
        project_dir: cwd.clone(),
        modules: selected_modules,
        main_branch,
        prod_branch,
        need_fetch_branches,
        ..Default::default()
    };
    println!("Config: {:#?}", config);
    config.save()?;
    Ok(())
}
