use crate::commands::{Command, CommonArgs};
use crate::config::Config;
use crate::git_wrapper::{checkout, list_branches, merge, pull, push};
use crate::print::print_section;
use clap_derive::Args;
use inquire::Select;
use std::fmt::{Display, Formatter};

#[derive(Debug, Clone, Args)]
pub struct DeployCommand {
    // #[clap(flatten)]
    // pub common_args: CommonArgs,
}

impl Command for DeployCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        let project_dir = config.project_dir()?;
        let branches = list_branches(project_dir.join(&config.modules[0]))?
            .into_iter()
            .enumerate()
            .map(|(i, b)| BranchOption {
                index: i,
                branch: b,
            })
            .collect::<Vec<_>>();
        let selected_feature_branch =
            select_branch("选择功能分支", config.last_selected_from, branches.clone())?;
        let selected_target_branch =
            select_branch("选择目标分支", config.last_selected_to, branches.clone())?;
        println!("将 [{selected_feature_branch}] 发布至 [{selected_target_branch}]");
        let args = CommonArgs {
            from: selected_feature_branch.branch,
            to: selected_target_branch.branch,
        };
        for module in &config.modules {
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            let cwd = config.project_dir()?.join(module);
            checkout(&args.to, &cwd)?;
            pull(&cwd)?;
            merge(&args.from, &cwd)?;
            push(&cwd)?;
            checkout(&args.from, &cwd)?;
        }
        config.last_selected_from = selected_feature_branch.index;
        config.last_selected_to = selected_target_branch.index;
        config.save()?;
        Ok(())
    }
}

pub fn select_branch(
    prompt: &str,
    last_selected: usize,
    branches: Vec<BranchOption>,
) -> color_eyre::Result<BranchOption> {
    Ok(Select::new(prompt, branches)
        .with_starting_cursor(last_selected)
        .with_vim_mode(true)
        .with_page_size(10)
        .prompt()?)
}

#[derive(Debug, Clone)]
pub struct BranchOption {
    pub index: usize,
    pub branch: String,
}

impl Display for BranchOption {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.branch)
    }
}
