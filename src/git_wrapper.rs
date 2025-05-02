use crate::commands::deploy_command::BranchOption;
use crate::config::Config;
use color_eyre::eyre::eyre;
use std::fmt::{Display, Formatter};
use std::path::Path;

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

pub fn list_branches_with_config(config: &Config) -> color_eyre::Result<Vec<BranchOption>> {
    let project_dir = config.project_dir()?;
    let branches = list_branches(project_dir.join(&config.modules[0]))?
        .into_iter()
        .enumerate()
        .map(|(i, b)| BranchOption {
            index: i,
            branch: b,
        })
        .collect::<Vec<_>>();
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

#[cfg(test)]
mod test {
    use crate::git_wrapper::{is_ancestor, merge_base, merge_base_count, rev_list_count};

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
}
