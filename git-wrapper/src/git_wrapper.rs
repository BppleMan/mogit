pub mod git_log;

use crate::git_wrapper::git_log::GitLog;
use color_eyre::eyre::eyre;
use std::collections::HashSet;
use std::fs;
use std::io::BufRead;
use std::path::Path;
use std::process::Stdio;

fn build_git_command(command: impl AsRef<str>, cwd: impl AsRef<Path>) -> std::process::Command {
    let mut child = std::process::Command::new("git");
    child.arg(command.as_ref()).current_dir(cwd);
    child
}

pub fn manual(command_string: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let args = command_string.as_ref().split(' ').collect::<Vec<_>>();
    if args.is_empty() {
        return Err(eyre!("Command string is empty"));
    }
    let status = build_git_command(args[0], cwd)
        .args(args[1..].iter())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to run command: [git {}]",
            command_string.as_ref()
        ));
    }
    Ok(())
}

pub fn init(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("init", &cwd).spawn()?.wait()?;
    if !status.success() {
        return Err(eyre!("Failed to init git for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn init_bare(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("init", &cwd)
        .arg("--bare")
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to init git for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn add_remote(
    name: impl AsRef<str>,
    url: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let status = build_git_command("remote", &cwd)
        .args(["add", name.as_ref(), url.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to add remote for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn add(path: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("add", &cwd)
        .arg(path.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Add failed"));
    }
    Ok(())
}

pub fn commit(message: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("commit", &cwd)
        .args(["-m", message.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to commit {} for {}",
            message.as_ref(),
            cwd.as_ref().display()
        ));
    }
    Ok(())
}

pub fn active_branch(cwd: impl AsRef<Path>) -> color_eyre::Result<String> {
    let output = build_git_command("symbolic-ref", &cwd)
        .args(["--quiet", "--short", "HEAD"])
        .output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to get active branch for {}",
            cwd.as_ref().display()
        ));
    }
    let branch = String::from_utf8_lossy(&output.stdout);
    Ok(branch.trim().to_string())
}

pub fn new_branch(
    branch: impl AsRef<str>,
    target: Option<impl AsRef<str>>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let target = target.as_ref().map(|s| s.as_ref()).unwrap_or("HEAD");
    let status = build_git_command("switch", cwd)
        .args(["-c", branch.as_ref(), target])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to create new branch {} into {}",
            branch.as_ref(),
            target
        ));
    }
    Ok(())
}

pub fn rename_branch(
    branch: impl AsRef<str>,
    new_name: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let status = build_git_command("branch", cwd)
        .args(["-m", branch.as_ref(), new_name.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to rename branch {} to {}",
            branch.as_ref(),
            new_name.as_ref()
        ));
    }
    Ok(())
}

pub fn get_upstream_branch(
    branch: impl AsRef<str>,
    remote: Option<impl AsRef<str>>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<Option<String>> {
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or("origin".to_string());
    let output = build_git_command("rev-parse", &cwd)
        .args([
            "--abbrev-ref",
            "--symbolic-full-name",
            &format!("{}@{{upstream}}", branch.as_ref()),
        ])
        .output()?;
    if !output.status.success() {
        return Ok(None);
    }
    let upstream = String::from_utf8_lossy(&output.stdout);
    if upstream.is_empty() {
        Ok(None)
    } else {
        let remote_prefix = format!("{}/", remote);
        Ok(Some(
            upstream
                .trim()
                .trim_start_matches(&remote_prefix)
                .to_string(),
        ))
    }
}

pub fn delete_branch(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("branch", cwd)
        .args(["-D", branch.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to delete branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn delete_remote_branch(
    remote: Option<impl AsRef<str>>,
    branch: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or("origin".to_string());
    let status = build_git_command("push", cwd.as_ref())
        .args([&remote, "--delete", branch.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to delete remote branch {} on remote {}",
            branch.as_ref(),
            remote
        ));
    }
    Ok(())
}

pub fn checkout(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("checkout", cwd)
        .arg(branch.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to checkout branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn push(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("push", cwd.as_ref()).spawn()?.wait()?;
    if !status.success() {
        return Err(eyre!("Failed to push for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn push_branch(
    remote: Option<impl AsRef<str>>,
    branch: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or("origin".to_string());
    let status = build_git_command("push", cwd.as_ref())
        .args([&remote, branch.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to push branch {} to remote {}",
            branch.as_ref(),
            remote
        ));
    }
    Ok(())
}

pub fn push_force(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("push", cwd.as_ref())
        .arg("--force")
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to force push for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn pull(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("pull", cwd.as_ref()).spawn()?.wait()?;
    if !status.success() {
        return Err(eyre!("Failed to pull for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn merge_conflict(cwd: impl AsRef<Path>) -> color_eyre::Result<bool> {
    let output = build_git_command("rev-parse", cwd)
        .args(["-q", "--verify", "MERGE_HEAD"])
        .output()?;
    Ok(output.status.success())
}

pub fn merge(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("merge", cwd)
        .arg(branch.as_ref())
        .arg("--no-ff")
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to merge branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn merge_continue(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("merge", cwd)
        .arg("--continue")
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to merge-continue"));
    }
    Ok(())
}

pub fn rebase(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command("rebase", cwd)
        .arg(branch.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to rebase branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn check_rebase_conflict(cwd: impl AsRef<Path>) -> color_eyre::Result<bool> {
    let rebase_merge_exists = fs::exists(cwd.as_ref().join(".git").join("rebase-merge"))?;
    let rebase_apply_exists = fs::exists(cwd.as_ref().join(".git").join("rebase-apply"))?;
    Ok(rebase_merge_exists || rebase_apply_exists)
}

pub fn rebase_continue(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    rebase("--continue", cwd.as_ref())
}

pub fn interactive_rebase(
    oldest: impl AsRef<str>,
    newest: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let status = build_git_command("rebase", cwd)
        .args(["-i", oldest.as_ref(), newest.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to interactive-rebase branch {} into {}",
            newest.as_ref(),
            oldest.as_ref()
        ));
    }
    Ok(())
}

pub fn reset(
    to: impl AsRef<str>,
    mode: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let status = build_git_command("reset", &cwd)
        .args([mode.as_ref(), to.as_ref()])
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to reset for {}", to.as_ref()));
    }
    Ok(())
}

pub fn list_branches(cwd: impl AsRef<Path>) -> color_eyre::Result<Vec<String>> {
    let output = build_git_command("for-each-ref", &cwd)
        .args([r#"--format=%(refname:short)"#, "refs/heads"])
        .output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to list branches for {}",
            cwd.as_ref().display()
        ));
    }
    let branches = String::from_utf8_lossy(&output.stdout);
    Ok(branches.lines().map(|s| s.to_string()).collect())
}

pub fn normalize_branches(
    branches_set: Vec<HashSet<String>>,
    high_priority_branches: HashSet<String>,
) -> Vec<String> {
    branches_set
        .split_first()
        .map(|(first, rest)| {
            rest.iter()
                .fold(first.iter().collect::<HashSet<_>>(), |acc, set| {
                    acc.intersection(&set.iter().collect()).copied().collect()
                })
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        })
        .map(|mut set| {
            set.sort_by(|a, b| {
                let a_weight = if high_priority_branches.contains(a) {
                    0
                } else {
                    1
                };
                let b_weight = if high_priority_branches.contains(b) {
                    0
                } else {
                    1
                };
                a_weight.cmp(&b_weight).then(a.cmp(b))
            });
            set
        })
        .unwrap_or_default()
}

pub fn merge_base(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<String> {
    let output = build_git_command("merge-base", &cwd)
        .args([from.as_ref(), to.as_ref()])
        .output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to find merge-base {} {} for {}",
            from.as_ref(),
            to.as_ref(),
            cwd.as_ref().display()
        ));
    }
    let point = String::from_utf8_lossy(&output.stdout);
    Ok(point.trim().to_string())
}

/// from..to 的提交数量
/// from是更早的提交，to是更新的提交
pub fn rev_list_count(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<usize> {
    let output = build_git_command("rev-list", &cwd)
        .arg("--count")
        .arg(format!("{}..{}", from.as_ref(), to.as_ref()))
        .output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to list branches for {}",
            cwd.as_ref().display()
        ));
    }
    let count = String::from_utf8_lossy(&output.stdout);
    Ok(count.trim().parse::<usize>()?)
}

/// from..to 的提交数量
/// from是源分支(如master)，to是feature分支
pub fn merge_base_count(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<usize> {
    let point = merge_base(&from, &to, &cwd)?;
    let count = rev_list_count(point, &from, &cwd)?;
    Ok(count)
}

pub fn is_ancestor(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<bool> {
    let output = build_git_command("merge-base", &cwd)
        .args(["--is-ancestor", from.as_ref(), to.as_ref()])
        .output()?;
    Ok(output.status.success())
}

pub fn fetch_branches(
    branches: impl IntoIterator<Item = impl AsRef<str>>,
    remote: Option<impl AsRef<str>>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let remote = remote
        .map(|r| r.as_ref().to_string())
        .unwrap_or("origin".to_string());
    let branches = branches
        .into_iter()
        .map(|b| format!("{}:{}", b.as_ref(), b.as_ref()))
        .collect::<Vec<_>>();
    let status = build_git_command("fetch", &cwd)
        .arg(remote)
        .args(&branches)
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to fetch branch {:?}", branches));
    }
    Ok(())
}

pub fn log<BI, BT, OI>(
    branches: BI,
    options: OI,
    max_lines: usize,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<Vec<GitLog>>
where
    BI: IntoIterator<Item = BT>,
    BT: AsRef<str>,
    OI: IntoIterator<Item = LogOption>,
{
    let branches = branches.into_iter().collect::<Vec<_>>();
    let options = options.into_iter().collect::<Vec<_>>();
    let max_lines = max_lines.to_string();
    let output = build_git_command("log", &cwd)
        .args(branches.iter().map(|b| b.as_ref()))
        .args(options.iter().map(|o| o.option_str()))
        .args(["-n", &max_lines, "--date-order"])
        .stdout(Stdio::piped())
        .spawn()?
        .wait_with_output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to log branches {:?} for {}",
            branches.iter().map(|b| b.as_ref()).collect::<Vec<_>>(),
            cwd.as_ref().display()
        ));
    }
    let logs = output
        .stdout
        .lines()
        .map_while(Result::ok)
        .map(|line| {
            let (_, r) = line.trim().rsplit_once(' ').unwrap_or_default();
            let sha = r.to_string();
            GitLog { message: line, sha }
        })
        .collect::<Vec<_>>();
    Ok(logs)
}

pub fn format_patch(
    branch: impl AsRef<str>,
    source: impl AsRef<str>,
    target_dir: impl AsRef<Path>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<String> {
    let target_path = target_dir
        .as_ref()
        .join(format!("{}.patch", source.as_ref()));
    if let Some(parent) = target_path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
        }
    }
    let output = build_git_command("format-patch", &cwd)
        .args(["-1", branch.as_ref()])
        .arg(format!("--output={}", target_path.display()))
        .arg(branch.as_ref())
        .stdout(Stdio::piped())
        .spawn()?
        .wait_with_output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to format patch for branch {} in {}",
            branch.as_ref(),
            target_path.display()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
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
            LogOption::Pretty => "--pretty=format:%s %H",
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        LogOption, fetch_branches, is_ancestor, merge_base, merge_base_count, rev_list_count,
    };

    #[test]
    pub fn test_merge_base() -> color_eyre::Result<()> {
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
    pub fn test_is_ancestor() -> color_eyre::Result<()> {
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
    pub fn test_fetch_branches() -> color_eyre::Result<()> {
        color_eyre::install()?;

        fetch_branches(
            vec!["test", "uat", "master"],
            Option::<&str>::None,
            "/Users/bppleman/fusu/fusu",
        )?;

        Ok(())
    }

    #[test]
    pub fn test_log() -> color_eyre::Result<()> {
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
}
