use crate::cli::{CommonArgs, multi_select_branch, select_branch};
use crate::commands::deploy_command::DeployArgument;
use crate::commands::manual_command::ManualArgument;
use crate::core::command::{Command, CommandStatus};
use crate::core::config::Config;
use crate::core::list_branches_with_config;
use crate::core::module::Module;
use crate::print::{print_section, print_separator};
use color_eyre::eyre::WrapErr;
use color_eyre::owo_colors::OwoColorize;
use inquire::Confirm;
use std::time::Duration;

#[derive(Debug, Eq, PartialEq, Clone)]
pub struct Workspace {
    pub config: Config,
    pub modules: Vec<Module>,
}

impl Workspace {
    pub fn run(&mut self, command: Command) -> color_eyre::Result<()> {
        match command {
            Command::Manual(args) => self.manual(args),
            Command::Deploy(args) => self.deploy(args),
            Command::Fetch(_args) => self.fetch(),
            Command::Squash(_args) => self.squash(),
        }
    }

    pub fn manual(&mut self, command: ManualArgument) -> color_eyre::Result<()> {
        let command_string = command.args.join(" ");
        let mut results = self
            .modules
            .iter_mut()
            .map(|m| m.manual(&command_string))
            .collect::<Vec<_>>();
        for m in self.modules.iter() {
            if let Err(e) = results
                .pop()
                .unwrap_or_else(|| Err(color_eyre::eyre::eyre!("No result for module {}", m.name)))
                .wrap_err(format!("Cannot exec: {} ", command_string))
                .wrap_err(format!("In path: {}", m.path.display()))
            {
                eprintln!("{}", e);
            }
        }
        Ok(())
    }

    pub fn deploy(&mut self, args: DeployArgument) -> color_eyre::Result<()> {
        let common_args = if args.prod {
            CommonArgs {
                from: self.config.main_branch.clone(),
                to: self.config.prod_branch.clone(),
            }
        } else {
            let branches = list_branches_with_config(&self.config)?;
            let selected_feature_branch = select_branch(
                "选择功能分支",
                self.config.last_feature.as_deref().unwrap_or_default(),
                branches.clone(),
            )?;
            let selected_target_branch = select_branch(
                "选择目标分支",
                self.config.last_target.as_deref().unwrap_or_default(),
                branches.clone(),
            )?;
            self.config.last_feature = Some(selected_feature_branch.clone());
            self.config.last_target = Some(selected_target_branch.clone());
            self.config.save()?;
            CommonArgs {
                from: selected_feature_branch,
                to: selected_target_branch,
            }
        };
        println!("将 [{}] 发布至 [{}]", common_args.from, common_args.to);

        let results = self
            .modules
            .iter_mut()
            .map(|m| m.deploy(&common_args, args.prod))
            .collect::<Vec<_>>();
        print_separator();
        results
            .into_iter()
            .enumerate()
            .map(|(i, result)| (&self.modules[i], result))
            .map(|(m, result)| {
                match result {
                    Err(e) => eprintln!("{}", e),
                    Ok(status) => match status {
                        CommandStatus::Success => {
                            println!("{}", format!("{} 已部署", &m.name).green())
                        }
                        CommandStatus::Interrupted(reason) => {
                            println!("{}", format!("{} 中断: {}", &m.name, reason).red());
                            m.merge_continue()?;
                        }
                        CommandStatus::Skipped(reasons) => {
                            Self::print_skipped_reasons(&m.name, reasons)
                        }
                    },
                };
                Ok(())
            })
            .collect::<color_eyre::Result<Vec<_>>>()?;
        if let Ok(true) = self.wait_confirm_for_push() {
            for (i, module) in self.modules.iter().enumerate() {
                print_section(format!("Pushing {}", module.name).as_str(), 5, Some(20));
                if let Err(e) = module.push_branch(&common_args.to) {
                    eprintln!("{}: {}", module.name, e);
                }
                if let Err(e) = module.checkout(&common_args.from) {
                    eprintln!("{}: {}", module.name, e);
                }
                if i == 0 {
                    std::thread::sleep(Duration::from_secs(10));
                }
            }
        }
        Ok(())
    }

    pub fn fetch(&mut self) -> color_eyre::Result<()> {
        let branches = list_branches_with_config(&self.config)?;
        self.config.need_fetch_branches = multi_select_branch(
            "选择需要 fetch 的分支",
            std::mem::take(&mut self.config.need_fetch_branches),
            branches,
        )?;
        self.config.save()?;

        let results = self
            .modules
            .iter_mut()
            .map(|m| m.fetch(self.config.need_fetch_branches.to_vec()))
            .collect::<Vec<_>>();

        results
            .into_iter()
            .enumerate()
            .map(|(i, result)| (&self.modules[i], result))
            .map(|(m, result)| {
                match result {
                    Err(e) => eprintln!("{}", e),
                    Ok(status) => match status {
                        CommandStatus::Success => {}
                        CommandStatus::Interrupted(reason) => println!("{}", reason),
                        CommandStatus::Skipped(reasons) => {
                            Self::print_skipped_reasons(&m.name, reasons)
                        }
                    },
                };
                Ok(())
            })
            .collect::<color_eyre::Result<Vec<_>>>()?;
        Ok(())
    }

    pub fn squash(&mut self) -> color_eyre::Result<()> {
        let branches = list_branches_with_config(&self.config)?;
        let selected_feature = select_branch(
            "选择功能分支",
            self.config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;

        let results = self
            .modules
            .iter_mut()
            .map(|m| m.squash(&self.config.main_branch, &selected_feature))
            .collect::<Vec<_>>();

        results
            .into_iter()
            .enumerate()
            .map(|(i, result)| (&self.modules[i], result))
            .map(|(m, result)| {
                match result {
                    Err(e) => eprintln!("{}", e),
                    Ok(status) => match status {
                        CommandStatus::Success => {}
                        CommandStatus::Interrupted(reason) => {
                            println!("{}", reason);
                            m.rebase_continue()?;
                        }
                        CommandStatus::Skipped(reasons) => {
                            Self::print_skipped_reasons(&m.name, reasons)
                        }
                    },
                };
                Ok(())
            })
            .collect::<color_eyre::Result<Vec<_>>>()?;
        Ok(())
    }

    pub fn print_skipped_reasons(name: &str, reasons: impl IntoIterator<Item = String>) {
        println!("{}", format!("{} 已跳过: ", name).yellow());
        println!(
            "{}",
            reasons
                .into_iter()
                .enumerate()
                .map(|(i, r)| format!("{}. {}", i + 1, r))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    pub fn wait_confirm_for_push(&self) -> color_eyre::Result<bool> {
        Confirm::new("是否继续推送？")
            .with_default(true)
            .with_help_message("确保分支可用性")
            .prompt()
            .wrap_err("用户取消了操作")
    }
}

impl TryFrom<Config> for Workspace {
    type Error = color_eyre::Report;

    fn try_from(value: Config) -> Result<Self, Self::Error> {
        let modules = value
            .modules
            .iter()
            .map(|m| Module::new(m.display().to_string(), &value.project_dir))
            .collect::<color_eyre::Result<Vec<_>>>()?;
        Ok(Self {
            config: value,
            modules,
        })
    }
}
