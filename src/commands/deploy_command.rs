use crate::commands::{Command, CommonArgs, select_branch};
use crate::config::Config;
use crate::git_wrapper::{
    checkout, is_ancestor, list_branches_with_config, merge, merge_base_count, merge_continue,
    merge_head, pull, push,
};
use crate::print::print_section;
use clap_derive::Args;
use inquire::Confirm;

#[derive(Debug, Clone, Args)]
pub struct DeployCommand {
    #[arg(long, default_value = "false")]
    pub prod: bool,
}

impl DeployCommand {
    pub fn deploy(&self, config: &mut Config) -> color_eyre::Result<()> {
        let branches = list_branches_with_config(config)?;
        let selected_feature_branch = select_branch(
            "选择功能分支",
            config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        let selected_target_branch = select_branch(
            "选择目标分支",
            config.last_target.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        config.last_feature = Some(selected_feature_branch.clone());
        config.last_target = Some(selected_target_branch.clone());
        config.save()?;
        println!("将 [{selected_feature_branch}] 发布至 [{selected_target_branch}]");
        let args = CommonArgs {
            from: selected_feature_branch,
            to: selected_target_branch,
        };
        for module in &config.modules {
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            let cwd = config.module_path(module);
            checkout(&args.to, &cwd)?;
            pull(&cwd)?;
            let count = merge_base_count(&args.from, &config.main_branch, &cwd)?;
            if count == 0 {
                println!("没有新的提交需要合并");
            }
            let is_ancestor = is_ancestor(&args.from, &args.to, &cwd)?;
            if is_ancestor {
                println!("{} 已经是 {} 的祖先", args.from, args.to);
            }
            if count > 0 && !is_ancestor {
                if let Err(e) = merge(&args.from, &cwd) {
                    match merge_head(&cwd)? {
                        None => Err(e)?,
                        Some(_) => {
                            println!("合并冲突，请手动解决");
                            if self.wait_resolve()? {
                                merge_continue(&cwd)?;
                            }
                        }
                    }
                }
                push(&cwd)?;
            }
            checkout(&args.from, &cwd)?;
        }
        Ok(())
    }

    pub fn wait_resolve(&self) -> color_eyre::Result<bool> {
        Ok(Confirm::new("是否继续合并？")
            .with_default(true)
            .with_help_message("请手动解决冲突后继续")
            .prompt()?)
    }

    pub fn prod(&self, config: &mut Config) -> color_eyre::Result<()> {
        let args = CommonArgs {
            from: config.main_branch.clone(),
            to: config.prod_branch.clone(),
        };
        for module in &config.modules {
            print_section(module.as_path().to_str().unwrap(), 5, Some(40));
            let cwd = config.module_path(module);
            checkout(&args.to, &cwd)?;
            pull(&cwd)?;
            let is_ancestor = is_ancestor(&args.from, &args.to, &cwd)?;
            if is_ancestor {
                println!("{} 已经是 {} 的祖先", args.from, args.to);
            } else {
                merge(&args.from, &cwd)?;
                push(&cwd)?;
            }
            checkout(&args.from, &cwd)?;
        }
        Ok(())
    }
}

impl Command for DeployCommand {
    fn run(self, config: &mut Config) -> color_eyre::Result<()> {
        if self.prod {
            self.prod(config)?;
        } else {
            self.deploy(config)?;
        }
        Ok(())
    }
}
