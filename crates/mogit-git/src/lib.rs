pub mod cmd;
pub mod error;
pub mod model;
mod parse;
pub mod repo;
pub mod runner;
pub mod sys_unix;

pub use cmd::GitCmd;
pub use error::GitError;
pub use model::{
    DiffStat, InProgressOp, MergeCommitOutcome, MergeOpts, MergePreview, NameStatusEntry,
    NoWorktreeMergeOpts, Oid, PushOpts, RefRelation, WorktreeStatus,
};
pub use repo::{DryRunOdb, GitRepo, MIN_GIT_VERSION, ScratchDir, check_git_version};
pub use runner::{
    CapturedCommand, CapturedCommandError, CapturedCommandOutput, CapturedTermination,
    DEFAULT_LOCAL_TIMEOUT, DEFAULT_NETWORK_TIMEOUT, EXEC_NON_INTERACTIVE_ENVS, ExecutionMode,
    GitInvocation, GitOutput, GitRunner, INHERITED_GIT_HOOK_ENVS, PASSTHROUGH_NON_INTERACTIVE_ENVS,
    ProcessGitRunner, StreamingGitError, StreamingGitOutcome, format_command_display,
    run_captured_command, run_captured_command_with_interrupt, run_streaming_git,
};
pub use sys_unix::{
    InterruptToken, PgidGuard, SIGINT, SIGKILL, SIGTERM, clear_interrupted,
    configure_process_group, install_signal_handlers, interrupt_count, interrupted_signal,
    is_force_interrupted, is_interrupted, mark_interrupted, mark_tty_raw_interrupted,
    process_group_alive, register_child_pgid, reraise_interrupt_if_needed, signal_child_group,
    signal_process_group, terminate_and_reap_child_group, unregister_child_pgid,
    with_interrupt_cleanup,
};

#[cfg(any(test, feature = "test-utils"))]
pub use runner::FakeGitRunner;
