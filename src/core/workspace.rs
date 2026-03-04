use crate::cli::{CommonArgs, multi_select_branch, select_branch};
use crate::core::command::{
    CheckoutArg, Command, CommandStatus, DeployArg, FetchArg, ManualArg, RenameArg, SquashArg,
};
use crate::core::config::{Config, ConfigVersion, LatestConfig};
use crate::core::module::Module;
use crate::util::{common_prefix, print_section, print_separator, search_project_dir};
use color_eyre::eyre::{bail, OptionExt, WrapErr};
use color_eyre::owo_colors::OwoColorize;
use color_eyre::Result;
use git_wrapper::normalize_branches;
use inquire::{Confirm, Text};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

#[derive(Debug, Eq, PartialEq, Clone)]
pub struct Workspace {
    pub config: LatestConfig,
    pub modules: Vec<Module>,
}

impl Workspace {
    pub fn run(command: Command, cwd: PathBuf) -> Result<()> {
        let config = match command {
            Command::Init => Self::init(cwd)?,
            _ => LatestConfig::from_project_dir(search_project_dir(&cwd)?)?
        };
        let mut workspace: Workspace = config.try_into()?;
        match command {
            Command::Init => Ok(()),
            Command::Manual(args) => workspace.manual(args),
            Command::Deploy(args) => workspace.deploy(args),
            Command::Checkout(args) => workspace.checkout(args),
            Command::Fetch(args) => workspace.fetch(args),
            Command::Squash(args) => workspace.squash(args),
            Command::Rename(args) => workspace.rename(args),
        }?;
        Ok(())
    }

    pub fn init(cwd: PathBuf) -> Result<LatestConfig> {
        let config = LatestConfig::init(&cwd)?;
        println!("Config file created at: {}", config.file_path().display());
        println!("{:#?}", config);
        let mut config = match config {
            ConfigVersion::V4(config) => config,
            _ => bail!("无法初始化配置，版本不兼容"),
        };
        config.save()?;
        Ok(config)
    }

    pub fn manual(&mut self, command: ManualArg) -> Result<()> {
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

    pub fn deploy(&mut self, args: DeployArg) -> Result<()> {
        let common_args = if args.prod {
            CommonArgs {
                from: self.config.main.clone(),
                to: self.config.prod.clone(),
            }
        } else {
            let branches = self.list_branches();
            let selected_feature_branch = select_branch(
                "选择功能分支",
                self.current_branch().unwrap_or_default(),
                branches.clone(),
            )?;
            let selected_target_branch = select_branch(
                "选择目标分支",
                self.config.last_target.as_deref().unwrap_or_default(),
                branches.clone(),
            )?;
            self.config.last_target = Some(selected_target_branch.clone());
            self.config.use_branch(selected_feature_branch.clone());
            self.config.save()?;
            CommonArgs {
                from: selected_feature_branch,
                to: selected_target_branch,
            }
        };
        println!("将 [{}] 发布至 [{}]", common_args.from, common_args.to);

        let current_branches = self
            .modules
            .iter()
            .map(Module::current_branch)
            .collect::<Vec<_>>();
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
                    Err(e) => eprintln!("{e}"),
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
                let checkout = match (args.prod, &current_branches[i]) {
                    (true, Ok(branch)) => branch,
                    _ => &common_args.from,
                };
                if let Err(e) = module.checkout(checkout) {
                    eprintln!("{}: {}", module.name, e);
                }
                // if i == 0 {
                //     std::thread::sleep(Duration::from_secs(20));
                // }
            }
        }
        Ok(())
    }

    pub fn checkout(&mut self, _args: CheckoutArg) -> Result<()> {
        let branches = self.list_branches();
        let selected_branch = select_branch(
            "选择切换分支",
            self.config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        self.config.use_branch(selected_branch.clone());
        self.config.save()?;

        println!("正在切换至 [{}]", selected_branch);

        let results = self
            .modules
            .iter_mut()
            .map(|m| m.checkout(&selected_branch))
            .collect::<Result<Vec<_>>>()?;

        for result in results {
            match result {
                CommandStatus::Success => {}
                CommandStatus::Interrupted(reason) => eprintln!("切换分支中断: {}", reason),
                CommandStatus::Skipped(reasons) => Self::print_skipped_reasons("切换分支", reasons),
            }
        }

        Ok(())
    }

    pub fn fetch(&mut self, _args: FetchArg) -> Result<()> {
        let branches = self.list_branches();
        self.config.protected = multi_select_branch(
            "选择需要 fetch 的分支",
            std::mem::take(&mut self.config.protected),
            branches,
        )?;
        self.config.save()?;

        let results = self
            .modules
            .iter_mut()
            .map(|m| m.fetch(self.config.protected.to_vec()))
            .collect::<Vec<_>>();

        results
            .into_iter()
            .enumerate()
            .map(|(i, result)| (&self.modules[i], result))
            .map(|(m, result)| {
                match result {
                    Err(e) => eprintln!("{e}"),
                    Ok(status) => match status {
                        CommandStatus::Success => {}
                        CommandStatus::Interrupted(reason) => println!("{reason}"),
                        CommandStatus::Skipped(reasons) => {
                            Self::print_skipped_reasons(&m.name, reasons)
                        }
                    },
                };
                Ok(())
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(())
    }

    pub fn squash(&mut self, args: SquashArg) -> Result<()> {
        let branches = self.list_branches();
        let selected_feature = select_branch(
            "选择功能分支",
            self.config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        self.config.last_feature = Some(selected_feature.clone());
        self.config.save()?;

        let results = self
            .modules
            .iter_mut()
            .map(|m| m.squash(&self.config.main, &selected_feature, args.max_lines))
            .collect::<Vec<_>>();

        let patches = self.config.project_dir.join("patches");
        if !patches.exists() {
            std::fs::create_dir_all(&patches)
                .wrap_err_with(|| format!("无法创建目录: {}", patches.display()))?;
        }
        let need_patch = results
            .into_iter()
            .enumerate()
            .flat_map(|(i, result)| match result {
                Err(e) => {
                    eprintln!("{e}");
                    None
                }
                Ok(status) => match status {
                    CommandStatus::Success => Some(i),
                    CommandStatus::Interrupted(reason) => {
                        println!("{reason}");
                        if let Err(e) = self.modules[i].rebase_continue() {
                            eprintln!("{}: {}", self.modules[i].name, e);
                            None
                        } else {
                            Some(i)
                        }
                    }
                    CommandStatus::Skipped(reasons) => {
                        Self::print_skipped_reasons(&self.modules[i].name, reasons);
                        None
                    }
                },
            })
            .collect::<Vec<_>>();
        for i in need_patch {
            if let Err(e) = self.modules[i].format_patch(&selected_feature, &patches) {
                eprintln!("{}: {}", self.modules[i].name, e);
            }
        }
        Ok(())
    }

    pub fn rename(&mut self, _args: RenameArg) -> Result<()> {
        let branches = self.list_branches();

        let selected_branch = multi_select_branch("选择需要 rename 的分支", vec![], branches)?;
        let common_prefix = common_prefix(
            &selected_branch
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        println!("{common_prefix}");
        let prefix = Text::new("输入需要批量重命名的前缀")
            .with_default(common_prefix)
            .prompt()?;
        let replacement = Text::new("输入需要批量替换的前缀")
            .with_default(common_prefix)
            .prompt()?;
        let confirm = Confirm::new(&format!(
            "是否确认批量重命名? [{}] -> [{}]",
            prefix.yellow(),
            replacement.green()
        ))
        .with_default(true)
        .with_help_message("请确保分支可用性")
        .prompt()?;
        if !confirm {
            return Ok(());
        }
        for module in &self.modules {
            module
                .rename_branch(&selected_branch, &prefix, &replacement)
                .wrap_err_with(|| format!("在模块 {} 中重命名分支失败", module.name))?;
        }

        Ok(())
    }
}

impl Workspace {
    fn current_branch(&self) -> Result<String> {
        let current_branches = self
            .modules
            .iter()
            .map(Module::current_branch)
            .collect::<Result<Vec<_>>>()?;
        current_branches.into_iter()
            .fold(HashMap::new(), |mut acc, branch| {
                *acc.entry(branch).or_insert(0) += 1;
                acc
            })
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map(|(b, _)| b)
            .ok_or_eyre("无法获取当前分支")
    }

    fn list_branches(&self) -> Vec<String> {
        let mut high_priority_branches = self.config.protected.clone();
        high_priority_branches.extend(
            self.config
                .used_branches
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
        );
        let branches_set = self
            .modules
            .iter()
            .flat_map(|m| {
                m.list_branches()
                    .map(|b| b.into_iter().collect::<HashSet<_>>())
            })
            .collect::<Vec<_>>();
        normalize_branches(branches_set, high_priority_branches)
    }

    fn print_skipped_reasons(name: &str, reasons: impl IntoIterator<Item = String>) {
        println!("{}", format!("{name} 已跳过: ").yellow());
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

    fn wait_confirm_for_push(&self) -> color_eyre::Result<bool> {
        Confirm::new("是否继续推送？")
            .with_default(true)
            .with_help_message("确保分支可用性")
            .prompt()
            .wrap_err("用户取消了操作")
    }
}

impl TryFrom<LatestConfig> for Workspace {
    type Error = color_eyre::Report;

    fn try_from(config: LatestConfig) -> Result<Self, Self::Error> {
        let modules = config
            .modules
            .iter()
            .map(|m| Module::new(m.display().to_string(), &config.project_dir))
            .collect::<color_eyre::Result<Vec<_>>>()?;
        Ok(Self { config, modules })
    }
}
