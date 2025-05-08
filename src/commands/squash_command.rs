use crate::commands::Command;
use crate::commands::deploy_command::{BranchOption, select_branch};
use crate::config::{Config, ConfigProtocol};
use crate::git_wrapper::{
    checkout, interactive_rebase, list_branches_with_config, merge_base_count, new_branch, pull,
    reset,
};
use crate::print::print_section;
use clap_derive::Args;

#[derive(Debug, Clone, Args)]
pub struct SquashCommand {}

impl Command for SquashCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        let branches = list_branches_with_config(config)?;
        println!(
            "{}",
            branches
                .iter()
                .map(BranchOption::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        );
        let selected_feature_branch =
            select_branch("选择功能分支", config.last_selected_from, branches.clone())?;
        // interactive_rebase(&selected_feature_branch.branch, &config.main_branch)?;
        for module in &config.modules {
            let cwd = config.module_path(module);
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            checkout(&config.main_branch, &cwd)?;
            pull(&cwd)?;
            let count =
                merge_base_count(&selected_feature_branch.branch, &config.main_branch, &cwd)?;
            if count <= 1 {
                println!("没有新的提交需要压缩");
                continue;
            }
            match branches.iter().find(|b| b.branch == "temp") {
                Some(temp) => {
                    println!("检出临时分支 {}", temp.branch);
                    checkout(&temp.branch, &cwd)?;
                }
                None => {
                    println!("没有临时分支，创建一个");
                    new_branch("temp", &cwd)?;
                }
            };
            reset(&selected_feature_branch.branch, "--hard", &cwd)?;
            interactive_rebase("temp", &config.main_branch, &cwd)?
        }
        Ok(())
    }
}
