pub mod adapt;
pub mod classify;
pub mod execute;
pub mod validate;

pub use adapt::{capture_pre_observation, finalize_repo_passthrough};
pub use classify::inspect_git_argv;
pub use execute::{
    build_passthrough_invocation, complete_single_repo_passthrough, derive_passthrough_overall,
    execute_prepared_passthrough,
};
pub use validate::prepare_passthrough;

use crate::config::LoadedConfig;
use crate::report::{RepoSnap, WorkspaceSummary};
use crate::topology::{RepoFilter, SelectedRepo};
use mogit_git::Oid;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct PassthroughOptions {
    pub filter: RepoFilter,
    pub args: Vec<OsString>,
    pub escaped_via_double_dash: bool,
    pub dry_run: bool,
    pub strict_utf8_output: bool,
    pub stdin_is_piped: bool,
    pub stdin_bytes: Option<Vec<u8>>,
    pub interactive_tty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedGitCommand {
    pub subcommand_idx: Option<usize>,
    pub subcommand: Option<String>,
    pub command_label: String,
    pub is_bare_status: bool,
    pub is_bare_log: bool,
    pub reads_stdin: bool,
    pub has_nul_flag: bool,
    pub prefers_raw_bytes_single_repo: bool,
    pub is_long_output: bool,
    pub has_git_no_pager: bool,
    pub has_git_worktree_redirect: bool,
    pub requires_foreground_tty: bool,
    pub is_network_command: bool,
    pub has_help_or_version: bool,
}

impl InspectedGitCommand {
    /// Returns `true` when `mogit` applies a structured post-execution state adapter
    /// (bare `status`, or `switch`, `checkout`, `fetch`, `add`, `commit`, `merge`, `pull`, `push`
    /// without `-h` / `--help` / `--version`).
    pub fn is_adapted(&self) -> bool {
        !self.has_help_or_version
            && (self.is_bare_status || classify::is_adapted_subcommand(self.subcommand.as_deref()))
    }
}

#[derive(Debug, Clone)]
pub struct ValidatedPassthroughRepo {
    pub selected: SelectedRepo,
    pub toplevel: PathBuf,
    pub git_dir: Option<PathBuf>,
}

pub struct PreparedPassthrough {
    pub loaded: LoadedConfig,
    pub ws_summary: WorkspaceSummary,
    pub inspected: InspectedGitCommand,
    pub repos: Vec<ValidatedPassthroughRepo>,
}

#[derive(Debug, Default)]
pub struct PreRepoObservation {
    pub before_snap: Option<RepoSnap>,
    pub before_head_oid: Option<Oid>,
    pub raw_head_contents: Option<String>,
    pub remote_refs: Option<BTreeMap<String, String>>,
    pub upstream_oid: Option<Oid>,
}

#[cfg(test)]
mod tests {
    use super::classify::ADAPTED_SUBCOMMANDS;
    use super::*;

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn inspect_git_argv_identifies_subcommands_and_is_adapted() {
        let a = inspect_git_argv(&os_vec(&["-c", "color.ui=never", "status", "-sb"]));
        assert_eq!(a.subcommand.as_deref(), Some("status"));
        assert!(!a.is_bare_status && !a.is_adapted());

        let b = inspect_git_argv(&os_vec(&["status"]));
        assert!(b.is_bare_status && b.is_adapted());

        let c = inspect_git_argv(&os_vec(&["--no-pager", "log", "-5"]));
        assert_eq!(c.subcommand.as_deref(), Some("log"));
        assert!(c.has_git_no_pager && c.is_long_output && !c.is_bare_log && !c.is_adapted());

        for sub in ADAPTED_SUBCOMMANDS {
            assert!(inspect_git_argv(&os_vec(&[sub])).is_adapted());
            assert!(!inspect_git_argv(&os_vec(&[sub, "-h"])).is_adapted());
        }
    }

    #[test]
    fn inspect_git_argv_distinguishes_stdin_from_previous_branch_shorthand() {
        for cmd in [
            &["switch", "-"][..],
            &["checkout", "-"],
            &["merge", "-"],
            &["apply", "fix.patch"],
        ] {
            assert!(!inspect_git_argv(&os_vec(cmd)).reads_stdin);
        }
        for cmd in [
            &["commit", "-F", "-"][..],
            &["commit", "-F-"],
            &["apply", "-"],
            &["apply"],
            &["hash-object", "--stdin"],
        ] {
            assert!(inspect_git_argv(&os_vec(cmd)).reads_stdin);
        }
    }

    #[test]
    fn inspect_git_argv_detects_foreground_interactive_tty_requirements() {
        for cmd in [
            &["commit"][..],
            &["commit", "-a"],
            &["commit", "--amend"],
            &["commit", "-m", "msg", "-e"],
            &["add", "-p"],
            &["rebase", "-i", "HEAD~2"],
            &["tag", "-a", "v1.0"],
        ] {
            assert!(inspect_git_argv(&os_vec(cmd)).requires_foreground_tty);
        }
        for cmd in [
            &["commit", "--amend", "--no-edit"][..],
            &["commit", "-m", "msg"],
            &["commit", "-m", "-e"],
            &["add", "src/lib.rs"],
            &["tag", "-a", "v1.0", "-m", "rel"],
        ] {
            assert!(!inspect_git_argv(&os_vec(cmd)).requires_foreground_tty);
        }
    }

    #[test]
    fn finalize_and_complete_single_repo_passthrough_handle_adapted_and_unadapted_outputs() {
        use crate::config::{ConfigSource, ConfigV5, RepoConfig};
        use crate::ports::NoopEventSink;
        use crate::report::RepoAction;
        use mogit_git::{GitError, GitInvocation, GitOutput, GitRunner};
        use std::path::Path;

        struct NoopRunner;
        impl GitRunner for NoopRunner {
            fn run(&self, _inv: &GitInvocation) -> Result<GitOutput, GitError> {
                Err(GitError::NotAGitRepo(PathBuf::from(
                    "/tmp/nonexistent-mogit-unit/core",
                )))
            }
        }

        let runner = NoopRunner;
        let vrepo = ValidatedPassthroughRepo {
            selected: SelectedRepo {
                config: RepoConfig {
                    name: "core".to_string(),
                    path: PathBuf::from("core"),
                    remote: None,
                    tags: vec!["default".to_string()],
                    push_tier: None,
                    depends_on: Vec::new(),
                    default_branch: None,
                },
                abs_path: PathBuf::from("/tmp/nonexistent-mogit-unit/core"),
                remote: "origin".to_string(),
                default_branch: "master".to_string(),
                effective_push_tier: 0,
            },
            toplevel: PathBuf::from("/tmp/nonexistent-mogit-unit/core"),
            git_dir: None,
        };
        let args = os_vec(&["-c", "i18n.commitEncoding=ISO-8859-1", "commit", "-m", "x"]);
        let inspected = inspect_git_argv(&args);
        assert!(inspected.is_adapted());

        let raw_stdout = b"[master 1234567] raw-\xff-\xfe\n".to_vec();
        let out = GitOutput {
            command_display: "git commit".to_string(),
            exit_code: Some(0),
            stdout: String::from_utf8_lossy(&raw_stdout).into_owned(),
            stderr: String::new(),
            stdout_bytes: raw_stdout,
            stderr_bytes: Vec::new(),
        };

        let human_opts = PassthroughOptions {
            args: args.clone(),
            strict_utf8_output: false,
            ..Default::default()
        };
        let human_rep = finalize_repo_passthrough(
            &vrepo,
            Path::new("/tmp/nonexistent-mogit-unit"),
            &human_opts,
            &inspected,
            PreRepoObservation::default(),
            Ok(out.clone()),
            &runner,
        );
        assert_ne!(human_rep.action, RepoAction::Failed);

        let json_opts = PassthroughOptions {
            args,
            strict_utf8_output: true,
            ..Default::default()
        };
        let json_rep = finalize_repo_passthrough(
            &vrepo,
            Path::new("/tmp/nonexistent-mogit-unit"),
            &json_opts,
            &inspected,
            PreRepoObservation::default(),
            Ok(out),
            &runner,
        );
        assert_eq!(json_rep.action, RepoAction::Failed);

        let alias_args = vec![OsString::from("probe")];
        let alias_inspected = inspect_git_argv(&alias_args);
        assert!(!alias_inspected.is_adapted());
        let prepared = PreparedPassthrough {
            loaded: LoadedConfig {
                workspace_root: PathBuf::from("/tmp/nonexistent-mogit-unit"),
                source: ConfigSource::DotMogit(PathBuf::from(
                    "/tmp/nonexistent-mogit-unit/.mogit/config.toml",
                )),
                config: ConfigV5::default(),
            },
            ws_summary: WorkspaceSummary::default(),
            inspected: alias_inspected,
            repos: vec![vrepo],
        };
        let alias_out = GitOutput {
            command_display: "git probe".to_string(),
            exit_code: Some(0),
            stdout: "## master\n".to_string(),
            stderr: String::new(),
            stdout_bytes: b"## master\n".to_vec(),
            stderr_bytes: Vec::new(),
        };
        let completed = complete_single_repo_passthrough(
            &prepared,
            &PassthroughOptions {
                args: alias_args,
                ..Default::default()
            },
            PreRepoObservation::default(),
            Ok(alias_out),
            &runner,
            &NoopEventSink,
        );
        assert_eq!(completed.command, "probe");
        assert_eq!(completed.exit_code, 0);
        assert_eq!(completed.repos.len(), 1);
        assert_eq!(completed.repos[0].action, RepoAction::Ok);
    }
}
