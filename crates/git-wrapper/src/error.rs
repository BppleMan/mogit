use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git version {found} is below minimum required {required}")]
    UnsupportedGitVersion { found: String, required: String },
    #[error("not a git repository: {}", .0.display())]
    NotAGitRepo(PathBuf),
    #[error("failed to spawn git command `{cmd}`: {source}")]
    SpawnFailed {
        cmd: String,
        #[source]
        source: std::io::Error,
    },
    #[error("git command timed out after {timeout_ms}ms: `{cmd}`")]
    Timeout { cmd: String, timeout_ms: u64 },
    #[error("authentication failed for `{cmd}`")]
    AuthFailed { cmd: String, stderr: String },
    #[error("network error for `{cmd}`")]
    NetworkError { cmd: String, stderr: String },
    #[error("ref not found `{reference}` in {}", repo.display())]
    RefNotFound { repo: PathBuf, reference: String },
    #[error("repository {} is in detached HEAD state", repo.display())]
    DetachedHead { repo: PathBuf },
    #[error("working tree is dirty in {}", repo.display())]
    DirtyWorktree { repo: PathBuf, files: Vec<String> },
    #[error("target branch `{branch}` is currently checked out in {}", repo.display())]
    TargetBranchCheckedOut { repo: PathBuf, branch: String },
    #[error("merge conflict in {}", repo.display())]
    MergeConflict { repo: PathBuf, files: Vec<String> },
    #[error("rebase conflict in {}", repo.display())]
    RebaseConflict { repo: PathBuf, files: Vec<String> },
    #[error("non-fast-forward update rejected for `{branch}` on `{remote}`")]
    NonFastForward {
        repo: PathBuf,
        remote: String,
        branch: String,
    },
    #[error("CAS ref update conflict for `{reference}` in {}", repo.display())]
    RefUpdateConflict {
        repo: PathBuf,
        reference: String,
        stderr: String,
    },
    #[error("git command `{cmd}` failed (exit {exit_code:?})")]
    CommandFailed {
        cmd: String,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    #[error("failed to parse git output ({what}): {detail}")]
    ParseError { what: &'static str, detail: String },
}
