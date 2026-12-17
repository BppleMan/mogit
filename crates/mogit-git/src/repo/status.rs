use super::{DryRunOdb, GitRepo, ScratchDir, odb_envs, reject_empty_pathspecs};
use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::{DiffStat, InProgressOp, NameStatusEntry, Oid, WorktreeStatus};
use crate::parse::{parse_diff_name_status_z, parse_diff_numstat_z, parse_status_porcelain_v2_z};
use crate::runner::{DEFAULT_LOCAL_TIMEOUT, GitRunner};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};

impl<R: GitRunner> GitRepo<R> {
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

    pub fn reset_hard(&self, target: &str) -> Result<(), GitError> {
        self.run_local_ok(GitCmd::new("reset").flag("--hard").arg(target), None)?;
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

    pub fn diff_numstat_between(
        &self,
        from: &Oid,
        to: &Oid,
    ) -> Result<(DiffStat, Vec<String>), GitError> {
        self.diff_numstat_between_with_odb(from, to, None)
    }

    pub(super) fn diff_numstat_between_with_odb(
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

    /// Queries `.gitattributes` `conflict-marker-size` for each path consistently with the content
    /// being inspected (`None` for current staged index, `Some(spec)` via an isolated [`ScratchDir`]
    /// `GIT_INDEX_FILE`), defaulting to `7`.
    pub fn conflict_marker_sizes_at(
        &self,
        paths: &[String],
        commit_spec: Option<&str>,
    ) -> Result<HashMap<String, usize>, GitError> {
        let mut sizes = HashMap::new();
        if paths.is_empty() {
            return Ok(sizes);
        }

        let mut envs: Vec<(OsString, OsString)> = Vec::new();
        let _scratch = if let Some(spec) = commit_spec {
            let scratch = ScratchDir::create().map_err(|source| GitError::Io {
                context: "create scratch directory for check-attr index".to_string(),
                source,
            })?;
            let temp_index = scratch.path().join("index");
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::test_support::run_git_fixture;
    use crate::runner::ProcessGitRunner;
    use std::time::{Duration, SystemTime};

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
    fn rejects_leading_dash_arguments_with_invalid_argument_and_supports_colon_odb() {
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

        assert!(matches!(
            repo.fetch_remote("--all", false),
            Err(GitError::InvalidArgument(_))
        ));
        assert!(matches!(
            repo.ls_remote_head("--upload-pack=false", "main"),
            Err(GitError::InvalidArgument(_))
        ));
        assert!(matches!(
            repo.rename_branch("release/v1", "--force"),
            Err(GitError::InvalidArgument(_))
        ));
        assert!(matches!(
            repo.switch("--orphan"),
            Err(GitError::InvalidArgument(_))
        ));
        assert!(matches!(
            repo.stage_paths([""]),
            Err(GitError::InvalidArgument(_))
        ));

        let odb = repo
            .open_dry_run_odb()
            .expect("open dry-run odb on colon path");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(odb.path())
                .expect("odb meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "ephemeral ODB dir must have 0o700 permissions");
        }
        assert!(odb.path().join("info/alternates").is_file());
        let head = repo.resolve_commit("HEAD").expect("head");
        assert!(repo.commit_exists_with_odb(&head, Some(&odb)));

        let sizes = repo
            .conflict_marker_sizes_at(&["huge.txt".to_string()], Some("HEAD"))
            .expect("marker sizes");
        assert_eq!(sizes.get("huge.txt"), Some(&7));

        let branches = repo.list_local_branches().expect("branches");
        assert!(
            branches.iter().any(|b| b == "release/v1"),
            "branches must contain plain release/v1, got {branches:?}"
        );
    }
}
