use crate::core::config::Config;
use git_wrapper::list_branches;

pub mod command;
pub mod config;
pub mod module;
pub mod workspace;

pub fn list_branches_with_config(config: &Config) -> color_eyre::Result<Vec<String>> {
    let branches = list_branches(config.module_path(&config.modules[0]))?;
    Ok(branches)
}
