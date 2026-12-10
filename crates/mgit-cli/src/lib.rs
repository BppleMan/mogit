mod dispatch;
pub mod envelope;

pub use envelope::{JsonEnvelope, JsonlEventSink, SCHEMA_VERSION};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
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
#[command(name = "mgit", version, about = "Multi-repository Git CLI")]
pub struct Cli {
    #[arg(short = 'C', long, global = true)]
    pub cwd: Option<PathBuf>,

    #[arg(long, global = true)]
    pub profile: Option<String>,

    #[arg(long, global = true, value_delimiter = ',')]
    pub repos: Vec<String>,

    #[arg(long, global = true, value_delimiter = ',')]
    pub exclude: Vec<String>,

    #[arg(long, global = true, conflicts_with = "jsonl")]
    pub json: bool,

    #[arg(long, global = true, conflicts_with = "json")]
    pub jsonl: bool,

    #[arg(long, global = true)]
    pub non_interactive: bool,

    #[arg(long, global = true)]
    pub dry_run: bool,

    #[arg(short = 'y', long, global = true)]
    pub yes: bool,

    #[arg(short = 'v', long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    Init(InitArgs),
    Status(StatusArgs),
    Fetch(FetchArgs),
    #[command(visible_alias = "checkout")]
    Switch(SwitchArgs),
    Commit(CommitArgs),
    #[command(visible_alias = "deploy")]
    Merge(MergeArgs),
    Push(PushArgs),
    Resume(RunIdArgs),
    Abort(RunIdArgs),
    Rename(RenameArgs),
    #[command(visible_alias = "manual")]
    Exec(ExecArgs),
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
    #[arg(long)]
    pub scan: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    #[arg(long)]
    pub fetch: bool,

    #[arg(long)]
    pub compare: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct FetchArgs {
    #[arg(long)]
    pub remote: Option<String>,

    #[arg(long)]
    pub ff_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SwitchArgs {
    pub branch: Option<String>,

    #[arg(long, value_enum)]
    pub missing_branch: Option<MissingBranchArg>,
}

#[derive(Debug, Clone, Args)]
pub struct CommitArgs {
    #[arg(short = 'm', long)]
    pub message: String,

    #[arg(long, conflicts_with = "files_file")]
    pub files_json: Option<String>,

    #[arg(long, conflicts_with = "files_json")]
    pub files_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct MergeArgs {
    #[arg(long)]
    pub from: Option<String>,

    #[arg(long)]
    pub to: Option<String>,

    #[arg(long)]
    pub flow: Option<String>,

    #[arg(long, conflicts_with = "push")]
    pub no_push: bool,

    #[arg(long, conflicts_with = "no_push")]
    pub push: bool,

    #[arg(long)]
    pub no_fetch: bool,

    #[arg(long)]
    pub materialize_conflicts: bool,

    #[arg(long, value_enum)]
    pub restore: Option<RestoreArg>,

    #[arg(long, value_enum)]
    pub missing_branch: Option<MissingBranchArg>,
}

#[derive(Debug, Clone, Args)]
pub struct PushArgs {
    #[arg(long)]
    pub branch: Option<String>,

    #[arg(long)]
    pub set_upstream: bool,

    #[arg(long, conflicts_with = "always")]
    pub only_if_ahead: bool,

    #[arg(long, conflicts_with = "only_if_ahead")]
    pub always: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RunIdArgs {
    #[arg(long)]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct RenameArgs {
    #[arg(long)]
    pub from_prefix: Option<String>,

    #[arg(long)]
    pub to_prefix: Option<String>,

    #[arg(long, value_delimiter = ',')]
    pub branches: Vec<String>,

    #[arg(long)]
    pub delete_remote: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ExecArgs {
    #[arg(long)]
    pub shell: bool,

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
    Migrate {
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
pub fn is_machine_mode(cli: &Cli) -> bool {
    cli.json
        || cli.jsonl
        || cli.non_interactive
        || !std::io::stdin().is_terminal()
        || std::env::var_os("CI").is_some()
}

struct RawArgHints {
    json: bool,
    jsonl: bool,
    command: String,
    cwd: Option<PathBuf>,
    profile: Option<String>,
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
        if s == "--json" {
            json = true;
            continue;
        }
        if s == "--jsonl" {
            jsonl = true;
            continue;
        }
        if s == "-C" || s == "--cwd" {
            if let Some(val) = iter.next() {
                cwd = Some(PathBuf::from(val));
            }
            continue;
        }
        if let Some(val) = s.strip_prefix("--cwd=") {
            cwd = Some(PathBuf::from(val));
            continue;
        }
        if s == "--profile" {
            if let Some(val) = iter.next() {
                profile = Some(val.to_string_lossy().into_owned());
            }
            continue;
        }
        if let Some(val) = s.strip_prefix("--profile=") {
            profile = Some(val.to_string());
            continue;
        }
        if matches!(s.as_ref(), "--repos" | "--exclude") {
            let _ = iter.next();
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
    run_from_args(std::env::args_os())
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
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = err.print();
                return ExitCode::from(0);
            }

            let hints = inspect_raw_args(&raw_args);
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
            Command::Merge(args) => assert_eq!(args.flow.as_deref(), Some("prod")),
            other => panic!("expected Merge command, got {other:?}"),
        }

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
    }
}
