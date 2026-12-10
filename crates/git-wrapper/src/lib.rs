pub mod cmd;
pub mod error;
pub mod model;
mod parse;
pub mod repo;
pub mod runner;

pub use cmd::GitCmd;
pub use error::GitError;
pub use model::{
    DiffStat, InProgressOp, MergeCommitOutcome, MergeOpts, MergePreview, NameStatusEntry,
    NoWorktreeMergeOpts, Oid, PushOpts, RefRelation, WorktreeStatus,
};
pub use repo::{GitRepo, MIN_GIT_VERSION, check_git_version};
pub use runner::{
    DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, ExecutionMode, GitInvocation, GitOutput,
    GitRunner, ProcessGitRunner,
};

#[cfg(any(test, feature = "test-utils"))]
pub use runner::FakeGitRunner;
