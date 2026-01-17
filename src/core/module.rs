use crate::cli::CommonArgs;
use crate::core::command::{CommandStatus, InterruptedReason};
use crate::util::print_section;
use color_eyre::eyre::eyre;
use color_eyre::owo_colors::OwoColorize;
use git_wrapper::{
    LogOption, active_branch, check_rebase_conflict, checkout, delete_branch, delete_remote_branch,
    fetch_branches, format_patch, get_upstream_branch, interactive_rebase, is_ancestor,
    list_branches, log, merge, merge_base, merge_base_count, merge_conflict, merge_continue,
    new_branch, pull, push_branch, rebase_continue, rename_branch, rev_list_count,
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
        println!("Running [{}] ......", command_string.as_ref());
        let mut child = std::process::Command::new("zsh");
        child
            .arg("-c")
            .arg(command_string.as_ref())
            .current_dir(&self.path);
        child.spawn()?.wait()?;
        Ok(CommandStatus::Success)
    }

    pub fn deploy(&mut self, args: &CommonArgs, prod: bool) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        checkout(&args.from, &self.path)?;
        fetch_branches([&args.to], Option::<&str>::None, &self.path)?;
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
            checkout(&args.to, &self.path)?;
            if let Err(e) = merge(&args.from, &self.path) {
                return if merge_conflict(&self.path)? {
                    Ok(CommandStatus::Interrupted(InterruptedReason::MergeConflict))
                } else {
                    Err(e)
                };
            }
            Ok(CommandStatus::Success)
        } else {
            Ok(CommandStatus::Skipped(skip_reason))
        }
    }

    pub fn fetch<I, T>(&mut self, need_fetch_branches: I) -> color_eyre::Result<CommandStatus>
    where
        T: AsRef<str>,
        I: IntoIterator<Item = T>,
    {
        print_section(&self.name, 5, Some(40));
        let need_fetch_branches = need_fetch_branches.into_iter().collect::<Vec<_>>();
        let current_branch = active_branch(&self.path)?;
        if need_fetch_branches
            .iter()
            .any(|b| b.as_ref() == current_branch)
        {
            pull(&self.path)?;
        }
        let batch_branches = need_fetch_branches
            .iter()
            .filter(|b| b.as_ref() != current_branch.as_str())
            .collect::<Vec<_>>();
        fetch_branches(batch_branches, Option::<&str>::None, &self.path)?;
        Ok(CommandStatus::Success)
    }

    pub fn squash(
        &mut self,
        main: impl AsRef<str>,
        feature: impl AsRef<str>,
        max_lines: Option<usize>,
    ) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        self.checkout(&feature)?;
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
        if let Err(e) = delete_branch("temp", &self.path) {
            eprintln!("删除临时分支失败: {}", e);
        }
        let Some(point) = point else {
            return Ok(CommandStatus::Skipped(vec![
                "没有需要 squash 的提交".to_string(),
            ]));
        };
        new_branch("temp", Some(&feature), &self.path)?;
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
        self.checkout(&source)?;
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
        print_section(&self.name, 5, Some(40));
        let mut batch = false;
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
                    if let Err(e) =
                        delete_remote_branch(Option::<&str>::None, &upstream, &self.path)
                    {
                        eprintln!("删除远程分支 {} 失败: {}", upstream, e);
                    }
                }
            }
            let new_branch = branch
                .as_ref()
                .replace(prefix.as_ref(), replacement.as_ref());
            let confirm = batch
                || Confirm::new(&format!(
                    "是否将分支 [{}] 重命名为 [{}] ?",
                    branch.as_ref().blue(),
                    new_branch.blue()
                ))
                .with_default(true)
                .prompt()?;
            if confirm {
                if let Err(e) = rename_branch(&branch, &new_branch, &self.path) {
                    eprintln!(
                        "{}",
                        format!("重命名分支 {} 失败: {}", branch.as_ref(), e).red()
                    );
                } else {
                    println!(
                        "{}",
                        format!(
                            "分支 [{}] 重命名为 [{}] 成功",
                            branch.as_ref().blue(),
                            new_branch.blue()
                        )
                        .green()
                    );
                }
            } else {
                println!("跳过重命名分支 [{}]", branch.as_ref().blue());
            }
        }

        Ok(CommandStatus::Success)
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
        checkout(branch.as_ref(), &self.path)?;
        Ok(CommandStatus::Success)
    }

    pub fn push_branch(&self, branch: impl AsRef<str>) -> color_eyre::Result<CommandStatus> {
        push_branch(Option::<&str>::None, branch.as_ref(), &self.path)?;
        Ok(CommandStatus::Success)
    }

    pub fn wait_resolve(&self) -> color_eyre::Result<bool> {
        Ok(Confirm::new("是否继续合并？")
            .with_default(true)
            .with_help_message("请手动解决冲突后继续")
            .prompt()?)
    }

    pub fn merge_continue(&self) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        if self.wait_resolve()? {
            merge_continue(&self.path)?;
        }
        Ok(CommandStatus::Success)
    }

    pub fn rebase_continue(&self) -> color_eyre::Result<CommandStatus> {
        print_section(&self.name, 5, Some(40));
        if self.wait_resolve()? {
            rebase_continue(&self.path)?;
        }
        Ok(CommandStatus::Success)
    }
}
