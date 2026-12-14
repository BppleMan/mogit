mod dispatch;
pub mod envelope;

pub use envelope::{JsonEnvelope, JsonlEventSink, SCHEMA_VERSION};

use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use dispatch::{core_error_to_exit_and_issue, execute_command, resolve_start_dir};
use envelope::strip_ansi;
use mgit_core::{
    InteractionProvider, Issue, IssueCode, MissingBranchPolicy, NonInteractiveProvider,
    NoopEventSink, RestorePolicy,
};
use mgit_tui::{DualZoneEventSink, InquireProvider, format_error_line};
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Once};

static COLOR_EYRE_INIT: Once = Once::new();

#[derive(Debug, Parser)]
#[command(
    name = "mgit",
    version,
    about = "Multi-repository Git CLI for humans and AI agents"
)]
pub struct Cli {
    /// Run as if mgit was started in <CWD> instead of the current working directory
    #[arg(short = 'C', long, global = true)]
    pub cwd: Option<PathBuf>,

    /// Select repositories defined by a named profile in .mgit/config.toml
    #[arg(long, global = true)]
    pub profile: Option<String>,

    /// Comma-separated list of repository names to include
    #[arg(long, global = true)]
    pub repos: Vec<String>,

    /// Comma-separated list of repository names to exclude
    #[arg(long, global = true)]
    pub exclude: Vec<String>,

    /// Output a single machine-readable JSON envelope (schema v1) to stdout
    #[arg(long, global = true, conflicts_with = "jsonl")]
    pub json: bool,

    /// Stream newline-delimited JSON events (NDJSON) to stdout
    #[arg(long, global = true, conflicts_with = "json")]
    pub jsonl: bool,

    /// Disable interactive prompts and TTY cursor control
    #[arg(long, global = true)]
    pub non_interactive: bool,

    /// Preview planned actions without modifying repositories or remotes
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Automatically accept confirmation prompts (for example push in `deploy`)
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,

    /// Show raw underlying git command stdout/stderr details
    #[arg(short = 'v', long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Initialize .mgit/config.toml for a multi-repository workspace
    Init(InitArgs),
    /// Show branch, dirty state, ahead/behind, and optional merge comparison across repos
    Status(StatusArgs),
    /// Fetch remote updates across repositories (optionally fast-forwarding local branches)
    Fetch(FetchArgs),
    /// Switch repositories to a target branch
    #[command(visible_alias = "checkout")]
    Switch(SwitchArgs),
    /// Selectively stage and commit an explicit per-repository file map
    Commit(CommitArgs),
    /// Merge source branch into target branch locally across repositories (never pushes)
    Merge(MergeArgs),
    /// Merge source branch into target branch and push merged/ahead repos in push_tier order
    Deploy(MergeArgs),
    /// Push repositories in ascending push_tier order (defaults to each repo's current branch)
    Push(PushArgs),
    /// Resume a paused checkpoint run after resolving merge or rebase conflicts
    Resume(RunIdArgs),
    /// Safely abort and roll back unpushed changes from a checkpoint run
    Abort(RunIdArgs),
    /// Batch-rename local branches by prefix across repositories
    Rename(RenameArgs),
    /// Run a command across selected repositories
    #[command(visible_alias = "manual")]
    Exec(ExecArgs),
    /// Manage workspace configuration files (migrate legacy config.toml to V5)
    Config(ConfigArgs),
}

impl Command {
    pub fn name(&self) -> &'static str {
        match self {
            Command::Init(_) => "init",
            Command::Status(_) => "status",
            Command::Fetch(_) => "fetch",
            Command::Switch(_) => "switch",
            Command::Commit(_) => "commit",
            Command::Merge(_) => "merge",
            Command::Deploy(_) => "deploy",
            Command::Push(_) => "push",
            Command::Resume(_) => "resume",
            Command::Abort(_) => "abort",
            Command::Rename(_) => "rename",
            Command::Exec(_) => "exec",
            Command::Config(args) => match args.action {
                ConfigCommand::Migrate { .. } => "config migrate",
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MissingBranchArg {
    Skip,
    Fail,
}

impl From<MissingBranchArg> for MissingBranchPolicy {
    fn from(arg: MissingBranchArg) -> Self {
        match arg {
            MissingBranchArg::Skip => MissingBranchPolicy::Skip,
            MissingBranchArg::Fail => MissingBranchPolicy::Fail,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RestoreArg {
    Original,
    Source,
    None,
}

impl From<RestoreArg> for RestorePolicy {
    fn from(arg: RestoreArg) -> Self {
        match arg {
            RestoreArg::Original => RestorePolicy::Original,
            RestoreArg::Source => RestorePolicy::Source,
            RestoreArg::None => RestorePolicy::None,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct InitArgs {
    /// Scan subdirectories for Git repositories
    #[arg(long)]
    pub scan: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Fetch from remotes before computing status
    #[arg(long)]
    pub fetch: bool,

    /// Compare each repository's HEAD against <REF> with read-only merge preview
    #[arg(long)]
    pub compare: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct FetchArgs {
    /// Remote name to fetch (defaults to each repo's configured remote)
    #[arg(long)]
    pub remote: Option<String>,

    /// Fast-forward non-protected local branches after fetching
    #[arg(long)]
    pub ff_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SwitchArgs {
    /// Target branch name to switch to (prompts interactively if omitted)
    pub branch: Option<String>,

    /// Behavior when a repository does not have the target branch
    #[arg(long, value_enum)]
    pub missing_branch: Option<MissingBranchArg>,
}

#[derive(Debug, Clone, Args)]
pub struct CommitArgs {
    /// Commit message applied to all repositories with staged changes
    #[arg(short = 'm', long)]
    pub message: String,

    /// Inline JSON map of `{"repo": ["path/a", "path/b"]}` specifying exact files to commit
    #[arg(long, conflicts_with = "files_file")]
    pub files_json: Option<String>,

    /// Path to a JSON file containing the per-repository file map to commit
    #[arg(long, conflicts_with = "files_json")]
    pub files_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct MergeArgs {
    /// Source branch or commit to merge from
    #[arg(long)]
    pub from: Option<String>,

    /// Target branch to merge into
    #[arg(long)]
    pub to: Option<String>,

    /// Named multi-step merge route defined under `[flows.<NAME>]` in config
    #[arg(long)]
    pub flow: Option<String>,

    /// Skip fetching remotes before planning merges
    #[arg(long)]
    pub no_fetch: bool,

    /// Switch only conflicted repositories into MERGE_HEAD state for IDE/manual resolution
    #[arg(long)]
    pub materialize_conflicts: bool,

    /// Policy for restoring worktrees switched during worktree merges
    #[arg(long, value_enum)]
    pub restore: Option<RestoreArg>,

    /// Behavior when a repository is missing the source branch
    #[arg(long, value_enum)]
    pub missing_branch: Option<MissingBranchArg>,
}

#[derive(Debug, Clone, Args)]
pub struct PushArgs {
    /// Specific branch to push across repositories (defaults to each repo's current branch)
    #[arg(long)]
    pub branch: Option<String>,

    /// Set upstream tracking reference after pushing
    #[arg(long)]
    pub set_upstream: bool,

    /// Push only repositories whose branch is ahead of its remote tracking branch
    #[arg(long, conflicts_with = "always")]
    pub only_if_ahead: bool,

    /// Always invoke git push even when local and remote tracking refs match
    #[arg(long, conflicts_with = "only_if_ahead")]
    pub always: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RunIdArgs {
    /// Specific checkpoint run ID from .mgit/runs/ (defaults to latest.json)
    #[arg(long)]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct RenameArgs {
    /// Branch prefix to replace
    #[arg(long)]
    pub from_prefix: Option<String>,

    /// New replacement branch prefix
    #[arg(long)]
    pub to_prefix: Option<String>,

    /// Comma-separated list of branch names to rename
    #[arg(long)]
    pub branches: Vec<String>,

    /// Push renamed branch and lease-delete old remote branch after verifying no unmerged remote commits
    #[arg(long)]
    pub delete_remote: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ExecArgs {
    /// Execute the command via `sh -c` instead of direct argv
    #[arg(long)]
    pub shell: bool,

    /// Optional per-repository command timeout in seconds (default: no timeout)
    #[arg(long)]
    pub timeout: Option<u64>,

    /// Command and arguments to run inside each repository (after `--`)
    #[arg(last = true)]
    pub cmd: Vec<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum ConfigCommand {
    /// Preview or write migration of legacy config.toml (V0-V4) to .mgit/config.toml (V5)
    Migrate {
        /// Write .mgit/config.toml and back up legacy config.toml to config.toml.bak
        #[arg(long)]
        write: bool,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Core(#[from] mgit_core::CoreError),
    #[error(transparent)]
    Tui(#[from] mgit_tui::TuiError),
    #[error(transparent)]
    Git(#[from] git_wrapper::GitError),
}

/// Auto-detects machine mode per `docs/spec/architecture.md` §5.2.
/// Checks both `stdin` and `stderr` (where interactive `inquire` prompts render) so redirected
/// background runs (`>out 2>err`) never hang in raw mode while interactive stdout pipelines
/// (`mgit deploy ... | cat`) can still prompt on the controlling terminal.
pub fn is_machine_mode(cli: &Cli) -> bool {
    cli.json
        || cli.jsonl
        || cli.non_interactive
        || !std::io::stdin().is_terminal()
        || !std::io::stderr().is_terminal()
        || std::env::var_os("CI").is_some()
}

struct RawArgHints {
    json: bool,
    jsonl: bool,
    command: String,
    cwd: Option<PathBuf>,
    profile: Option<String>,
}

fn should_not_swallow_as_option_value(tok: &OsString) -> bool {
    let s = tok.to_string_lossy();
    s == "--"
        || s == "--json"
        || s == "--jsonl"
        || s.starts_with("--json=")
        || s.starts_with("--jsonl=")
}

fn inspect_raw_args(raw_args: &[OsString]) -> RawArgHints {
    let mut json = false;
    let mut jsonl = false;
    let mut cwd = None;
    let mut profile = None;
    let mut command: Option<String> = None;

    let mut iter = raw_args.iter().skip(1).peekable();
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        if s == "--" {
            break;
        }
        if s == "--json" || s == "--json=true" {
            json = true;
            continue;
        }
        if s == "--json=false" {
            json = false;
            continue;
        }
        if s == "--jsonl" || s == "--jsonl=true" {
            jsonl = true;
            continue;
        }
        if s == "--jsonl=false" {
            jsonl = false;
            continue;
        }
        if s == "-C" || s == "--cwd" {
            if iter
                .peek()
                .is_some_and(|next| !should_not_swallow_as_option_value(next))
                && let Some(val) = iter.next()
            {
                cwd = Some(PathBuf::from(val));
            }
            continue;
        }
        if let Some(val) = s.strip_prefix("--cwd=") {
            cwd = Some(PathBuf::from(val));
            continue;
        }
        if s == "--profile" {
            if iter
                .peek()
                .is_some_and(|next| !should_not_swallow_as_option_value(next))
                && let Some(val) = iter.next()
            {
                profile = Some(val.to_string_lossy().into_owned());
            }
            continue;
        }
        if let Some(val) = s.strip_prefix("--profile=") {
            profile = Some(val.to_string());
            continue;
        }
        if matches!(s.as_ref(), "--repos" | "--exclude") {
            if iter
                .peek()
                .is_some_and(|next| !should_not_swallow_as_option_value(next))
            {
                let _ = iter.next();
            }
            continue;
        }
        if !s.starts_with('-') && command.is_none() {
            command = Some(s.into_owned());
        }
    }

    RawArgHints {
        json,
        jsonl,
        command: command.unwrap_or_else(|| "cli".to_string()),
        cwd,
        profile,
    }
}

fn write_json_stdout(envelope: &JsonEnvelope) {
    if let Ok(serialized) = serde_json::to_string_pretty(envelope) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{serialized}");
        let _ = out.flush();
    }
}

pub fn run() -> ExitCode {
    git_wrapper::install_signal_handlers();
    let code = run_from_args(std::env::args_os());
    // POSIX Wait-and-Cooperative-Exit: after waiting for git and flushing cleanup output,
    // re-raise SIGINT/SIGTERM to self so parent shells (`bash` loops/scripts) abort immediately.
    git_wrapper::reraise_interrupt_if_needed();
    code
}

pub fn run_from_args<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match Cli::try_parse_from(&raw_args) {
        Ok(parsed) => parsed,
        Err(err) => {
            let hints = inspect_raw_args(&raw_args);
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                if hints.json || hints.jsonl {
                    let clean = strip_ansi(&err.to_string());
                    let mut out = std::io::stdout().lock();
                    let _ = write!(out, "{clean}");
                    let _ = out.flush();
                } else {
                    let _ = err.print();
                }
                return ExitCode::from(0);
            }

            if err.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                && !hints.json
                && !hints.jsonl
            {
                let mut cmd = Cli::command();
                let _ = cmd.print_help();
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out);
                let _ = out.flush();
                return ExitCode::from(0);
            }

            let clean_msg = strip_ansi(&err.to_string()).trim().to_string();
            if hints.json || hints.jsonl {
                let root = hints.cwd.unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                });
                let envelope = JsonEnvelope::from_error(
                    hints.command,
                    root,
                    hints.profile,
                    4,
                    Issue::error(IssueCode::InvalidArguments, clean_msg),
                );
                if hints.jsonl {
                    JsonlEventSink::new_stdout().emit_error_envelope(envelope);
                } else {
                    write_json_stdout(&envelope);
                }
            } else {
                let use_color =
                    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
                let _ = format_error_line(&mut std::io::stderr(), &clean_msg, use_color);
            }
            return ExitCode::from(4);
        }
    };

    let machine_mode = is_machine_mode(&cli);
    if !machine_mode {
        COLOR_EYRE_INIT.call_once(|| {
            let _ = color_eyre::install();
        });
    }

    if cli.json {
        let sink = NoopEventSink;
        let interaction = NonInteractiveProvider;
        return match execute_command(&cli, true, &sink, &interaction) {
            Ok(report) => {
                let code = report.exit_code;
                let envelope = JsonEnvelope::from_report(report);
                write_json_stdout(&envelope);
                ExitCode::from(code)
            }
            Err(err) => {
                let (code, issue) = core_error_to_exit_and_issue(&err);
                let envelope = JsonEnvelope::from_error(
                    cli.command.name(),
                    resolve_start_dir(&cli),
                    cli.profile.clone(),
                    code,
                    issue,
                );
                write_json_stdout(&envelope);
                ExitCode::from(code)
            }
        };
    }

    if cli.jsonl {
        let sink = JsonlEventSink::new_stdout();
        let interaction = NonInteractiveProvider;
        return match execute_command(&cli, true, &sink, &interaction) {
            Ok(report) => ExitCode::from(report.exit_code),
            Err(err) => {
                let (code, issue) = core_error_to_exit_and_issue(&err);
                let envelope = JsonEnvelope::from_error(
                    cli.command.name(),
                    resolve_start_dir(&cli),
                    cli.profile.clone(),
                    code,
                    issue,
                );
                sink.emit_error_envelope(envelope);
                ExitCode::from(code)
            }
        };
    }

    // Human or non-interactive plain-text mode via Gradle-style dual-zone TUI.
    // In machine mode (e.g. `--non-interactive` or `CI=1` inside a PTY), strictly disable
    // `MultiProgress` and ANSI styling so `stdout` never contains ANSI escape sequences.
    let sink = Arc::new(if machine_mode {
        DualZoneEventSink::new_plain_stdout(cli.verbose)
    } else {
        DualZoneEventSink::new(cli.verbose)
    });
    if let Ok(loaded) = mgit_core::load_workspace_config(&resolve_start_dir(&cli)) {
        let max_w = loaded
            .config
            .repos
            .iter()
            .map(|r| mgit_tui::display_width(&r.name))
            .max()
            .unwrap_or(0);
        sink.set_name_width(max_w);
    }
    let interaction: Box<dyn InteractionProvider> = if machine_mode {
        Box::new(NonInteractiveProvider)
    } else {
        Box::new(InquireProvider::with_sink(Arc::clone(&sink)))
    };

    match execute_command(&cli, machine_mode, sink.as_ref(), interaction.as_ref()) {
        Ok(report) => ExitCode::from(report.exit_code),
        Err(err) => {
            sink.clear_live_zone();
            let (code, issue) = core_error_to_exit_and_issue(&err);
            let use_color = !machine_mode
                && std::io::stderr().is_terminal()
                && std::env::var_os("NO_COLOR").is_none();
            let _ = format_error_line(&mut std::io::stderr(), &issue.message, use_color);
            ExitCode::from(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command, inspect_raw_args};
    use clap::Parser;
    use std::ffi::OsString;

    #[test]
    fn rejects_removed_squash_subcommand() {
        assert!(Cli::try_parse_from(["mgit", "squash"]).is_err());
    }

    #[test]
    fn rejects_removed_prod_flag_on_deploy() {
        assert!(Cli::try_parse_from(["mgit", "deploy", "--prod"]).is_err());
    }

    #[test]
    fn parses_retained_aliases_and_flow_flags() {
        let deploy = Cli::try_parse_from(["mgit", "deploy", "--flow", "prod"])
            .expect("deploy --flow prod should parse");
        match deploy.command {
            Command::Deploy(args) => assert_eq!(args.flow.as_deref(), Some("prod")),
            other => panic!("expected Deploy command, got {other:?}"),
        }

        // `merge` is pure local merge and MUST reject `--push` / `--no-push`.
        assert!(Cli::try_parse_from(["mgit", "merge", "--push"]).is_err());
        assert!(Cli::try_parse_from(["mgit", "merge", "--no-push"]).is_err());

        let checkout =
            Cli::try_parse_from(["mgit", "checkout", "main"]).expect("checkout main should parse");
        match checkout.command {
            Command::Switch(args) => assert_eq!(args.branch.as_deref(), Some("main")),
            other => panic!("expected Switch command, got {other:?}"),
        }

        let manual = Cli::try_parse_from(["mgit", "manual", "--", "git", "status"])
            .expect("manual -- git status should parse");
        match manual.command {
            Command::Exec(args) => assert_eq!(args.cmd, vec!["git", "status"]),
            other => panic!("expected Exec command, got {other:?}"),
        }
    }

    #[test]
    fn inspects_raw_args_for_json_flag_and_subcommand_before_double_dash() {
        let args: Vec<OsString> = ["mgit", "-C", "/tmp/ws", "commit", "--json", "--", "--jsonl"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let hints = inspect_raw_args(&args);
        assert!(hints.json);
        assert!(!hints.jsonl);
        assert_eq!(hints.command, "commit");
        assert_eq!(hints.cwd.as_deref(), Some(std::path::Path::new("/tmp/ws")));

        // Missing value before `--json` must NOT swallow `--json`; `--` before `--json` must NOT enable JSON.
        let missing_val: Vec<OsString> = ["mgit", "status", "--repos", "--json"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(inspect_raw_args(&missing_val).json);

        let eq_true: Vec<OsString> = ["mgit", "status", "--json=true"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(inspect_raw_args(&eq_true).json);

        let after_dd: Vec<OsString> = ["mgit", "status", "--repos", "--", "--json"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(!inspect_raw_args(&after_dd).json);
    }
}
