use super::{DryRunOdb, GitRepo, odb_envs, reject_leading_dash};
use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::{DiffStat, Oid, PushOpts};
use crate::parse::{classify_remote_error, extract_branch_from_refspec};
use crate::runner::{DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, GitOutput, GitRunner};
use std::collections::{BTreeMap, HashSet};

impl<R: GitRunner> GitRepo<R> {
    pub fn list_remotes(&self) -> Result<Vec<String>, GitError> {
        let out = self.run_local_ok(GitCmd::new("remote"), None)?;
        Ok(out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    pub fn upstream_branch(&self, branch: &str) -> Result<Option<String>, GitError> {
        let spec = format!("{branch}@{{upstream}}");
        let out = self.run_captured(
            GitCmd::new("rev-parse")
                .flag("--abbrev-ref")
                .flag("--symbolic-full-name")
                .arg(spec),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            let trimmed = out.stdout.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        } else {
            Ok(None)
        }
    }

    pub fn set_branch_upstream(&self, branch: &str, upstream: &str) -> Result<(), GitError> {
        reject_leading_dash("branch", branch)?;
        reject_leading_dash("upstream", upstream)?;
        self.run_local_ok(
            GitCmd::new("branch")
                .option("--set-upstream-to", upstream)
                .end_of_options()
                .arg(branch),
            None,
        )?;
        Ok(())
    }

    pub fn fetch_remote(&self, remote: &str, prune: bool) -> Result<GitOutput, GitError> {
        reject_leading_dash("remote", remote)?;
        let out = self.run_captured(
            GitCmd::new("fetch")
                .flag_if(prune, "--prune")
                .end_of_options()
                .arg(remote),
            None,
            DEFAULT_NETWORK_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            Ok(out)
        } else {
            Err(classify_remote_error(
                out,
                &self.toplevel,
                remote,
                None,
                false,
            ))
        }
    }

    fn remote_urls(&self, remote: &str, push: bool) -> Result<Vec<String>, GitError> {
        reject_leading_dash("remote", remote)?;
        let out = self.run_captured(
            GitCmd::new("remote")
                .arg("get-url")
                .flag_if(push, "--push")
                .flag("--all")
                .end_of_options()
                .arg(remote),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code != Some(0) {
            return Err(GitError::CommandFailed {
                cmd: out.command_display,
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            });
        }
        Ok(out
            .stdout
            .lines()
            .map(|l| l.trim_end_matches('\r'))
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    pub fn remote_push_urls(&self, remote: &str) -> Result<Vec<String>, GitError> {
        self.remote_urls(remote, true)
    }

    pub fn remote_fetch_urls(&self, remote: &str) -> Result<Vec<String>, GitError> {
        self.remote_urls(remote, false)
    }

    pub fn ls_remote_resolved_url(&self, remote_or_url: &str) -> Result<String, GitError> {
        reject_leading_dash("remote", remote_or_url)?;
        let out = self.run_local_ok(
            GitCmd::new("ls-remote")
                .flag("--get-url")
                .end_of_options()
                .arg(remote_or_url),
            None,
        )?;
        let line = out
            .stdout
            .lines()
            .next()
            .map(|l| l.trim_end_matches('\r'))
            .unwrap_or("");
        Ok(line.to_string())
    }

    pub fn ls_remote_heads(&self, remote: &str) -> Result<BTreeMap<String, Oid>, GitError> {
        reject_leading_dash("remote", remote)?;
        let out = self.run_captured(
            GitCmd::new("ls-remote")
                .flag("--heads")
                .end_of_options()
                .arg(remote),
            None,
            DEFAULT_NETWORK_TIMEOUT,
        )?;
        if out.exit_code != Some(0) {
            return Err(classify_remote_error(
                out,
                &self.toplevel,
                remote,
                None,
                false,
            ));
        }
        let mut heads = BTreeMap::new();
        for line in out.stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((oid_str, ref_name)) = trimmed.split_once('\t') else {
                continue;
            };
            if let Some(branch) = ref_name.trim().strip_prefix("refs/heads/")
                && !branch.is_empty()
            {
                let oid = Oid::parse(oid_str.trim())?;
                heads.insert(branch.to_string(), oid);
            }
        }
        Ok(heads)
    }

    pub fn ls_remote_head(&self, remote: &str, branch: &str) -> Result<Option<Oid>, GitError> {
        reject_leading_dash("remote", remote)?;
        reject_leading_dash("branch", branch)?;
        let ref_name = format!("refs/heads/{branch}");
        let out = self.run_captured(
            GitCmd::new("ls-remote")
                .flag("--heads")
                .end_of_options()
                .arg(remote)
                .arg(&ref_name),
            None,
            DEFAULT_NETWORK_TIMEOUT,
        )?;
        if out.exit_code != Some(0) {
            return Err(classify_remote_error(
                out,
                &self.toplevel,
                remote,
                Some(branch),
                false,
            ));
        }
        let trimmed = out.stdout.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let Some(first_tok) = trimmed.split_whitespace().next() else {
            return Ok(None);
        };
        Oid::parse(first_tok).map(Some)
    }

    pub fn push(&self, opts: PushOpts) -> Result<GitOutput, GitError> {
        reject_leading_dash("remote", &opts.remote)?;
        reject_leading_dash("refspec", &opts.refspec)?;
        let out = self.run_captured(
            GitCmd::new("push")
                .flag_if(opts.set_upstream, "--set-upstream")
                .flag_if(opts.dry_run, "--dry-run")
                .flag_if(opts.force_with_lease, "--force-with-lease")
                .end_of_options()
                .arg(&opts.remote)
                .arg(&opts.refspec),
            None,
            DEFAULT_NETWORK_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            Ok(out)
        } else {
            let branch = extract_branch_from_refspec(&opts.refspec);
            Err(classify_remote_error(
                out,
                &self.toplevel,
                &opts.remote,
                Some(&branch),
                true,
            ))
        }
    }

    pub fn delete_remote_branch(&self, remote: &str, branch: &str) -> Result<(), GitError> {
        reject_leading_dash("remote", remote)?;
        reject_leading_dash("branch", branch)?;
        let out = self.run_captured(
            GitCmd::new("push")
                .flag("--delete")
                .end_of_options()
                .arg(remote)
                .arg(branch),
            None,
            DEFAULT_NETWORK_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            Ok(())
        } else {
            Err(classify_remote_error(
                out,
                &self.toplevel,
                remote,
                Some(branch),
                false,
            ))
        }
    }

    pub fn delete_remote_branch_with_lease(
        &self,
        remote: &str,
        branch: &str,
        expected_oid: &Oid,
    ) -> Result<GitOutput, GitError> {
        reject_leading_dash("remote", remote)?;
        reject_leading_dash("branch", branch)?;
        let lease = format!("--force-with-lease=refs/heads/{branch}:{expected_oid}");
        let refspec = format!(":refs/heads/{branch}");
        let out = self.run_captured(
            GitCmd::new("push")
                .arg(lease)
                .end_of_options()
                .arg(remote)
                .arg(refspec),
            None,
            DEFAULT_NETWORK_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            Ok(out)
        } else {
            Err(classify_remote_error(
                out,
                &self.toplevel,
                remote,
                Some(branch),
                true,
            ))
        }
    }

    fn unpushed_stats_from_rev_list(
        &self,
        cmd: GitCmd,
        tip: &Oid,
        odb: Option<&DryRunOdb>,
    ) -> Result<(usize, DiffStat, Vec<String>), GitError> {
        let out = self.run_local_ok_with_envs(cmd, odb_envs(odb), None)?;
        let mut count = 0usize;
        let mut boundary: Option<Oid> = None;
        for line in out.stdout.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('-') {
                if boundary.is_none()
                    && let Ok(oid) = Oid::parse(rest.trim())
                {
                    boundary = Some(oid);
                }
            } else {
                count += 1;
            }
        }

        let (stat, files) = if let Some(base_oid) = boundary {
            self.diff_numstat_between_with_odb(&base_oid, tip, odb)?
        } else {
            let empty_tree_out = self.run_local_ok_with_envs(
                GitCmd::new("hash-object")
                    .option("-t", "tree")
                    .flag("--stdin"),
                odb_envs(odb),
                Some(Vec::new()),
            )?;
            let empty_tree = Oid::parse(empty_tree_out.stdout.trim())?;
            self.diff_numstat_between_with_odb(&empty_tree, tip, odb)?
        };
        Ok((count.max(1), stat, files))
    }

    /// Counts unpushed commits on `tip` that are not reachable from any commit in `remote_oids`,
    /// and computes `(commit_count, diff_stat, changed_files)` against either the nearest remote
    /// boundary commit or Git's empty tree when no remote commits exist locally (or in `odb`).
    pub fn unpushed_ahead_stats_against_oids(
        &self,
        tip: &Oid,
        remote_oids: &[Oid],
        odb: Option<&DryRunOdb>,
    ) -> Result<(usize, DiffStat, Vec<String>), GitError> {
        let mut seen = HashSet::new();
        let existing_remote_oids: Vec<&Oid> = remote_oids
            .iter()
            .filter(|oid| seen.insert(*oid) && self.commit_exists_with_odb(oid, odb))
            .collect();

        let cmd = if existing_remote_oids.is_empty() {
            GitCmd::new("rev-list").arg(tip.as_str())
        } else {
            let mut cmd = GitCmd::new("rev-list")
                .flag("--boundary")
                .arg(tip.as_str())
                .flag("--not");
            for oid in existing_remote_oids {
                cmd = cmd.arg(oid.as_str());
            }
            cmd
        };
        self.unpushed_stats_from_rev_list(cmd, tip, odb)
    }

    /// Counts unpushed commits on `tip` that are not reachable from any ref under `remotes/<remote>`,
    /// and computes `(commit_count, diff_stat, changed_files)` against either the nearest remote
    /// boundary commit or Git's empty tree when the remote has no commits.
    pub fn unpushed_remote_ahead_stats(
        &self,
        remote: &str,
        tip: &Oid,
    ) -> Result<(usize, DiffStat, Vec<String>), GitError> {
        let cmd = GitCmd::new("rev-list")
            .flag("--boundary")
            .arg(tip.as_str())
            .flag("--not")
            .flag(format!("--remotes={remote}"));
        self.unpushed_stats_from_rev_list(cmd, tip, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::test_support::open_fake_repo;
    use crate::runner::FakeGitRunner;

    #[test]
    fn push_maps_non_fast_forward_error() {
        let repo = open_fake_repo(FakeGitRunner::new());
        repo.runner().push_exit(
            1,
            "",
            "To file:///tmp/bare.git\n ! [rejected] prod -> prod (non-fast-forward)\n",
        );

        let err = repo
            .push(PushOpts {
                remote: "origin".to_string(),
                refspec: "prod:prod".to_string(),
                set_upstream: false,
                dry_run: false,
                force_with_lease: false,
            })
            .expect_err("non-ff error");

        assert!(matches!(
            err,
            GitError::NonFastForward { remote, branch, .. }
            if remote == "origin" && branch == "prod"
        ));
    }

    #[test]
    fn ls_remote_heads_parses_branches_and_classifies_remote_errors() {
        let oid_a = "1111111111111111111111111111111111111111";
        let oid_b = "2222222222222222222222222222222222222222";
        let repo = open_fake_repo(FakeGitRunner::new());
        repo.runner().push_ok(format!(
            "{oid_a}\trefs/heads/main\n{oid_b}\trefs/heads/release/v1\n"
        ));

        let heads = repo.ls_remote_heads("origin").expect("ls_remote_heads");
        assert_eq!(heads.len(), 2);
        assert_eq!(heads.get("main").map(Oid::as_str), Some(oid_a));
        assert_eq!(heads.get("release/v1").map(Oid::as_str), Some(oid_b));

        repo.runner().push_exit(
            128,
            "",
            "fatal: unable to access 'https://example.invalid/repo.git/': Could not resolve host: example.invalid\n",
        );
        let err = repo
            .ls_remote_heads("origin")
            .expect_err("network error expected");
        assert!(matches!(err, GitError::NetworkError { .. }));
    }
}
