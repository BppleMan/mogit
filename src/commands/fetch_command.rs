use crate::commands::Command;
use crate::commands::deploy_command::BranchOption;
use crate::config::{Config, ConfigProtocol};
use crate::git_wrapper::{active_branch, fetch_branches, pull};
use crate::print::print_section;
use clap_derive::Args;
use inquire::MultiSelect;
use std::option::Option;

#[derive(Debug, Clone, Args)]
pub struct FetchCommand {}

impl Command for FetchCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        let current = active_branch(config.module_path(&config.modules[0]))?;
        let branches = config
            .need_fetch_branches
            .iter()
            .enumerate()
            .map(BranchOption::from)
            .collect::<Vec<_>>();
        let current_branch = branches.iter().find(|b| b.branch == current);
        let first_branch = branches.iter().find(|b| b.branch != current);

        let need_fetch_branches = MultiSelect::new("选择需要 fetch 的分支", branches.to_vec())
            .with_default(&config.last_fetched)
            .with_help_message("使用空格选择")
            .with_vim_mode(true)
            .with_page_size(10)
            .with_starting_cursor(first_branch.map(BranchOption::index).unwrap_or_default())
            .prompt()?;

        let batch_branches = need_fetch_branches
            .iter()
            .filter(|b| Some(*b) != current_branch)
            .collect::<Vec<_>>();
        config.last_fetched = need_fetch_branches
            .iter()
            .map(|b| b.index)
            .collect::<Vec<_>>();
        config.save()?;

        for module in &config.modules {
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            let cwd = config.module_path(module);
            if current_branch.is_some() {
                pull(&cwd)?;
            }
            fetch_branches(batch_branches.to_vec(), Option::<&str>::None, &cwd)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub mod tests {
    use crate::commands::Command;
    use crate::config::{Config, ConfigProtocol};
    use std::path::PathBuf;

    #[test]
    fn test_fetch_command() -> color_eyre::Result<()> {
        let fetch_command = super::FetchCommand {};
        let mut config =
            Config::from_project_dir(PathBuf::from("/Users/bppleman/fusu/config.toml"))?;
        println!("{:?}", config);
        fetch_command.run(&mut config)?;
        Ok(())
    }
}
