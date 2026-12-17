use super::{DryRunOdb, GitRepo, odb_envs};
use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::{MergeCommitOutcome, MergeOpts, MergePreview, NoWorktreeMergeOpts, Oid};
use crate::parse::{MergeTreeRaw, parse_merge_tree_preview, parse_merge_tree_raw};
use crate::runner::{DEFAULT_LOCAL_TIMEOUT, GitOutput, GitRunner};

impl<R: GitRunner> GitRepo<R> {
    pub fn preview_merge(&self, target: &str, source: &str) -> Result<MergePreview, GitError> {
        self.preview_merge_with_odb(target, source, None)
    }

    pub fn preview_merge_with_odb(
        &self,
        target: &str,
        source: &str,
        odb: Option<&DryRunOdb>,
    ) -> Result<MergePreview, GitError> {
        let owned_odb: Option<DryRunOdb> = if odb.is_none() && self.git_common_dir.exists() {
            Some(self.open_dry_run_odb()?)
        } else {
            None
        };
        let active_odb = odb.or(owned_odb.as_ref());
        let target_tree_oid = self.resolve_tree_with_odb(target, active_odb)?;

        let out = self.run_captured_with_envs(
            GitCmd::new("merge-tree")
                .flag("--write-tree")
                .flag("--name-only")
                .flag("--no-messages")
                .flag("-z")
                .arg(target)
                .arg(source),
            odb_envs(active_odb),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        match out.exit_code {
            Some(0) | Some(1) => {
                parse_merge_tree_preview(out.exit_code, &out.stdout, &target_tree_oid)
            }
            _ => {
                if out
                    .stderr
                    .to_ascii_lowercase()
                    .contains("not a valid object name")
                {
                    return Err(GitError::RefNotFound {
                        repo: self.toplevel.clone(),
                        reference: source.to_string(),
                    });
                }
                Err(GitError::CommandFailed {
                    cmd: out.command_display,
                    exit_code: out.exit_code,
                    stdout: out.stdout,
                    stderr: out.stderr,
                })
            }
        }
    }

    pub fn merge_no_worktree(
        &self,
        opts: NoWorktreeMergeOpts,
    ) -> Result<MergeCommitOutcome, GitError> {
        if let Some(cur) = self.symbolic_head_branch()?
            && (cur == opts.target_branch || cur.eq_ignore_ascii_case(&opts.target_branch))
        {
            return Err(GitError::TargetBranchCheckedOut {
                repo: self.toplevel.clone(),
                branch: opts.target_branch,
            });
        }
        if let Some(other_wt) = self.other_worktree_for_branch(&opts.target_branch)? {
            return Err(GitError::TargetBranchCheckedOut {
                repo: other_wt,
                branch: opts.target_branch,
            });
        }

        let target_ref = format!("refs/heads/{}", opts.target_branch);
        let target_oid = self.resolve_commit(&target_ref)?;
        let source_oid = self.resolve_commit(&opts.source_ref)?;

        let mt_out = self.run_captured(
            GitCmd::new("merge-tree")
                .flag("--write-tree")
                .flag("--name-only")
                .flag("--no-messages")
                .flag("-z")
                .arg(target_oid.as_str())
                .arg(source_oid.as_str()),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;

        let tree_oid = match mt_out.exit_code {
            Some(0) | Some(1) => match parse_merge_tree_raw(mt_out.exit_code, &mt_out.stdout)? {
                MergeTreeRaw::Clean { tree_oid } => tree_oid,
                MergeTreeRaw::Conflict { files } => {
                    return Err(GitError::MergeConflict {
                        repo: self.toplevel.clone(),
                        files,
                    });
                }
            },
            _ => {
                return Err(GitError::CommandFailed {
                    cmd: mt_out.command_display,
                    exit_code: mt_out.exit_code,
                    stdout: mt_out.stdout,
                    stderr: mt_out.stderr,
                });
            }
        };

        let commit_out = self.run_local_ok(
            GitCmd::new("commit-tree")
                .arg(tree_oid.as_str())
                .option("-p", target_oid.as_str())
                .option("-p", source_oid.as_str())
                .flag_if(opts.sign, "-S")
                .option("-F", "-"),
            Some(opts.message.as_bytes().to_vec()),
        )?;
        let new_target_oid = Oid::parse(commit_out.stdout.trim())?;

        let reflog_msg = format!(
            "mogit: merge {} into {}",
            opts.source_ref, opts.target_branch
        );
        self.update_branch_ref(
            &opts.target_branch,
            &new_target_oid,
            Some(&target_oid),
            &reflog_msg,
        )?;

        let (diff_stat, changed_files) = self.diff_numstat_between(&target_oid, &new_target_oid)?;

        Ok(MergeCommitOutcome {
            prev_target_oid: target_oid.clone(),
            new_target_oid,
            tree_oid,
            parents: vec![target_oid, source_oid],
            diff_stat,
            changed_files,
        })
    }

    pub fn merge_worktree(&self, source: &str, opts: MergeOpts) -> Result<GitOutput, GitError> {
        let cmd = GitCmd::new("merge")
            .flag_if(opts.no_ff, "--no-ff")
            .flag_if(opts.no_commit, "--no-commit")
            .flag(if opts.edit { "--edit" } else { "--no-edit" })
            .option_if("-m", opts.message.as_deref())
            .arg(source);

        let out = if opts.edit {
            self.run_interactive(cmd)?
        } else {
            self.run_captured(cmd, None, DEFAULT_LOCAL_TIMEOUT)?
        };

        if out.exit_code == Some(0) {
            return Ok(out);
        }

        if let Ok(st) = self.status()
            && !st.unmerged_files.is_empty()
        {
            return Err(GitError::MergeConflict {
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

    pub fn merge_continue(&self, edit: bool) -> Result<GitOutput, GitError> {
        let cmd = GitCmd::new("merge").flag("--continue");
        let out = if edit {
            self.run_interactive(cmd)?
        } else {
            self.run_captured(cmd, None, DEFAULT_LOCAL_TIMEOUT)?
        };

        if out.exit_code == Some(0) {
            return Ok(out);
        }

        if let Ok(st) = self.status()
            && !st.unmerged_files.is_empty()
        {
            return Err(GitError::MergeConflict {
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

    pub fn merge_abort(&self) -> Result<(), GitError> {
        self.run_local_ok(GitCmd::new("merge").flag("--abort"), None)?;
        Ok(())
    }

    /// Reads the commit OID recorded in `.git/MERGE_HEAD` when a merge is in progress.
    pub fn merge_head_oid(&self) -> Option<Oid> {
        let raw = std::fs::read_to_string(self.git_dir.join("MERGE_HEAD")).ok()?;
        let first = raw.lines().next()?.trim();
        Oid::parse(first).ok()
    }

    /// Searches `prev_oid..tip_oid` for a unique 2-parent merge commit whose exact parents are
    /// `[prev_oid, source_oid]`. Returns `Ok(Some(oid))` only when exactly one such commit exists.
    pub fn find_direct_two_parent_merge(
        &self,
        prev_oid: &Oid,
        tip_oid: &Oid,
        source_oid: &Oid,
    ) -> Result<Option<Oid>, GitError> {
        let range = format!("{prev_oid}..{tip_oid}");
        let out = self.run_local_ok(
            GitCmd::new("rev-list")
                .flag("--parents")
                .flag("--merges")
                .arg(range),
            None,
        )?;
        let mut found: Option<Oid> = None;
        for line in out.stdout.lines() {
            let mut toks = line.split_whitespace();
            let Some(commit_str) = toks.next() else {
                continue;
            };
            let parents: Vec<&str> = toks.collect();
            if parents.len() == 2
                && parents[0] == prev_oid.as_str()
                && parents[1] == source_oid.as_str()
            {
                let oid = Oid::parse(commit_str)?;
                if found.is_some() {
                    return Ok(None);
                }
                found = Some(oid);
            }
        }
        Ok(found)
    }

    pub fn has_two_parent_merge_between(
        &self,
        ancestor: &Oid,
        tip: &Oid,
    ) -> Result<bool, GitError> {
        let range = format!("{ancestor}..{tip}");
        let out = self.run_local_ok(
            GitCmd::new("rev-list")
                .flag("--merges")
                .flag("--parents")
                .arg(range),
            None,
        )?;
        Ok(out
            .stdout
            .lines()
            .any(|line| line.split_whitespace().count() == 3))
    }

    pub fn commit_parents(&self, reference: &str) -> Result<Vec<Oid>, GitError> {
        let out = self.run_local_ok(
            GitCmd::new("rev-list")
                .flag("--parents")
                .option("-n", "1")
                .arg(reference),
            None,
        )?;
        let mut tokens = out.stdout.split_whitespace();
        let _commit = tokens.next().ok_or_else(|| GitError::ParseError {
            what: "commit_parents",
            detail: format!("empty rev-list output for {reference:?}"),
        })?;
        tokens.map(Oid::parse).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::test_support::open_fake_repo;
    use crate::runner::FakeGitRunner;

    #[test]
    fn merge_no_worktree_rejects_checked_out_target_branch() {
        let repo = open_fake_repo(FakeGitRunner::new());
        repo.runner().push_ok("refs/heads/prod\n");

        let err = repo
            .merge_no_worktree(NoWorktreeMergeOpts {
                source_ref: "master".to_string(),
                target_branch: "prod".to_string(),
                message: "merge master into prod".to_string(),
                sign: false,
            })
            .expect_err("must reject checked out target");

        assert!(matches!(
            err,
            GitError::TargetBranchCheckedOut { branch, .. } if branch == "prod"
        ));
    }

    #[test]
    fn merge_no_worktree_executes_object_db_sequence_and_cas_update() {
        let target_oid = "1111111111111111111111111111111111111111";
        let source_oid = "2222222222222222222222222222222222222222";
        let tree_oid = "3333333333333333333333333333333333333333";
        let new_oid = "4444444444444444444444444444444444444444";

        let repo = open_fake_repo(FakeGitRunner::new());
        repo.runner().push_ok("refs/heads/feature/x\n");
        repo.runner().push_ok(format!("{target_oid}\n"));
        repo.runner().push_ok(format!("{source_oid}\n"));
        repo.runner().push_ok(format!("{tree_oid}\0"));
        repo.runner().push_ok(format!("{new_oid}\n"));
        repo.runner().push_ok("");
        repo.runner().push_ok("5\t1\tsrc/app.rs\0");

        let outcome = repo
            .merge_no_worktree(NoWorktreeMergeOpts {
                source_ref: "master".to_string(),
                target_branch: "prod".to_string(),
                message: "Merge master into prod".to_string(),
                sign: true,
            })
            .expect("no-worktree merge");

        assert_eq!(outcome.prev_target_oid.as_str(), target_oid);
        assert_eq!(outcome.new_target_oid.as_str(), new_oid);
        assert_eq!(outcome.tree_oid.as_str(), tree_oid);
        assert_eq!(outcome.parents.len(), 2);
        assert_eq!(outcome.diff_stat.insertions, 5);
        assert_eq!(outcome.changed_files, vec!["src/app.rs"]);

        let invs = repo.runner().invocations();
        let commit_tree_inv = &invs[5];
        assert!(commit_tree_inv.args.iter().any(|a| a == "-S"));
        assert_eq!(
            commit_tree_inv.stdin.as_deref(),
            Some(b"Merge master into prod".as_slice())
        );
    }

    #[test]
    fn merge_no_worktree_maps_cas_failure_to_ref_update_conflict() {
        let target_oid = "1111111111111111111111111111111111111111";
        let source_oid = "2222222222222222222222222222222222222222";
        let tree_oid = "3333333333333333333333333333333333333333";
        let new_oid = "4444444444444444444444444444444444444444";

        let repo = open_fake_repo(FakeGitRunner::new());
        repo.runner().push_ok("refs/heads/feature/x\n");
        repo.runner().push_ok(format!("{target_oid}\n"));
        repo.runner().push_ok(format!("{source_oid}\n"));
        repo.runner().push_ok(format!("{tree_oid}\0"));
        repo.runner().push_ok(format!("{new_oid}\n"));
        repo.runner().push_exit(
            128,
            "",
            "fatal: cannot lock ref 'refs/heads/prod': is at 5555... but expected 1111...\n",
        );

        let err = repo
            .merge_no_worktree(NoWorktreeMergeOpts {
                source_ref: "master".to_string(),
                target_branch: "prod".to_string(),
                message: "Merge master into prod".to_string(),
                sign: false,
            })
            .expect_err("cas failure");

        assert!(matches!(
            err,
            GitError::RefUpdateConflict { reference, .. } if reference == "refs/heads/prod"
        ));
    }
}
