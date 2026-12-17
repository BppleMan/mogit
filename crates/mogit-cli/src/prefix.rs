use crate::args::{BuiltinCommand, try_parse_builtin_command};
use crate::help::render_top_level_help;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// Strict left-to-right global prefix options consumed ONLY before `<COMMAND>` or `--`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlobalPrefix {
    pub cwd: Option<PathBuf>,
    pub profile: Option<String>,
    pub repos: Vec<String>,
    pub exclude: Vec<String>,
    pub json: bool,
    pub jsonl: bool,
    pub non_interactive: bool,
    pub dry_run: bool,
    pub yes: bool,
    pub verbose: bool,
    pub help: bool,
    pub version: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassthroughArgs {
    pub args: Vec<OsString>,
    pub escaped_via_double_dash: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRoute {
    Builtin(BuiltinCommand),
    Passthrough(PassthroughArgs),
}

impl CommandRoute {
    pub fn command_name(&self) -> String {
        match self {
            Self::Builtin(builtin) => builtin.name().to_string(),
            Self::Passthrough(p) => mogit_core::inspect_git_argv(&p.args).command_label,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    pub prefix: GlobalPrefix,
    pub route: CommandRoute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCliOutcome {
    PrintHelp { text: String, plain: bool },
    PrintVersion { text: String },
    Execute(Cli),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliParseFailure {
    pub prefix: Box<GlobalPrefix>,
    pub command_name: String,
    pub message: String,
}

type ValueFlagTable = [(
    &'static str,
    &'static str,
    &'static str,
    bool,
    fn(&mut GlobalPrefix, String),
)];
type BoolFlagTable = [(
    &'static str,
    Option<&'static str>,
    fn(&mut GlobalPrefix, bool),
)];

const VALUE_FLAGS: &ValueFlagTable = &[
    ("--profile", "--profile=", "<NAME>", true, |p, v| {
        p.profile = Some(v)
    }),
    ("--repos", "--repos=", "<LIST>", false, |p, v| {
        p.repos.push(v)
    }),
    ("--exclude", "--exclude=", "<LIST>", false, |p, v| {
        p.exclude.push(v)
    }),
];

const BOOL_FLAGS: &BoolFlagTable = &[
    ("--json", Some("--json="), |p, v| p.json = v),
    ("--jsonl", Some("--jsonl="), |p, v| p.jsonl = v),
    ("--non-interactive", Some("--non-interactive="), |p, v| {
        p.non_interactive = v
    }),
    ("--dry-run", Some("--dry-run="), |p, v| p.dry_run = v),
    ("--yes", Some("--yes="), |p, v| p.yes = v),
    ("--verbose", Some("--verbose="), |p, v| p.verbose = v),
    ("--help", None, |p, v| p.help = v),
    ("--version", None, |p, v| p.version = v),
];

fn set_first_err(slot: &mut Option<String>, msg: String) {
    if slot.is_none() {
        *slot = Some(msg);
    }
}

fn strip_os_prefix(tok: &OsStr, prefix: &[u8]) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        tok.as_bytes()
            .strip_prefix(prefix)
            .map(|rest| OsString::from_vec(rest.to_vec()))
    }
    #[cfg(not(unix))]
    {
        tok.to_str()?
            .strip_prefix(std::str::from_utf8(prefix).ok()?)
            .map(OsString::from)
    }
}

fn try_scan_prefix_token(
    raw_args: &[OsString],
    idx: usize,
    prefix: &mut GlobalPrefix,
    forced_passthrough: &mut bool,
    err: &mut Option<String>,
) -> Option<usize> {
    let tok = &raw_args[idx];
    if let Some(val_os) = strip_os_prefix(tok, b"--cwd=") {
        if val_os.is_empty() {
            set_first_err(
                err,
                "invalid value '' for '--cwd <CWD>': path must not be empty".to_string(),
            );
        } else {
            prefix.cwd = Some(PathBuf::from(val_os));
        }
        return Some(1);
    }
    if let Some(val_os) = strip_os_prefix(tok, b"-C")
        && !val_os.is_empty()
    {
        prefix.cwd = Some(PathBuf::from(val_os));
        return Some(1);
    }

    let s = tok.to_str()?;
    if s == "--" {
        *forced_passthrough = true;
        return Some(1);
    }
    if matches!(s, "-C" | "--cwd") {
        let Some(val) = raw_args.get(idx + 1) else {
            set_first_err(
                err,
                format!("a value is required for '{s} <CWD>' but none was supplied"),
            );
            return Some(1);
        };
        if val.is_empty() {
            set_first_err(
                err,
                format!("invalid value '' for '{s} <CWD>': path must not be empty"),
            );
        } else {
            prefix.cwd = Some(PathBuf::from(val));
        }
        return Some(2);
    }

    for &(long, eq_p, hint, non_empty, apply) in VALUE_FLAGS {
        if s == long {
            let Some(val) = raw_args.get(idx + 1) else {
                set_first_err(
                    err,
                    format!("a value is required for '{long} {hint}' but none was supplied"),
                );
                return Some(1);
            };
            match val.to_str() {
                Some(v) if non_empty && v.trim().is_empty() => {
                    set_first_err(err, format!("{long} value must not be empty"))
                }
                Some(v) => apply(prefix, v.to_string()),
                None => set_first_err(err, format!("{long} value must be valid UTF-8")),
            }
            return Some(2);
        }
        if let Some(v) = s.strip_prefix(eq_p) {
            if non_empty && v.trim().is_empty() {
                set_first_err(err, format!("{long} value must not be empty"));
            } else {
                apply(prefix, v.to_string());
            }
            return Some(1);
        }
    }

    for &(long, eq_p, apply) in BOOL_FLAGS {
        if s == long {
            apply(prefix, true);
            return Some(1);
        }
        if let Some(p) = eq_p
            && let Some(v) = s.strip_prefix(p)
        {
            match v {
                "true" => apply(prefix, true),
                "false" => apply(prefix, false),
                other => set_first_err(
                    err,
                    format!("invalid value '{other}' for '{long}': expected 'true' or 'false'"),
                ),
            }
            return Some(1);
        }
    }

    if s.starts_with('-')
        && !s.starts_with("--")
        && s.len() >= 2
        && s[1..].chars().all(|c| matches!(c, 'y' | 'v' | 'h' | 'V'))
    {
        for c in s[1..].chars() {
            match c {
                'y' => prefix.yes = true,
                'v' => prefix.verbose = true,
                'h' => prefix.help = true,
                'V' => prefix.version = true,
                _ => unreachable!(),
            }
        }
        return Some(1);
    }

    None
}

/// Strictly left-to-right table-driven `OsString` prefix parser & router (`architecture.md` §2.2).
pub fn parse_cli_args(raw_args: &[OsString]) -> Result<ParsedCliOutcome, CliParseFailure> {
    let (mut prefix, mut forced_passthrough, mut pending_error, mut idx) =
        (GlobalPrefix::default(), false, None, 1usize);

    while idx < raw_args.len() && !forced_passthrough {
        let Some(step) = try_scan_prefix_token(
            raw_args,
            idx,
            &mut prefix,
            &mut forced_passthrough,
            &mut pending_error,
        ) else {
            break;
        };
        idx += step;
    }

    let remainder: Vec<OsString> = raw_args.get(idx..).unwrap_or(&[]).to_vec();
    if prefix.json && prefix.jsonl {
        prefix.jsonl = false;
        set_first_err(
            &mut pending_error,
            "the argument '--json' cannot be used with '--jsonl'".to_string(),
        );
    }
    for (flag, list) in [("--repos", &prefix.repos), ("--exclude", &prefix.exclude)] {
        if list
            .iter()
            .any(|raw| raw.is_empty() || raw.split(',').any(|p| p.trim().is_empty()))
        {
            set_first_err(
                &mut pending_error,
                format!("{flag} filter contains an empty repository name"),
            );
        }
    }

    if pending_error.is_none() {
        if prefix.help {
            return Ok(ParsedCliOutcome::PrintHelp {
                text: render_top_level_help(),
                plain: prefix.json || prefix.jsonl || prefix.non_interactive,
            });
        }
        if prefix.version {
            return Ok(ParsedCliOutcome::PrintVersion {
                text: format!("mogit {}\n", env!("CARGO_PKG_VERSION")),
            });
        }
    }

    if let Some(message) = pending_error {
        let command_name = remainder
            .first()
            .and_then(|a| a.to_str())
            .filter(|s| !s.starts_with('-') && !s.is_empty())
            .unwrap_or("cli")
            .to_string();
        return Err(CliParseFailure {
            prefix: Box::new(prefix),
            command_name,
            message,
        });
    }

    if remainder.is_empty() {
        if !forced_passthrough
            && raw_args.len() <= 1
            && !prefix.json
            && !prefix.jsonl
            && !prefix.non_interactive
        {
            return Ok(ParsedCliOutcome::PrintHelp {
                text: render_top_level_help(),
                plain: false,
            });
        }
        let message = if forced_passthrough {
            "expected a Git command or option after `--`".to_string()
        } else {
            "missing <COMMAND>; run `mogit --help` for usage".to_string()
        };
        return Err(CliParseFailure {
            prefix: Box::new(prefix),
            command_name: "cli".to_string(),
            message,
        });
    }

    if !forced_passthrough
        && let Some(builtin_res) = try_parse_builtin_command(prefix.clone(), &remainder)
    {
        return builtin_res;
    }

    Ok(ParsedCliOutcome::Execute(Cli {
        prefix,
        route: CommandRoute::Passthrough(PassthroughArgs {
            args: remainder,
            escaped_via_double_dash: forced_passthrough,
        }),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }
    fn parse_exec(items: &[&str]) -> Cli {
        match parse_cli_args(&os_args(items)) {
            Ok(ParsedCliOutcome::Execute(cli)) => cli,
            other => panic!("expected Execute for {items:?}, got {other:?}"),
        }
    }
    fn parse_err(items: &[&str]) -> CliParseFailure {
        parse_cli_args(&os_args(items)).unwrap_err()
    }

    #[test]
    fn table_driven_prefix_routing_escapes_and_non_utf8_os_strings() {
        for (argv, expect_json, expect_verbose, expect_repos, expect_pt) in [
            (
                &["mogit", "-C", "/work", "--json", "status", "-sb"][..],
                true,
                false,
                &[][..],
                &["status", "-sb"][..],
            ),
            (
                &["mogit", "commit", "-C", "HEAD", "-v"],
                false,
                false,
                &[],
                &["commit", "-C", "HEAD", "-v"],
            ),
            (
                &["mogit", "commit", "-m", "--json", "-m", ""],
                false,
                false,
                &[],
                &["commit", "-m", "--json", "-m", ""],
            ),
            (
                &["mogit", "status", "--json"],
                false,
                false,
                &[],
                &["status", "--json"],
            ),
            (
                &["mogit", "-v", "push", "--dry-run", "origin", "main"],
                false,
                true,
                &[],
                &["push", "--dry-run", "origin", "main"],
            ),
            (
                &["mogit", "add", "--", "--repos", "a b"],
                false,
                false,
                &[],
                &["add", "--", "--repos", "a b"],
            ),
            (
                &[
                    "mogit",
                    "--repos",
                    "api",
                    "-c",
                    "color.ui=never",
                    "status",
                    "-v",
                ],
                false,
                false,
                &["api"],
                &["-c", "color.ui=never", "status", "-v"],
            ),
            (
                &[
                    "mogit",
                    "--json",
                    "status",
                    "--future-option",
                    "--repos",
                    "api",
                ],
                true,
                false,
                &[],
                &["status", "--future-option", "--repos", "api"],
            ),
            (
                &["mogit", "-yx", "status"],
                false,
                false,
                &[],
                &["-yx", "status"],
            ),
        ] {
            let cli = parse_exec(argv);
            assert_eq!(cli.prefix.json, expect_json, "{argv:?}");
            assert_eq!(cli.prefix.verbose, expect_verbose, "{argv:?}");
            assert_eq!(cli.prefix.repos, expect_repos, "{argv:?}");
            assert_eq!(
                cli.route,
                CommandRoute::Passthrough(PassthroughArgs {
                    args: os_args(expect_pt),
                    escaped_via_double_dash: false
                })
            );
        }

        assert!(matches!(
            parse_exec(&["mogit", "--dry-run", "deploy", "--flow", "prod"]).route,
            CommandRoute::Builtin(BuiltinCommand::Deploy(_))
        ));
        assert!(matches!(
            parse_exec(&["mogit", "setup", "--scan"]).route,
            CommandRoute::Builtin(BuiltinCommand::Setup(_))
        ));
        assert!(matches!(
            parse_exec(&["mogit", "exec", "--", "tool", "--json"]).route,
            CommandRoute::Builtin(BuiltinCommand::Exec(_))
        ));
        assert_eq!(
            parse_exec(&["mogit", "--repos", "core", "--", "deploy"]).route,
            CommandRoute::Passthrough(PassthroughArgs {
                args: os_args(&["deploy"]),
                escaped_via_double_dash: true
            })
        );

        assert!(
            parse_err(&["mogit", "--json", "deploy", "--typo"])
                .prefix
                .json
        );
        assert!(
            !parse_err(&["mogit", "deploy", "--typo", "--json"])
                .prefix
                .json
        );
        for bad in [
            &["mogit", "--repos", "", "push"][..],
            &["mogit", "--repos", "api,", "push"],
            &["mogit", "--exclude", ",core", "push"],
            &["mogit", "--json", "--"],
            &["mogit", "deploy", "--local-only", "--prepare"],
            &[
                "mogit", "deploy", "--from", "a", "--to", "b", "--run-id", "r1",
            ],
        ] {
            let _ = parse_err(bad);
        }
        for retired in [
            &["mogit", "migrate"][..],
            &["mogit", "manual"],
            &["mogit", "init"],
            &["mogit", "merge", "x"],
            &["mogit", "push"],
            &["mogit", "squash"],
        ] {
            assert!(matches!(
                parse_exec(retired).route,
                CommandRoute::Passthrough(_)
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let (bad_p, bad_f) = (
                OsString::from_vec(vec![b'/', 0xff]),
                OsString::from_vec(vec![b'f', 0xfe]),
            );
            let c = match parse_cli_args(&[
                OsString::from("mogit"),
                OsString::from("-C"),
                bad_p.clone(),
                OsString::from("add"),
                bad_f.clone(),
            ])
            .unwrap()
            {
                ParsedCliOutcome::Execute(c) => c,
                other => panic!("{other:?}"),
            };
            assert_eq!(c.prefix.cwd, Some(PathBuf::from(bad_p)));
            assert_eq!(
                c.route,
                CommandRoute::Passthrough(PassthroughArgs {
                    args: vec![OsString::from("add"), bad_f],
                    escaped_via_double_dash: false
                })
            );
        }
    }
}
