use crate::envelope::strip_ansi;
use crate::prefix::{Cli, CliParseFailure, CommandRoute, GlobalPrefix, ParsedCliOutcome};
use clap::error::ErrorKind;
use clap::{Parser, ValueEnum};
use mogit_core::{
    AbortOptions, CoreError, DeployExecutionMode, DeployOptions, MissingBranchPolicy, RepoFilter,
    RestorePolicy, ResumeOptions,
};
use std::ffi::OsString;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinCommand {
    Deploy(DeployArgs),
    Setup(SetupArgs),
    Rename(RenameArgs),
    Exec(ExecArgs),
}

impl BuiltinCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Deploy(args) if args.resume => "resume",
            Self::Deploy(args) if args.abort => "abort",
            Self::Deploy(_) => "deploy",
            Self::Setup(_) => "setup",
            Self::Rename(_) => "rename",
            Self::Exec(_) => "exec",
        }
    }

    pub fn requires_git_version_check(&self) -> bool {
        !matches!(self, Self::Exec(_))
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
            MissingBranchArg::Skip => Self::Skip,
            MissingBranchArg::Fail => Self::Fail,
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
            RestoreArg::Original => Self::Original,
            RestoreArg::Source => Self::Source,
            RestoreArg::None => Self::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "deploy",
    about = "Merge source branch into target branch with dual-track execution, external check freeze, push_tier ordering, and checkpoint recovery"
)]
pub struct DeployArgs {
    /// Source branch or commit to merge from
    #[arg(long, conflicts_with_all = ["flow", "resume", "abort"])]
    pub from: Option<String>,
    /// Target branch to merge into
    #[arg(long, conflicts_with_all = ["flow", "resume", "abort"])]
    pub to: Option<String>,
    /// Named multi-step merge route defined under `[flows.<NAME>]` in config
    #[arg(long, conflicts_with_all = ["from", "to", "resume", "abort"])]
    pub flow: Option<String>,
    /// Skip fetching remotes before planning merges
    #[arg(long, conflicts_with_all = ["resume", "abort"])]
    pub no_fetch: bool,
    /// Switch only conflicted repositories into MERGE_HEAD state for IDE/manual resolution
    #[arg(long, conflicts_with_all = ["resume", "abort"])]
    pub materialize_conflicts: bool,
    /// Policy for restoring worktrees switched during worktree merges
    #[arg(long, value_enum, conflicts_with_all = ["resume", "abort"])]
    pub restore: Option<RestoreArg>,
    /// Behavior when a repository is missing the source branch
    #[arg(long, value_enum, conflicts_with_all = ["resume", "abort"])]
    pub missing_branch: Option<MissingBranchArg>,
    /// Complete dual-track local merge without pushing to remotes
    #[arg(long, conflicts_with_all = ["prepare", "resume", "abort"])]
    pub local_only: bool,
    /// Freeze push candidates and verified target OIDs before pushing for external verification
    #[arg(long, conflicts_with_all = ["local_only", "resume", "abort"])]
    pub prepare: bool,
    /// Resume a paused conflict or prepared deploy checkpoint run
    #[arg(long, conflicts_with_all = ["local_only", "prepare", "abort"])]
    pub resume: bool,
    /// Safely abort and roll back unpushed local changes from a deploy checkpoint run
    #[arg(long, conflicts_with_all = ["local_only", "prepare", "resume"])]
    pub abort: bool,
    /// Specific checkpoint run ID from .mogit/runs/ (valid only with --resume or --abort)
    #[arg(long)]
    pub run_id: Option<String>,
    /// Preview planned release actions without modifying repositories, remotes, or checkpoints
    #[arg(long)]
    pub dry_run: bool,
    /// Automatically accept confirmation prompts
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Clone)]
pub enum DeployAction {
    Run(DeployOptions),
    Resume(ResumeOptions),
    Abort(AbortOptions),
}

impl DeployArgs {
    /// Converts parsed CLI `deploy` arguments + global prefix into a typed core [`DeployAction`].
    pub fn to_action(
        &self,
        prefix: &GlobalPrefix,
        filter: RepoFilter,
        machine_mode: bool,
    ) -> Result<DeployAction, CoreError> {
        let dry_run = prefix.dry_run || self.dry_run;
        let yes = prefix.yes || self.yes;
        if self.resume {
            return Ok(DeployAction::Resume(ResumeOptions {
                filter,
                run_id: self.run_id.clone(),
                dry_run,
                yes,
                non_interactive: machine_mode,
            }));
        }
        if self.abort {
            return Ok(DeployAction::Abort(AbortOptions {
                filter,
                run_id: self.run_id.clone(),
                dry_run,
            }));
        }
        let mode = DeployExecutionMode::from_flags(
            dry_run,
            self.local_only,
            self.prepare,
            yes || machine_mode,
        )?;
        Ok(DeployAction::Run(DeployOptions {
            filter,
            from: self.from.clone(),
            to: self.to.clone(),
            flow: self.flow.clone(),
            mode,
            no_fetch: self.no_fetch,
            materialize_conflicts: self.materialize_conflicts,
            restore: self.restore.map(Into::into),
            missing_branch: self.missing_branch.map(Into::into),
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "setup",
    about = "Scan existing Git repositories and generate .mogit/config.toml (V5)"
)]
pub struct SetupArgs {
    /// Scan root and direct subdirectories for Git repositories
    #[arg(long)]
    pub scan: bool,
    /// Preview discovered repositories without writing .mogit/config.toml
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "rename",
    about = "Batch-rename local branches by prefix across repositories"
)]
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
    /// Preview planned branch renames without modifying repositories or remotes
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "exec",
    about = "Run an external command across selected repositories"
)]
pub struct ExecArgs {
    /// Execute the command via `sh -c` instead of direct argv
    #[arg(long)]
    pub shell: bool,
    /// Optional per-repository command timeout in seconds (default: no timeout)
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Preview planned command execution without spawning processes
    #[arg(long)]
    pub dry_run: bool,
    /// Command and arguments to run inside each repository (after `--`)
    #[arg(last = true)]
    pub cmd: Vec<String>,
}

pub(crate) fn try_parse_builtin_command(
    prefix: GlobalPrefix,
    remainder: &[OsString],
) -> Option<Result<ParsedCliOutcome, CliParseFailure>> {
    let cmd_str = remainder.first()?.to_str()?;
    let wrap = |prefix, builtin| {
        Ok(ParsedCliOutcome::Execute(Cli {
            prefix,
            route: CommandRoute::Builtin(builtin),
        }))
    };
    let res = match cmd_str {
        "deploy" => match DeployArgs::try_parse_from(remainder) {
            Ok(args) if args.run_id.is_some() && !args.resume && !args.abort => {
                Err(CliParseFailure {
                    prefix: Box::new(prefix),
                    command_name: "deploy".to_string(),
                    message: "`--run-id` can only be used with `mogit deploy --resume` or `mogit deploy --abort`".to_string(),
                })
            }
            Ok(args) => wrap(prefix, BuiltinCommand::Deploy(args)),
            Err(err) => handle_builtin_clap_error(prefix, "deploy", err),
        },
        "setup" => match SetupArgs::try_parse_from(remainder) {
            Ok(a) => wrap(prefix, BuiltinCommand::Setup(a)),
            Err(e) => handle_builtin_clap_error(prefix, "setup", e),
        },
        "rename" => match RenameArgs::try_parse_from(remainder) {
            Ok(a) => wrap(prefix, BuiltinCommand::Rename(a)),
            Err(e) => handle_builtin_clap_error(prefix, "rename", e),
        },
        "exec" => match ExecArgs::try_parse_from(remainder) {
            Ok(a) => wrap(prefix, BuiltinCommand::Exec(a)),
            Err(e) => handle_builtin_clap_error(prefix, "exec", e),
        },
        _ => return None,
    };
    Some(res)
}

pub(crate) fn handle_builtin_clap_error(
    prefix: GlobalPrefix,
    command_name: &str,
    err: clap::Error,
) -> Result<ParsedCliOutcome, CliParseFailure> {
    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        let plain = prefix.json || prefix.jsonl || prefix.non_interactive;
        let text = if plain {
            strip_ansi(&err.to_string())
        } else {
            err.to_string()
        };
        return Ok(ParsedCliOutcome::PrintHelp { text, plain });
    }
    Err(CliParseFailure {
        prefix: Box::new(prefix),
        command_name: command_name.to_string(),
        message: strip_ansi(&err.to_string()).trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{BuiltinCommand, DeployAction, DeployArgs};
    use crate::prefix::GlobalPrefix;
    use clap::Parser;
    use mogit_core::{DeployExecutionMode, RepoFilter};

    #[test]
    fn deploy_args_convert_cleanly_into_typed_deploy_actions() {
        let p = GlobalPrefix::default();
        let direct = DeployArgs::try_parse_from(["deploy", "--from", "a", "--to", "b"]).unwrap();
        assert_eq!(BuiltinCommand::Deploy(direct.clone()).name(), "deploy");
        match direct.to_action(&p, RepoFilter::default(), false).unwrap() {
            DeployAction::Run(o) => assert_eq!(
                o.mode,
                DeployExecutionMode::Direct {
                    auto_confirm_push: false
                }
            ),
            other => panic!("expected Run, got {other:?}"),
        }
        let prep = DeployArgs::try_parse_from(["deploy", "--prepare"]).unwrap();
        match prep.to_action(&p, RepoFilter::default(), true).unwrap() {
            DeployAction::Run(o) => assert_eq!(o.mode, DeployExecutionMode::Prepare),
            other => panic!("expected Prepare, got {other:?}"),
        }
        let resume = DeployArgs::try_parse_from(["deploy", "--resume", "--run-id", "r1"]).unwrap();
        assert_eq!(BuiltinCommand::Deploy(resume.clone()).name(), "resume");
        assert!(matches!(
            resume.to_action(&p, RepoFilter::default(), true).unwrap(),
            DeployAction::Resume(_)
        ));
    }
}
