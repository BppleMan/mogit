use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::{
    DiffStat, InProgressOp, MergeCommitOutcome, MergeOpts, MergePreview, NameStatusEntry,
    NoWorktreeMergeOpts, Oid, PushOpts, RefRelation, WorktreeStatus,
};
use crate::parse::{
    MergeTreeRaw, classify_remote_error, extract_branch_from_refspec, parse_diff_name_status_z,
    parse_diff_numstat_z, parse_git_version, parse_merge_tree_preview, parse_merge_tree_raw,
    parse_rev_list_left_right_count, parse_status_porcelain_v2_z,
};
use crate::runner::{
    DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, ExecutionMode, GitInvocation, GitOutput,
    GitRunner, ProcessGitRunner,
};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    toplevel: PathBuf,
    git_dir: PathBuf,
    git_common_dir: PathBuf,
    runner: R,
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

        Ok(Self {
            toplevel: PathBuf::from(lines[0]),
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

    fn run_captured(
        &self,
        cmd: GitCmd,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<GitOutput, GitError> {
        let inv = GitInvocation {
            cwd: self.toplevel.clone(),
            args: cmd.into_args(),
            envs: Vec::new(),
            stdin,
            mode: ExecutionMode::Captured { timeout },
        };
        self.runner.run(&inv)
    }

    fn run_interactive(&self, cmd: GitCmd) -> Result<GitOutput, GitError> {
        let inv = GitInvocation {
            cwd: self.toplevel.clone(),
            args: cmd.into_args(),
            envs: Vec::new(),
            stdin: None,
            mode: ExecutionMode::Interactive,
        };
        self.runner.run(&inv)
    }

    fn run_local_ok(&self, cmd: GitCmd, stdin: Option<Vec<u8>>) -> Result<GitOutput, GitError> {
        let out = self.run_captured(cmd, stdin, DEFAULT_LOCAL_TIMEOUT)?;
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

    fn detect_in_progress(&self) -> Option<InProgressOp> {
        // Check rebase markers BEFORE `MERGE_HEAD`: during `git rebase --rebase-merges`,
        // a conflicted `merge` todo step creates `MERGE_HEAD` while `rebase-merge/` is active,
        // and the controlling operation MUST be continued/aborted via `git rebase`.
        if self.git_dir.join("REBASE_HEAD").exists()
            || self.git_dir.join("rebase-merge").exists()
            || self.git_dir.join("rebase-apply").exists()
        {
            Some(InProgressOp::Rebasing)
        } else if self.git_dir.join("MERGE_HEAD").exists() {
            Some(InProgressOp::Merging)
        } else if self.git_dir.join("CHERRY_PICK_HEAD").exists() {
            Some(InProgressOp::CherryPicking)
        } else if self.git_dir.join("REVERT_HEAD").exists() {
            Some(InProgressOp::Reverting)
        } else if self.git_dir.join("BISECT_LOG").exists() {
            Some(InProgressOp::Bisecting)
        } else {
            None
        }
    }

    pub fn status(&self) -> Result<WorktreeStatus, GitError> {
        let out = self.run_local_ok(
            GitCmd::new("status")
                .flag("--porcelain=v2")
                .flag("--branch")
                .flag("--untracked-files=all")
                .flag("-z"),
            None,
        )?;
        let mut status = parse_status_porcelain_v2_z(&out.stdout)?;
        status.in_progress = self.detect_in_progress();
        Ok(status)
    }

    pub fn resolve_commit(&self, reference: &str) -> Result<Oid, GitError> {
        let spec = format!("{reference}^{{commit}}");
        let out = self.run_captured(
            GitCmd::new("rev-parse").flag("--verify").arg(spec),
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

    pub fn resolve_tree(&self, reference: &str) -> Result<Oid, GitError> {
        let spec = format!("{reference}^{{tree}}");
        let out = self.run_captured(
            GitCmd::new("rev-parse").flag("--verify").arg(spec),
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

    pub fn compare_refs(&self, source: &str, target: &str) -> Result<RefRelation, GitError> {
        let source_oid = self.resolve_commit(source)?;
        let target_oid = self.resolve_commit(target)?;

        if source_oid == target_oid {
            return Ok(RefRelation::Same { oid: source_oid });
        }

        let mb_out = self.run_captured(
            GitCmd::new("merge-base")
                .flag("--all")
                .arg(source_oid.as_str())
                .arg(target_oid.as_str()),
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
        let count_out = self.run_local_ok(
            GitCmd::new("rev-list")
                .flag("--left-right")
                .flag("--count")
                .arg(range),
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

    pub fn preview_merge(&self, target: &str, source: &str) -> Result<MergePreview, GitError> {
        let target_tree_oid = self.resolve_tree(target)?;
        let out = self.run_captured(
            GitCmd::new("merge-tree")
                .flag("--write-tree")
                .flag("--name-only")
                .flag("--no-messages")
                .flag("-z")
                .arg(target)
                .arg(source),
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
        if self.symbolic_head_branch()?.as_deref() == Some(opts.target_branch.as_str()) {
            return Err(GitError::TargetBranchCheckedOut {
                repo: self.toplevel.clone(),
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
            "mgit: merge {} into {}",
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

    pub fn reset_hard(&self, target: &str) -> Result<(), GitError> {
        self.run_local_ok(GitCmd::new("reset").flag("--hard").arg(target), None)?;
        Ok(())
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
            && (!st.unmerged_files.is_empty() || st.in_progress == Some(InProgressOp::Merging))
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

    pub fn fetch_remote(&self, remote: &str, prune: bool) -> Result<GitOutput, GitError> {
        let out = self.run_captured(
            GitCmd::new("fetch").flag_if(prune, "--prune").arg(remote),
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

        let local_ref = format!("refs/heads/{branch}");
        let local_oid = self.resolve_commit(&local_ref)?;
        if &local_oid == target_oid {
            return Ok(());
        }

        let anc_out = self.run_captured(
            GitCmd::new("merge-base")
                .flag("--is-ancestor")
                .arg(local_oid.as_str())
                .arg(target_oid.as_str()),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        match anc_out.exit_code {
            Some(0) => {}
            Some(1) => {
                return Err(GitError::NonFastForward {
                    repo: self.toplevel.clone(),
                    remote: String::new(),
                    branch: branch.to_string(),
                });
            }
            _ => {
                return Err(GitError::CommandFailed {
                    cmd: anc_out.command_display,
                    exit_code: anc_out.exit_code,
                    stdout: anc_out.stdout,
                    stderr: anc_out.stderr,
                });
            }
        }

        let msg = format!("mgit: fast-forward {branch} to {}", target_oid.short());
        self.update_branch_ref(branch, target_oid, Some(&local_oid), &msg)
    }

    pub fn rebase(&self, onto: &str, rebase_merges: bool) -> Result<GitOutput, GitError> {
        let out = self.run_captured(
            GitCmd::new("rebase")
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

    pub fn switch(&self, branch: &str) -> Result<(), GitError> {
        let out = self.run_captured(
            GitCmd::new("switch").arg(branch),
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
        let mut cmd = GitCmd::new("branch").arg(branch);
        if let Some(start) = start_point {
            cmd = cmd.arg(start);
        }
        self.run_local_ok(cmd, None)?;
        Ok(())
    }

    pub fn stage_paths<I, S>(&self, paths: I) -> Result<(), GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let collected: Vec<_> = paths
            .into_iter()
            .map(|p| p.as_ref().to_os_string())
            .collect();
        if collected.is_empty() {
            return Ok(());
        }
        self.run_local_ok(GitCmd::new("add").pathspecs(collected), None)?;
        Ok(())
    }

    pub fn diff_check(&self, cached: bool) -> Result<(), GitError> {
        self.run_local_ok(
            GitCmd::new("diff")
                .flag_if(cached, "--cached")
                .flag("--check"),
            None,
        )?;
        Ok(())
    }

    pub fn commit(&self, message: &str) -> Result<Oid, GitError> {
        self.run_local_ok(
            GitCmd::new("commit").option("-F", "-"),
            Some(message.as_bytes().to_vec()),
        )?;
        self.resolve_commit("HEAD")
    }

    pub fn diff_name_status(&self, range: &str) -> Result<Vec<NameStatusEntry>, GitError> {
        let out = self.run_local_ok(
            GitCmd::new("diff")
                .flag("--name-status")
                .flag("-z")
                .arg(range),
            None,
        )?;
        parse_diff_name_status_z(&out.stdout)
    }

    pub fn diff_numstat(&self, range: &str) -> Result<(DiffStat, Vec<String>), GitError> {
        let out = self.run_local_ok(
            GitCmd::new("diff").flag("--numstat").flag("-z").arg(range),
            None,
        )?;
        parse_diff_numstat_z(&out.stdout)
    }

    pub fn diff_numstat_between(
        &self,
        from: &Oid,
        to: &Oid,
    ) -> Result<(DiffStat, Vec<String>), GitError> {
        let out = self.run_local_ok(
            GitCmd::new("diff")
                .flag("--numstat")
                .flag("-z")
                .arg(from.as_str())
                .arg(to.as_str()),
            None,
        )?;
        parse_diff_numstat_z(&out.stdout)
    }

    pub fn push(&self, opts: PushOpts) -> Result<GitOutput, GitError> {
        let out = self.run_captured(
            GitCmd::new("push")
                .flag_if(opts.set_upstream, "--set-upstream")
                .flag_if(opts.dry_run, "--dry-run")
                .flag_if(opts.force_with_lease, "--force-with-lease")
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

    pub fn list_local_branches(&self) -> Result<Vec<String>, GitError> {
        let out = self.run_local_ok(
            GitCmd::new("for-each-ref")
                .flag("--format=%(refname:short)")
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

    pub fn rename_branch(&self, old: &str, new: &str) -> Result<(), GitError> {
        self.run_local_ok(GitCmd::new("branch").flag("-m").arg(old).arg(new), None)?;
        Ok(())
    }

    pub fn delete_remote_branch(&self, remote: &str, branch: &str) -> Result<(), GitError> {
        let out = self.run_captured(
            GitCmd::new("push").arg(remote).flag("--delete").arg(branch),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::FakeGitRunner;

    fn open_fake_repo(fake: FakeGitRunner) -> GitRepo<FakeGitRunner> {
        fake.push_ok("/virtual/repo\n/virtual/repo/.git\n/virtual/repo/.git\n");
        GitRepo::open("/virtual/repo", fake).expect("open fake repo")
    }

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
    fn compare_refs_handles_all_five_relations_via_fake_runner() {
        let s = "1111111111111111111111111111111111111111";
        let t = "2222222222222222222222222222222222222222";
        let b = "3333333333333333333333333333333333333333";

        // Same
        let fake = FakeGitRunner::new();
        let repo = open_fake_repo(fake);
        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{s}\n"));
        assert_eq!(
            repo.compare_refs("a", "b").expect("same"),
            RefRelation::Same {
                oid: Oid::parse(s).expect("oid")
            }
        );

        // Unrelated (merge-base exit 1)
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

        // AlreadyMerged (0\t3)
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

        // FastForwardable (4\t0)
        repo.runner().push_ok(format!("{s}\n"));
        repo.runner().push_ok(format!("{t}\n"));
        repo.runner().push_ok(format!("{b}\n"));
        repo.runner().push_ok("4\t0\n");
        assert_eq!(
            repo.compare_refs("feat", "main").expect("ff"),
            RefRelation::FastForwardable { ahead: 4 }
        );

        // Diverged (2\t5)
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

    #[test]
    fn merge_no_worktree_rejects_checked_out_target_branch() {
        let fake = FakeGitRunner::new();
        let repo = open_fake_repo(fake);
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

        let fake = FakeGitRunner::new();
        let repo = open_fake_repo(fake);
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
        // Verify commit-tree passed -S and message via stdin.
        let commit_tree_inv = &invs[5];
        assert!(commit_tree_inv.args.iter().any(|a| a == "-S"));
        assert_eq!(
            commit_tree_inv.stdin.as_deref(),
            Some(b"Merge master into prod".as_slice())
        );
    }

    #[test]
    fn push_maps_non_fast_forward_error() {
        let fake = FakeGitRunner::new();
        let repo = open_fake_repo(fake);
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
    fn merge_no_worktree_maps_cas_failure_to_ref_update_conflict() {
        let target_oid = "1111111111111111111111111111111111111111";
        let source_oid = "2222222222222222222222222222222222222222";
        let tree_oid = "3333333333333333333333333333333333333333";
        let new_oid = "4444444444444444444444444444444444444444";

        let fake = FakeGitRunner::new();
        let repo = open_fake_repo(fake);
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
