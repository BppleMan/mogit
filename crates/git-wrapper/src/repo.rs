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
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MIN_GIT_VERSION: (u32, u32, u32) = (2, 38, 0);

static EPHEMERAL_ODB_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary object directory isolating read-only dry-run Git object writes
/// so no loose objects or packfiles are ever written into the repository's `.git/objects`.
#[derive(Debug)]
struct EphemeralOdb {
    dir: PathBuf,
}

impl EphemeralOdb {
    fn create() -> std::io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..32 {
            let seq = EPHEMERAL_ODB_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mgit-odb-{pid}-{ts}-{seq}"));
            let create_res = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&dir)
                }
                #[cfg(not(unix))]
                {
                    std::fs::create_dir(&dir)
                }
            };
            match create_res {
                Ok(()) => return Ok(Self { dir }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate ephemeral git object directory",
        ))
    }
}

impl Drop for EphemeralOdb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Reusable ephemeral Git object database overlay backed by an auto-deleted temporary
/// directory. Passing this to `*_with_odb` / `*_in_dry_run_odb` APIs redirects all object
/// writes (`fetch`, `merge-tree`, `commit-tree`) into the scratch directory while reading
/// existing objects via `GIT_ALTERNATE_OBJECT_DIRECTORIES`.
#[derive(Debug)]
pub struct DryRunOdb {
    _scratch: EphemeralOdb,
    envs: Vec<(OsString, OsString)>,
}

impl DryRunOdb {
    pub(crate) fn envs(&self) -> Vec<(OsString, OsString)> {
        self.envs.clone()
    }
}

fn odb_envs(odb: Option<&DryRunOdb>) -> Vec<(OsString, OsString)> {
    odb.map(DryRunOdb::envs).unwrap_or_default()
}

fn same_worktree_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn reject_leading_dash(kind: &str, val: &str) -> Result<(), GitError> {
    if val.starts_with('-') {
        return Err(GitError::CommandFailed {
            cmd: format!("git ({kind})"),
            exit_code: Some(129),
            stdout: String::new(),
            stderr: format!("invalid {kind} `{val}`: must not start with `-`"),
        });
    }
    Ok(())
}

fn reject_empty_pathspecs(paths: &[OsString]) -> Result<(), GitError> {
    if paths.iter().any(|p| p.is_empty()) {
        return Err(GitError::CommandFailed {
            cmd: "git (pathspec)".to_string(),
            exit_code: Some(128),
            stdout: String::new(),
            stderr: "empty pathspec is not allowed".to_string(),
        });
    }
    Ok(())
}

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

    fn run_captured(
        &self,
        cmd: GitCmd,
        stdin: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<GitOutput, GitError> {
        self.run_captured_with_envs(cmd, Vec::new(), stdin, timeout)
    }

    fn run_captured_with_envs(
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
        self.run_local_ok_with_envs(cmd, Vec::new(), stdin)
    }

    fn run_local_ok_with_envs(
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

    /// Opens an isolated ephemeral ODB overlay backed by an auto-deleted temporary directory
    /// so dry-run fetches, merge previews, and synthetic commits write zero bytes to the real
    /// repository's `.git/objects`.
    pub fn open_dry_run_odb(&self) -> Result<DryRunOdb, GitError> {
        let scratch = EphemeralOdb::create().map_err(|source| GitError::SpawnFailed {
            cmd: "open dry-run ODB".to_string(),
            source,
        })?;
        let objects_dir = self.git_common_dir.join("objects");
        let mut alternates = vec![objects_dir.clone()];
        let alt_file = objects_dir.join("info").join("alternates");
        if let Ok(contents) = std::fs::read_to_string(&alt_file) {
            for raw_line in contents.lines() {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let alt_path = Path::new(trimmed);
                if alt_path.is_absolute() {
                    alternates.push(alt_path.to_path_buf());
                } else {
                    alternates.push(objects_dir.join(alt_path));
                }
            }
        }
        // Write `<scratch>/info/alternates` and export only `GIT_OBJECT_DIRECTORY` so paths
        // containing `:` on Unix are handled natively by Git without `join_paths` errors.
        let info_dir = scratch.dir.join("info");
        std::fs::create_dir_all(&info_dir).map_err(|source| GitError::SpawnFailed {
            cmd: "open dry-run ODB info/alternates".to_string(),
            source,
        })?;
        let mut alt_buf = String::new();
        for alt in &alternates {
            alt_buf.push_str(&alt.to_string_lossy());
            alt_buf.push('\n');
        }
        std::fs::write(info_dir.join("alternates"), alt_buf).map_err(|source| {
            GitError::SpawnFailed {
                cmd: "write dry-run ODB info/alternates".to_string(),
                source,
            }
        })?;
        let envs = vec![(
            OsString::from("GIT_OBJECT_DIRECTORY"),
            scratch.dir.as_os_str().to_os_string(),
        )];
        Ok(DryRunOdb {
            _scratch: scratch,
            envs,
        })
    }

    pub fn detect_in_progress(&self) -> Option<InProgressOp> {
        // Match upstream Git's `wt-status.c`: only active rebase state directories
        // (`rebase-merge/` or `rebase-apply/`) indicate an ongoing rebase; stale `REBASE_HEAD`
        // files can legitimately remain after a completed rebase.
        // Check rebase markers BEFORE `MERGE_HEAD` because `git rebase --rebase-merges` creates
        // `MERGE_HEAD` inside an active `rebase-merge/`.
        if self.git_dir.join("rebase-merge").exists() || self.git_dir.join("rebase-apply").exists()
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
        let out = self.run_captured_with_envs(
            GitCmd::new("status")
                .flag("--porcelain=v2")
                .flag("--branch")
                .flag("--untracked-files=all")
                .flag("-z"),
            vec![(OsString::from("GIT_OPTIONAL_LOCKS"), OsString::from("0"))],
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
        let mut status = parse_status_porcelain_v2_z(&out.stdout)?;
        status.in_progress = self.detect_in_progress();
        Ok(status)
    }

    pub fn resolve_commit(&self, reference: &str) -> Result<Oid, GitError> {
        self.resolve_commit_with_odb(reference, None)
    }

    pub fn resolve_commit_with_odb(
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

    pub fn resolve_tree(&self, reference: &str) -> Result<Oid, GitError> {
        self.resolve_tree_with_odb(reference, None)
    }

    pub fn resolve_tree_with_odb(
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

    /// Returns the path of another worktree (main or linked, distinct from `self.toplevel`)
    /// that currently has `branch` checked out, or `None` if no other worktree checks it out.
    pub fn other_worktree_for_branch(&self, branch: &str) -> Result<Option<PathBuf>, GitError> {
        // Zero-subprocess fast path for normal single-worktree repositories and virtual tests.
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

        // Also inspect detached rebase/bisect branch ownership in sibling worktree gitdirs.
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

    pub fn commit_tree_in_dry_run_odb(
        &self,
        tree_oid: &Oid,
        parents: &[&Oid],
        message: &str,
        odb: &DryRunOdb,
    ) -> Result<Oid, GitError> {
        let mut cmd = GitCmd::new("commit-tree").arg(tree_oid.as_str());
        for parent in parents {
            cmd = cmd.option("-p", parent.as_str());
        }
        cmd = cmd.option("-F", "-");
        let out =
            self.run_local_ok_with_envs(cmd, odb.envs(), Some(message.as_bytes().to_vec()))?;
        Oid::parse(out.stdout.trim())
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

    pub fn fetch_branch_into_dry_run_odb(
        &self,
        remote: &str,
        branch: &str,
        odb: &DryRunOdb,
    ) -> Result<GitOutput, GitError> {
        reject_leading_dash("remote", remote)?;
        reject_leading_dash("branch", branch)?;
        let ref_name = format!("refs/heads/{branch}");
        let out = self.run_captured_with_envs(
            GitCmd::new("fetch")
                .flag("--refmap=")
                .flag("--no-write-fetch-head")
                .flag("--no-tags")
                .flag("--quiet")
                .end_of_options()
                .arg(remote)
                .arg(&ref_name),
            odb.envs(),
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
                false,
            ))
        }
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
        reject_empty_pathspecs(&collected)?;
        self.run_local_ok(
            GitCmd::new("add")
                .flag("-A")
                .literal_pathspecs_magic(collected),
            None,
        )?;
        Ok(())
    }

    pub fn unstage_paths<I, S>(&self, paths: I) -> Result<(), GitError>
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
        reject_empty_pathspecs(&collected)?;
        if self.resolve_commit("HEAD").is_ok() {
            self.run_local_ok(
                GitCmd::new("reset")
                    .flag("-q")
                    .arg("HEAD")
                    .literal_pathspecs_magic(collected),
                None,
            )?;
        } else {
            self.run_local_ok(
                GitCmd::new("rm")
                    .flag("--cached")
                    .flag("-q")
                    .flag("--ignore-unmatch")
                    .literal_pathspecs_magic(collected),
                None,
            )?;
        }
        Ok(())
    }

    pub fn diff_check(&self, cached: bool) -> Result<(), GitError> {
        self.run_local_ok(
            GitCmd::new("diff")
                .flag("--no-color")
                .flag_if(cached, "--cached")
                .flag("--check"),
            None,
        )?;
        Ok(())
    }

    pub fn diff_check_paths<I, S>(&self, cached: bool, paths: I) -> Result<(), GitError>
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
        reject_empty_pathspecs(&collected)?;
        self.run_local_ok(
            GitCmd::new("diff")
                .flag("--no-color")
                .flag_if(cached, "--cached")
                .flag("--check")
                .literal_pathspecs_magic(collected),
            None,
        )?;
        Ok(())
    }

    pub fn has_staged_changes_for_paths<I, S>(&self, paths: I) -> Result<bool, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let collected: Vec<_> = paths
            .into_iter()
            .map(|p| p.as_ref().to_os_string())
            .collect();
        if collected.is_empty() {
            return Ok(false);
        }
        reject_empty_pathspecs(&collected)?;
        let out = self.run_local_ok(
            GitCmd::new("diff")
                .flag("--cached")
                .flag("--name-only")
                .flag("-z")
                .literal_pathspecs_magic(collected),
            None,
        )?;
        Ok(out.stdout.split('\0').any(|entry| !entry.is_empty()))
    }

    /// Resolves `HEAD` directly from `.git/HEAD` (loose ref or `packed-refs`) without spawning a
    /// subprocess, falling back to `git rev-parse` under `with_interrupt_cleanup` when not force-
    /// interrupted. This allows callers (such as `commit` rollback guards) to verify whether a
    /// commit landed even after `SIGINT` arrived during `post-commit`.
    pub fn read_head_oid_direct(&self) -> Option<Oid> {
        if let Some(oid) = self.read_head_oid_from_fs() {
            return Some(oid);
        }
        if !crate::runner::is_force_interrupted() {
            return crate::runner::with_interrupt_cleanup(|| self.resolve_commit("HEAD").ok());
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

    pub fn commit(&self, message: &str) -> Result<Oid, GitError> {
        self.run_local_ok(
            GitCmd::new("commit").option("-F", "-"),
            Some(message.as_bytes().to_vec()),
        )?;
        match self.read_head_oid_direct() {
            Some(oid) => Ok(oid),
            None => self.resolve_commit("HEAD"),
        }
    }

    pub fn commit_only_paths<I, S>(&self, message: &str, paths: I) -> Result<Oid, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let collected: Vec<_> = paths
            .into_iter()
            .map(|p| p.as_ref().to_os_string())
            .collect();
        reject_empty_pathspecs(&collected)?;
        self.run_local_ok(
            GitCmd::new("commit")
                .flag("--only")
                .option("-F", "-")
                .literal_pathspecs_magic(collected),
            Some(message.as_bytes().to_vec()),
        )?;
        match self.read_head_oid_direct() {
            Some(oid) => Ok(oid),
            None => self.resolve_commit("HEAD"),
        }
    }

    /// Commits a selected subset of files that includes `git rm --cached` staged deletions whose
    /// files still remain on disk. Uses an ephemeral `GIT_INDEX_FILE` so `git commit --only` does
    /// not re-add the untracked working-tree copy, while keeping unlisted staged entries in the
    /// real `.git/index` untouched.
    pub fn commit_selective_with_cached_deletions(
        &self,
        message: &str,
        to_stage: &[&str],
        cached_deletions: &[&str],
        all_effective: &[&str],
    ) -> Result<Oid, GitError> {
        let all_os: Vec<OsString> = all_effective.iter().map(OsString::from).collect();
        reject_empty_pathspecs(&all_os)?;
        let before_head = self.read_head_oid_direct();

        let scratch = EphemeralOdb::create().map_err(|source| GitError::SpawnFailed {
            cmd: "git commit (ephemeral index)".to_string(),
            source,
        })?;
        let temp_index = scratch.dir.join("index");
        let envs = vec![(
            OsString::from("GIT_INDEX_FILE"),
            temp_index.into_os_string(),
        )];

        if before_head.is_some() {
            self.run_local_ok_with_envs(GitCmd::new("read-tree").arg("HEAD"), envs.clone(), None)?;
        }
        if !to_stage.is_empty() {
            self.run_local_ok_with_envs(
                GitCmd::new("add")
                    .flag("-A")
                    .literal_pathspecs_magic(to_stage),
                envs.clone(),
                None,
            )?;
        }
        if !cached_deletions.is_empty() {
            self.run_local_ok_with_envs(
                GitCmd::new("rm")
                    .flag("-q")
                    .flag("--cached")
                    .flag("--ignore-unmatch")
                    .literal_pathspecs_magic(cached_deletions),
                envs.clone(),
                None,
            )?;
        }
        self.run_local_ok_with_envs(
            GitCmd::new("diff")
                .flag("--no-color")
                .flag("--cached")
                .flag("--check")
                .literal_pathspecs_magic(all_effective),
            envs.clone(),
            None,
        )?;

        let commit_res = self.run_local_ok_with_envs(
            GitCmd::new("commit").option("-F", "-"),
            envs,
            Some(message.as_bytes().to_vec()),
        );
        let after_head = self.read_head_oid_direct();
        let head_advanced = after_head.is_some() && after_head != before_head;
        if head_advanced {
            let _ = crate::runner::with_interrupt_cleanup(|| {
                self.run_local_ok(
                    GitCmd::new("reset")
                        .flag("-q")
                        .arg("HEAD")
                        .literal_pathspecs_magic(all_effective),
                    None,
                )
            });
        }
        commit_res?;
        match after_head {
            Some(oid) => Ok(oid),
            None => self.resolve_commit("HEAD"),
        }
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

    pub fn commit_diff_numstat(
        &self,
        commit_oid: &Oid,
        parent_oid: Option<&Oid>,
    ) -> Result<(DiffStat, Vec<String>), GitError> {
        if let Some(parent) = parent_oid {
            return self.diff_numstat_between(parent, commit_oid);
        }
        let out = self.run_local_ok(
            GitCmd::new("diff-tree")
                .flag("--root")
                .flag("--no-commit-id")
                .flag("--numstat")
                .flag("-r")
                .flag("-z")
                .arg(commit_oid.as_str()),
            None,
        )?;
        parse_diff_numstat_z(&out.stdout)
    }

    pub fn commit_exists(&self, oid: &Oid) -> bool {
        self.commit_exists_with_odb(oid, None)
    }

    pub fn commit_exists_with_odb(&self, oid: &Oid, odb: Option<&DryRunOdb>) -> bool {
        let spec = format!("{oid}^{{commit}}");
        self.run_captured_with_envs(
            GitCmd::new("cat-file").flag("-e").arg(spec),
            odb_envs(odb),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )
        .is_ok_and(|out| out.exit_code == Some(0))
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

    pub fn ls_remote_heads(
        &self,
        remote: &str,
    ) -> Result<std::collections::BTreeMap<String, Oid>, GitError> {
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
        let mut heads = std::collections::BTreeMap::new();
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

    pub fn remote_push_urls(&self, remote: &str) -> Result<Vec<String>, GitError> {
        reject_leading_dash("remote", remote)?;
        let out = self.run_captured(
            GitCmd::new("remote")
                .arg("get-url")
                .flag("--push")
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

    pub fn remote_fetch_urls(&self, remote: &str) -> Result<Vec<String>, GitError> {
        reject_leading_dash("remote", remote)?;
        let out = self.run_captured(
            GitCmd::new("remote")
                .arg("get-url")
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

    /// Reads the commit OID recorded in `.git/MERGE_HEAD` when a merge is in progress.
    pub fn merge_head_oid(&self) -> Option<Oid> {
        let raw = std::fs::read_to_string(self.git_dir.join("MERGE_HEAD")).ok()?;
        let first = raw.lines().next()?.trim();
        Oid::parse(first).ok()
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

    /// Reads `(head_name, orig_head)` from `.git/rebase-merge` or `.git/rebase-apply` when a
    /// rebase is in progress.
    pub fn rebase_state_heads(&self) -> Option<(Option<String>, Option<Oid>)> {
        self.rebase_state_identity()
            .map(|(head_name, orig_head, _)| (head_name, orig_head))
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

    /// Reads the UTF-8 text (lossy) of an object spec such as `:0:<path>` or `HEAD:<path>`.
    /// Returns `Ok(None)` when the object does not exist.
    pub fn read_object_text(&self, spec: &str) -> Result<Option<String>, GitError> {
        let out = self.run_captured(
            GitCmd::new("cat-file").flag("-p").arg(spec),
            None,
            DEFAULT_LOCAL_TIMEOUT,
        )?;
        if out.exit_code == Some(0) {
            Ok(Some(out.stdout))
        } else {
            Ok(None)
        }
    }

    /// Queries `.gitattributes` `conflict-marker-size` for each path from the staged index,
    /// defaulting to `7`.
    pub fn conflict_marker_sizes(
        &self,
        paths: &[String],
    ) -> Result<std::collections::HashMap<String, usize>, GitError> {
        self.conflict_marker_sizes_at(paths, None)
    }

    /// Queries `.gitattributes` `conflict-marker-size` for each path consistently with the content
    /// being inspected:
    /// - `commit_spec == None`: reads attributes from the current staged index (`--cached`) plus
    ///   `.git/info/attributes`.
    /// - `commit_spec == Some(spec)`: loads `<spec>` into an ephemeral `/tmp` `GIT_INDEX_FILE` via
    ///   `git read-tree` and runs `git check-attr --cached`, guaranteeing zero writes to `.git/`
    ///   and full Git `>= 2.38.0` hierarchical `.gitattributes` compatibility even when `HEAD` is
    ///   checked out on another branch.
    pub fn conflict_marker_sizes_at(
        &self,
        paths: &[String],
        commit_spec: Option<&str>,
    ) -> Result<std::collections::HashMap<String, usize>, GitError> {
        let mut sizes = std::collections::HashMap::new();
        if paths.is_empty() {
            return Ok(sizes);
        }

        let mut envs: Vec<(OsString, OsString)> = Vec::new();
        let _scratch = if let Some(spec) = commit_spec {
            let scratch = EphemeralOdb::create().map_err(|source| GitError::SpawnFailed {
                cmd: "git check-attr (ephemeral index)".to_string(),
                source,
            })?;
            let temp_index = scratch.dir.join("index");
            envs.push((
                OsString::from("GIT_INDEX_FILE"),
                temp_index.into_os_string(),
            ));
            self.run_local_ok_with_envs(GitCmd::new("read-tree").arg(spec), envs.clone(), None)?;
            Some(scratch)
        } else {
            None
        };

        let out = self.run_local_ok_with_envs(
            GitCmd::new("check-attr")
                .flag("--cached")
                .flag("-z")
                .arg("conflict-marker-size")
                .pathspecs(paths),
            envs,
            None,
        )?;
        let parts: Vec<&str> = out.stdout.split('\0').collect();
        let mut idx = 0;
        while idx + 2 < parts.len() {
            let path = parts[idx];
            let val = parts[idx + 2];
            if !path.is_empty() {
                let size = val
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .map(|n| n as usize)
                    .unwrap_or(7);
                sizes.insert(path.to_string(), size);
            }
            idx += 3;
        }
        Ok(sizes)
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
        let mut seen = std::collections::HashSet::new();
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

    /// Counts unpushed commits on `tip` that are not reachable from any ref under `remotes/<remote>`,
    /// and computes `(commit_count, diff_stat, changed_files)` against either the nearest remote
    /// boundary commit or Git's empty tree when the remote has no commits.
    pub fn unpushed_remote_ahead_stats(
        &self,
        remote: &str,
        tip: &Oid,
    ) -> Result<(usize, DiffStat, Vec<String>), GitError> {
        let out = self.run_local_ok(
            GitCmd::new("rev-list")
                .flag("--boundary")
                .arg(tip.as_str())
                .flag("--not")
                .flag(format!("--remotes={remote}")),
            None,
        )?;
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
            self.diff_numstat_between(&base_oid, tip)?
        } else {
            // Remote has no reachable commits: diff against Git's empty tree object.
            let empty_tree_out = self.run_local_ok(
                GitCmd::new("hash-object")
                    .option("-t", "tree")
                    .flag("--stdin"),
                Some(Vec::new()),
            )?;
            let empty_tree = Oid::parse(empty_tree_out.stdout.trim())?;
            self.diff_numstat_between(&empty_tree, tip)?
        };
        Ok((count.max(1), stat, files))
    }

    /// Returns the number of commits in `<from>..<to>`.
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
        let remote_only: std::collections::HashSet<&str> = remote_only_out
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
        let mut seen = std::collections::HashSet::new();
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

        // Stream all reflog tips via `--stdin` so large reflogs never hit `ARG_MAX`.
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
        self.diff_numstat_between_with_odb(from, to, None)
    }

    pub fn diff_numstat_between_with_odb(
        &self,
        from: &Oid,
        to: &Oid,
        odb: Option<&DryRunOdb>,
    ) -> Result<(DiffStat, Vec<String>), GitError> {
        let out = self.run_local_ok_with_envs(
            GitCmd::new("diff")
                .flag("--numstat")
                .flag("-z")
                .arg(from.as_str())
                .arg(to.as_str()),
            odb_envs(odb),
            None,
        )?;
        parse_diff_numstat_z(&out.stdout)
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

    fn run_git_fixture(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "mgit-test")
            .env("GIT_AUTHOR_EMAIL", "mgit-test@example.com")
            .env("GIT_COMMITTER_NAME", "mgit-test")
            .env("GIT_COMMITTER_EMAIL", "mgit-test@example.com")
            .output()
            .expect("spawn git fixture");
        assert!(
            out.status.success(),
            "git {:?} failed: stdout={}, stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn snapshot_dir_bytes(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fn walk(base: &Path, cur: &Path, out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
            let mut entries: Vec<_> = std::fs::read_dir(cur)
                .expect("read_dir")
                .map(|e| e.expect("dir entry"))
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).expect("metadata");
                if meta.is_dir() {
                    walk(base, &path, out);
                } else {
                    let rel = path.strip_prefix(base).expect("strip_prefix").to_path_buf();
                    let bytes = std::fs::read(&path).expect("read file");
                    out.insert(rel, bytes);
                }
            }
        }
        let mut map = std::collections::BTreeMap::new();
        walk(root, root, &mut map);
        map
    }

    #[test]
    fn status_does_not_refresh_git_index_after_mtime_change() {
        let tmp = tempfile::tempdir().expect("tempdir");
        run_git_fixture(tmp.path(), &["init", "-b", "main"]);
        let tracked = tmp.path().join("tracked.txt");
        std::fs::write(&tracked, "hello\n").expect("write tracked");
        run_git_fixture(tmp.path(), &["add", "tracked.txt"]);
        run_git_fixture(tmp.path(), &["commit", "-m", "initial"]);

        let repo = GitRepo::open(tmp.path(), ProcessGitRunner).expect("open repo");
        let index_path = repo.git_dir().join("index");
        let index_before = std::fs::read(&index_path).expect("read index before");

        // Bump tracked file mtime without changing its contents. Without GIT_OPTIONAL_LOCKS=0,
        // `git status` would rewrite `.git/index` to refresh the cached stat entry.
        let future_mtime = SystemTime::now() + Duration::from_secs(60);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&tracked)
            .expect("open tracked");
        file.set_modified(future_mtime).expect("set mtime");
        drop(file);

        let st = repo.status().expect("status should succeed");
        assert!(!st.is_dirty());
        assert_eq!(st.branch.as_deref(), Some("main"));

        let index_after = std::fs::read(&index_path).expect("read index after");
        assert_eq!(
            index_after, index_before,
            "read-only GitRepo::status must not refresh or modify .git/index"
        );
    }

    #[test]
    fn dry_run_odb_remote_preview_and_synthetic_commit_leave_dot_git_untouched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bare = tmp.path().join("remote.git");
        let local = tmp.path().join("local");
        let peer = tmp.path().join("peer");
        std::fs::create_dir(&bare).expect("mkdir bare");
        run_git_fixture(&bare, &["init", "--bare", "-b", "main"]);

        // Seed remote via peer clone.
        run_git_fixture(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), peer.to_str().unwrap()],
        );
        run_git_fixture(&peer, &["checkout", "-B", "main"]);
        std::fs::write(peer.join("base.txt"), "base\n").expect("write base");
        run_git_fixture(&peer, &["add", "base.txt"]);
        run_git_fixture(&peer, &["commit", "-m", "base"]);
        run_git_fixture(&peer, &["push", "-u", "origin", "main"]);

        // Clone into local and create a diverged local feature branch.
        run_git_fixture(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), local.to_str().unwrap()],
        );
        run_git_fixture(&local, &["config", "user.name", "mgit-test"]);
        run_git_fixture(&local, &["config", "user.email", "mgit-test@example.com"]);
        run_git_fixture(&local, &["checkout", "-b", "feat"]);
        std::fs::write(local.join("feat.txt"), "feat line 1\nfeat line 2\n").expect("write feat");
        run_git_fixture(&local, &["add", "feat.txt"]);
        run_git_fixture(&local, &["commit", "-m", "feat commit"]);
        let feat_oid = Oid::parse(&run_git_fixture(&local, &["rev-parse", "HEAD"])).unwrap();

        // Advance remote main from peer so local does NOT have the new remote commit.
        std::fs::write(peer.join("remote.txt"), "remote change\n").expect("write remote");
        run_git_fixture(&peer, &["add", "remote.txt"]);
        run_git_fixture(&peer, &["commit", "-m", "remote advance"]);
        run_git_fixture(&peer, &["push", "origin", "main"]);
        let remote_main_oid = Oid::parse(&run_git_fixture(&peer, &["rev-parse", "HEAD"])).unwrap();

        let repo = GitRepo::open(&local, ProcessGitRunner).expect("open local repo");
        let git_dir_before = snapshot_dir_bytes(repo.git_dir());

        // 1. ls_remote_heads discovers remote main without writing locally.
        let heads = repo.ls_remote_heads("origin").expect("ls_remote_heads");
        assert_eq!(heads.get("main"), Some(&remote_main_oid));
        assert!(!repo.commit_exists_with_odb(&remote_main_oid, None));

        // 2. Open DryRunOdb and fetch remote main strictly into the ephemeral ODB.
        let odb = repo.open_dry_run_odb().expect("open_dry_run_odb");
        let scratch_dir = odb._scratch.dir.clone();
        assert!(scratch_dir.exists());
        repo.fetch_branch_into_dry_run_odb("origin", "main", &odb)
            .expect("fetch into dry-run odb");

        assert!(repo.commit_exists_with_odb(&remote_main_oid, Some(&odb)));
        assert!(!repo.commit_exists_with_odb(&remote_main_oid, None));

        // 3. Compare refs using the ephemeral ODB.
        let relation = repo
            .compare_refs_with_odb(feat_oid.as_str(), remote_main_oid.as_str(), Some(&odb))
            .expect("compare_refs_with_odb");
        assert!(matches!(
            relation,
            RefRelation::Diverged {
                ahead: 1,
                behind: 1,
                ..
            }
        ));

        // 4. Preview merge and create synthetic merge commit inside DryRunOdb.
        let preview = repo
            .preview_merge_with_odb(remote_main_oid.as_str(), feat_oid.as_str(), Some(&odb))
            .expect("preview_merge_with_odb");
        let tree_oid = match preview {
            MergePreview::Clean { tree_oid } => tree_oid,
            other => panic!("expected Clean merge preview, got {other:?}"),
        };
        let synth_oid = repo
            .commit_tree_in_dry_run_odb(
                &tree_oid,
                &[&remote_main_oid, &feat_oid],
                "dry-run merge feat into main",
                &odb,
            )
            .expect("commit_tree_in_dry_run_odb");
        assert!(repo.commit_exists_with_odb(&synth_oid, Some(&odb)));
        assert!(!repo.commit_exists_with_odb(&synth_oid, None));

        // 5. Compute unpushed ahead stats against remote OIDs (with boundary & empty-tree fallback).
        let (ahead_count, stat, files) = repo
            .unpushed_ahead_stats_against_oids(
                &synth_oid,
                std::slice::from_ref(&remote_main_oid),
                Some(&odb),
            )
            .expect("unpushed_ahead_stats_against_oids with boundary");
        assert_eq!(ahead_count, 2); // feat commit + synthetic merge commit
        assert_eq!(stat.files, 1);
        assert_eq!(stat.insertions, 2);
        assert_eq!(files, vec!["feat.txt"]);

        let fake_missing = Oid::parse("ffffffffffffffffffffffffffffffffffffffff").unwrap();
        let (fallback_count, fallback_stat, fallback_files) = repo
            .unpushed_ahead_stats_against_oids(&feat_oid, &[fake_missing], Some(&odb))
            .expect("unpushed_ahead_stats_against_oids fallback");
        assert_eq!(fallback_count, 2); // base + feat
        assert_eq!(fallback_stat.files, 2);
        assert_eq!(fallback_files, vec!["base.txt", "feat.txt"]);

        // 6. Real .git directory must be 100% untouched byte-for-byte.
        let git_dir_after = snapshot_dir_bytes(repo.git_dir());
        let added: Vec<_> = git_dir_after
            .keys()
            .filter(|k| !git_dir_before.contains_key(*k))
            .collect();
        let removed: Vec<_> = git_dir_before
            .keys()
            .filter(|k| !git_dir_after.contains_key(*k))
            .collect();
        let modified: Vec<_> = git_dir_after
            .iter()
            .filter(|(k, v)| git_dir_before.get(*k).is_some_and(|prev| prev != *v))
            .map(|(k, _)| k)
            .collect();
        assert!(
            added.is_empty() && removed.is_empty() && modified.is_empty(),
            "dry-run ODB operations modified .git: added={added:?}, removed={removed:?}, modified={modified:?}"
        );

        // 7. Dropping DryRunOdb cleans up the ephemeral directory.
        drop(odb);
        assert!(!scratch_dir.exists());
    }

    #[test]
    fn ls_remote_heads_parses_branches_and_classifies_remote_errors() {
        let oid_a = "1111111111111111111111111111111111111111";
        let oid_b = "2222222222222222222222222222222222222222";
        let fake = FakeGitRunner::new();
        let repo = open_fake_repo(fake);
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

    #[test]
    fn rejects_leading_dash_arguments_and_supports_colon_odb_and_same_name_tag_branch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let colon_repo_dir = tmp.path().join("ws:colon");
        std::fs::create_dir(&colon_repo_dir).expect("mkdir colon");
        run_git_fixture(&colon_repo_dir, &["init", "-b", "main"]);
        std::fs::write(
            colon_repo_dir.join(".gitattributes"),
            "huge.txt conflict-marker-size=999999999999\n",
        )
        .expect("attrs");
        std::fs::write(colon_repo_dir.join("huge.txt"), "base\n").expect("huge");
        run_git_fixture(&colon_repo_dir, &["add", ".gitattributes", "huge.txt"]);
        run_git_fixture(&colon_repo_dir, &["commit", "-m", "init"]);
        run_git_fixture(&colon_repo_dir, &["branch", "release/v1"]);
        run_git_fixture(&colon_repo_dir, &["tag", "release/v1"]);

        let repo = GitRepo::open(&colon_repo_dir, ProcessGitRunner).expect("open colon repo");

        // Leading `-` options rejected at L1 without executing git.
        assert!(repo.fetch_remote("--all", false).is_err());
        assert!(repo.ls_remote_head("--upload-pack=false", "main").is_err());
        assert!(repo.rename_branch("release/v1", "--force").is_err());
        assert!(repo.switch("--orphan").is_err());
        assert!(repo.stage_paths([""]).is_err());

        // DryRunOdb works on paths containing `:` via `info/alternates` and uses 0o700 on Unix.
        let odb = repo
            .open_dry_run_odb()
            .expect("open dry-run odb on colon path");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&odb._scratch.dir)
                .expect("odb meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "ephemeral ODB dir must have 0o700 permissions");
        }
        assert!(odb._scratch.dir.join("info/alternates").is_file());
        let head = repo.resolve_commit("HEAD").expect("head");
        assert!(repo.commit_exists_with_odb(&head, Some(&odb)));

        // Huge conflict-marker-size overflowing i32 falls back to 7.
        let sizes = repo
            .conflict_marker_sizes_at(&["huge.txt".to_string()], Some("HEAD"))
            .expect("marker sizes");
        assert_eq!(sizes.get("huge.txt"), Some(&7));

        // Same-name branch and tag `release/v1` returns `release/v1`, not `heads/release/v1`.
        let branches = repo.list_local_branches().expect("branches");
        assert!(
            branches.iter().any(|b| b == "release/v1"),
            "branches must contain plain release/v1, got {branches:?}"
        );
    }
}
