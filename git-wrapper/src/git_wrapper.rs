mod command;
mod command_arg;
pub mod git_log;
mod runner;

pub use command::{command, command_builder, command_cwd};
pub use command_arg::{CommandArg, CommandArgs};
use git_log::GitLog;
pub use runner::{GitCommandOutput, git_failure};

use color_eyre::eyre::{Result, bail};
use runner::{run_capture, run_checked_capture, run_interactive};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const COPY_SEQUENCE_TODO_AND_STOP: &str =
    r#"sh -c 'cp "$1" "$MGIT_REBASE_TODO"; exit 1' mgit-sequence-editor"#;
const RESTORE_SEQUENCE_TODO: &str = r#"sh -c 'cp "$MGIT_REBASE_TODO" "$1"' mgit-sequence-editor"#;

fn git(
    template: impl AsRef<str>,
    args: impl Into<CommandArgs>,
    cwd: impl AsRef<Path>,
) -> Result<Command> {
    command_cwd(template, args, cwd)
}

fn capture(
    template: impl AsRef<str>,
    args: impl Into<CommandArgs>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    run_capture(git(template, args, cwd)?)
}

fn checked(
    template: impl AsRef<str>,
    args: impl Into<CommandArgs>,
    cwd: impl AsRef<Path>,
    context: impl AsRef<str>,
) -> Result<GitCommandOutput> {
    run_checked_capture(git(template, args, cwd)?, context)
}

fn checked_no_editor(
    template: impl AsRef<str>,
    args: impl Into<CommandArgs>,
    cwd: impl AsRef<Path>,
    context: impl AsRef<str>,
) -> Result<GitCommandOutput> {
    let mut command = git(template, args, cwd)?;
    disable_git_editor(&mut command);
    run_checked_capture(command, context)
}

fn disable_git_editor(command: &mut Command) {
    command
        .env("GIT_EDITOR", "true")
        .env("VISUAL", "true")
        .env("EDITOR", "true");
}

pub fn manual(command_string: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<()> {
    let template = format!("git {}", command_string.as_ref());
    run_interactive(
        git(&template, (), cwd)?,
        format!("git {}", command_string.as_ref()),
    )
}

pub fn init(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    checked(
        "git init",
        (),
        &cwd,
        format!("Failed to init git for {}", cwd.as_ref().display()),
    )
}

pub fn init_bare(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    checked(
        "git init --bare",
        (),
        &cwd,
        format!("Failed to init bare git for {}", cwd.as_ref().display()),
    )
}

pub fn add_remote(
    name: impl AsRef<str>,
    url: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    checked(
        "git remote add ${name} ${url}",
        (("name", name), ("url", url)),
        &cwd,
        format!("Failed to add remote for {}", cwd.as_ref().display()),
    )
}

pub fn add(path: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    checked("git add ${path}", [("path", path)], cwd, "Add failed")
}

pub fn commit(message: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    let message = message.as_ref();
    checked(
        "git commit -m ${message}",
        [("message", message)],
        &cwd,
        format!(
            "Failed to commit {} for {}",
            message,
            cwd.as_ref().display()
        ),
    )
}

pub fn active_branch(cwd: impl AsRef<Path>) -> Result<String> {
    let output = checked(
        "git symbolic-ref --quiet --short HEAD",
        (),
        &cwd,
        format!("Failed to get active branch for {}", cwd.as_ref().display()),
    )?;
    Ok(output.stdout.trim().to_string())
}

pub fn new_branch(
    branch: impl AsRef<str>,
    target: Option<impl AsRef<str>>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    let target = target
        .as_ref()
        .map(|s| s.as_ref().to_string())
        .unwrap_or_else(|| "HEAD".to_string());
    checked(
        "git switch -c ${branch} ${target}",
        (("branch", branch), ("target", target)),
        cwd,
        format!("Failed to create new branch {}", branch),
    )
}

pub fn rename_branch(
    branch: impl AsRef<str>,
    new_name: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    let new_name = new_name.as_ref();
    checked(
        "git branch -m ${branch} ${new_name}",
        (("branch", branch), ("new_name", new_name)),
        cwd,
        format!("Failed to rename branch {} to {}", branch, new_name),
    )
}

pub fn get_upstream_branch(
    branch: impl AsRef<str>,
    remote: Option<impl AsRef<str>>,
    cwd: impl AsRef<Path>,
) -> Result<Option<String>> {
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| "origin".to_string());
    let output = capture(
        "git rev-parse --abbrev-ref --symbolic-full-name ${branch}@{upstream}",
        [("branch", branch)],
        &cwd,
    )?;
    if !output.status.success() {
        return Ok(None);
    }
    let upstream = output.stdout.trim();
    if upstream.is_empty() {
        Ok(None)
    } else {
        let remote_prefix = format!("{}/", remote);
        Ok(Some(
            upstream.trim_start_matches(&remote_prefix).to_string(),
        ))
    }
}

pub fn delete_branch(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    checked(
        "git branch -D ${branch}",
        [("branch", branch)],
        cwd,
        format!("Failed to delete branch {}", branch),
    )
}

pub fn delete_remote_branch(
    remote: Option<impl AsRef<str>>,
    branch: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| "origin".to_string());
    checked(
        "git push ${remote} --delete ${branch}",
        (("remote", remote.clone()), ("branch", branch)),
        cwd,
        format!(
            "Failed to delete remote branch {} on remote {}",
            branch, remote
        ),
    )
}

pub fn checkout(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    checked(
        "git checkout ${branch}",
        [("branch", branch)],
        cwd,
        format!("Failed to checkout branch {}", branch),
    )
}

pub fn push(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    checked(
        "git push",
        (),
        &cwd,
        format!("Failed to push for {}", cwd.as_ref().display()),
    )
}

pub fn push_branch(
    remote: Option<impl AsRef<str>>,
    branch: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| "origin".to_string());
    checked(
        "git push ${remote} ${branch}",
        (("remote", remote.clone()), ("branch", branch)),
        cwd,
        format!("Failed to push branch {} to remote {}", branch, remote),
    )
}

pub fn push_force(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    checked(
        "git push --force",
        (),
        &cwd,
        format!("Failed to force push for {}", cwd.as_ref().display()),
    )
}

pub fn pull(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    checked_no_editor(
        "git pull --no-edit",
        (),
        &cwd,
        format!("Failed to pull for {}", cwd.as_ref().display()),
    )
}

pub fn merge_conflict(cwd: impl AsRef<Path>) -> Result<bool> {
    let output = capture("git rev-parse -q --verify MERGE_HEAD", (), cwd)?;
    Ok(output.status.success())
}

pub fn unmerged_files(cwd: impl AsRef<Path>) -> Result<Vec<String>> {
    let output = checked(
        "git diff --name-only --diff-filter=U",
        (),
        cwd,
        "Failed to list unmerged files",
    )?;
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect())
}

pub fn enter_merge_pending_message(
    branch: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    capture(
        "git merge ${branch} --no-ff --no-commit --no-edit",
        [("branch", branch)],
        cwd,
    )
}

pub fn finish_pending_merge(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    let message_file = pending_merge_message_path(&cwd)?;
    checked_no_editor(
        "git commit -F ${message_file} --cleanup=strip",
        [("message_file", message_file.display().to_string())],
        cwd,
        "Failed to finish pending merge",
    )
}

pub fn last_commit_stat(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    capture("git show --stat --format=", (), cwd)
}

pub fn pending_merge_message_path(cwd: impl AsRef<Path>) -> Result<PathBuf> {
    let output = checked(
        "git rev-parse --git-path MERGE_MSG",
        (),
        &cwd,
        "Failed to resolve MERGE_MSG path",
    )?;
    let path = PathBuf::from(output.stdout.trim());
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(cwd.as_ref().join(path))
    }
}

pub fn edit_pending_merge_message(cwd: impl AsRef<Path>) -> Result<()> {
    let message_file = pending_merge_message_path(&cwd)?;
    edit_file_with_git_editor(message_file, cwd)
}

pub fn edit_file_with_git_editor(path: impl AsRef<Path>, cwd: impl AsRef<Path>) -> Result<()> {
    let editor = checked(
        "git var GIT_EDITOR",
        (),
        &cwd,
        "Failed to resolve git editor",
    )?
    .stdout
    .trim()
    .to_string();
    if editor.is_empty() {
        bail!("Git editor is empty");
    }
    let script = format!("{editor} \"$1\"");
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(script)
        .arg("mgit-editor")
        .arg(path.as_ref())
        .current_dir(cwd);
    run_interactive(command, "Git editor")
}

pub fn merge_continue(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    edit_pending_merge_message(&cwd)?;
    finish_pending_merge(cwd)
}

pub fn rebase(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    let branch = branch.as_ref();
    checked(
        "git rebase ${branch}",
        [("branch", branch)],
        cwd,
        format!("Failed to rebase branch {}", branch),
    )
}

pub fn check_rebase_conflict(cwd: impl AsRef<Path>) -> Result<bool> {
    let rebase_merge = git_path("rebase-merge", &cwd)?;
    let rebase_apply = git_path("rebase-apply", &cwd)?;
    Ok(fs::exists(rebase_merge)? || fs::exists(rebase_apply)?)
}

pub fn pending_rebase_message_path(cwd: impl AsRef<Path>) -> Result<Option<PathBuf>> {
    for path in ["rebase-merge/message", "rebase-apply/final-commit"] {
        let path = git_path(path, &cwd)?;
        if fs::exists(&path)? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

pub fn edit_pending_rebase_message(cwd: impl AsRef<Path>) -> Result<()> {
    if let Some(message_file) = pending_rebase_message_path(&cwd)? {
        edit_file_with_git_editor(message_file, cwd)?;
    }
    Ok(())
}

pub fn rebase_continue(cwd: impl AsRef<Path>) -> Result<GitCommandOutput> {
    edit_pending_rebase_message(&cwd)?;
    checked_no_editor(
        "git rebase --continue",
        (),
        cwd,
        "Failed to continue rebase",
    )
}

pub fn enter_interactive_rebase_pending_todo(
    oldest: impl AsRef<str>,
    newest: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<PathBuf> {
    let oldest = oldest.as_ref();
    let newest = newest.as_ref();
    let todo_file = git_path("MGIT_REBASE_TODO", &cwd)?;
    let _ = fs::remove_file(&todo_file);
    let mut command = git(
        "git rebase -i ${oldest} ${newest}",
        (("oldest", oldest), ("newest", newest)),
        &cwd,
    )?;
    disable_git_editor(&mut command);
    command
        .env("MGIT_REBASE_TODO", &todo_file)
        .env("GIT_SEQUENCE_EDITOR", COPY_SEQUENCE_TODO_AND_STOP);
    let output = run_capture(command)?;
    if fs::exists(&todo_file)? {
        Ok(todo_file)
    } else {
        Err(git_failure(
            format!(
                "Failed to enter interactive rebase pending todo for {} into {}",
                newest, oldest
            ),
            &output,
        ))
    }
}

pub fn interactive_rebase(
    oldest: impl AsRef<str>,
    newest: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<()> {
    let oldest = oldest.as_ref();
    let newest = newest.as_ref();
    let todo_file = enter_interactive_rebase_pending_todo(oldest, newest, &cwd)?;
    edit_file_with_git_editor(&todo_file, &cwd)?;
    let mut command = git(
        "git rebase -i ${oldest} ${newest}",
        (("oldest", oldest), ("newest", newest)),
        &cwd,
    )?;
    disable_git_editor(&mut command);
    command
        .env("MGIT_REBASE_TODO", todo_file)
        .env("GIT_SEQUENCE_EDITOR", RESTORE_SEQUENCE_TODO);
    let result = run_checked_capture(
        command,
        format!(
            "Failed to interactive-rebase branch {} into {}",
            newest, oldest
        ),
    );
    let _ = fs::remove_file(git_path("MGIT_REBASE_TODO", &cwd)?);
    result?;
    Ok(())
}

pub fn reset(
    to: impl AsRef<str>,
    mode: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    let to = to.as_ref();
    let mode = mode.as_ref();
    checked(
        "git reset ${mode} ${to}",
        (("mode", mode), ("to", to)),
        cwd,
        format!("Failed to reset for {}", to),
    )
}

pub fn list_branches(cwd: impl AsRef<Path>) -> Result<Vec<String>> {
    let output = checked(
        r#"git for-each-ref "--format=%(refname:short)" refs/heads"#,
        (),
        &cwd,
        format!("Failed to list branches for {}", cwd.as_ref().display()),
    )?;
    Ok(output.stdout.lines().map(ToString::to_string).collect())
}

pub fn normalize_branches<I>(branches_set: Vec<HashSet<String>>, used_branches: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
    I::IntoIter: DoubleEndedIterator<Item = String>,
{
    let used_branches = used_branches
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, b)| (b, i))
        .collect::<HashMap<_, _>>();
    let mut branches = branches_set
        .into_iter()
        .flatten()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    branches.sort_by(|a, b| {
        used_branches
            .get(a)
            .cmp(&used_branches.get(b))
            .reverse()
            .then(a.cmp(b))
    });

    branches
}

pub fn merge_base(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<String> {
    let from = from.as_ref();
    let to = to.as_ref();
    let output = checked(
        "git merge-base ${from} ${to}",
        (("from", from), ("to", to)),
        &cwd,
        format!(
            "Failed to find merge-base {} {} for {}",
            from,
            to,
            cwd.as_ref().display()
        ),
    )?;
    Ok(output.stdout.trim().to_string())
}

/// from..to 的提交数量
/// from是更早的提交，to是更新的提交
pub fn rev_list_count(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<usize> {
    let rev_range = format!("{}..{}", from.as_ref(), to.as_ref());
    let output = checked(
        "git rev-list --count ${rev_range}",
        [("rev_range", rev_range)],
        &cwd,
        format!("Failed to count commits for {}", cwd.as_ref().display()),
    )?;
    Ok(output.stdout.trim().parse::<usize>()?)
}

/// from..to 的提交数量
/// from是源分支(如master)，to是feature分支
pub fn merge_base_count(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<usize> {
    let point = merge_base(&from, &to, &cwd)?;
    let count = rev_list_count(point, &from, &cwd)?;
    Ok(count)
}

pub fn is_ancestor(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> Result<bool> {
    let from = from.as_ref();
    let to = to.as_ref();
    let output = capture(
        "git merge-base --is-ancestor ${from} ${to}",
        (("from", from), ("to", to)),
        cwd,
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failure(
            format!("Failed to check whether {} is ancestor of {}", from, to),
            &output,
        )),
    }
}

pub fn fetch_branches(
    branches: impl IntoIterator<Item = impl AsRef<str>>,
    remote: Option<impl AsRef<str>>,
    cwd: impl AsRef<Path>,
) -> Result<GitCommandOutput> {
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or_else(|| "origin".to_string());
    let branches = branches
        .into_iter()
        .map(|b| format!("{}:{}", b.as_ref(), b.as_ref()))
        .collect::<Vec<_>>();
    checked(
        "git fetch ${remote} ${branches}",
        (
            ("remote", remote),
            ("branches", CommandArg::many(branches.clone())),
        ),
        cwd,
        format!("Failed to fetch branch {:?}", branches),
    )
}

pub fn log<BI, BT, OI>(
    branches: BI,
    options: OI,
    max_lines: usize,
    cwd: impl AsRef<Path>,
) -> Result<Vec<GitLog>>
where
    BI: IntoIterator<Item = BT>,
    BT: AsRef<str>,
    OI: IntoIterator<Item = LogOption>,
{
    let branches = branches
        .into_iter()
        .map(|b| b.as_ref().to_string())
        .collect::<Vec<_>>();
    let options = options
        .into_iter()
        .map(|o| o.option_str().to_string())
        .collect::<Vec<_>>();
    let output = checked(
        "git log ${branches} ${options} -n ${max_lines} --date-order",
        [
            ("branches", CommandArg::many(branches.clone())),
            ("options", CommandArg::many(options)),
            ("max_lines", max_lines.to_string().into()),
        ],
        &cwd,
        format!(
            "Failed to log branches {:?} for {}",
            branches,
            cwd.as_ref().display()
        ),
    )?;
    output.stdout.lines().map(GitLog::try_from).collect()
}

pub fn format_patch(
    branch: impl AsRef<str>,
    source: impl AsRef<str>,
    target_dir: impl AsRef<Path>,
    cwd: impl AsRef<Path>,
) -> Result<String> {
    let branch = branch.as_ref();
    let target_path = target_dir
        .as_ref()
        .join(format!("{}.patch", source.as_ref()));
    if let Some(parent) = target_path.parent()
        && !parent.exists()
    {
        fs::create_dir_all(parent)?;
    }
    let output_arg = format!("--output={}", target_path.display());
    let output = checked(
        "git format-patch -1 ${branch} ${output} ${branch}",
        (("branch", branch), ("output", output_arg)),
        &cwd,
        format!(
            "Failed to format patch for branch {} in {}",
            branch,
            target_path.display()
        ),
    )?;
    Ok(output.stdout)
}

fn git_path(path: impl AsRef<str>, cwd: impl AsRef<Path>) -> Result<PathBuf> {
    let path_arg = path.as_ref();
    let output = checked(
        "git rev-parse --git-path ${path}",
        [("path", path_arg)],
        &cwd,
        format!("Failed to resolve git path {}", path_arg),
    )?;
    let path = PathBuf::from(output.stdout.trim());
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(cwd.as_ref().join(path))
    }
}

#[derive(Copy, Clone, Debug)]
#[allow(unused)]
pub enum LogOption {
    Graph,
    Oneline,
    Color,
    Pretty,
}

impl LogOption {
    pub fn option_str(&self) -> &'static str {
        match self {
            LogOption::Graph => "--graph",
            LogOption::Oneline => "--oneline",
            LogOption::Color => "--color",
            LogOption::Pretty => "--pretty=format:%H\x1f%s",
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        LogOption, add, checkout, commit, edit_pending_merge_message, enter_merge_pending_message,
        fetch_branches, init, init_bare, is_ancestor, last_commit_stat, merge_base,
        merge_base_count, merge_conflict, pending_merge_message_path, rev_list_count,
    };
    use std::fs;

    #[test]
    #[ignore = "依赖本机外部仓库和固定分支，仅用于手动验证"]
    pub fn test_merge_base() -> Result<()> {
        color_eyre::install()?;
        let point = merge_base(
            "master-invite_code",
            "master",
            "/Users/bppleman/liaoyu/liaoyu-user",
        )?;
        println!("{}", point);
        let count = rev_list_count(
            point,
            "master-invite_code",
            "/Users/bppleman/liaoyu/liaoyu-user",
        )?;
        println!("{}", count);

        let count = merge_base_count(
            "master-invite_code",
            "master",
            "/Users/bppleman/liaoyu/liaoyu-user",
        )?;
        println!("{}", count);

        Ok(())
    }

    #[test]
    #[ignore = "依赖本机外部仓库和固定分支，仅用于手动验证"]
    pub fn test_is_ancestor() -> Result<()> {
        color_eyre::install()?;
        let is_ancestor = is_ancestor(
            "master-invite_code",
            "test",
            "/Users/bppleman/liaoyu/liaoyu-user",
        )?;
        println!("{}", is_ancestor);

        let is_ancestor = crate::git_wrapper::is_ancestor(
            "master-invite_code",
            "uat",
            "/Users/bppleman/liaoyu/liaoyu-user",
        )?;
        println!("{}", is_ancestor);
        Ok(())
    }

    #[test]
    #[ignore = "依赖本机外部仓库和远端状态，仅用于手动验证"]
    pub fn test_fetch_branches() -> Result<()> {
        color_eyre::install()?;

        fetch_branches(
            vec!["test", "uat", "master"],
            Option::<&str>::None,
            "/Users/bppleman/fusu/fusu",
        )?;

        Ok(())
    }

    #[test]
    #[ignore = "依赖本机外部仓库和固定分支，仅用于手动验证"]
    pub fn test_log() -> Result<()> {
        color_eyre::install()?;
        let logs = crate::git_wrapper::log(
            vec!["master-invite_code", "master"],
            vec![LogOption::Graph, LogOption::Pretty, LogOption::Color],
            20,
            "/Users/bppleman/liaoyu/liaoyu",
        )?;
        println!("{}", logs.join("\n"));
        Ok(())
    }

    #[test]
    fn captured_output_success() -> Result<()> {
        let repo = tempfile::tempdir()?;
        init(repo.path())?;

        let output = last_commit_stat(repo.path())?;

        assert!(!output.success());
        assert!(!output.combined_output().trim().is_empty());
        Ok(())
    }

    #[test]
    fn enters_merge_pending_message_without_committing() -> Result<()> {
        let repo = repo_with_clean_merge()?;

        let output = enter_merge_pending_message("feature", repo.path())?;

        assert!(output.success(), "{}", output.combined_output());
        assert!(merge_conflict(repo.path())?);
        assert!(pending_merge_message_path(repo.path())?.exists());
        assert_ne!(active_subject(repo.path())?, "Merge branch 'feature'");
        Ok(())
    }

    #[test]
    fn finishes_pending_merge_message_file_with_cleanup() -> Result<()> {
        let repo = repo_with_conflict()?;
        enter_merge_pending_message("feature", repo.path())?;
        fs::write(repo.path().join("file.txt"), "resolved\n")?;
        add("file.txt", repo.path())?;
        let message_file = pending_merge_message_path(repo.path())?;
        fs::write(
            &message_file,
            "Merge branch 'feature'\n\nEdited body\n# Conflicts:\n#\tfile.txt\n",
        )?;

        let output = super::finish_pending_merge(repo.path())?;

        assert!(output.success(), "{}", output.combined_output());
        assert_eq!(active_subject(repo.path())?, "Merge branch 'feature'");
        assert_eq!(active_body(repo.path())?.trim(), "Edited body");
        assert!(!repo.path().join(".git").join("MERGE_HEAD").exists());
        Ok(())
    }

    #[test]
    fn edit_pending_merge_message_uses_git_editor_without_git_opening_editor() -> Result<()> {
        let repo = repo_with_clean_merge()?;
        enter_merge_pending_message("feature", repo.path())?;
        let editor = repo.path().join("editor.sh");
        fs::write(
            &editor,
            "#!/bin/sh\nprintf '\\nEdited by fake editor\\n' >> \"$1\"\n",
        )?;
        make_executable(&editor)?;
        let editor_value = editor.display().to_string();
        checked_test_config(repo.path(), "core.editor", &editor_value)?;

        edit_pending_merge_message(repo.path())?;
        let output = super::finish_pending_merge(repo.path())?;

        assert!(output.success(), "{}", output.combined_output());
        assert!(active_body(repo.path())?.contains("Edited by fake editor"));
        Ok(())
    }

    #[test]
    fn interactive_rebase_uses_mgit_editor_for_todo() -> Result<()> {
        let repo = empty_repo()?;
        fs::write(repo.path().join("file.txt"), "base\n")?;
        add("file.txt", repo.path())?;
        commit("base", repo.path())?;
        fs::write(repo.path().join("first.txt"), "first\n")?;
        add("first.txt", repo.path())?;
        commit("first", repo.path())?;
        fs::write(repo.path().join("second.txt"), "second\n")?;
        add("second.txt", repo.path())?;
        commit("second", repo.path())?;
        let editor = repo.path().join("drop-second.sh");
        fs::write(
            &editor,
            "#!/bin/sh\nawk '!/ second$/' \"$1\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
        )?;
        make_executable(&editor)?;
        let editor_value = editor.display().to_string();
        checked_test_config(repo.path(), "core.editor", &editor_value)?;

        super::interactive_rebase("HEAD~2", "master", repo.path())?;

        assert_eq!(active_subject(repo.path())?, "first");
        assert!(!repo.path().join("second.txt").exists());
        Ok(())
    }

    #[test]
    fn rebase_continue_uses_mgit_editor_for_rebase_message() -> Result<()> {
        let repo = repo_with_conflict()?;
        checkout("feature", repo.path())?;
        let err =
            super::rebase("master", repo.path()).expect_err("rebase should stop for the conflict");
        assert!(
            err.to_string().contains("Failed to rebase"),
            "unexpected error: {err}"
        );
        assert!(super::check_rebase_conflict(repo.path())?);
        assert!(super::pending_rebase_message_path(repo.path())?.is_some());
        fs::write(repo.path().join("file.txt"), "resolved\n")?;
        add("file.txt", repo.path())?;
        let editor = repo.path().join("edit-rebase-message.sh");
        fs::write(
            &editor,
            "#!/bin/sh\nprintf '\\nEdited rebase body\\n' >> \"$1\"\n",
        )?;
        make_executable(&editor)?;
        let editor_value = editor.display().to_string();
        checked_test_config(repo.path(), "core.editor", &editor_value)?;

        let output = super::rebase_continue(repo.path())?;

        assert!(output.success(), "{}", output.combined_output());
        assert_eq!(active_subject(repo.path())?, "feature");
        assert!(active_body(repo.path())?.contains("Edited rebase body"));
        assert!(!super::check_rebase_conflict(repo.path())?);
        Ok(())
    }

    fn repo_with_clean_merge() -> Result<tempfile::TempDir> {
        let repo = empty_repo()?;
        fs::write(repo.path().join("base.txt"), "base\n")?;
        add("base.txt", repo.path())?;
        commit("base", repo.path())?;
        super::new_branch("feature", Option::<&str>::None, repo.path())?;
        fs::write(repo.path().join("feature.txt"), "feature\n")?;
        add("feature.txt", repo.path())?;
        commit("feature", repo.path())?;
        checkout("master", repo.path())?;
        Ok(repo)
    }

    fn repo_with_conflict() -> Result<tempfile::TempDir> {
        let repo = empty_repo()?;
        fs::write(repo.path().join("file.txt"), "base\n")?;
        add("file.txt", repo.path())?;
        commit("base", repo.path())?;
        super::new_branch("feature", Option::<&str>::None, repo.path())?;
        fs::write(repo.path().join("file.txt"), "feature\n")?;
        add("file.txt", repo.path())?;
        commit("feature", repo.path())?;
        checkout("master", repo.path())?;
        fs::write(repo.path().join("file.txt"), "master\n")?;
        add("file.txt", repo.path())?;
        commit("master", repo.path())?;
        Ok(repo)
    }

    fn empty_repo() -> Result<tempfile::TempDir> {
        let repo = tempfile::tempdir()?;
        init(repo.path())?;
        checked_test_config(repo.path(), "user.name", "Tester")?;
        checked_test_config(repo.path(), "user.email", "tester@example.com")?;
        Ok(repo)
    }

    fn checked_test_config(repo: &std::path::Path, key: &str, value: &str) -> Result<()> {
        let output = super::checked(
            "git config ${key} ${value}",
            [("key", key), ("value", value)],
            repo,
            format!("Failed to set config {}", key),
        )?;
        assert!(output.success());
        Ok(())
    }

    fn active_subject(repo: &std::path::Path) -> Result<String> {
        let output = super::checked(
            "git log -1 --pretty=format:%s",
            (),
            repo,
            "Failed to read subject",
        )?;
        Ok(output.stdout)
    }

    fn active_body(repo: &std::path::Path) -> Result<String> {
        let output = super::checked(
            "git log -1 --pretty=format:%b",
            (),
            repo,
            "Failed to read body",
        )?;
        Ok(output.stdout)
    }

    #[cfg(unix)]
    fn make_executable(path: &std::path::Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
        Ok(())
    }

    #[cfg(not(unix))]
    fn make_executable(_path: &std::path::Path) -> Result<()> {
        Ok(())
    }

    use color_eyre::Result;

    #[allow(dead_code)]
    fn _keeps_init_bare_referenced() -> Result<()> {
        let repo = tempfile::tempdir()?;
        init_bare(repo.path())?;
        Ok(())
    }
}
