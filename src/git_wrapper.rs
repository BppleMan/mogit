use crate::config::Config;
use color_eyre::eyre::eyre;
use std::fmt::{Display, Formatter};
use std::io::BufRead;
use std::path::Path;
use std::process::Stdio;

#[derive(Debug, Clone)]
pub enum GitCommand {
    Checkout,
    Push,
    Pull,
    Merge,
}

impl Display for GitCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            GitCommand::Checkout => write!(f, "checkout"),
            GitCommand::Push => write!(f, "push"),
            GitCommand::Pull => write!(f, "pull"),
            GitCommand::Merge => write!(f, "merge"),
        }
    }
}

fn build_git_command<I, T>(commands: I, cwd: impl AsRef<Path>) -> std::process::Command
where
    T: Display,
    I: IntoIterator<Item = T>,
{
    let mut child = std::process::Command::new("git");
    child
        .args(
            commands
                .into_iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>(),
        )
        .current_dir(cwd);
    child
}

pub fn active_branch(cwd: impl AsRef<Path>) -> color_eyre::Result<String> {
    let output =
        build_git_command(vec!["symbolic-ref", "--quiet", "--short", "HEAD"], &cwd).output()?;
    if !output.status.success() {
        return Err(eyre!(
            "Failed to get active branch for {}",
            cwd.as_ref().display()
        ));
    }
    let branch = String::from_utf8_lossy(&output.stdout);
    Ok(branch.trim().to_string())
}

pub fn new_branch(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(vec!["switch", "-c", branch.as_ref()], cwd)
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to create new branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn checkout(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(vec![GitCommand::Checkout], cwd)
        .arg(branch.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to checkout branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn push(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(vec![GitCommand::Push], cwd.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to push for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn pull(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(vec![GitCommand::Pull], cwd.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to pull for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn merge_head(cwd: impl AsRef<Path>) -> color_eyre::Result<Option<String>> {
    let output =
        build_git_command(vec!["rev-parse", "-q", "--verify", "MERGE_HEAD"], cwd).output()?;
    if !output.status.success() {
        Ok(None)
    } else {
        let head = String::from_utf8_lossy(&output.stdout);
        Ok(Some(head.trim().to_string()))
    }
}

pub fn merge(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(vec![GitCommand::Merge], cwd)
        .arg(branch.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to merge branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn merge_continue(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(vec!["merge", "--continue"], &cwd)
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to continue merge for {}",
            cwd.as_ref().display()
        ));
    }
    Ok(())
}

pub fn reset(
    to: impl AsRef<str>,
    mode: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let status = build_git_command(vec!["reset", mode.as_ref(), to.as_ref()], &cwd)
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to reset for {}", to.as_ref()));
    }
    Ok(())
}

pub fn list_branches(cwd: impl AsRef<Path>) -> color_eyre::Result<Vec<String>> {
    let output = build_git_command(
        vec!["for-each-ref", r#"--format=%(refname:short)"#, "refs/heads"],
        &cwd,
    )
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

pub fn list_branches_with_config(config: &Config) -> color_eyre::Result<Vec<String>> {
    let branches = list_branches(config.module_path(&config.modules[0]))?;
    Ok(branches)
}

pub fn merge_base(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<String> {
    let output =
        build_git_command(vec!["merge-base", from.as_ref(), to.as_ref()], &cwd).output()?;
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
    let output = build_git_command(
        vec![
            "rev-list",
            "--count",
            &format!("{}..{}", from.as_ref(), to.as_ref()),
        ],
        &cwd,
    )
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
    let count = rev_list_count(point, &to, &cwd)?;
    Ok(count)
}

pub fn is_ancestor(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<bool> {
    let output = build_git_command(
        vec!["merge-base", "--is-ancestor", from.as_ref(), to.as_ref()],
        &cwd,
    )
    .output()?;
    Ok(output.status.success())
}

pub fn interactive_rebase(
    from: impl AsRef<str>,
    to: impl AsRef<str>,
    cwd: impl AsRef<Path>,
) -> color_eyre::Result<()> {
    let point = merge_base(&from, &to, &cwd)?;
    let status = build_git_command(vec!["rebase", "-i", &point, from.as_ref()], cwd)
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!(
            "Failed to rebase branch {} into {}",
            from.as_ref(),
            to.as_ref()
        ));
    }
    Ok(())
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
    let status = build_git_command(
        vec!["fetch", &remote]
            .into_iter()
            .chain(branches.iter().map(String::as_str))
            .collect::<Vec<_>>(),
        &cwd,
    )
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
) -> color_eyre::Result<Vec<String>>
where
    BI: IntoIterator<Item = BT>,
    BT: AsRef<str>,
    OI: IntoIterator<Item = LogOption>,
{
    let branches = branches.into_iter().collect::<Vec<_>>();
    let options = options.into_iter().collect::<Vec<_>>();
    let max_lines = max_lines.to_string();
    let mut args = vec!["log"];
    args.extend(branches.iter().map(|b| b.as_ref()));
    args.extend(options.iter().map(|o| o.option_str()));
    args.extend(["-n", &max_lines]);
    let output = build_git_command(args, &cwd)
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
        .collect::<Vec<_>>();
    Ok(logs)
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
    use crate::git_wrapper::{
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
