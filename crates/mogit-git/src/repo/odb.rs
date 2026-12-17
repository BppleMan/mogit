use super::{GitRepo, odb_envs, reject_leading_dash};
use crate::cmd::GitCmd;
use crate::error::GitError;
use crate::model::Oid;
use crate::parse::classify_remote_error;
use crate::runner::{DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, GitOutput, GitRunner};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SCRATCH_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII temporary scratch directory (`0o700` on Unix) used for isolated ephemeral Git object
/// databases and temporary `GIT_INDEX_FILE` workspaces without touching the real `.git/` directory.
#[derive(Debug)]
pub struct ScratchDir {
    dir: PathBuf,
}

impl ScratchDir {
    pub fn create() -> std::io::Result<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..32 {
            let seq = SCRATCH_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("mogit-scratch-{pid}-{ts}-{seq}"));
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
            "failed to allocate ephemeral scratch directory",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Reusable ephemeral Git object database overlay backed by an auto-deleted [`ScratchDir`].
///
/// Passing this to `*_with_odb` / `*_in_dry_run_odb` APIs redirects all object writes
/// (`fetch`, `merge-tree`, `commit-tree`) into the scratch directory while reading existing
/// repository objects via `info/alternates`.
#[derive(Debug)]
pub struct DryRunOdb {
    scratch: ScratchDir,
    envs: Vec<(OsString, OsString)>,
}

impl DryRunOdb {
    pub(super) fn envs(&self) -> Vec<(OsString, OsString)> {
        self.envs.clone()
    }

    pub fn path(&self) -> &Path {
        self.scratch.path()
    }
}

impl<R: GitRunner> GitRepo<R> {
    /// Opens an isolated ephemeral ODB overlay backed by an auto-deleted [`ScratchDir`] so
    /// dry-run fetches, merge previews, and synthetic commits write zero bytes to `.git/objects`.
    pub fn open_dry_run_odb(&self) -> Result<DryRunOdb, GitError> {
        let scratch = ScratchDir::create().map_err(|source| GitError::Io {
            context: "create dry-run ODB scratch directory".to_string(),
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
        let info_dir = scratch.path().join("info");
        std::fs::create_dir_all(&info_dir).map_err(|source| GitError::Io {
            context: "create dry-run ODB info directory".to_string(),
            source,
        })?;
        let mut alt_buf = String::new();
        for alt in &alternates {
            alt_buf.push_str(&alt.to_string_lossy());
            alt_buf.push('\n');
        }
        std::fs::write(info_dir.join("alternates"), alt_buf).map_err(|source| GitError::Io {
            context: "write dry-run ODB info/alternates".to_string(),
            source,
        })?;
        let envs = vec![(
            OsString::from("GIT_OBJECT_DIRECTORY"),
            scratch.path().as_os_str().to_os_string(),
        )];
        Ok(DryRunOdb { scratch, envs })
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MergePreview, RefRelation};
    use crate::repo::test_support::{run_git_fixture, snapshot_dir_bytes};
    use crate::runner::ProcessGitRunner;

    #[test]
    fn dry_run_odb_remote_preview_and_synthetic_commit_leave_dot_git_untouched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bare = tmp.path().join("remote.git");
        let local = tmp.path().join("local");
        let peer = tmp.path().join("peer");
        std::fs::create_dir(&bare).expect("mkdir bare");
        run_git_fixture(&bare, &["init", "--bare", "-b", "main"]);

        run_git_fixture(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), peer.to_str().unwrap()],
        );
        run_git_fixture(&peer, &["checkout", "-B", "main"]);
        std::fs::write(peer.join("base.txt"), "base\n").expect("write base");
        run_git_fixture(&peer, &["add", "base.txt"]);
        run_git_fixture(&peer, &["commit", "-m", "base"]);
        run_git_fixture(&peer, &["push", "-u", "origin", "main"]);

        run_git_fixture(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), local.to_str().unwrap()],
        );
        run_git_fixture(&local, &["config", "user.name", "mogit-test"]);
        run_git_fixture(&local, &["config", "user.email", "mogit-test@example.com"]);
        run_git_fixture(&local, &["checkout", "-b", "feat"]);
        std::fs::write(local.join("feat.txt"), "feat line 1\nfeat line 2\n").expect("write feat");
        run_git_fixture(&local, &["add", "feat.txt"]);
        run_git_fixture(&local, &["commit", "-m", "feat commit"]);
        let feat_oid = Oid::parse(&run_git_fixture(&local, &["rev-parse", "HEAD"])).unwrap();

        std::fs::write(peer.join("remote.txt"), "remote change\n").expect("write remote");
        run_git_fixture(&peer, &["add", "remote.txt"]);
        run_git_fixture(&peer, &["commit", "-m", "remote advance"]);
        run_git_fixture(&peer, &["push", "origin", "main"]);
        let remote_main_oid = Oid::parse(&run_git_fixture(&peer, &["rev-parse", "HEAD"])).unwrap();

        let repo = GitRepo::open(&local, ProcessGitRunner).expect("open local repo");
        let git_dir_before = snapshot_dir_bytes(repo.git_dir());

        let heads = repo.ls_remote_heads("origin").expect("ls_remote_heads");
        assert_eq!(heads.get("main"), Some(&remote_main_oid));
        assert!(!repo.commit_exists_with_odb(&remote_main_oid, None));

        let odb = repo.open_dry_run_odb().expect("open_dry_run_odb");
        let scratch_dir = odb.path().to_path_buf();
        assert!(scratch_dir.exists());
        repo.fetch_branch_into_dry_run_odb("origin", "main", &odb)
            .expect("fetch into dry-run odb");

        assert!(repo.commit_exists_with_odb(&remote_main_oid, Some(&odb)));
        assert!(!repo.commit_exists_with_odb(&remote_main_oid, None));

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

        let (ahead_count, stat, files) = repo
            .unpushed_ahead_stats_against_oids(
                &synth_oid,
                std::slice::from_ref(&remote_main_oid),
                Some(&odb),
            )
            .expect("unpushed_ahead_stats_against_oids with boundary");
        assert_eq!(ahead_count, 2);
        assert_eq!(stat.files, 1);
        assert_eq!(stat.insertions, 2);
        assert_eq!(files, vec!["feat.txt"]);

        let fake_missing = Oid::parse("ffffffffffffffffffffffffffffffffffffffff").unwrap();
        let (fallback_count, fallback_stat, fallback_files) = repo
            .unpushed_ahead_stats_against_oids(&feat_oid, &[fake_missing], Some(&odb))
            .expect("unpushed_ahead_stats_against_oids fallback");
        assert_eq!(fallback_count, 2);
        assert_eq!(fallback_stat.files, 2);
        assert_eq!(fallback_files, vec!["base.txt", "feat.txt"]);

        let git_dir_after = snapshot_dir_bytes(repo.git_dir());
        assert_eq!(
            git_dir_after, git_dir_before,
            "dry-run ODB operations must leave .git untouched byte-for-byte"
        );

        drop(odb);
        assert!(!scratch_dir.exists());
    }
}
