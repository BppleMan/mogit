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
pub use repo::{DryRunOdb, GitRepo, MIN_GIT_VERSION, check_git_version};
pub use runner::{
    DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, ExecutionMode, GitInvocation, GitOutput,
    GitRunner, ProcessGitRunner, clear_interrupted, install_signal_handlers, interrupt_count,
    interrupted_signal, is_force_interrupted, is_interrupted, mark_interrupted,
    mark_tty_raw_interrupted, process_group_alive, register_child_pgid,
    reraise_interrupt_if_needed, unregister_child_pgid, with_interrupt_cleanup,
};

#[cfg(any(test, feature = "test-utils"))]
pub use runner::FakeGitRunner;
