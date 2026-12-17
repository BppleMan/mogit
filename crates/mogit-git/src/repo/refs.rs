use super::{DryRunOdb, GitRepo, odb_envs, reject_leading_dash};
use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::{Oid, RefRelation};
use crate::parse::parse_rev_list_left_right_count;
use crate::runner::{
    DEFAULT_LOCAL_TIMEOUT, GitRunner, is_force_interrupted, with_interrupt_cleanup,
};

impl<R: GitRunner> GitRepo<R> {
    pub fn resolve_commit(&self, reference: &str) -> Result<Oid, GitError> {
        self.resolve_commit_with_odb(reference, None)
    }

    pub(super) fn resolve_commit_with_odb(
        &self,
        reference: &str,
        odb: Option<&DryRunOdb>,
    ) -> Result<Oid, GitError> {
        let spec = format!("{reference}^{{commit}}");
        let out = self.run_captured_with_envs(
            GitCmd::new("rev-parse").flag("--verify").arg(spec),
            odb_envs(odb),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code != Some(0) {
            return Err(GitError::RefNotFound {
                repo: self.toplevel.clone(),
                reference: reference.to_string(),
            });
        }
        Oid::parse(out.stdout.trim())
    }

    pub(super) fn resolve_tree_with_odb(
        &self,
        reference: &str,
        odb: Option<&DryRunOdb>,
    ) -> Result<Oid, GitError> {
        let spec = format!("{reference}^{{tree}}");
        let out = self.run_captured_with_envs(
            GitCmd::new("rev-parse").flag("--verify").arg(spec),
            odb_envs(odb),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code != Some(0) {
            return Err(GitError::RefNotFound {
                repo: self.toplevel.clone(),
                reference: reference.to_string(),
            });
        }
        Oid::parse(out.stdout.trim())
    }

    pub fn symbolic_head_branch(&self) -> Result<Option<String>, GitError> {
        let out = self.run_captured(
            GitCmd::new("symbolic-ref").flag("-q").arg("HEAD"),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        match out.exit_code {
            Some(0) => {
                let raw = out.stdout.trim();
                let branch = raw.strip_prefix("refs/heads/").unwrap_or(raw);
                Ok(Some(branch.to_string()))
            }
            Some(1) => Ok(None),
            _ => Err(GitError::CommandFailed {
                cmd: out.command_display,
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            }),
        }
    }

    /// Resolves `HEAD` directly from `.git/HEAD` (loose ref or `packed-refs`) without spawning a
    /// subprocess, falling back to `git rev-parse` under `with_interrupt_cleanup` when not force-
    /// interrupted.
    pub fn read_head_oid_direct(&self) -> Option<Oid> {
        if let Some(oid) = self.read_head_oid_from_fs() {
            return Some(oid);
        }
        if !is_force_interrupted() {
            return with_interrupt_cleanup(|| self.resolve_commit("HEAD").ok());
        }
        None
    }

    fn read_head_oid_from_fs(&self) -> Option<Oid> {
        let head_raw = std::fs::read_to_string(self.git_dir.join("HEAD")).ok()?;
        let head = head_raw.trim();
        if let Some(ref_name) = head.strip_prefix("ref:") {
            let ref_name = ref_name.trim();
            if ref_name.is_empty() {
                return None;
            }
            for base in [&self.git_dir, &self.git_common_dir] {
                let ref_path = base.join(ref_name);
                if let Ok(val) = std::fs::read_to_string(&ref_path)
                    && let Ok(oid) = Oid::parse(val.trim())
                {
                    return Some(oid);
                }
            }
            let packed_path = self.git_common_dir.join("packed-refs");
            if let Ok(packed) = std::fs::read_to_string(&packed_path) {
                for line in packed.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
                        continue;
                    }
                    if let Some((oid_str, name)) = trimmed.split_once(' ')
                        && name.trim() == ref_name
                        && let Ok(oid) = Oid::parse(oid_str.trim())
                    {
                        return Some(oid);
                    }
                }
            }
            None
        } else {
            Oid::parse(head).ok()
        }
    }

    pub fn compare_refs(&self, source: &str, target: &str) -> Result<RefRelation, GitError> {
        self.compare_refs_with_odb(source, target, None)
    }

    pub fn compare_refs_with_odb(
        &self,
        source: &str,
        target: &str,
        odb: Option<&DryRunOdb>,
    ) -> Result<RefRelation, GitError> {
        let source_oid = self.resolve_commit_with_odb(source, odb)?;
        let target_oid = self.resolve_commit_with_odb(target, odb)?;

        if source_oid == target_oid {
            return Ok(RefRelation::Same { oid: source_oid });
        }

        let mb_out = self.run_captured_with_envs(
            GitCmd::new("merge-base")
                .flag("--all")
                .arg(source_oid.as_str())
                .arg(target_oid.as_str()),
            odb_envs(odb),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;

        let merge_bases = match mb_out.exit_code {
            Some(0) => mb_out
                .stdout
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(Oid::parse)
                .collect::<Result<Vec<_>, _>>()?,
            Some(1) => {
                return Ok(RefRelation::Unrelated {
                    source_oid,
                    target_oid,
                });
            }
            _ => {
                return Err(GitError::CommandFailed {
                    cmd: mb_out.command_display,
                    exit_code: mb_out.exit_code,
                    stdout: mb_out.stdout,
                    stderr: mb_out.stderr,
                });
            }
        };

        let range = format!("{source_oid}...{target_oid}");
        let count_out = self.run_local_ok_with_envs(
            GitCmd::new("rev-list")
                .flag("--left-right")
                .flag("--count")
                .arg(range),
            odb_envs(odb),
            None,
        )?;
        let (source_ahead, target_ahead) = parse_rev_list_left_right_count(&count_out.stdout)?;

        if source_ahead == 0 {
            Ok(RefRelation::AlreadyMerged {
                behind: target_ahead,
                merge_bases,
            })
        } else if target_ahead == 0 {
            Ok(RefRelation::FastForwardable {
                ahead: source_ahead,
            })
        } else {
            Ok(RefRelation::Diverged {
                ahead: source_ahead,
                behind: target_ahead,
                merge_bases,
            })
        }
    }

    pub fn update_branch_ref(
        &self,
        branch: &str,
        new_oid: &Oid,
        expected_old_oid: Option<&Oid>,
        reflog_msg: &str,
    ) -> Result<(), GitError> {
        let reference = format!("refs/heads/{branch}");
        let mut cmd = GitCmd::new("update-ref")
            .option("-m", reflog_msg)
            .arg(&reference)
            .arg(new_oid.as_str());
        if let Some(old) = expected_old_oid {
            cmd = cmd.arg(old.as_str());
        }

        let out = self.run_captured(cmd, None, DEFAULT_LOCAL_TIMEOUT)?;
        if out.exit_code == Some(0) {
            Ok(())
        } else {
            Err(GitError::RefUpdateConflict {
                repo: self.toplevel.clone(),
                reference,
                stderr: out.stderr,
            })
        }
    }

    pub fn fast_forward_local_branch(
        &self,
        branch: &str,
        target_oid: &Oid,
        current_branch: Option<&str>,
    ) -> Result<(), GitError> {
        if current_branch == Some(branch) {
            let out = self.run_captured(
                GitCmd::new("merge")
                    .flag("--ff-only")
                    .arg(target_oid.as_str()),
                None,
                DEFAULT_LOCAL_TIMEOUT,
            )?;
            if out.exit_code == Some(0) {
                return Ok(());
            }
            if out
                .stderr
                .to_ascii_lowercase()
                .contains("not possible to fast-forward")
            {
                return Err(GitError::NonFastForward {
                    repo: self.toplevel.clone(),
                    remote: String::new(),
                    branch: branch.to_string(),
                });
            }
            return Err(GitError::CommandFailed {
                cmd: out.command_display,
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            });
        }

        if current_branch.is_some_and(|cur| cur != branch && cur.eq_ignore_ascii_case(branch)) {
            return Err(GitError::TargetBranchCheckedOut {
                repo: self.toplevel.clone(),
                branch: branch.to_string(),
            });
        }
        if let Some(other_wt) = self.other_worktree_for_branch(branch)? {
            return Err(GitError::TargetBranchCheckedOut {
                repo: other_wt,
                branch: branch.to_string(),
            });
        }

        let local_ref = format!("refs/heads/{branch}");
        let local_oid = self.resolve_commit(&local_ref)?;
        if &local_oid == target_oid {
            return Ok(());
        }

        if !self.is_ancestor(&local_oid, target_oid)? {
            return Err(GitError::NonFastForward {
                repo: self.toplevel.clone(),
                remote: String::new(),
                branch: branch.to_string(),
            });
        }

        let msg = format!("mogit: fast-forward {branch} to {}", target_oid.short());
        self.update_branch_ref(branch, target_oid, Some(&local_oid), &msg)
    }

    pub fn switch(&self, branch: &str) -> Result<(), GitError> {
        reject_leading_dash("branch", branch)?;
        let out = self.run_captured(
            GitCmd::new("switch").end_of_options().arg(branch),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            return Ok(());
        }

        let lower = out.stderr.to_ascii_lowercase();
        if lower.contains("invalid reference") || lower.contains("did not match any") {
            return Err(GitError::RefNotFound {
                repo: self.toplevel.clone(),
                reference: branch.to_string(),
            });
        }
        if lower.contains("would be overwritten by checkout")
            || lower.contains("local changes to the following files")
        {
            let files = self.status().map(|st| st.dirty_files).unwrap_or_default();
            return Err(GitError::DirtyWorktree {
                repo: self.toplevel.clone(),
                files,
            });
        }

        Err(GitError::CommandFailed {
            cmd: out.command_display,
            exit_code: out.exit_code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    pub fn create_branch(&self, branch: &str, start_point: Option<&str>) -> Result<(), GitError> {
        reject_leading_dash("branch", branch)?;
        if let Some(start) = start_point {
            reject_leading_dash("start_point", start)?;
        }
        let mut cmd = GitCmd::new("branch").end_of_options().arg(branch);
        if let Some(start) = start_point {
            cmd = cmd.arg(start);
        }
        self.run_local_ok(cmd, None)?;
        Ok(())
    }

    pub fn list_local_branches(&self) -> Result<Vec<String>, GitError> {
        let out = self.run_local_ok(
            GitCmd::new("for-each-ref")
                .flag("--format=%(refname:lstrip=2)")
                .arg("refs/heads"),
            None,
        )?;
        Ok(out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    pub fn rename_branch(&self, old: &str, new: &str) -> Result<(), GitError> {
        reject_leading_dash("branch", old)?;
        reject_leading_dash("branch", new)?;
        self.run_local_ok(
            GitCmd::new("branch")
                .flag("-m")
                .end_of_options()
                .arg(old)
                .arg(new),
            None,
        )?;
        Ok(())
    }

    pub fn is_ancestor(&self, ancestor: &Oid, descendant: &Oid) -> Result<bool, GitError> {
        let out = self.run_captured(
            GitCmd::new("merge-base")
                .flag("--is-ancestor")
                .arg(ancestor.as_str())
                .arg(descendant.as_str()),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        match out.exit_code {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitError::CommandFailed {
                cmd: out.command_display,
                exit_code: out.exit_code,
                stdout: out.stdout,
                stderr: out.stderr,
            }),
        }
    }

    pub fn rev_list_count_between(&self, from_ref: &str, to_ref: &str) -> Result<usize, GitError> {
        let range = format!("{from_ref}..{to_ref}");
        let out = self.run_local_ok(GitCmd::new("rev-list").flag("--count").arg(range), None)?;
        out.stdout
            .trim()
            .parse::<usize>()
            .map_err(|err| GitError::ParseError {
                what: "rev-list --count",
                detail: format!("invalid count `{}`: {err}", out.stdout.trim()),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::test_support::open_fake_repo;
    use crate::runner::FakeGitRunner;

    #[test]
    fn compare_refs_handles_all_five_relations_via_fake_runner() {
        let s = "1111111111111111111111111111111111111111";
        let t = "2222222222222222222222222222222222222222";
        let b = "3333333333333333333333333333333333333333";

        let repo = open_fake_repo(FakeGitRunner::new());
        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{s}\n"));
        assert_eq!(
            repo.compare_refs("a", "b").expect("same"),
            RefRelation::Same {
                oid: Oid::parse(s).expect("oid")
            }
        );

        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{t}\n"));
        repo.runner().push_exit(1, "", "");
        assert_eq!(
            repo.compare_refs("orphan", "main").expect("unrelated"),
            RefRelation::Unrelated {
                source_oid: Oid::parse(s).expect("oid"),
                target_oid: Oid::parse(t).expect("oid"),
            }
        );

        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{t}\n"));
        repo.runner().push_ok(format!("{b}\n"));
        repo.runner().push_ok("0\t3\n");
        assert_eq!(
            repo.compare_refs("feat", "main").expect("merged"),
            RefRelation::AlreadyMerged {
                behind: 3,
                merge_bases: vec![Oid::parse(b).expect("oid")],
            }
        );

        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{t}\n"));
        repo.runner().push_ok(format!("{b}\n"));
        repo.runner().push_ok("4\t0\n");
        assert_eq!(
            repo.compare_refs("feat", "main").expect("ff"),
            RefRelation::FastForwardable { ahead: 4 }
        );

        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{t}\n"));
        repo.runner().push_ok(format!("{b}\n"));
        repo.runner().push_ok("2\t5\n");
        assert_eq!(
            repo.compare_refs("feat", "main").expect("diverged"),
            RefRelation::Diverged {
                ahead: 2,
                behind: 5,
                merge_bases: vec![Oid::parse(b).expect("oid")],
            }
        );
    }
}
