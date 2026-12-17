use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::parse::parse_git_version;
use crate::repo::same_worktree_path;
use crate::runner::{
    DEFAULT_LOCAL_TIMEOUT, ExecutionMode, GitInvocation, GitOutput, GitRunner, ProcessGitRunner,
};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn matches_branch_name(candidate: &str, target_branch: &str, target_ref: &str) -> bool {
    let trimmed = candidate.trim();
    trimmed == target_ref
        || trimmed.eq_ignore_ascii_case(target_ref)
        || trimmed == target_branch
        || trimmed.eq_ignore_ascii_case(target_branch)
}

fn worktree_in_progress_branch_matches(
    wt_git_dir: &Path,
    target_branch: &str,
    target_ref: &str,
) -> bool {
    for rel in [
        "rebase-merge/head-name",
        "rebase-apply/head-name",
        "BISECT_START",
    ] {
        if let Ok(contents) = std::fs::read_to_string(wt_git_dir.join(rel))
            && matches_branch_name(&contents, target_branch, target_ref)
        {
            return true;
        }
    }
    false
}

pub const MIN_GIT_VERSION: (u32, u32, u32) = (2, 38, 0);

pub fn check_git_version(runner: &impl GitRunner) -> Result<String, GitError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let inv = GitInvocation {
        cwd,
        args: GitCmd::empty().flag("--version").into_args(),
        envs: Vec::new(),
        stdin: None,
        mode: ExecutionMode::Captured {
            timeout: DEFAULT_LOCAL_TIMEOUT,
        },
    };
    let out = runner.run(&inv)?;
    if out.exit_code != Some(0) {
        return Err(GitError::CommandFailed {
            cmd: out.command_display,
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        });
    }
    let (version_str, parsed) = parse_git_version(&out.stdout)?;
    if parsed < MIN_GIT_VERSION {
        return Err(GitError::UnsupportedGitVersion {
            found: version_str,
            required: format!(
                "{}.{}.{}",
                MIN_GIT_VERSION.0, MIN_GIT_VERSION.1, MIN_GIT_VERSION.2
            ),
        });
    }
    Ok(version_str)
}

#[derive(Debug, Clone)]
pub struct GitRepo<R: GitRunner = ProcessGitRunner> {
    pub(super) toplevel: PathBuf,
    pub(super) git_dir: PathBuf,
    pub(super) git_common_dir: PathBuf,
    pub(super) runner: R,
}

impl<R: GitRunner> GitRepo<R> {
    pub fn open(path: impl AsRef<Path>, runner: R) -> Result<Self, GitError> {
        let path_ref = path.as_ref();
        let inv = GitInvocation {
            cwd: path_ref.to_path_buf(),
            args: GitCmd::new("rev-parse")
                .flag("--path-format=absolute")
                .flag("--show-toplevel")
                .flag("--git-dir")
                .flag("--git-common-dir")
                .into_args(),
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Captured {
                timeout: DEFAULT_LOCAL_TIMEOUT,
            },
        };

        let out = match runner.run(&inv) {
            Ok(out) => out,
            Err(GitError::SpawnFailed { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound && !path_ref.exists() =>
            {
                return Err(GitError::NotAGitRepo(path_ref.to_path_buf()));
            }
            Err(err) => return Err(err),
        };

        if out.exit_code != Some(0) {
            let lower = out.stderr.to_ascii_lowercase();
            if out.exit_code == Some(128) || lower.contains("not a git repository") {
                return Err(GitError::NotAGitRepo(path_ref.to_path_buf()));
            }
            return Err(GitError::CommandFailed {
                cmd: out.command_display,
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            });
        }

        let lines: Vec<&str> = out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.len() < 3 {
            return Err(GitError::ParseError {
                what: "rev-parse open",
                detail: format!("expected 3 paths, got {}: {:?}", lines.len(), out.stdout),
            });
        }

        let toplevel = PathBuf::from(lines[0]);
        let same_dir = if path_ref == toplevel.as_path() {
            true
        } else if let (Ok(asked), Ok(found)) = (
            std::fs::canonicalize(path_ref),
            std::fs::canonicalize(&toplevel),
        ) {
            asked == found
        } else {
            false
        };
        if !same_dir {
            return Err(GitError::NotAGitRepo(path_ref.to_path_buf()));
        }

        Ok(Self {
            toplevel,
            git_dir: PathBuf::from(lines[1]),
            git_common_dir: PathBuf::from(lines[2]),
            runner,
        })
    }

    pub fn toplevel(&self) -> &Path {
        &self.toplevel
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub fn git_common_dir(&self) -> &Path {
        &self.git_common_dir
    }

    pub fn runner(&self) -> &R {
        &self.runner
    }

    /// Returns the path of another worktree (main or linked, distinct from `self.toplevel`)
    /// that currently has `branch` checked out, or `None` if no other worktree checks it out.
    pub fn other_worktree_for_branch(&self, branch: &str) -> Result<Option<PathBuf>, GitError> {
        if self.git_dir == self.git_common_dir && !self.git_common_dir.join("worktrees").exists() {
            return Ok(None);
        }

        let target_ref = format!("refs/heads/{branch}");
        let out = self.run_local_ok(
            GitCmd::new("worktree")
                .arg("list")
                .flag("--porcelain")
                .flag("-z"),
            None,
        )?;

        let mut current_wt: Option<PathBuf> = None;
        for token in out.stdout.split('\0') {
            if token.is_empty() {
                current_wt = None;
                continue;
            }
            if let Some(wt) = token.strip_prefix("worktree ") {
                current_wt = Some(PathBuf::from(wt));
            } else if let Some(b_ref) = token.strip_prefix("branch ")
                && (b_ref == target_ref || b_ref.eq_ignore_ascii_case(&target_ref))
                && let Some(wt) = &current_wt
                && !same_worktree_path(wt, &self.toplevel)
            {
                return Ok(Some(wt.clone()));
            }
        }

        if !same_worktree_path(&self.git_dir, &self.git_common_dir)
            && worktree_in_progress_branch_matches(&self.git_common_dir, branch, &target_ref)
        {
            let main_wt = self
                .git_common_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.git_common_dir.clone());
            if !same_worktree_path(&main_wt, &self.toplevel) {
                return Ok(Some(main_wt));
            }
        }
        let worktrees_dir = self.git_common_dir.join("worktrees");
        if let Ok(entries) = std::fs::read_dir(&worktrees_dir) {
            for entry in entries.flatten() {
                let wt_git_dir = entry.path();
                if !wt_git_dir.is_dir() || same_worktree_path(&wt_git_dir, &self.git_dir) {
                    continue;
                }
                if worktree_in_progress_branch_matches(&wt_git_dir, branch, &target_ref) {
                    let wt_path = std::fs::read_to_string(wt_git_dir.join("gitdir"))
                        .ok()
                        .and_then(|s| Path::new(s.trim()).parent().map(Path::to_path_buf))
                        .unwrap_or(wt_git_dir);
                    if !same_worktree_path(&wt_path, &self.toplevel) {
                        return Ok(Some(wt_path));
                    }
                }
            }
        }

        Ok(None)
    }

    pub(super) fn run_captured(
        &self,
        cmd: GitCmd,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<GitOutput, GitError> {
        self.run_captured_with_envs(cmd, Vec::new(), stdin, timeout)
    }

    pub(super) fn run_captured_with_envs(
        &self,
        cmd: GitCmd,
        envs: Vec<(OsString, OsString)>,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<GitOutput, GitError> {
        let inv = GitInvocation {
            cwd: self.toplevel.clone(),
            args: cmd.into_args(),
            envs,
            stdin,
            mode: ExecutionMode::Captured { timeout },
        };
        self.runner.run(&inv)
    }

    pub(super) fn run_interactive(&self, cmd: GitCmd) -> Result<GitOutput, GitError> {
        let inv = GitInvocation {
            cwd: self.toplevel.clone(),
            args: cmd.into_args(),
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Interactive,
        };
        self.runner.run(&inv)
    }

    pub(super) fn run_local_ok(
        &self,
        cmd: GitCmd,
        stdin: Option<Vec<u8>>,
    ) -> Result<GitOutput, GitError> {
        self.run_local_ok_with_envs(cmd, Vec::new(), stdin)
    }

    pub(super) fn run_local_ok_with_envs(
        &self,
        cmd: GitCmd,
        envs: Vec<(OsString, OsString)>,
        stdin: Option<Vec<u8>>,
    ) -> Result<GitOutput, GitError> {
        let out = self.run_captured_with_envs(cmd, envs, stdin, DEFAULT_LOCAL_TIMEOUT)?;
        if out.exit_code == Some(0) {
            Ok(out)
        } else {
            Err(GitError::CommandFailed {
                cmd: out.command_display,
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::FakeGitRunner;

    #[test]
    fn check_git_version_accepts_2_38_and_rejects_2_37() {
        let ok_runner = FakeGitRunner::new();
        ok_runner.push_ok("git version 2.38.0 (Apple Git-140)\n");
        let ver = check_git_version(&ok_runner).expect("2.38.0 accepted");
        assert_eq!(ver, "2.38.0 (Apple Git-140)");

        let old_runner = FakeGitRunner::new();
        old_runner.push_ok("git version 2.37.9\n");
        let err = check_git_version(&old_runner).expect_err("2.37.9 rejected");
        assert!(matches!(err, GitError::UnsupportedGitVersion { .. }));
    }

    #[test]
    fn git_repo_opens_directly_with_borrowed_runner_reference() {
        let fake = FakeGitRunner::new();
        fake.push_ok("/virtual/repo\n/virtual/repo/.git\n/virtual/repo/.git\n");
        let repo: GitRepo<&FakeGitRunner> =
            GitRepo::open("/virtual/repo", &fake).expect("open with &FakeGitRunner");
        assert_eq!(repo.toplevel(), Path::new("/virtual/repo"));
        assert_eq!(fake.invocations().len(), 1);
    }
}
