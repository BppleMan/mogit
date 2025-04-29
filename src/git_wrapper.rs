use crate::commands::GitCommand;
use color_eyre::eyre::eyre;
use std::path::Path;

fn build_git_command(command: GitCommand, cwd: impl AsRef<Path>) -> std::process::Command {
    let mut child = std::process::Command::new("git");
    child.arg(command.to_string()).current_dir(cwd);
    child
}

pub fn checkout(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(GitCommand::Checkout, cwd)
        .arg(branch.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to checkout branch {}", branch.as_ref()));
    }
    Ok(())
}

pub fn push(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(GitCommand::Push, cwd.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to push for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn pull(cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(GitCommand::Pull, cwd.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to pull for {}", cwd.as_ref().display()));
    }
    Ok(())
}

pub fn merge(branch: impl AsRef<str>, cwd: impl AsRef<Path>) -> color_eyre::Result<()> {
    let status = build_git_command(GitCommand::Merge, cwd)
        .arg(branch.as_ref())
        .spawn()?
        .wait()?;
    if !status.success() {
        return Err(eyre!("Failed to merge branch {}", branch.as_ref()));
    }
    Ok(())
}
