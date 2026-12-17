use crate::args::{BuiltinCommand, DeployAction};
use crate::envelope::strip_ansi;
use crate::prefix::{Cli, CommandRoute, PassthroughArgs};
use mogit_core::{
    CoreError, EventSink, ExecOptions, ExecutionReport, InteractionError, InteractionProvider,
    Issue, IssueCode, PassthroughOptions, PreRepoObservation, PreparedPassthrough, RenameOptions,
    RepoFilter, SetupOptions, ValidatedPassthroughRepo, build_passthrough_invocation,
    complete_single_repo_passthrough, execute_prepared_passthrough, prepare_passthrough, run_abort,
    run_deploy, run_exec, run_rename, run_resume, run_setup,
};
use mogit_git::{
    GitRepo, GitRunner, ProcessGitRunner, StreamingGitError, StreamingGitOutcome,
    check_git_version, is_interrupted,
};
use mogit_tui::UnifiedPager;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;

pub enum TerminalPassthroughOutcome {
    Report(Box<ExecutionReport>),
    DirectExit(u8),
}

/// Maps pre-report `CoreError` variants to the normative exit code (`0..=5`, `130`)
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
        | CoreError::Git(mogit_git::GitError::Interrupted) => {
            (130, Issue::error(IssueCode::CommandFailed, message))
        }
        CoreError::Interaction(InteractionError::Cancelled | InteractionError::Failed(_)) => {
            (1, Issue::error(IssueCode::CommandFailed, message))
        }
        CoreError::InvalidArguments { .. } => {
            (4, Issue::error(IssueCode::InvalidArguments, message))
        }
        CoreError::ConfigNotFound { .. }
        | CoreError::ConfigParse { .. }
        | CoreError::ConfigMigration { .. }
        | CoreError::InvalidWorkspaceRepo { .. }
        | CoreError::StateParse { .. } => (1, Issue::error(IssueCode::ConfigError, message)),
        CoreError::RunNotFound { .. } | CoreError::Git(_) | CoreError::Io(_) => {
            (1, Issue::error(IssueCode::CommandFailed, message))
        }
    }
}

pub fn resolve_start_dir(cli: &Cli) -> PathBuf {
    cli.prefix
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

pub fn build_filter(cli: &Cli) -> RepoFilter {
    RepoFilter {
        profile: cli.prefix.profile.clone(),
        repos: cli.prefix.repos.clone(),
        exclude: cli.prefix.exclude.clone(),
    }
}

pub fn execute_builtin_command(
    cli: &Cli,
    machine_mode: bool,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let CommandRoute::Builtin(builtin) = &cli.route else {
        unreachable!("execute_builtin_command called on Passthrough route");
    };
    let runner = ProcessGitRunner;
    if builtin.requires_git_version_check() {
        check_git_version(&runner)?;
    }
    let start_dir = resolve_start_dir(cli);
    let filter = build_filter(cli);

    match builtin {
        BuiltinCommand::Deploy(args) => match args.to_action(&cli.prefix, filter, machine_mode)? {
            DeployAction::Resume(opts) => run_resume(&start_dir, &opts, &runner, sink, interaction),
            DeployAction::Abort(opts) => run_abort(&start_dir, &opts, &runner, sink),
            DeployAction::Run(opts) => run_deploy(&start_dir, &opts, &runner, sink, interaction),
        },
        BuiltinCommand::Setup(args) => {
            let _ = args.scan;
            let opts = SetupOptions {
                main_branch: None,
                protected: Vec::new(),
                dry_run: cli.prefix.dry_run || args.dry_run,
            };
            run_setup(&start_dir, &opts, &runner, sink)
        }
        BuiltinCommand::Rename(args) => run_rename(
            &start_dir,
            &RenameOptions {
                filter,
                branches: args.branches.clone(),
                from_prefix: args.from_prefix.clone(),
                to_prefix: args.to_prefix.clone(),
                delete_remote: args.delete_remote,
                dry_run: cli.prefix.dry_run || args.dry_run,
            },
            &runner,
            sink,
            interaction,
        ),
        BuiltinCommand::Exec(args) => run_exec(
            &start_dir,
            &ExecOptions {
                filter,
                shell: args.shell,
                cmd: args.cmd.clone(),
                timeout_secs: args.timeout,
                dry_run: cli.prefix.dry_run || args.dry_run,
            },
            sink,
        ),
    }
}

fn prepare_cli_passthrough(
    cli: &Cli,
    strict_utf8_output: bool,
    interactive_tty: bool,
    runner: &ProcessGitRunner,
    interaction: &dyn InteractionProvider,
) -> Result<(PreparedPassthrough, PassthroughOptions), CoreError> {
    let passthrough: &PassthroughArgs = match &cli.route {
        CommandRoute::Passthrough(p) => p,
        CommandRoute::Builtin(_) => unreachable!("passthrough dispatch called on Builtin route"),
    };
    check_git_version(runner)?;
    let stdin_is_piped = !io::stdin().is_terminal();
    let mut opts = PassthroughOptions {
        filter: build_filter(cli),
        args: passthrough.args.clone(),
        escaped_via_double_dash: passthrough.escaped_via_double_dash,
        dry_run: cli.prefix.dry_run,
        strict_utf8_output,
        stdin_is_piped,
        stdin_bytes: None,
        interactive_tty,
    };
    let prepared = prepare_passthrough(&resolve_start_dir(cli), &opts, runner, interaction)?;
    if prepared.inspected.reads_stdin && stdin_is_piped {
        let mut buf = Vec::new();
        io::stdin().lock().read_to_end(&mut buf)?;
        opts.stdin_bytes = Some(buf);
    }
    Ok((prepared, opts))
}

/// Runs Universal Git Passthrough in strict captured UTF-8 mode (`--json` or `--jsonl`).
pub fn execute_captured_passthrough(
    cli: &Cli,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<ExecutionReport, CoreError> {
    let runner = ProcessGitRunner;
    let (prepared, opts) = prepare_cli_passthrough(cli, true, false, &runner, interaction)?;
    execute_prepared_passthrough(&prepared, &opts, &runner, sink)
}

/// Runs Universal Git Passthrough in terminal TTY or `--non-interactive` / piped plain-text mode.
pub fn execute_terminal_passthrough(
    cli: &Cli,
    machine_mode: bool,
    sink: &dyn EventSink,
    interaction: &dyn InteractionProvider,
) -> Result<TerminalPassthroughOutcome, CoreError> {
    let runner = ProcessGitRunner;
    let interactive_tty = !machine_mode && io::stdout().is_terminal();
    let (mut prepared, opts) =
        prepare_cli_passthrough(cli, false, interactive_tty, &runner, interaction)?;

    if prepared.repos.len() == 1 && prepared.inspected.prefers_raw_bytes_single_repo {
        let inv = build_passthrough_invocation(
            &prepared.repos[0].toplevel,
            &opts,
            &prepared.inspected,
            false,
        );
        let out = runner.run(&inv)?;
        return finish_raw_single_repo_output(&out, cli.prefix.verbose)
            .map(TerminalPassthroughOutcome::DirectExit);
    }
    if prepared.inspected.is_long_output {
        return run_long_output_passthrough(&mut prepared, &opts, interactive_tty, interaction)
            .map(TerminalPassthroughOutcome::DirectExit);
    }
    if interactive_tty && prepared.inspected.requires_foreground_tty {
        return run_foreground_interactive_tty(&prepared, &opts)
            .map(TerminalPassthroughOutcome::DirectExit);
    }
    if prepared.repos.len() == 1 && !prepared.inspected.is_adapted() {
        let inv = build_passthrough_invocation(
            &prepared.repos[0].toplevel,
            &opts,
            &prepared.inspected,
            false,
        );
        let out = runner.run(&inv)?;
        if out.stdout_bytes.contains(&0) || std::str::from_utf8(&out.stdout_bytes).is_err() {
            return finish_raw_single_repo_output(&out, cli.prefix.verbose)
                .map(TerminalPassthroughOutcome::DirectExit);
        }
        let report = complete_single_repo_passthrough(
            &prepared,
            &opts,
            PreRepoObservation::default(),
            Ok(out),
            &runner,
            sink,
        );
        return Ok(TerminalPassthroughOutcome::Report(Box::new(report)));
    }

    let report = execute_prepared_passthrough(&prepared, &opts, &runner, sink)?;
    Ok(TerminalPassthroughOutcome::Report(Box::new(report)))
}

fn exit_code_from_git_status(ok: bool) -> u8 {
    if is_interrupted() {
        130
    } else if ok {
        0
    } else {
        1
    }
}

fn finish_raw_single_repo_output(
    out: &mogit_git::GitOutput,
    verbose: bool,
) -> Result<u8, CoreError> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(&out.stdout_bytes)
        .and_then(|()| stdout.flush())
    {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
        Err(e) => return Err(CoreError::Io(e)),
    }
    if !out.stderr_bytes.is_empty() && (out.exit_code != Some(0) || verbose) {
        let mut err_out = io::stderr().lock();
        let _ = err_out.write_all(&out.stderr_bytes);
        let _ = err_out.flush();
    }
    Ok(exit_code_from_git_status(out.exit_code == Some(0)))
}

fn run_foreground_interactive_tty(
    prepared: &PreparedPassthrough,
    opts: &PassthroughOptions,
) -> Result<u8, CoreError> {
    let runner = ProcessGitRunner;
    let (multi, mut any_failed) = (prepared.repos.len() > 1, false);
    for vrepo in &prepared.repos {
        if is_interrupted() {
            return Ok(130);
        }
        if multi {
            let _ = writeln!(io::stderr(), "==> {} <==", vrepo.selected.config.name);
        }
        let inv = build_passthrough_invocation(&vrepo.toplevel, opts, &prepared.inspected, true);
        match runner.run(&inv) {
            Ok(out) if out.exit_code != Some(0) => any_failed = true,
            Ok(_) => {}
            Err(mogit_git::GitError::Interrupted) => return Ok(130),
            Err(err) => {
                any_failed = true;
                let _ = writeln!(
                    io::stderr(),
                    "error ({}): {err}",
                    vrepo.selected.config.name
                );
            }
        }
    }
    Ok(exit_code_from_git_status(!any_failed))
}

fn describe_repo_branch(vrepo: &ValidatedPassthroughRepo) -> String {
    if let Ok(gr) = GitRepo::open(&vrepo.toplevel, ProcessGitRunner) {
        if let Ok(Some(branch)) = gr.symbolic_head_branch() {
            return branch;
        }
        if let Some(oid) = gr.read_head_oid_direct() {
            return format!("detached@{}", oid.short());
        }
    }
    "HEAD".to_string()
}

pub(crate) fn select_log_repos_via_provider(
    repos: &mut Vec<ValidatedPassthroughRepo>,
    interaction: &dyn InteractionProvider,
) -> Result<Option<u8>, CoreError> {
    let mut options = Vec::with_capacity(repos.len() + 1);
    options.push(format!("All repositories ({})", repos.len()));
    for vrepo in repos.iter() {
        options.push(format!(
            "{} ({})",
            vrepo.selected.config.name,
            describe_repo_branch(vrepo)
        ));
    }
    match interaction.select_option("Select repository for git log", &options, 0) {
        Ok(0) => Ok(None),
        Ok(choice) if choice <= repos.len() => {
            *repos = vec![repos[choice - 1].clone()];
            Ok(None)
        }
        Ok(_) => Ok(None),
        Err(InteractionError::Cancelled) => Ok(Some(0)),
        Err(InteractionError::Interrupted) => Ok(Some(130)),
        Err(other) => Err(CoreError::Interaction(other)),
    }
}

fn run_long_output_passthrough(
    prepared: &mut PreparedPassthrough,
    opts: &PassthroughOptions,
    interactive_tty: bool,
    interaction: &dyn InteractionProvider,
) -> Result<u8, CoreError> {
    let runner = ProcessGitRunner;
    if interactive_tty
        && prepared.inspected.is_bare_log
        && prepared.repos.len() > 1
        && let Some(early_exit) = select_log_repos_via_provider(&mut prepared.repos, interaction)?
    {
        return Ok(early_exit);
    }
    if interactive_tty && prepared.repos.len() == 1 && !prepared.inspected.has_git_no_pager {
        let inv = build_passthrough_invocation(
            &prepared.repos[0].toplevel,
            opts,
            &prepared.inspected,
            true,
        );
        return match runner.run(&inv) {
            Ok(out) => Ok(exit_code_from_git_status(out.exit_code == Some(0))),
            Err(mogit_git::GitError::Interrupted) => Ok(130),
            Err(err) => Err(CoreError::Git(err)),
        };
    }

    let mut pager = (interactive_tty && !prepared.inspected.has_git_no_pager)
        .then(UnifiedPager::try_spawn)
        .flatten();
    let (multi, mut any_failed) = (prepared.repos.len() > 1, false);
    let mut write_chunk = |bytes: &[u8]| -> io::Result<()> {
        if let Some(p) = pager.as_mut() {
            p.write_chunk(bytes)
        } else {
            let mut out = io::stdout().lock();
            out.write_all(bytes).and_then(|()| out.flush())
        }
    };

    for (idx, vrepo) in prepared.repos.iter().enumerate() {
        if is_interrupted() {
            break;
        }
        if multi {
            let hdr = if idx == 0 {
                format!("=== {} ===\n", vrepo.selected.config.name)
            } else {
                format!("\n=== {} ===\n", vrepo.selected.config.name)
            };
            match write_chunk(hdr.as_bytes()) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) => return Err(CoreError::Io(e)),
            }
        }
        match runner.run_streaming(
            &vrepo.toplevel,
            &opts.args,
            opts.stdin_bytes.as_deref(),
            &mut write_chunk,
        ) {
            Ok(StreamingGitOutcome::Completed {
                exit_code,
                stderr_bytes,
            }) if exit_code != Some(0) => {
                any_failed = true;
                if !stderr_bytes.is_empty() {
                    let _ = io::stderr().lock().write_all(&stderr_bytes);
                }
            }
            Ok(StreamingGitOutcome::Completed { .. }) => {}
            Ok(StreamingGitOutcome::BrokenPipe | StreamingGitOutcome::Interrupted) => break,
            Err(StreamingGitError::Spawn(err)) => {
                any_failed = true;
                let _ = writeln!(
                    io::stderr(),
                    "failed to spawn git in `{}`: {err}",
                    vrepo.selected.config.name
                );
            }
            Err(StreamingGitError::Write(err)) => return Err(CoreError::Io(err)),
        }
    }
    if let Some(mut p) = pager.take() {
        p.finish();
    }
    Ok(exit_code_from_git_status(!any_failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mogit_core::{BranchChoice, RepoConfig, SelectedRepo};

    struct MockPicker(Result<usize, fn() -> InteractionError>);
    impl InteractionProvider for MockPicker {
        fn select_branch(
            &self,
            _: &str,
            _: &[BranchChoice],
            _: Option<&str>,
        ) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn multi_select_branches(
            &self,
            _: &str,
            _: &[BranchChoice],
        ) -> Result<Vec<String>, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn confirm(&self, _: &str, _: bool) -> Result<bool, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn input_text(&self, _: &str, _: Option<&str>) -> Result<String, InteractionError> {
            Err(InteractionError::Cancelled)
        }
        fn select_option(
            &self,
            _: &str,
            _: &[String],
            _: usize,
        ) -> Result<usize, InteractionError> {
            self.0.map_err(|mk| mk())
        }
    }

    #[test]
    fn error_mapping_filters_and_injected_log_picker_behave_accurately() {
        assert_eq!(
            core_error_to_exit_and_issue(&CoreError::WorkspaceLocked {
                lock_path: PathBuf::from("l")
            })
            .0,
            5
        );
        assert_eq!(
            core_error_to_exit_and_issue(&CoreError::Git(mogit_git::GitError::Interrupted)).0,
            130
        );
        assert_eq!(
            core_error_to_exit_and_issue(&CoreError::StateParse {
                path: PathBuf::from("p"),
                detail: "x".into()
            })
            .0,
            1
        );
        let (code, iss) = core_error_to_exit_and_issue(&CoreError::Interaction(
            InteractionError::NonInteractiveRequired {
                prompt: "\x1b[31mp\x1b[0m".into(),
            },
        ));
        assert_eq!(
            (code, iss.code, iss.message.contains('\x1b')),
            (4, IssueCode::NonInteractiveRequired, false)
        );

        let fake = |n: &str| ValidatedPassthroughRepo {
            selected: SelectedRepo {
                config: RepoConfig {
                    name: n.into(),
                    path: PathBuf::from(n),
                    remote: None,
                    tags: vec![],
                    push_tier: None,
                    depends_on: vec![],
                    default_branch: None,
                },
                abs_path: PathBuf::from(n),
                remote: "origin".into(),
                default_branch: "main".into(),
                effective_push_tier: 0,
            },
            toplevel: PathBuf::from("/tmp/nonexistent-mogit-cli"),
            git_dir: None,
        };
        let mut repos = vec![fake("a"), fake("b")];
        assert_eq!(
            select_log_repos_via_provider(&mut repos, &MockPicker(Ok(2))).unwrap(),
            None
        );
        assert_eq!(repos[0].selected.config.name, "b");
        assert_eq!(
            select_log_repos_via_provider(
                &mut repos,
                &MockPicker(Err(|| InteractionError::Cancelled))
            )
            .unwrap(),
            Some(0)
        );
        assert_eq!(
            select_log_repos_via_provider(
                &mut repos,
                &MockPicker(Err(|| InteractionError::Interrupted))
            )
            .unwrap(),
            Some(130)
        );
    }
}
