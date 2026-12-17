pub fn render_top_level_help() -> String {
    format!(
        "\
Multi-repository Git CLI for humans and AI agents

Usage: mogit [GLOBAL_OPTIONS...] [--] <COMMAND> [ARGS...]

Global Prefix Options (must appear before <COMMAND>):
  -C, --cwd <CWD>         Run as if mogit was started in <CWD>
      --profile <NAME>    Select repositories from [profiles.<NAME>] in .mogit/config.toml
      --repos <LIST>      Comma-separated repository names to include
      --exclude <LIST>    Comma-separated repository names to exclude
      --json              Output a single JSON Envelope (schema v1) to stdout
      --jsonl             Stream newline-delimited JSON events (NDJSON) to stdout
      --non-interactive   Disable prompts and TTY cursor control (plain text stdout)
      --dry-run           Preview planned actions (built-in commands only)
  -y, --yes               Automatically accept built-in confirmation prompts
  -v, --verbose           Show underlying raw command stdout/stderr details
  -h, --help              Print top-level help
  -V, --version           Print mogit version ({})
      --                  Force remaining arguments to Universal Git Passthrough

Built-in Commands:
  deploy    Dual-track merge, --local-only, --prepare, push_tier release, --resume, --abort
  setup     Scan repositories and generate .mogit/config.toml (e.g. `mogit setup --scan`)
  rename    Batch-rename branches by prefix across repositories (`--delete-remote`)
  exec      Run an external command across repositories (`mogit exec -- <CMD>...`)

Universal Git Passthrough (any Git command, flag, or repo-local alias):
  mogit status
  mogit --repos core,api status -sb
  mogit --repos core add -- src/lib.rs
  mogit --repos core,api commit -m \"sync interface\"
  mogit push --dry-run origin main
  mogit --repos core -- deploy
",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    use super::render_top_level_help;

    #[test]
    fn top_level_help_lists_builtin_commands_without_retired_entries() {
        let help = render_top_level_help();
        assert!(help.contains("\nBuilt-in Commands:\n  deploy "));
        for cmd in ["  deploy ", "  setup ", "  rename ", "  exec "] {
            assert!(help.contains(cmd), "missing `{cmd}` in:\n{help}");
        }
        assert!(!help.contains("  migrate "));
        assert!(help.contains("Universal Git Passthrough"));
    }
}
