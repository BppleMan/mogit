#![forbid(unsafe_code)]

mod merge;
mod odb;
mod open;
mod rebase;
mod refs;
mod remote;
mod status;

pub use odb::{DryRunOdb, ScratchDir};
pub use open::{GitRepo, MIN_GIT_VERSION, check_git_version};

use crate::error::GitError;
use std::ffi::OsString;
use std::path::Path;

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
        return Err(GitError::InvalidArgument(format!(
            "invalid {kind} `{val}`: must not start with `-`"
        )));
    }
    Ok(())
}

fn reject_empty_pathspecs(paths: &[OsString]) -> Result<(), GitError> {
    if paths.iter().any(|p| p.is_empty()) {
        return Err(GitError::InvalidArgument(
            "empty pathspec is not allowed".to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod test_support {
    use super::GitRepo;
    use crate::runner::FakeGitRunner;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    pub(super) fn open_fake_repo(fake: FakeGitRunner) -> GitRepo<FakeGitRunner> {
        fake.push_ok("/virtual/repo\n/virtual/repo/.git\n/virtual/repo/.git\n");
        GitRepo::open("/virtual/repo", fake).expect("open fake repo")
    }

    pub(super) fn run_git_fixture(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "mogit-test")
            .env("GIT_AUTHOR_EMAIL", "mogit-test@example.com")
            .env("GIT_COMMITTER_NAME", "mogit-test")
            .env("GIT_COMMITTER_EMAIL", "mogit-test@example.com")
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

    pub(super) fn snapshot_dir_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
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
        let mut map = BTreeMap::new();
        walk(root, root, &mut map);
        map
    }
}
