use crate::commands::{Command, select_branch};
use crate::config::Config;
use crate::git_wrapper::{
    LogOption, checkout, fetch_branches, interactive_rebase, list_branches_with_config, log,
    merge_base_count, new_branch, pull, reset,
};
use crate::print::print_section;
use clap_derive::Args;
use inquire::Select;

#[derive(Debug, Clone, Args)]
pub struct SquashCommand {}

impl Command for SquashCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        let branches = list_branches_with_config(config)?;
        let selected_feature = select_branch(
            "选择功能分支",
            config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        for module in &config.modules {
            let cwd = config.module_path(module);
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            checkout(&selected_feature, &cwd)?;
            pull(&cwd)?;
            fetch_branches([&config.main_branch], Option::<&str>::None, &cwd)?;
            let count = merge_base_count(&selected_feature, &config.main_branch, &cwd)?;
            let target = if count <= 1 {
                let logs = log(
                    [&selected_feature],
                    [LogOption::Pretty, LogOption::Color, LogOption::Graph],
                    15,
                    &cwd,
                )?;
                Select::new("选择想要 squash 的提交", logs)
                    .with_vim_mode(true)
                    .with_page_size(10)
                    .prompt()?
            } else {
                config.main_branch.to_owned()
            };
            match checkout("temp", &cwd) {
                Ok(_) => {
                    println!("检出临时分支 temp");
                    reset(&selected_feature, "--hard", &cwd)?;
                }
                Err(_) => {
                    println!("没有临时分支，创建一个");
                    new_branch("temp", &cwd)?;
                }
            }
            interactive_rebase("temp", target, &cwd)?
        }
        Ok(())
    }
}
