use color_eyre::eyre::{Result, eyre};
use std::process::{Command, ExitStatus, Stdio};

#[derive(Debug, Clone)]
pub struct GitCommandOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl GitCommandOutput {
    pub fn success(&self) -> bool {
        self.status.success()
    }

    pub fn combined_output(&self) -> String {
        [self.stdout.trim(), self.stderr.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn run_capture(mut command: Command) -> Result<GitCommandOutput> {
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    Ok(GitCommandOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    })
}

pub fn run_checked_capture(command: Command, context: impl AsRef<str>) -> Result<GitCommandOutput> {
    let output = run_capture(command)?;
    if output.success() {
        Ok(output)
    } else {
        Err(git_failure(context, &output))
    }
}

pub fn run_interactive(mut command: Command, context: impl AsRef<str>) -> Result<()> {
    let status = command.spawn()?.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(eyre!("{} failed with {}", context.as_ref(), status))
    }
}

pub fn git_failure(context: impl AsRef<str>, output: &GitCommandOutput) -> color_eyre::Report {
    let detail = output.combined_output();
    if detail.trim().is_empty() {
        eyre!("{}", context.as_ref())
    } else {
        eyre!("{}\n{}", context.as_ref(), detail)
    }
}
