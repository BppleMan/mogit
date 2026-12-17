use super::classify::{inspect_git_argv, split_at_double_dash};
use super::{
    InspectedGitCommand, PassthroughOptions, PreparedPassthrough, ValidatedPassthroughRepo,
};
use crate::CoreError;
use crate::concurrency::parallel_map;
use crate::config::load_workspace_config;
use crate::lock::WorkspaceLock;
use crate::ops::workspace_summary;
use crate::ports::InteractionProvider;
use crate::report::{Issue, IssueCode, RawCommandOutput, RepoAction, RepoReport};
use crate::topology::select_repos;
use mogit_git::{
    DEFAULT_LOCAL_TIMEOUT, ExecutionMode, GitInvocation, GitOutput, GitRepo, GitRunner,
};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

fn canonical_or_normalized(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Validates output UTF-8 losslessness when `strict_utf8_output` is requested or the command is
/// unadapted, returning `Ok((exact_stdout, exact_stderr))` or populating `report` with failure.
pub(super) fn validate_output_utf8(
    report: &mut RepoReport,
    repo_name: &str,
    inspected: &InspectedGitCommand,
    strict_utf8_output: bool,
    out: &GitOutput,
) -> Option<(String, String)> {
    let stdout_utf8 = std::str::from_utf8(&out.stdout_bytes);
    let stderr_utf8 = std::str::from_utf8(&out.stderr_bytes);
    if (strict_utf8_output || !inspected.is_adapted())
        && let Err(utf8_err) = stdout_utf8
    {
        report.action = RepoAction::Failed;
        report.raw_outputs.push(RawCommandOutput {
            label: inspected.command_label.clone(),
            command: out.command_display.clone(),
            exit_code: out.exit_code,
            stdout: String::new(),
            stderr: stderr_utf8.map_or_else(|_| out.stderr.clone(), str::to_string),
        });
        report.issues.push(Issue::error(
            IssueCode::InvalidArguments,
            format!(
                "stdout of `{}` in `{repo_name}` contains non-UTF-8 binary data ({} bytes, {utf8_err}) and cannot be encoded losslessly as text/JSON; run single-repo `mogit --repos {repo_name} ...` without `--json`/`--jsonl` for raw binary stdout",
                out.command_display,
                out.stdout_bytes.len(),
            ),
        ));
        return None;
    }
    Some((
        stdout_utf8.map_or_else(|_| out.stdout.clone(), str::to_string),
        stderr_utf8.map_or_else(|_| out.stderr.clone(), str::to_string),
    ))
}

pub(super) fn retired_subcommand_hint<R: GitRunner + ?Sized>(
    toplevel: &Path,
    subcmd: Option<&str>,
    sub_args: &[OsString],
    escaped_via_double_dash: bool,
    exit_code: Option<i32>,
    stderr: &str,
    runner: &R,
) -> Option<Issue> {
    if escaped_via_double_dash || exit_code == Some(0) {
        return None;
    }
    if subcmd == Some("config") && sub_args.first().and_then(|a| a.to_str()) == Some("migrate") {
        return Some(Issue::info(
            IssueCode::InvalidArguments,
            "hint: `mogit config migrate` was removed; legacy root `config.toml` (V0-V4) is now migrated automatically to `.mogit/config.toml` on any `mogit` command",
        ));
    }
    if exit_code != Some(1) {
        return None;
    }
    let cmd = match subcmd {
        Some(c @ ("resume" | "abort" | "manual" | "migrate")) => c,
        _ => return None,
    };
    let lower = stderr.to_ascii_lowercase();
    if !lower.contains("is not a git command") && !lower.contains("git --help") {
        return None;
    }
    let alias_inv = GitInvocation {
        cwd: toplevel.to_path_buf(),
        args: vec![
            OsString::from("config"),
            OsString::from("--get"),
            OsString::from(format!("alias.{cmd}")),
        ],
        envs: Vec::new(),
        stdin: None,
        mode: ExecutionMode::Captured {
            timeout: DEFAULT_LOCAL_TIMEOUT,
        },
    };
    if runner
        .run(&alias_inv)
        .is_ok_and(|out| out.exit_code == Some(0))
    {
        return None;
    }
    let msg = match cmd {
        "resume" => {
            "hint: `mogit resume` moved to `mogit deploy --resume` (e.g. `mogit deploy --resume --run-id <ID>`)"
        }
        "abort" => {
            "hint: `mogit abort` moved to `mogit deploy --abort` (e.g. `mogit deploy --abort --run-id <ID>`)"
        }
        "manual" => "hint: `mogit manual` was removed; use `mogit exec -- <cmd>...`",
        "migrate" => {
            "hint: `mogit migrate` was removed; legacy root `config.toml` (V0-V4) is now migrated automatically to `.mogit/config.toml` on any `mogit` command"
        }
        _ => return None,
    };
    Some(Issue::info(IssueCode::InvalidArguments, msg))
}

/// Validates global passthrough preconditions, safety guards, zero-write lock probing,
/// worktree roots (`rev-parse --show-toplevel`), and duplicate canonical worktree detection
/// BEFORE executing any user Git command.
pub fn prepare_passthrough<R: GitRunner + ?Sized>(
    start_dir: &Path,
    opts: &PassthroughOptions,
    runner: &R,
    interaction: &dyn InteractionProvider,
) -> Result<PreparedPassthrough, CoreError> {
    if opts.args.is_empty() {
        return Err(CoreError::InvalidArguments {
            detail: "missing Git command".to_string(),
        });
    }

    if opts.dry_run {
        return Err(CoreError::InvalidArguments {
            detail: "global `--dry-run` is only supported for mogit built-in commands (`deploy`, `setup`, `rename`, `exec`); place `--dry-run` after a Git command that supports it (e.g. `mogit push --dry-run`) or use `mogit --dry-run deploy`".to_string(),
        });
    }

    let inspected = inspect_git_argv(&opts.args);
    let sub_args: &[OsString] = match inspected.subcommand_idx {
        Some(sc_idx) if sc_idx < opts.args.len() => &opts.args[sc_idx + 1..],
        _ => &[],
    };
    let (opts_before_dd, _) = split_at_double_dash(sub_args);

    // Guard retired `mogit init --scan` BEFORE config discovery so both uninitialized and
    // initialized directories get an actionable exit-4 migration error.
    if !opts.escaped_via_double_dash
        && inspected.subcommand.as_deref() == Some("init")
        && opts_before_dd.iter().any(|a| a.to_str() == Some("--scan"))
    {
        return Err(CoreError::InvalidArguments {
            detail: "`mogit init --scan` was replaced by `mogit setup --scan`; run `mogit setup --scan` to initialize .mogit/config.toml".to_string(),
        });
    }

    let loaded = load_workspace_config(start_dir)?;
    let selected = select_repos(&loaded, &opts.filter)?;

    // Zero-write lock probe: fails with exit 5 if another active mogit write operation holds `.mogit/lock`,
    // never creates `.mogit/` or `.mogit/lock`, and allows passthrough when a deploy checkpoint is paused.
    WorkspaceLock::check_unlocked_if_exists(&loaded.workspace_root)?;

    // Check configured repository path deduplication across all configured repos whose paths exist,
    // so two `[[repos]]` pointing to the same canonical directory are rejected deterministically.
    {
        let mut seen_cfg_paths: HashMap<PathBuf, &str> = HashMap::new();
        for cfg_repo in &loaded.config.repos {
            let abs = if cfg_repo.path.is_absolute() {
                cfg_repo.path.clone()
            } else {
                loaded.workspace_root.join(&cfg_repo.path)
            };
            if let Ok(canon) = std::fs::canonicalize(&abs)
                && let Some(prev_name) =
                    seen_cfg_paths.insert(canon.clone(), cfg_repo.name.as_str())
            {
                return Err(CoreError::InvalidWorkspaceRepo {
                    detail: format!(
                        "repositories `{prev_name}` and `{}` resolve to the same worktree path `{}`",
                        cfg_repo.name,
                        canon.display()
                    ),
                });
            }
        }
    }

    if selected.len() > 1 {
        if inspected.has_git_worktree_redirect {
            return Err(CoreError::InvalidArguments {
                detail: "Git directory/worktree redirection flags (`--git-dir`, `--work-tree`, absolute `-C`) cannot be broadcast across multiple repositories; target a single repository with `--repos <name>`".to_string(),
            });
        }

        if inspected.subcommand.as_deref() == Some("config")
            && opts_before_dd.iter().any(|a| {
                matches!(
                    a.to_str(),
                    Some("--global" | "--system" | "--file" | "-f" | "--blob")
                ) || a
                    .to_str()
                    .is_some_and(|s| s.starts_with("--file=") || s.starts_with("--blob="))
            })
        {
            return Err(CoreError::InvalidArguments {
                detail: "`mogit config --global/--system/--file` across multiple repositories would contend on a shared configuration file; pass `--repos <name>` or run `git config --global` directly".to_string(),
            });
        }

        if opts.stdin_is_piped && inspected.reads_stdin {
            return Err(CoreError::InvalidArguments {
                detail: "piped stdin cannot be broadcast across multiple repositories; target a single repository with `--repos <name>`".to_string(),
            });
        }

        if !opts.strict_utf8_output && inspected.has_nul_flag {
            return Err(CoreError::InvalidArguments {
                detail: "NUL-delimited (`-z`/`--null`) output across multiple repositories has no safe stream boundary on plain stdout; pass `--json` or target a single repository with `--repos <name>`".to_string(),
            });
        }

        if !opts.escaped_via_double_dash
            && matches!(inspected.subcommand.as_deref(), Some("init" | "clone"))
        {
            let sub = inspected.subcommand.as_deref().unwrap_or("init");
            if !opts.interactive_tty {
                return Err(CoreError::InvalidArguments {
                    detail: format!(
                        "refusing unescaped `mogit {sub}` across {} repositories in non-interactive mode (to initialize `.mogit/config.toml`, run `mogit setup --scan`; to target one repo, pass `--repos <name>`; to force multi-repo `git {sub}`, pass `mogit -- {sub}`)",
                        selected.len()
                    ),
                });
            }
            let confirmed = interaction.confirm(
                &format!(
                    "Run `git {sub}` across {} selected repositories? (Use `mogit setup --scan` to initialize `.mogit/config.toml`)",
                    selected.len()
                ),
                false,
            )?;
            if !confirmed {
                return Err(CoreError::InvalidArguments {
                    detail: format!("cancelled multi-repository `git {sub}`"),
                });
            }
        }
    }

    let validated_repos = if matches!(inspected.subcommand.as_deref(), Some("init" | "clone")) {
        let mut out = Vec::with_capacity(selected.len());
        let mut seen_roots: HashMap<PathBuf, String> = HashMap::new();
        for repo in selected {
            if !repo.abs_path.is_dir() {
                return Err(CoreError::InvalidWorkspaceRepo {
                    detail: format!(
                        "configured repository `{}` directory does not exist: {}",
                        repo.config.name,
                        repo.abs_path.display()
                    ),
                });
            }
            let canon = canonical_or_normalized(&repo.abs_path);
            if let Some(prev) = seen_roots.insert(canon.clone(), repo.config.name.clone()) {
                return Err(CoreError::InvalidWorkspaceRepo {
                    detail: format!(
                        "repositories `{prev}` and `{}` resolve to the same directory `{}`",
                        repo.config.name,
                        canon.display()
                    ),
                });
            }
            out.push(ValidatedPassthroughRepo {
                toplevel: repo.abs_path.clone(),
                selected: repo,
                git_dir: None,
            });
        }
        out
    } else {
        let opened = parallel_map(&selected, loaded.config.policies.concurrency, |repo| {
            GitRepo::open(&repo.abs_path, runner)
                .map(|gr| (gr.toplevel().to_path_buf(), gr.git_dir().to_path_buf()))
        });
        let mut out = Vec::with_capacity(selected.len());
        let mut seen_worktrees: HashMap<PathBuf, String> = HashMap::new();
        for (repo, res) in selected.into_iter().zip(opened) {
            let (toplevel, git_dir) = match res {
                Ok(pair) => pair,
                Err(err) => {
                    return Err(CoreError::InvalidWorkspaceRepo {
                        detail: format!(
                            "repository `{}` at `{}` is not a valid Git worktree root: {err}",
                            repo.config.name,
                            repo.abs_path.display()
                        ),
                    });
                }
            };
            let canon = canonical_or_normalized(&toplevel);
            if let Some(prev) = seen_worktrees.insert(canon.clone(), repo.config.name.clone()) {
                return Err(CoreError::InvalidWorkspaceRepo {
                    detail: format!(
                        "repositories `{prev}` and `{}` resolve to the same Git worktree root `{}`",
                        repo.config.name,
                        canon.display()
                    ),
                });
            }
            out.push(ValidatedPassthroughRepo {
                selected: repo,
                toplevel,
                git_dir: Some(git_dir),
            });
        }
        out
    };

    let ws_summary = workspace_summary(&loaded, &opts.filter);

    Ok(PreparedPassthrough {
        loaded,
        ws_summary,
        inspected,
        repos: validated_repos,
    })
}
