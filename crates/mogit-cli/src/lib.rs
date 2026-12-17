#![forbid(unsafe_code)]

pub mod args;
mod dispatch;
pub mod envelope;
pub mod help;
pub mod prefix;

pub use args::{
    BuiltinCommand, DeployAction, DeployArgs, ExecArgs, MissingBranchArg, RenameArgs, RestoreArg,
    SetupArgs,
};
pub use envelope::{JsonEnvelope, JsonlEventSink, SCHEMA_VERSION};
pub use help::render_top_level_help;
pub use prefix::{
    Cli, CliParseFailure, CommandRoute, GlobalPrefix, ParsedCliOutcome, PassthroughArgs,
    parse_cli_args,
};

use dispatch::{
    TerminalPassthroughOutcome, core_error_to_exit_and_issue, execute_builtin_command,
    execute_captured_passthrough, execute_terminal_passthrough, resolve_start_dir,
};
use envelope::{strip_ansi, write_json_envelope_stdout};
use mogit_core::{InteractionProvider, Issue, IssueCode, NonInteractiveProvider, NoopEventSink};
use mogit_tui::{DualZoneEventSink, InquireProvider, format_error_line};
use std::ffi::OsString;
use std::io::{self, ErrorKind, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

/// Auto-detects machine mode per `docs/spec/architecture.md` §5.2.
/// Checks both `stdin` and `stderr` (where interactive `inquire` prompts render) so redirected
/// background runs (`>out 2>err`) never hang in raw mode while interactive stdout pipelines
/// (`mogit deploy ... | cat`) can still prompt on the controlling terminal.
pub fn is_machine_mode(cli: &Cli) -> bool {
    cli.prefix.json
        || cli.prefix.jsonl
        || cli.prefix.non_interactive
        || !io::stdin().is_terminal()
        || !io::stderr().is_terminal()
        || std::env::var_os("CI").is_some()
}

fn write_text_stdout(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::BrokenPipe => return Ok(()),
        Err(err) => return Err(err),
    }
    match out.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

fn report_stdout_write_failure(err: &io::Error, plain: bool) -> ExitCode {
    let use_color = !plain && io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let _ = format_error_line(
        &mut io::stderr(),
        &format!("failed to write output to stdout: {err}"),
        use_color,
    );
    ExitCode::from(1)
}

pub fn run() -> ExitCode {
    mogit_git::install_signal_handlers();
    let code = run_from_args(std::env::args_os());
    // POSIX Wait-and-Cooperative-Exit: after waiting for git and flushing cleanup output,
    // re-raise SIGINT/SIGTERM to self so parent shells (`bash` loops/scripts) abort immediately.
    mogit_git::reraise_interrupt_if_needed();
    code
}

pub fn run_from_args<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let cli = match parse_cli_args(&raw_args) {
        Ok(ParsedCliOutcome::PrintHelp { text, plain }) => {
            return match write_text_stdout(&text) {
                Ok(()) => ExitCode::from(0),
                Err(err) => report_stdout_write_failure(&err, plain),
            };
        }
        Ok(ParsedCliOutcome::PrintVersion { text }) => {
            return match write_text_stdout(&text) {
                Ok(()) => ExitCode::from(0),
                Err(err) => report_stdout_write_failure(&err, true),
            };
        }
        Ok(ParsedCliOutcome::Execute(cli)) => cli,
        Err(failure) => return emit_parse_failure(failure),
    };

    let machine_mode = is_machine_mode(&cli);
    let command_name = cli.route.command_name();

    if cli.prefix.json {
        let sink = NoopEventSink;
        let interaction = NonInteractiveProvider;
        let res = match &cli.route {
            CommandRoute::Builtin(_) => execute_builtin_command(&cli, true, &sink, &interaction),
            CommandRoute::Passthrough(_) => execute_captured_passthrough(&cli, &sink, &interaction),
        };
        let (code, envelope) = match res {
            Ok(report) => (report.exit_code, JsonEnvelope::from_report(report)),
            Err(err) => {
                let (code, issue) = core_error_to_exit_and_issue(&err);
                let env = JsonEnvelope::from_error(
                    command_name,
                    resolve_start_dir(&cli),
                    cli.prefix.profile.clone(),
                    code,
                    issue,
                );
                (code, env)
            }
        };
        return match write_json_envelope_stdout(&envelope) {
            Ok(()) => ExitCode::from(code),
            Err(io_err) => report_stdout_write_failure(&io_err, true),
        };
    }

    if cli.prefix.jsonl {
        let sink = JsonlEventSink::new_stdout();
        let interaction = NonInteractiveProvider;
        let res = match &cli.route {
            CommandRoute::Builtin(_) => execute_builtin_command(&cli, true, &sink, &interaction),
            CommandRoute::Passthrough(_) => execute_captured_passthrough(&cli, &sink, &interaction),
        };
        let code = match res {
            Ok(report) => report.exit_code,
            Err(err) => {
                let (code, issue) = core_error_to_exit_and_issue(&err);
                let envelope = JsonEnvelope::from_error(
                    command_name,
                    resolve_start_dir(&cli),
                    cli.prefix.profile.clone(),
                    code,
                    issue,
                );
                let _ = sink.emit_error_envelope(envelope);
                code
            }
        };
        if let Some(io_err) = sink.take_io_error() {
            return report_stdout_write_failure(&io_err, true);
        }
        return ExitCode::from(code);
    }

    // Human or non-interactive plain-text mode via Gradle-style dual-zone TUI.
    let sink = Arc::new(if machine_mode {
        DualZoneEventSink::new_plain_stdout(cli.prefix.verbose)
    } else {
        DualZoneEventSink::new(cli.prefix.verbose)
    });
    let interaction: Box<dyn InteractionProvider> = if machine_mode {
        Box::new(NonInteractiveProvider)
    } else {
        Box::new(InquireProvider::with_sink(Arc::clone(&sink)))
    };

    let outcome = match &cli.route {
        CommandRoute::Builtin(_) => {
            execute_builtin_command(&cli, machine_mode, sink.as_ref(), interaction.as_ref())
                .map(|rep| rep.exit_code)
        }
        CommandRoute::Passthrough(_) => {
            execute_terminal_passthrough(&cli, machine_mode, sink.as_ref(), interaction.as_ref())
                .map(|res| match res {
                    TerminalPassthroughOutcome::Report(rep) => rep.exit_code,
                    TerminalPassthroughOutcome::DirectExit(code) => code,
                })
        }
    };

    match outcome {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            sink.stop_spinner();
            let (code, issue) = core_error_to_exit_and_issue(&err);
            let use_color = !machine_mode
                && io::stderr().is_terminal()
                && std::env::var_os("NO_COLOR").is_none();
            let _ = format_error_line(&mut io::stderr(), &issue.message, use_color);
            ExitCode::from(code)
        }
    }
}

fn emit_parse_failure(failure: CliParseFailure) -> ExitCode {
    let clean_msg = strip_ansi(&failure.message).trim().to_string();
    if failure.prefix.json || failure.prefix.jsonl {
        let root = failure
            .prefix
            .cwd
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let envelope = JsonEnvelope::from_error(
            failure.command_name,
            root,
            failure.prefix.profile,
            4,
            Issue::error(IssueCode::InvalidArguments, clean_msg),
        );
        let write_res = if failure.prefix.jsonl {
            JsonlEventSink::new_stdout().emit_error_envelope(envelope)
        } else {
            write_json_envelope_stdout(&envelope)
        };
        if let Err(io_err) = write_res {
            return report_stdout_write_failure(&io_err, true);
        }
    } else {
        let use_color = !failure.prefix.non_interactive
            && io::stderr().is_terminal()
            && std::env::var_os("NO_COLOR").is_none();
        let _ = format_error_line(&mut io::stderr(), &clean_msg, use_color);
    }
    ExitCode::from(4)
}
