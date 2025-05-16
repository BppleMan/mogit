use crate::commands::{Command, multi_select_branch};
use crate::config::Config;
use crate::git_wrapper::{active_branch, fetch_branches, list_branches_with_config, pull};
use crate::print::print_section;
use clap_derive::Args;
use std::option::Option;

#[derive(Debug, Clone, Args)]
pub struct FetchCommand {}

impl Command for FetchCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        let current_branch = active_branch(config.module_path(&config.modules[0]))?;
        let branches = list_branches_with_config(config)?;
        let need_fetch_branches = multi_select_branch(
            "选择需要 fetch 的分支",
            config.need_fetch_branches.clone(),
            branches,
        )?;

        config.need_fetch_branches = need_fetch_branches;
        config.save()?;

        let batch_branches = config
            .need_fetch_branches
            .iter()
            .filter(|b| b != &&current_branch)
            .collect::<Vec<_>>();
        for module in &config.modules {
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            let cwd = config.module_path(module);
            if !current_branch.is_empty() {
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
    use crate::config::Config;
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
