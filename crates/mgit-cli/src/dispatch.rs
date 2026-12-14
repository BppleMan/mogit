use crate::envelope::strip_ansi;
use crate::{Cli, Command, ConfigCommand};
use git_wrapper::{ProcessGitRunner, check_git_version};
use mgit_core::{
    AbortOptions, CommitOptions, ConfigMigrateOptions, CoreError, EventSink, ExecOptions,
    ExecutionReport, FetchOptions, InitOptions, InteractionError, InteractionProvider, Issue,
    IssueCode, MergeRunOptions, PushNoopPolicy, PushRunOptions, RenameOptions, RepoFilter,
    ResumeOptions, StatusOptions, SwitchOptions, run_abort, run_commit, run_config_migrate,
    run_exec, run_fetch, run_init, run_merge, run_push, run_rename, run_resume, run_status,
    run_switch,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// Maps pre-report `CoreError` variants to the normative exit code (`0..=5`)
/// and structured `Issue` (`docs/spec/architecture.md` §5.3–§5.4).
pub fn core_error_to_exit_and_issue(err: &CoreError) -> (u8, Issue) {
    let message = strip_ansi(&err.to_string());
    match err {
        CoreError::WorkspaceLocked { .. } | CoreError::RunPaused { .. } => {
            (5, Issue::error(IssueCode::WorkspaceLocked, message))
        }
        CoreError::Interaction(InteractionError::NonInteractiveRequired { .. }) => {
            (4, Issue::error(IssueCode::NonInteractiveRequired, message))
        }
        CoreError::Interaction(InteractionError::Interrupted)
        | CoreError::Git(git_wrapper::GitError::Interrupted) => {
            (130, Issue::error(IssueCode::CommandFailed, message))
        }
        CoreError::Interaction(InteractionError::Cancelled)
        | CoreError::Interaction(InteractionError::Failed(_)) => {
            (1, Issue::error(IssueCode::CommandFailed, message))
        }
        CoreError::InvalidArguments { .. } => {
            (4, Issue::error(IssueCode::InvalidArguments, message))
        }
        CoreError::ConfigNotFound { .. }
        | CoreError::ConfigParse { .. }
        | CoreError::ConfigMigration { .. } => (1, Issue::error(IssueCode::ConfigError, message)),
        CoreError::RunNotFound { .. } | CoreError::Git(_) | CoreError::Io(_) => {
            (1, Issue::error(IssueCode::CommandFailed, message))
        }
    }
}

pub fn resolve_start_dir(cli: &Cli) -> PathBuf {
    cli.cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn build_filter(cli: &Cli) -> RepoFilter {
    RepoFilter {
        profile: cli.profile.clone(),
        repos: cli.repos.clone(),
        exclude: cli.exclude.clone(),
    }
}

fn parse_commit_files_map(
    files_json: Option<&str>,
    files_file: Option<&PathBuf>,
) -> Result<BTreeMap<String, Vec<String>>, CoreError> {
    let raw = match (files_json, files_file) {
        (Some(inline), None) => inline.to_string(),
        (None, Some(path)) => {
            fs::read_to_string(path).map_err(|err| CoreError::InvalidArguments {
                detail: format!("failed to read --files-file `{}`: {err}", path.display()),
            })?
        }
        (None, None) => {
            return Err(CoreError::InvalidArguments {
                detail: "commit requires either --files-json <JSON> or --files-file <PATH>"
                    .to_string(),
            });
        }
        (Some(_), Some(_)) => {
            return Err(CoreError::InvalidArguments {
                detail: "specify either --files-json or --files-file, not both".to_string(),
            });
        }
    };

    serde_json::from_str::<BTreeMap<String, Vec<String>>>(&raw).map_err(|err| {
        CoreError::InvalidArguments {
            detail: format!("invalid commit file map JSON: {err}"),
        }
    })
}

fn requires_git_version_check(command: &Command) -> bool {
    !matches!(command, Command::Config(_) | Command::Exec(_))
}

pub fn execute_command(
    cli: &Cli,
    machine_mode: bool,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let runner = ProcessGitRunner;
    if requires_git_version_check(&cli.command) {
        check_git_version(&runner)?;
    }

    let start_dir = resolve_start_dir(cli);
    let filter = build_filter(cli);

    match &cli.command {
        Command::Init(args) => {
            let opts = InitOptions {
                scan: args.scan,
                main_branch: None,
                protected: Vec::new(),
                dry_run: cli.dry_run,
            };
            run_init(&start_dir, &opts, &runner, sink)
        }
        Command::Status(args) => {
            let opts = StatusOptions {
                filter,
                fetch: args.fetch,
                compare: args.compare.clone(),
            };
            run_status(&start_dir, &opts, &runner, sink)
        }
        Command::Fetch(args) => {
            let opts = FetchOptions {
                filter,
                remote: args.remote.clone(),
                ff_only: args.ff_only,
                dry_run: cli.dry_run,
            };
            run_fetch(&start_dir, &opts, &runner, sink)
        }
        Command::Switch(args) => {
            let opts = SwitchOptions {
                filter,
                branch: args.branch.clone(),
                missing_branch: args.missing_branch.map(Into::into),
                dry_run: cli.dry_run,
            };
            run_switch(&start_dir, &opts, &runner, sink, interaction)
        }
        Command::Commit(args) => {
            let files_by_repo =
                parse_commit_files_map(args.files_json.as_deref(), args.files_file.as_ref())?;
            let opts = CommitOptions {
                filter,
                message: args.message.clone(),
                files_by_repo,
                dry_run: cli.dry_run,
            };
            run_commit(&start_dir, &opts, &runner, sink)
        }
        Command::Merge(args) => {
            let opts = MergeRunOptions {
                filter,
                from: args.from.clone(),
                to: args.to.clone(),
                flow: args.flow.clone(),
                push: Some(false),
                command_name: Some("merge".to_string()),
                no_fetch: args.no_fetch,
                dry_run: cli.dry_run,
                yes: cli.yes,
                materialize_conflicts: args.materialize_conflicts,
                restore: args.restore.map(Into::into),
                missing_branch: args.missing_branch.map(Into::into),
                non_interactive: machine_mode,
            };
            run_merge(&start_dir, &opts, &runner, sink, interaction)
        }
        Command::Deploy(args) => {
            let push = if cli.yes || machine_mode {
                Some(true)
            } else {
                None
            };
            let opts = MergeRunOptions {
                filter,
                from: args.from.clone(),
                to: args.to.clone(),
                flow: args.flow.clone(),
                push,
                command_name: Some("deploy".to_string()),
                no_fetch: args.no_fetch,
                dry_run: cli.dry_run,
                yes: cli.yes,
                materialize_conflicts: args.materialize_conflicts,
                restore: args.restore.map(Into::into),
                missing_branch: args.missing_branch.map(Into::into),
                non_interactive: machine_mode,
            };
            run_merge(&start_dir, &opts, &runner, sink, interaction)
        }
        Command::Push(args) => {
            let push_noop = if args.always {
                Some(PushNoopPolicy::Always)
            } else if args.only_if_ahead {
                Some(PushNoopPolicy::OnlyIfAhead)
            } else {
                None
            };
            let opts = PushRunOptions {
                filter,
                branch: args.branch.clone(),
                set_upstream: args.set_upstream,
                push_noop,
                dry_run: cli.dry_run,
            };
            run_push(&start_dir, &opts, &runner, sink)
        }
        Command::Resume(args) => {
            let opts = ResumeOptions {
                filter,
                run_id: args.run_id.clone(),
                dry_run: cli.dry_run,
                yes: cli.yes,
                non_interactive: machine_mode,
            };
            run_resume(&start_dir, &opts, &runner, sink, interaction)
        }
        Command::Abort(args) => {
            let opts = AbortOptions {
                filter,
                run_id: args.run_id.clone(),
                dry_run: cli.dry_run,
            };
            run_abort(&start_dir, &opts, &runner, sink)
        }
        Command::Rename(args) => {
            let opts = RenameOptions {
                filter,
                branches: args.branches.clone(),
                from_prefix: args.from_prefix.clone(),
                to_prefix: args.to_prefix.clone(),
                delete_remote: args.delete_remote,
                dry_run: cli.dry_run,
            };
            run_rename(&start_dir, &opts, &runner, sink, interaction)
        }
        Command::Exec(args) => {
            let opts = ExecOptions {
                filter,
                shell: args.shell,
                cmd: args.cmd.clone(),
                timeout_secs: args.timeout,
                dry_run: cli.dry_run,
            };
            run_exec(&start_dir, &opts, sink)
        }
        Command::Config(args) => match &args.action {
            ConfigCommand::Migrate { write } => {
                let opts = ConfigMigrateOptions {
                    write: *write && !cli.dry_run,
                };
                run_config_migrate(&start_dir, &opts, sink)
            }
        },
    }
}
