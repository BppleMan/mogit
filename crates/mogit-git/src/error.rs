use std::path::PathBuf;

fn format_exit_status(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(code) => format!("exit {code}"),
        None => "terminated by signal".to_string(),
    }
}

fn format_stderr_detail(stderr: &str, stdout: &str) -> String {
    let detail = stderr.trim();
    let fallback = stdout.trim();
    let msg = if !detail.is_empty() {
        detail
    } else if !fallback.is_empty() {
        fallback
    } else {
        return String::new();
    };
    if msg.contains('\n') {
        format!(":\n{msg}")
    } else {
        format!(": {msg}")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git version {found} is below minimum required {required}")]
    UnsupportedGitVersion { found: String, required: String },
    #[error("not a git repository: {}", .0.display())]
    NotAGitRepo(PathBuf),
    #[error("invalid git argument: {0}")]
    InvalidArgument(String),
    #[error("git I/O error ({context}): {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to spawn git command `{cmd}`: {source}")]
    SpawnFailed {
        cmd: String,
        #[source]
        source: std::io::Error,
    },
    #[error("git operation interrupted by signal")]
    Interrupted,
    #[error("git command timed out after {timeout_ms}ms: `{cmd}`")]
    Timeout { cmd: String, timeout_ms: u64 },
    #[error("authentication failed for `{cmd}`{}", format_stderr_detail(.stderr, ""))]
    AuthFailed { cmd: String, stderr: String },
    #[error("network error for `{cmd}`{}", format_stderr_detail(.stderr, ""))]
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
    #[error(
        "CAS ref update conflict for `{reference}` in {}{}",
        repo.display(),
        format_stderr_detail(.stderr, "")
    )]
    RefUpdateConflict {
        repo: PathBuf,
        reference: String,
        stderr: String,
    },
    #[error(
        "git command `{cmd}` failed ({}){}",
        format_exit_status(*.exit_code),
        format_stderr_detail(.stderr, .stdout)
    )]
    CommandFailed {
        cmd: String,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    #[error("failed to parse git output ({what}): {detail}")]
    ParseError { what: &'static str, detail: String },
}
