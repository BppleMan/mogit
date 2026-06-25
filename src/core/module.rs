use crate::cli::CommonArgs;
use crate::core::command::{
    CommandStatus, DeployOutcome, FetchOutcome, GitStepOutput, InterruptedReason, MergeSummary,
    RenameOutcome, TargetSyncStatus,
};
use crate::util::print_section;
use color_eyre::eyre::{WrapErr, eyre};
use color_eyre::owo_colors::OwoColorize;
use git_wrapper::{
    GitCommandOutput, LogOption, active_branch, check_rebase_conflict, checkout as git_checkout,
    delete_branch, delete_remote_branch, edit_pending_merge_message, enter_merge_pending_message,
    fetch_branches, finish_pending_merge, format_patch, get_upstream_branch, interactive_rebase,
    is_ancestor, last_commit_stat, list_branches, log, merge_base, merge_base_count,
    merge_conflict, new_branch, pull, push_branch, rebase_continue, rename_branch, rev_list_count,
    unmerged_files,
};
use inquire::{Confirm, MultiSelect};
use std::path::{Path, PathBuf};

#[derive(Default, Debug, Eq, PartialEq, Clone)]
pub struct Module {
    pub name: String,
    pub path: PathBuf,
    pub branches: Vec<String>,
}

impl Module {
    pub fn new(name: impl AsRef<str>, project_dir: impl AsRef<Path>) -> color_eyre::Result<Self> {
        let name = name.as_ref().to_string();
        let path = project_dir.as_ref().join(&name).canonicalize()?;
        let branches = list_branches(project_dir.as_ref().join(&name))?;
        Ok(Self {
            name,
            path,
            branches,
        })
    }

    pub fn manual(&mut self, command_string: impl AsRef<str>) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        println!("正在执行 [{}] ......", command_string.as_ref());
        let mut child = std::process::Command::new("zsh");
        child
            .arg("-c")
            .arg(command_string.as_ref())
            .current_dir(&self.path);
        child.spawn()?.wait()?;
        Ok(CommandStatus::Success)
    }

    pub fn deploy(&mut self, args: &CommonArgs, prod: bool) -> color_eyre::Result<DeployOutcome> {
        let mut raw_outputs = Vec::new();

        let checkout_feature = git_checkout(&args.from, &self.path)?;
        raw_outputs.push(GitStepOutput::new("切换功能分支", &checkout_feature));
        ensure_git_success(
            &checkout_feature,
            format!("切换功能分支 {} 失败", args.from),
        )?;

        let fetch_target = fetch_branches([&args.to], Option::<&str>::None, &self.path)?;
        let target_sync = TargetSyncStatus::Updated;
        raw_outputs.push(GitStepOutput::new("同步目标分支", &fetch_target));

        let mut skip_reason = vec![];
        let count = merge_base_count(&args.from, &args.to, &self.path)?;
        if count == 0 && !prod {
            skip_reason.push("没有新的提交需要合并".to_string());
        }
        let is_ancestor = is_ancestor(&args.from, &args.to, &self.path)?;
        if is_ancestor {
            skip_reason.push(format!("{} 已经是 {} 的祖先\n", args.from, args.to));
        }
        if !is_ancestor || (!prod && (count > 0)) {
            let checkout_target = git_checkout(&args.to, &self.path)?;
            raw_outputs.push(GitStepOutput::new("切换目标分支", &checkout_target));
            ensure_git_success(&checkout_target, format!("切换目标分支 {} 失败", args.to))?;

            let pending_merge = enter_merge_pending_message(&args.from, &self.path)?;
            raw_outputs.push(GitStepOutput::new("进入待交互合并状态", &pending_merge));
            if !pending_merge.success() {
                let mut merge_summary = MergeSummary::default();
                return if merge_conflict(&self.path)? {
                    merge_summary.conflict_files = unmerged_files(&self.path).unwrap_or_default();
                    Ok(DeployOutcome {
                        status: CommandStatus::Interrupted(InterruptedReason::MergeConflict),
                        target_sync,
                        merge_summary,
                        raw_outputs,
                    })
                } else {
                    Err(git_failure(
                        format!("合并功能分支 {} 失败", args.from),
                        &pending_merge,
                    ))
                };
            }
            edit_pending_merge_message(&self.path).wrap_err("编辑待处理合并信息失败")?;
            raw_outputs.push(empty_step_output("编辑待处理合并信息"));
            let commit_merge = finish_pending_merge(&self.path)
                .wrap_err(format!("完成待处理合并 {} 失败", args.from))?;
            raw_outputs.push(GitStepOutput::new("完成待处理合并", &commit_merge));
            let merge_stat = last_commit_stat(&self.path)?;
            let merge_summary = MergeSummary::from_git_output(&merge_stat.combined_output());
            raw_outputs.push(GitStepOutput::new("合并结果摘要", &merge_stat));

            Ok(DeployOutcome {
                status: CommandStatus::Success,
                target_sync,
                merge_summary,
                raw_outputs,
            })
        } else {
            Ok(DeployOutcome {
                status: CommandStatus::Skipped(skip_reason),
                target_sync,
                merge_summary: MergeSummary::default(),
                raw_outputs,
            })
        }
    }

    pub fn fetch<I, T>(&mut self, need_fetch_branches: I) -> color_eyre::Result<CommandStatus>
    where
        T: AsRef<str>,
        I: IntoIterator<Item = T>,
    {
        self.fetch_for_report(need_fetch_branches)?;
        Ok(CommandStatus::Success)
    }

    pub fn fetch_for_report<I, T>(
        &mut self,
        need_fetch_branches: I,
    ) -> color_eyre::Result<FetchOutcome>
    where
        T: AsRef<str>,
        I: IntoIterator<Item = T>,
    {
        let need_fetch_branches = need_fetch_branches
            .into_iter()
            .map(|b| b.as_ref().to_string())
            .collect::<Vec<_>>();
        let current_branch = active_branch(&self.path)?;
        let mut raw_outputs = Vec::new();
        let mut pulled_branch = None;
        if need_fetch_branches
            .iter()
            .any(|b| b.as_str() == current_branch)
        {
            let pull_output = pull(&self.path)
                .wrap_err_with(|| format!("拉取当前分支 {} 失败", current_branch))?;
            raw_outputs.push(GitStepOutput::new("拉取当前分支", &pull_output));
            pulled_branch = Some(current_branch.clone());
        }
        let batch_branches = need_fetch_branches
            .iter()
            .filter(|b| b.as_str() != current_branch.as_str())
            .cloned()
            .collect::<Vec<_>>();
        let fetch_output = fetch_branches(
            batch_branches.iter().map(String::as_str),
            Option::<&str>::None,
            &self.path,
        )
        .wrap_err("同步远端分支失败")?;
        raw_outputs.push(GitStepOutput::new("同步远端分支", &fetch_output));
        Ok(FetchOutcome {
            current_branch,
            pulled_branch,
            fetched_branches: batch_branches,
            raw_outputs,
        })
    }

    pub fn squash(
        &mut self,
        main: impl AsRef<str>,
        feature: impl AsRef<str>,
        max_lines: Option<usize>,
    ) -> color_eyre::Result<CommandStatus> {
        let checkout_output = git_checkout(&feature, &self.path)?;
        ensure_git_success(
            &checkout_output,
            format!("切换功能分支 {} 失败", feature.as_ref()),
        )?;
        let target = merge_base(&feature, &main, &self.path)?;
        let count = rev_list_count(&target, &feature, &self.path)?;
        let point = if count <= 1 {
            let logs = log(
                [&feature],
                [LogOption::Pretty, LogOption::Color, LogOption::Graph],
                max_lines.unwrap_or(20),
                &self.path,
            )?;
            let mut log = MultiSelect::new("选择想要 squash 的提交", logs)
                .with_vim_mode(true)
                .with_page_size(15)
                .prompt()?;
            if log.is_empty() {
                None
            } else {
                Some(log.remove(0).sha)
            }
        } else {
            Some(target)
        };
        let _ = delete_branch("temp", &self.path);
        let Some(point) = point else {
            return Ok(CommandStatus::Skipped(vec![
                "没有需要 squash 的提交".to_string(),
            ]));
        };
        let new_branch_output = new_branch("temp", Some(&feature), &self.path)?;
        ensure_git_success(&new_branch_output, "创建临时分支 temp 失败")?;
        if let Err(e) = interactive_rebase(point, "temp", &self.path) {
            return if check_rebase_conflict(&self.path)? {
                Ok(CommandStatus::Interrupted(
                    InterruptedReason::RebaseConflict,
                ))
            } else {
                Err(e)
            };
        }
        Ok(CommandStatus::Success)
    }

    pub fn format_patch(
        &mut self,
        source: impl AsRef<str>,
        target_dir: impl AsRef<Path>,
    ) -> color_eyre::Result<()> {
        let checkout_output = git_checkout(&source, &self.path)?;
        ensure_git_success(
            &checkout_output,
            format!("切换分支 {} 失败", source.as_ref()),
        )?;
        let target_dir = target_dir.as_ref().join(&self.name);
        if !target_dir.exists() {
            std::fs::create_dir_all(&target_dir)?;
        }
        format_patch("temp", source, target_dir, &self.path)?;
        Ok(())
    }

    pub fn rename_branch<I, T>(
        &self,
        branches: I,
        prefix: impl AsRef<str>,
        replacement: impl AsRef<str>,
    ) -> color_eyre::Result<CommandStatus>
    where
        T: AsRef<str>,
        I: IntoIterator<Item = T>,
    {
        let outcome = self.rename_branch_for_report(branches, prefix, replacement)?;
        for renamed in outcome.renamed {
            println!(
                "{}",
                format!("分支 [{}] 重命名成功", renamed.blue()).green()
            );
        }
        for skipped in outcome.skipped {
            println!("跳过重命名分支 [{}]", skipped.blue());
        }
        for failure in outcome.failures {
            eprintln!("{}", failure.red());
        }
        Ok(CommandStatus::Success)
    }

    pub fn rename_branch_for_report<I, T>(
        &self,
        branches: I,
        prefix: impl AsRef<str>,
        replacement: impl AsRef<str>,
    ) -> color_eyre::Result<RenameOutcome>
    where
        T: AsRef<str>,
        I: IntoIterator<Item = T>,
    {
        let branches = branches
            .into_iter()
            .map(|b| b.as_ref().to_string())
            .collect::<Vec<_>>();
        let prefix = prefix.as_ref().to_string();
        let replacement = replacement.as_ref().to_string();
        let mut batch = false;
        let mut outcome = RenameOutcome::default();
        for branch in branches {
            if !batch {
                batch = Confirm::new("是否批量重命名分支？")
                    .with_default(batch)
                    .prompt()?;
            }
            if let Some(upstream) = get_upstream_branch(&branch, Option::<&str>::None, &self.path)?
            {
                let confirm = batch
                    || Confirm::new(&format!("是否删除远程分支 {} ?", upstream.blue()))
                        .with_default(true)
                        .prompt()?;
                if confirm {
                    match delete_remote_branch(Option::<&str>::None, &upstream, &self.path) {
                        Ok(output) => {
                            outcome
                                .raw_outputs
                                .push(GitStepOutput::new("删除远程分支", &output));
                            outcome.remote_deleted.push(upstream);
                        }
                        Err(e) => {
                            outcome
                                .failures
                                .push(format!("删除远程分支 {} 失败: {}", upstream, e));
                        }
                    }
                }
            }
            let new_branch = branch.replace(&prefix, &replacement);
            let confirm = batch
                || Confirm::new(&format!(
                    "是否将分支 [{}] 重命名为 [{}] ?",
                    branch.as_str().blue(),
                    new_branch.as_str().blue()
                ))
                .with_default(true)
                .prompt()?;
            if confirm {
                let output = rename_branch(&branch, &new_branch, &self.path)?;
                outcome
                    .raw_outputs
                    .push(GitStepOutput::new("重命名分支", &output));
                if output.success() {
                    outcome
                        .renamed
                        .push(format!("{} -> {}", branch, new_branch));
                } else {
                    outcome.failures.push(format!(
                        "重命名分支 {} 失败: {}",
                        branch,
                        output.combined_output()
                    ));
                }
            } else {
                outcome.skipped.push(branch);
            }
        }

        Ok(outcome)
    }

    pub fn list_branches(&self) -> color_eyre::Result<Vec<String>> {
        list_branches(&self.path)
    }

    pub fn current_branch(&self) -> color_eyre::Result<String> {
        match active_branch(&self.path) {
            Ok(branch) => Ok(branch),
            Err(e) => Err(eyre!("获取当前分支失败: {}", e)),
        }
    }

    pub fn checkout(&self, branch: impl AsRef<str>) -> color_eyre::Result<CommandStatus> {
        self.checkout_for_report(branch)?;
        Ok(CommandStatus::Success)
    }

    pub fn checkout_for_report(
        &self,
        branch: impl AsRef<str>,
    ) -> color_eyre::Result<GitStepOutput> {
        let output = git_checkout(branch.as_ref(), &self.path)?;
        ensure_git_success(&output, format!("切换分支 {} 失败", branch.as_ref()))?;
        Ok(GitStepOutput::new("切换分支", &output))
    }

    pub fn push_branch(&self, branch: impl AsRef<str>) -> color_eyre::Result<CommandStatus> {
        push_branch(Option::<&str>::None, branch.as_ref(), &self.path)?;
        Ok(CommandStatus::Success)
    }

    pub fn push_branch_for_deploy(
        &self,
        branch: impl AsRef<str>,
    ) -> color_eyre::Result<GitStepOutput> {
        let output = push_branch(Option::<&str>::None, branch.as_ref(), &self.path)
            .wrap_err_with(|| format!("推送目标分支 {} 失败", branch.as_ref()))?;
        Ok(GitStepOutput::new("推送目标分支", &output))
    }

    pub fn checkout_for_deploy(
        &self,
        branch: impl AsRef<str>,
    ) -> color_eyre::Result<GitStepOutput> {
        let output = git_checkout(branch.as_ref(), &self.path)?;
        ensure_git_success(&output, format!("恢复分支 {} 失败", branch.as_ref()))?;
        Ok(GitStepOutput::new("恢复工作分支", &output))
    }

    pub fn wait_resolve(&self) -> color_eyre::Result<bool> {
        Ok(Confirm::new("是否已解决冲突并继续合并？")
            .with_default(true)
            .with_help_message("请手动解决冲突后继续")
            .prompt()?)
    }

    pub fn merge_continue(&self) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        if self.wait_resolve()? {
            edit_pending_merge_message(&self.path).wrap_err("编辑待处理合并信息失败")?;
            finish_pending_merge(&self.path).wrap_err("继续合并失败")?;
        }
        Ok(CommandStatus::Success)
    }

    pub fn merge_continue_for_deploy(&self) -> color_eyre::Result<Vec<GitStepOutput>> {
        edit_pending_merge_message(&self.path).wrap_err("编辑待处理合并信息失败")?;
        let commit_output = finish_pending_merge(&self.path).wrap_err("继续合并失败")?;
        let stat_output = last_commit_stat(&self.path)?;
        Ok(vec![
            empty_step_output("编辑待处理合并信息"),
            GitStepOutput::new("继续合并", &commit_output),
            GitStepOutput::new("继续合并结果摘要", &stat_output),
        ])
    }

    pub fn rebase_continue(&self) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        if self.wait_resolve()? {
            rebase_continue(&self.path)?;
        }
        Ok(CommandStatus::Success)
    }
}

fn ensure_git_success(
    output: &GitCommandOutput,
    context: impl AsRef<str>,
) -> color_eyre::Result<()> {
    if output.success() {
        Ok(())
    } else {
        Err(git_failure(context, output))
    }
}

fn git_failure(context: impl AsRef<str>, output: &GitCommandOutput) -> color_eyre::Report {
    let detail = output.combined_output();
    if detail.trim().is_empty() {
        eyre!("{}", context.as_ref())
    } else {
        eyre!("{}\n{}", context.as_ref(), detail)
    }
}

fn empty_step_output(title: impl Into<String>) -> GitStepOutput {
    GitStepOutput {
        title: title.into(),
        stdout: String::new(),
        stderr: String::new(),
    }
}
