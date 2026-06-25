use crate::core::command::Command;
use clap_derive::{Args, Parser};
use inquire::{MultiSelect, Select};
use std::path::PathBuf;

#[derive(Debug, Parser)]
pub struct Cli {
    #[clap(subcommand)]
    pub command: Command,

    #[arg(long, short)]
    pub cwd: Option<PathBuf>,

    #[arg(long, global = true, default_value_t = false)]
    pub verbose: bool,
}

#[derive(Debug, Clone, Args)]
pub struct CommonArgs {
    pub from: String,
    pub to: String,
}

pub fn select_branch(
    prompt: &str,
    last_selected: impl AsRef<str>,
    branches: Vec<String>,
) -> color_eyre::Result<String> {
    let last_selected = branches
        .iter()
        .position(|b| b == last_selected.as_ref())
        .unwrap_or(0);
    let branch = Select::new(prompt, branches)
        .with_starting_cursor(last_selected)
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    Ok(branch)
}

pub fn multi_select_branch(
    prompt: &str,
    last_selected: Vec<String>,
    branches: Vec<String>,
) -> color_eyre::Result<Vec<String>> {
    let last_selected = branches
        .iter()
        .enumerate()
        .filter(|(_, b)| last_selected.contains(b))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let branch = MultiSelect::new(prompt, branches)
        .with_default(&last_selected)
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?;
    Ok(branch)
}
