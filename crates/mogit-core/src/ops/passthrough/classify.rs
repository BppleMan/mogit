use super::InspectedGitCommand;
use std::ffi::OsString;
use std::path::Path;

pub(super) const ADAPTED_SUBCOMMANDS: &[&str] = &[
    "switch", "checkout", "fetch", "add", "commit", "merge", "pull", "push",
];

pub(super) fn is_adapted_subcommand(sub: Option<&str>) -> bool {
    sub.is_some_and(|name| ADAPTED_SUBCOMMANDS.contains(&name))
}

pub(super) fn split_at_double_dash(args: &[OsString]) -> (&[OsString], Option<&[OsString]>) {
    if let Some(pos) = args.iter().position(|a| a.to_str() == Some("--")) {
        (&args[..pos], Some(&args[pos + 1..]))
    } else {
        (args, None)
    }
}

fn scan_commit_or_tag_flags(
    opts_before_dd: &[OsString],
    value_opts_short: &[char],
    value_opts_long: &[&str],
) -> Vec<String> {
    let mut flags = Vec::new();
    let mut idx = 0;
    while idx < opts_before_dd.len() {
        let Some(s) = opts_before_dd[idx].to_str() else {
            idx += 1;
            continue;
        };
        if !s.starts_with('-') || s == "-" {
            idx += 1;
            continue;
        }
        if let Some(rest) = s.strip_prefix("--") {
            if let Some((name, _val)) = rest.split_once('=') {
                flags.push(format!("--{name}="));
                flags.push(s.to_string());
                idx += 1;
                continue;
            }
            let full = format!("--{rest}");
            let takes_val = value_opts_long.contains(&full.as_str());
            flags.push(full);
            idx += if takes_val { 2 } else { 1 };
            continue;
        }
        let mut chars = s[1..].chars();
        while let Some(ch) = chars.next() {
            flags.push(format!("-{ch}"));
            if value_opts_short.contains(&ch) {
                if chars.as_str().is_empty() {
                    // Next argv token is this option's value; skip so `-m "-e"` is never misread as `-e`.
                    idx += 1;
                }
                break;
            }
        }
        idx += 1;
    }
    flags
}

fn has_short_flag_simple(opts_before_dd: &[OsString], targets: &[char]) -> bool {
    opts_before_dd.iter().filter_map(|t| t.to_str()).any(|s| {
        s.starts_with('-')
            && !s.starts_with("--")
            && s.len() > 1
            && s[1..].chars().any(|c| targets.contains(&c))
    })
}

/// Read-only inspection of a Git `argv` slice. Never modifies `args`.
pub fn inspect_git_argv(args: &[OsString]) -> InspectedGitCommand {
    let mut idx = 0;
    let mut subcommand_idx = None;
    let mut subcommand = None;
    let mut has_git_no_pager = false;
    let mut has_git_worktree_redirect = false;
    let mut top_help_or_version = false;

    while idx < args.len() {
        let Some(s) = args[idx].to_str() else {
            subcommand_idx = Some(idx);
            break;
        };
        if s == "--" {
            break;
        }
        if !s.starts_with('-') || s == "-" {
            subcommand_idx = Some(idx);
            subcommand = Some(s.to_string());
            break;
        }
        match s {
            "-P" | "--no-pager" => {
                has_git_no_pager = true;
                idx += 1;
            }
            "-p"
            | "--paginate"
            | "--no-replace-objects"
            | "--bare"
            | "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs"
            | "--no-optional-locks"
            | "--no-lazy-fetch"
            | "--exec-path"
            | "--html-path"
            | "--man-path"
            | "--info-path" => idx += 1,
            "-h" | "--help" | "-v" | "--version" => {
                top_help_or_version = true;
                break;
            }
            "-c" | "--namespace" | "--super-prefix" | "--config-env" | "--attr-source" => idx += 2,
            "--git-dir" | "--work-tree" => {
                has_git_worktree_redirect = true;
                idx += 2;
            }
            "-C" => {
                if args
                    .get(idx + 1)
                    .is_some_and(|v| Path::new(v).is_absolute())
                {
                    has_git_worktree_redirect = true;
                }
                idx += 2;
            }
            _ if s.starts_with("--git-dir=") || s.starts_with("--work-tree=") => {
                has_git_worktree_redirect = true;
                idx += 1;
            }
            _ if s.starts_with("-C") && s.len() > 2 => {
                if Path::new(&s[2..]).is_absolute() {
                    has_git_worktree_redirect = true;
                }
                idx += 1;
            }
            _ if (s.starts_with("-c") && s.len() > 2)
                || s.starts_with("--exec-path=")
                || s.starts_with("--namespace=")
                || s.starts_with("--super-prefix=")
                || s.starts_with("--config-env=")
                || s.starts_with("--attr-source=") =>
            {
                idx += 1;
            }
            _ => break,
        }
    }

    let sub_args: &[OsString] = match subcommand_idx {
        Some(sc_idx) if sc_idx < args.len() => &args[sc_idx + 1..],
        _ => &[],
    };
    let (opts_before_dd, paths_after_dd) = split_at_double_dash(sub_args);

    let has_help_or_version = top_help_or_version
        || opts_before_dd
            .iter()
            .any(|a| matches!(a.to_str(), Some("-h" | "--help" | "--version")));

    let command_label = subcommand.clone().unwrap_or_else(|| {
        args.first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_else(|| "git".to_string())
    });

    let is_bare_status = args.len() == 1 && subcommand.as_deref() == Some("status");
    let is_bare_log = args.len() == 1 && subcommand.as_deref() == Some("log");
    let has_nul_flag = !has_help_or_version
        && opts_before_dd
            .iter()
            .any(|a| matches!(a.to_str(), Some("-z" | "--null")));

    let prefers_raw_bytes_single_repo = has_nul_flag
        || (!has_help_or_version
            && match subcommand.as_deref() {
                Some("cat-file" | "archive") => true,
                Some("format-patch") => opts_before_dd
                    .iter()
                    .any(|a| a.to_str() == Some("--stdout")),
                Some("bundle") => {
                    sub_args.first().and_then(|a| a.to_str()) == Some("create")
                        && sub_args.iter().any(|a| a.to_str() == Some("-"))
                }
                Some("diff" | "show" | "log") => opts_before_dd
                    .iter()
                    .any(|a| a.to_str() == Some("--binary")),
                _ => false,
            });

    let reads_stdin = !has_help_or_version
        && detect_reads_stdin(subcommand.as_deref(), opts_before_dd, paths_after_dd);

    let is_diff_quiet = subcommand.as_deref() == Some("diff")
        && opts_before_dd
            .iter()
            .any(|a| matches!(a.to_str(), Some("--quiet" | "-q")));

    let is_long_output = !has_help_or_version
        && !has_nul_flag
        && !is_diff_quiet
        && matches!(
            subcommand.as_deref(),
            Some(
                "log"
                    | "diff"
                    | "show"
                    | "reflog"
                    | "shortlog"
                    | "blame"
                    | "grep"
                    | "whatchanged"
                    | "range-diff"
            )
        );

    let requires_foreground_tty = !has_help_or_version
        && detect_requires_foreground_tty(subcommand.as_deref(), opts_before_dd);

    let is_network_command = match subcommand.as_deref() {
        Some("fetch" | "pull" | "push" | "ls-remote" | "clone" | "submodule") => true,
        Some("remote") => sub_args.first().and_then(|a| a.to_str()) == Some("update"),
        _ => false,
    };

    InspectedGitCommand {
        subcommand_idx,
        subcommand,
        command_label,
        is_bare_status,
        is_bare_log,
        reads_stdin,
        has_nul_flag,
        prefers_raw_bytes_single_repo,
        is_long_output,
        has_git_no_pager,
        has_git_worktree_redirect,
        requires_foreground_tty,
        is_network_command,
        has_help_or_version,
    }
}

fn detect_reads_stdin(
    subcmd: Option<&str>,
    opts_before_dd: &[OsString],
    paths_after_dd: Option<&[OsString]>,
) -> bool {
    const DIRECT_STDIN_FLAGS: &[&str] = &[
        "--stdin",
        "--stdin-paths",
        "--stdin-packs",
        "--stdin-commits",
        "--batch",
        "--batch-check",
        "--batch-command",
        "-F-",
        "--file=-",
        "--pathspec-from-file=-",
    ];
    for (i, tok) in opts_before_dd.iter().enumerate() {
        let Some(s) = tok.to_str() else { continue };
        if DIRECT_STDIN_FLAGS.contains(&s)
            || s.starts_with("--batch=")
            || s.starts_with("--batch-check=")
            || (matches!(s, "-F" | "--file" | "--pathspec-from-file")
                && opts_before_dd.get(i + 1).and_then(|v| v.to_str()) == Some("-"))
        {
            return true;
        }
    }

    match subcmd {
        Some(
            "mktree" | "stripspace" | "patch-id" | "fast-import" | "mailinfo" | "unpack-objects",
        ) => true,
        Some("apply" | "am") => {
            if opts_before_dd.iter().any(|a| a.to_str() == Some("-")) {
                return true;
            }
            if opts_before_dd.iter().any(|a| {
                matches!(
                    a.to_str(),
                    Some("--abort" | "--continue" | "--skip" | "--quit" | "--show-current-patch")
                )
            }) || paths_after_dd.is_some_and(|p| !p.is_empty())
            {
                return false;
            }
            let mut idx = 0;
            let mut has_positional = false;
            while idx < opts_before_dd.len() {
                let Some(s) = opts_before_dd[idx].to_str() else {
                    has_positional = true;
                    idx += 1;
                    continue;
                };
                if matches!(
                    s,
                    "-p" | "-C" | "--directory" | "--exclude" | "--include" | "--whitespace"
                ) {
                    idx += 2;
                    continue;
                }
                if !s.starts_with('-') {
                    has_positional = true;
                }
                idx += 1;
            }
            !has_positional
        }
        // `switch -`, `checkout -`, `merge -`, `rebase -`, `cherry-pick -`, `revert -` refer to `@{-1}`, NEVER `stdin`.
        Some("switch" | "checkout" | "merge" | "rebase" | "cherry-pick" | "revert") => false,
        _ => opts_before_dd.iter().any(|a| a.to_str() == Some("-")),
    }
}

fn detect_requires_foreground_tty(subcmd: Option<&str>, opts_before_dd: &[OsString]) -> bool {
    let has_str = |needle: &str| opts_before_dd.iter().any(|a| a.to_str() == Some(needle));
    if has_str("--dry-run") || has_str("-n") {
        return false;
    }

    match subcmd {
        Some("add") => {
            has_short_flag_simple(opts_before_dd, &['p', 'i', 'e'])
                || ["--patch", "--interactive", "--edit"]
                    .into_iter()
                    .any(has_str)
        }
        Some("checkout" | "restore" | "reset" | "stash") => {
            has_short_flag_simple(opts_before_dd, &['p']) || has_str("--patch")
        }
        Some("clean") => has_short_flag_simple(opts_before_dd, &['i']) || has_str("--interactive"),
        Some("rebase") => {
            has_short_flag_simple(opts_before_dd, &['i'])
                || ["--interactive", "--continue", "--edit-todo"]
                    .into_iter()
                    .any(has_str)
        }
        Some("merge" | "cherry-pick" | "revert") => {
            has_short_flag_simple(opts_before_dd, &['e'])
                || has_str("--edit")
                || (has_str("--continue") && !has_str("--no-edit"))
        }
        Some("commit") => detect_commit_tty(opts_before_dd),
        Some("tag") => detect_tag_tty(opts_before_dd),
        Some("mergetool" | "difftool" | "citool" | "gui") => true,
        _ => false,
    }
}

fn detect_commit_tty(opts_before_dd: &[OsString]) -> bool {
    let flags = scan_commit_or_tag_flags(
        opts_before_dd,
        &['m', 'F', 'C', 'c', 'u', 'S'],
        &[
            "--message",
            "--file",
            "--reuse-message",
            "--reedit-message",
            "--author",
            "--date",
            "--cleanup",
            "--untracked-files",
            "--fixup",
            "--squash",
            "--gpg-sign",
            "--pathspec-from-file",
        ],
    );
    if flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "--short" | "--porcelain" | "--porcelain=" | "--status"
        )
    }) {
        return false;
    }
    if flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "-e" | "--edit" | "-c" | "--reedit-message" | "--reedit-message="
        ) || f.starts_with("--fixup=amend:")
            || f.starts_with("--fixup=reword:")
    }) {
        return true;
    }
    !flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "-m" | "--message"
                | "--message="
                | "-F"
                | "--file"
                | "--file="
                | "-C"
                | "--reuse-message"
                | "--reuse-message="
                | "--no-edit"
                | "--fixup"
        ) || (f.starts_with("--fixup=")
            && !f.starts_with("--fixup=amend:")
            && !f.starts_with("--fixup=reword:"))
    })
}

fn detect_tag_tty(opts_before_dd: &[OsString]) -> bool {
    let flags = scan_commit_or_tag_flags(
        opts_before_dd,
        &['m', 'F', 'u'],
        &["--message", "--file", "--local-user", "--cleanup"],
    );
    if flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "-l" | "--list" | "-d" | "--delete" | "-v" | "--verify"
        )
    }) {
        return false;
    }
    if flags.iter().any(|f| matches!(f.as_str(), "-e" | "--edit")) {
        return true;
    }
    let annotated = flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "-a" | "--annotate" | "-s" | "--sign" | "-u" | "--local-user" | "--local-user="
        )
    });
    let has_msg = flags.iter().any(|f| {
        matches!(
            f.as_str(),
            "-m" | "--message" | "--message=" | "-F" | "--file" | "--file="
        )
    });
    annotated && !has_msg
}
