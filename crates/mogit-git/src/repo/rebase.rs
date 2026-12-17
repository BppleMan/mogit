use super::GitRepo;
use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::{InProgressOp, Oid};
use crate::runner::{DEFAULT_LOCAL_TIMEOUT, GitOutput, GitRunner};
use std::collections::HashSet;

impl<R: GitRunner> GitRepo<R> {
    pub fn rebase(&self, onto: &str, rebase_merges: bool) -> Result<GitOutput, GitError> {
        let out = self.run_captured(
            GitCmd::new("rebase")
                .flag("--no-update-refs")
                .flag_if(rebase_merges, "--rebase-merges")
                .arg(onto),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            return Ok(out);
        }

        if let Ok(st) = self.status()
            && (!st.unmerged_files.is_empty() || st.in_progress == Some(InProgressOp::Rebasing))
        {
            return Err(GitError::RebaseConflict {
                repo: self.toplevel.clone(),
                files: st.unmerged_files,
            });
        }

        Err(GitError::CommandFailed {
            cmd: out.command_display,
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    pub fn rebase_continue(&self) -> Result<GitOutput, GitError> {
        let out = self.run_captured(
            GitCmd::new("rebase").flag("--continue"),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            return Ok(out);
        }

        if let Ok(st) = self.status()
            && (!st.unmerged_files.is_empty() || st.in_progress == Some(InProgressOp::Rebasing))
        {
            return Err(GitError::RebaseConflict {
                repo: self.toplevel.clone(),
                files: st.unmerged_files,
            });
        }

        Err(GitError::CommandFailed {
            cmd: out.command_display,
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    pub fn rebase_abort(&self) -> Result<(), GitError> {
        self.run_local_ok(GitCmd::new("rebase").flag("--abort"), None)?;
        Ok(())
    }

    /// Reads `(head_name, orig_head, onto)` from `.git/rebase-merge` or `.git/rebase-apply` when
    /// a rebase is in progress.
    pub fn rebase_state_identity(&self) -> Option<(Option<String>, Option<Oid>, Option<Oid>)> {
        let dir = if self.git_dir.join("rebase-merge").is_dir() {
            self.git_dir.join("rebase-merge")
        } else if self.git_dir.join("rebase-apply").is_dir() {
            self.git_dir.join("rebase-apply")
        } else {
            return None;
        };
        let head_name = std::fs::read_to_string(dir.join("head-name"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let orig_head = std::fs::read_to_string(dir.join("orig-head"))
            .ok()
            .and_then(|s| Oid::parse(s.trim()).ok());
        let onto = std::fs::read_to_string(dir.join("onto"))
            .ok()
            .and_then(|s| Oid::parse(s.trim()).ok());
        Some((head_name, orig_head, onto))
    }

    /// Returns `true` if any commit reachable from `remote_ref` but not from
    /// `refs/heads/<local_branch>` was previously reachable in `refs/heads/<local_branch>`'s
    /// local reflog — indicating the user locally rewrote history (`amend`/`rebase`/`reset`)
    /// rather than a colleague pushing brand-new commits.
    pub fn remote_has_locally_rewritten_commits(
        &self,
        local_branch: &str,
        remote_ref: &str,
    ) -> Result<bool, GitError> {
        let local_ref = format!("refs/heads/{local_branch}");
        let remote_only_out = self.run_local_ok(
            GitCmd::new("rev-list").arg(format!("{local_ref}..{remote_ref}")),
            None,
        )?;
        let remote_only: HashSet<&str> = remote_only_out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if remote_only.is_empty() {
            return Ok(false);
        }

        let reflog_out = self.run_local_ok(
            GitCmd::new("log")
                .flag("-g")
                .flag("--no-show-signature")
                .flag("--format=%H")
                .arg(&local_ref),
            None,
        )?;
        let mut seen = HashSet::new();
        let mut reflog_tips: Vec<String> = Vec::new();
        for line in reflog_out.stdout.lines() {
            let oid = line.trim();
            if oid.is_empty() || !seen.insert(oid.to_string()) {
                continue;
            }
            if remote_only.contains(oid) {
                return Ok(true);
            }
            reflog_tips.push(oid.to_string());
        }
        if reflog_tips.is_empty() {
            return Err(GitError::CommandFailed {
                cmd: "git log -g".to_string(),
                exit_code: Some(1),
                stdout: String::new(),
                stderr: format!(
                    "reflog for `{local_ref}` is empty or disabled; refusing automatic rebase without rewrite history"
                ),
            });
        }

        let mut stdin_buf = String::new();
        for tip in &reflog_tips {
            stdin_buf.push_str(tip);
            stdin_buf.push('\n');
        }
        stdin_buf.push('^');
        stdin_buf.push_str(&local_ref);
        stdin_buf.push('\n');

        let reachable_out = self.run_local_ok(
            GitCmd::new("rev-list")
                .flag("--ignore-missing")
                .flag("--stdin"),
            Some(stdin_buf.into_bytes()),
        )?;
        Ok(reachable_out
            .stdout
            .lines()
            .map(str::trim)
            .any(|oid| remote_only.contains(oid)))
    }

    /// Reads the latest reflog entry `(oid, reflog_subject)` for `refs/heads/<branch>`.
    pub fn latest_branch_reflog(&self, branch: &str) -> Result<Option<(Oid, String)>, GitError> {
        let local_ref = format!("refs/heads/{branch}");
        let out = self.run_local_ok(
            GitCmd::new("log")
                .flag("-g")
                .flag("--no-show-signature")
                .option("-n", "1")
                .flag("--format=%H%x09%gs")
                .arg(&local_ref),
            None,
        )?;
        let Some(line) = out.stdout.lines().next().map(str::trim) else {
            return Ok(None);
        };
        if line.is_empty() {
            return Ok(None);
        }
        let Some((oid_str, subject)) = line.split_once('\t') else {
            return Ok(None);
        };
        let oid = Oid::parse(oid_str.trim())?;
        Ok(Some((oid, subject.trim().to_string())))
    }

    /// Returns `(author_email, author_timestamp)` for every non-merge commit in `range`.
    pub fn commit_author_keys_in_range(
        &self,
        range: &str,
    ) -> Result<Vec<(String, String)>, GitError> {
        let out = self.run_local_ok(
            GitCmd::new("log")
                .flag("--no-merges")
                .flag("--no-show-signature")
                .flag("--format=%ae%x09%at")
                .arg(range),
            None,
        )?;
        let mut keys = Vec::new();
        for line in out.stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((email, ts)) = trimmed.split_once('\t') {
                keys.push((email.to_string(), ts.to_string()));
            }
        }
        Ok(keys)
    }
}
