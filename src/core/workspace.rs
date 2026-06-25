use crate::cli::{CommonArgs, multi_select_branch, select_branch};
use crate::core::command::{
    CheckoutArg, Command, CommandStatus, DeployArg, FetchArg, ManualArg, RenameArg, SquashArg,
};
use crate::core::config::{Config, ConfigVersion, LatestConfig};
use crate::core::module::Module;
use crate::output::{
    DeployModuleReport, DeployModuleState, DeployProgress, DeployStepReport, ModuleCommandReport,
    ModuleCommandState, print_command_plan, print_conflict_details, print_deploy_details,
    print_deploy_plan, print_deploy_summary, print_module_details, print_module_summary,
    print_module_verbose_outputs, print_next_steps, print_verbose_outputs,
};
use crate::util::{common_prefix, search_project_dir};
use color_eyre::Result;
use color_eyre::eyre::{OptionExt, WrapErr, bail};
use color_eyre::owo_colors::OwoColorize;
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
    pub fn run(command: Command, cwd: PathBuf, verbose: bool) -> Result<()> {
        let config = match command {
            Command::Init => Self::init(cwd)?,
            _ => LatestConfig::from_project_dir(search_project_dir(&cwd)?)?,
        };
        let mut workspace: Workspace = config.try_into()?;
        match command {
            Command::Init => Ok(()),
            Command::Manual(args) => workspace.manual(args),
            Command::Deploy(args) => workspace.deploy(args, verbose),
            Command::Checkout(args) => workspace.checkout(args, verbose),
            Command::Fetch(args) => workspace.fetch(args, verbose),
            Command::Squash(args) => workspace.squash(args, verbose),
            Command::Rename(args) => workspace.rename(args, verbose),
        }?;
        Ok(())
    }

    pub fn init(cwd: PathBuf) -> Result<LatestConfig> {
        let config = LatestConfig::init(&cwd)?;
        println!("配置文件已创建: {}", config.file_path().display());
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
                .unwrap_or_else(|| Err(color_eyre::eyre::eyre!("模块 {} 没有执行结果", m.name)))
                .wrap_err(format!("无法执行命令: {} ", command_string))
                .wrap_err(format!("所在路径: {}", m.path.display()))
            {
                eprintln!("{}", e);
            }
        }
        Ok(())
    }

    pub fn deploy(&mut self, args: DeployArg, verbose: bool) -> Result<()> {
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
        print_deploy_plan(&common_args.from, &common_args.to, self.modules.len());

        let current_branches = self
            .modules
            .iter()
            .map(Module::current_branch)
            .collect::<Vec<_>>();

        let total = self.modules.len();
        let progress = DeployProgress::new(total);
        let mut reports = Vec::with_capacity(self.modules.len());
        for (i, module) in self.modules.iter_mut().enumerate() {
            progress.set(i + 1, total, &module.name, "正在同步目标分支并合并");
            let report = match module.deploy(&common_args, args.prod) {
                Ok(outcome) => DeployModuleReport::from_outcome(
                    &module.name,
                    &common_args.from,
                    &common_args.to,
                    outcome,
                ),
                Err(e) => DeployModuleReport::failed(&module.name, e),
            };
            reports.push(report);
            progress.advance();
        }
        progress.finish();

        if reports
            .iter()
            .any(|report| report.state == DeployModuleState::Conflict)
        {
            print_conflict_details(&reports);
            for (i, report) in reports.iter_mut().enumerate() {
                if report.state != DeployModuleState::Conflict {
                    continue;
                }
                match self.modules[i].wait_resolve() {
                    Ok(true) => match self.modules[i].merge_continue_for_deploy() {
                        Ok(raw_output) => report.mark_merge_continued(raw_output),
                        Err(e) => report.mark_merge_continue_failed(e),
                    },
                    Ok(false) | Err(_) => report.mark_paused(),
                }
            }
        }

        print_deploy_summary("发布结果", &reports);
        print_deploy_details("执行明细", &reports);
        print_conflict_details(&reports);
        print_next_steps(&reports);
        if verbose {
            print_verbose_outputs(&reports);
        }

        if reports.iter().any(|report| report.state.blocks_push()) {
            return Ok(());
        }

        let should_push = self.wait_confirm_for_push().unwrap_or(false);
        if should_push {
            let progress = DeployProgress::new(total);
            for (i, module) in self.modules.iter().enumerate() {
                progress.set(i + 1, total, &module.name, "正在推送目标分支");
                match module.push_branch_for_deploy(&common_args.to) {
                    Ok(raw_output) => reports[i].mark_push_result(true, Some(raw_output)),
                    Err(e) => reports[i].mark_push_failed(e),
                }
                let checkout = match (args.prod, &current_branches[i]) {
                    (true, Ok(branch)) => branch,
                    _ => &common_args.from,
                };
                match module.checkout_for_deploy(checkout) {
                    Ok(raw_output) => reports[i].push_raw_output(raw_output),
                    Err(e) => reports[i].mark_restore_failed(e),
                }
                progress.advance();
            }
            progress.finish();
            print_deploy_summary("推送结果", &reports);
            print_deploy_details("推送明细", &reports);
            print_next_steps(&reports);
            if verbose {
                print_verbose_outputs(&reports);
            }
        } else {
            println!("{}", "已取消推送。".yellow());
        }
        Ok(())
    }

    pub fn checkout(&mut self, _args: CheckoutArg, verbose: bool) -> Result<()> {
        let branches = self.list_branches();
        let selected_branch = select_branch(
            "选择切换分支",
            self.config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        self.config.use_branch(selected_branch.clone());
        self.config.save()?;

        print_command_plan(
            "切换计划",
            [
                ("目标分支", selected_branch.clone()),
                ("仓库数量", self.modules.len().to_string()),
            ],
        );

        let total = self.modules.len();
        let progress = DeployProgress::new(total);
        let mut reports = Vec::with_capacity(self.modules.len());
        for (i, module) in self.modules.iter().enumerate() {
            progress.set(i + 1, total, &module.name, "正在切换分支");
            let report = match module.checkout_for_report(&selected_branch) {
                Ok(raw_output) => ModuleCommandReport::success(
                    &module.name,
                    "切换完成",
                    "工作区已切换到目标分支",
                    vec![DeployStepReport::success("已切换", &selected_branch)],
                    vec![raw_output],
                ),
                Err(e) => ModuleCommandReport::failed(&module.name, e),
            };
            reports.push(report);
            progress.advance();
        }
        progress.finish();

        print_module_summary("切换结果", &reports);
        print_module_details("切换明细", &reports);
        if verbose {
            print_module_verbose_outputs(&reports);
        }

        Ok(())
    }

    pub fn fetch(&mut self, _args: FetchArg, verbose: bool) -> Result<()> {
        let branches = self.list_branches();
        self.config.protected = multi_select_branch(
            "选择需要 fetch 的分支",
            std::mem::take(&mut self.config.protected),
            branches,
        )?;
        self.config.save()?;

        let protected = self.config.protected.to_vec();
        print_command_plan(
            "同步计划",
            [
                (
                    "目标分支",
                    if protected.is_empty() {
                        "origin 默认范围".to_string()
                    } else {
                        protected.join(", ")
                    },
                ),
                ("仓库数量", self.modules.len().to_string()),
            ],
        );

        let total = self.modules.len();
        let progress = DeployProgress::new(total);
        let mut reports = Vec::with_capacity(total);
        for (i, module) in self.modules.iter_mut().enumerate() {
            progress.set(i + 1, total, &module.name, "正在同步远端分支");
            let report = match module.fetch_for_report(protected.to_vec()) {
                Ok(outcome) => {
                    let mut steps = vec![DeployStepReport::muted(
                        "当前分支",
                        outcome.current_branch.clone(),
                    )];
                    if let Some(pulled_branch) = &outcome.pulled_branch {
                        steps.push(DeployStepReport::success("已拉取", pulled_branch));
                    }
                    steps.push(DeployStepReport::success(
                        "已同步",
                        if outcome.fetched_branches.is_empty() {
                            "origin 默认范围".to_string()
                        } else {
                            outcome.fetched_branches.join(", ")
                        },
                    ));
                    let result = if outcome.pulled_branch.is_some() {
                        "pull + fetch 完成"
                    } else {
                        "fetch 完成"
                    };
                    ModuleCommandReport::success(
                        &module.name,
                        result,
                        "远端分支已同步",
                        steps,
                        outcome.raw_outputs,
                    )
                }
                Err(e) => ModuleCommandReport::failed(&module.name, e),
            };
            reports.push(report);
            progress.advance();
        }
        progress.finish();

        print_module_summary("同步结果", &reports);
        print_module_details("同步明细", &reports);
        if verbose {
            print_module_verbose_outputs(&reports);
        }
        Ok(())
    }

    pub fn squash(&mut self, args: SquashArg, verbose: bool) -> Result<()> {
        let branches = self.list_branches();
        let selected_feature = select_branch(
            "选择功能分支",
            self.config.last_feature.as_deref().unwrap_or_default(),
            branches.clone(),
        )?;
        self.config.last_feature = Some(selected_feature.clone());
        self.config.save()?;

        let patches = self.config.project_dir.join("patches");
        print_command_plan(
            "压缩计划",
            [
                ("功能分支", selected_feature.clone()),
                ("基准分支", self.config.main.clone()),
                ("补丁目录", patches.display().to_string()),
                ("仓库数量", self.modules.len().to_string()),
            ],
        );

        if !patches.exists() {
            std::fs::create_dir_all(&patches)
                .wrap_err_with(|| format!("无法创建目录: {}", patches.display()))?;
        }

        let mut reports = Vec::with_capacity(self.modules.len());
        let mut need_patch = Vec::new();
        for (i, module) in self.modules.iter_mut().enumerate() {
            let report = match module.squash(&self.config.main, &selected_feature, args.max_lines) {
                Err(e) => ModuleCommandReport::failed(&module.name, e),
                Ok(CommandStatus::Success) => {
                    need_patch.push(i);
                    ModuleCommandReport::success(
                        &module.name,
                        "压缩完成",
                        "准备生成补丁",
                        vec![
                            DeployStepReport::success("已切换", &selected_feature),
                            DeployStepReport::success("已压缩", "临时分支 temp"),
                        ],
                        vec![],
                    )
                }
                Ok(CommandStatus::Interrupted(reason)) => {
                    let module_name = module.name.clone();
                    let mut report = ModuleCommandReport::interrupted(
                        &module_name,
                        reason.to_string(),
                        "等待手动继续",
                        vec![DeployStepReport::error("中断", reason.to_string())],
                        vec![],
                    );
                    if module.rebase_continue().is_ok() {
                        need_patch.push(i);
                        report.state = crate::output::ModuleCommandState::Success;
                        report.result = "压缩完成".to_string();
                        report.note = "冲突已继续，准备生成补丁".to_string();
                        report
                            .steps
                            .push(DeployStepReport::success("已继续", "rebase 已继续"));
                    }
                    report
                }
                Ok(CommandStatus::Skipped(reasons)) => {
                    let reasons = reasons
                        .into_iter()
                        .map(|reason| reason.trim().to_string())
                        .filter(|reason| !reason.is_empty())
                        .collect::<Vec<_>>();
                    ModuleCommandReport::skipped(
                        &module.name,
                        "无需压缩",
                        reasons.join("；"),
                        vec![DeployStepReport::warning(
                            "已跳过",
                            if reasons.is_empty() {
                                "没有需要 squash 的提交".to_string()
                            } else {
                                reasons.join("；")
                            },
                        )],
                        vec![],
                    )
                }
            };
            reports.push(report);
        }

        for i in need_patch {
            match self.modules[i].format_patch(&selected_feature, &patches) {
                Ok(()) => {
                    reports[i].note = "补丁已生成".to_string();
                    reports[i].steps.push(DeployStepReport::success(
                        "已生成",
                        patches.join(&self.modules[i].name).display().to_string(),
                    ));
                }
                Err(e) => {
                    reports[i] = ModuleCommandReport::failed(&self.modules[i].name, e);
                }
            }
        }

        print_module_summary("压缩结果", &reports);
        print_module_details("压缩明细", &reports);
        if verbose {
            print_module_verbose_outputs(&reports);
        }
        Ok(())
    }

    pub fn rename(&mut self, _args: RenameArg, verbose: bool) -> Result<()> {
        let branches = self.list_branches();

        let selected_branch = multi_select_branch("选择需要 rename 的分支", vec![], branches)?;
        let common_prefix = common_prefix(
            &selected_branch
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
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

        print_command_plan(
            "重命名计划",
            [
                ("原前缀", prefix.clone()),
                ("新前缀", replacement.clone()),
                ("分支数量", selected_branch.len().to_string()),
                ("仓库数量", self.modules.len().to_string()),
            ],
        );

        let mut reports = Vec::with_capacity(self.modules.len());
        for module in &self.modules {
            let report = match module
                .rename_branch_for_report(&selected_branch, &prefix, &replacement)
                .wrap_err_with(|| format!("在模块 {} 中重命名分支失败", module.name))
            {
                Ok(outcome) => {
                    let mut steps = Vec::new();
                    for remote in &outcome.remote_deleted {
                        steps.push(DeployStepReport::success("已删除", remote));
                    }
                    for renamed in &outcome.renamed {
                        steps.push(DeployStepReport::success("已重命名", renamed));
                    }
                    for skipped in &outcome.skipped {
                        steps.push(DeployStepReport::warning("已跳过", skipped));
                    }
                    for failure in &outcome.failures {
                        steps.push(DeployStepReport::error("失败", failure));
                    }

                    if !outcome.failures.is_empty() {
                        ModuleCommandReport {
                            name: module.name.clone(),
                            state: ModuleCommandState::Failed,
                            result: format!(
                                "{} 个成功，{} 个失败",
                                outcome.renamed.len(),
                                outcome.failures.len()
                            ),
                            note: "请检查分支状态".to_string(),
                            steps,
                            raw_outputs: outcome.raw_outputs,
                        }
                    } else if outcome.renamed.is_empty() {
                        ModuleCommandReport::skipped(
                            &module.name,
                            "没有分支被重命名",
                            "无需处理",
                            steps,
                            outcome.raw_outputs,
                        )
                    } else {
                        ModuleCommandReport::success(
                            &module.name,
                            format!("{} 个分支", outcome.renamed.len()),
                            if outcome.remote_deleted.is_empty() {
                                "本地分支已重命名".to_string()
                            } else {
                                format!("已删除 {} 个远程分支", outcome.remote_deleted.len())
                            },
                            steps,
                            outcome.raw_outputs,
                        )
                    }
                }
                Err(e) => ModuleCommandReport::failed(&module.name, e),
            };
            reports.push(report);
        }

        print_module_summary("重命名结果", &reports);
        print_module_details("重命名明细", &reports);
        if verbose {
            print_module_verbose_outputs(&reports);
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
        current_branches
            .into_iter()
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
