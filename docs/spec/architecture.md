# `mogit` Technical Architecture Specification

> Self-contained engineering specification for `mogit`. All crate boundaries, error contracts, prefix routing rules, Git passthrough invariants, config migration rules, release/merge algorithms, CLI/JSON protocols, and TUI rendering rules below are normative.
>
> For design rationale, migration history, and the real-Git differential acceptance matrix, see [Multi-Repo Git Passthrough & On-Demand Adaptation](git-passthrough.md).

---

## 1. Workspace Layout & Dependency Boundaries

Rust edition `2024`, Cargo `resolver = "3"`.

```text
mogit/
├── Cargo.toml                   # Workspace root + thin `mogit` binary package (`cargo install --path .`)
├── src/main.rs                  # Thin entrypoint delegating directly to `mogit_cli::run()`
├── README.md                    # Project landing page & quick start
├── AGENTS.md                    # Repository engineering conventions & hard red lines
├── skills/
│   └── mogit/                   # Official AI Agent Skill (`SKILL.md` + `references/`)
├── docs/
│   ├── guide.md                 # Human-oriented usage & configuration guide
│   ├── assets/                  # README banner & recorded terminal demo
│   ├── spec/
│   │   ├── architecture.md      # This file: normative current technical architecture
│   │   └── git-passthrough.md   # Passthrough design rationale & differential test matrix
│   └── archive/                 # Historical V5 refactor milestones, handoff logs & dev journal
└── crates/
    ├── mogit-git/               # L1: Pure single-repo Git CLI runner, Unix PGID/signal primitives & plumbing (lib)
    │   └── src/
    │       ├── sys_unix.rs      # Sole `unsafe` FFI surface: `sigaction` handlers & `-pgid` process-group lifecycle
    │       ├── runner.rs        # `GitRunner` (incl. `impl GitRunner for &R`), `ProcessGitRunner`, `FakeGitRunner`
    │       ├── cmd.rs           # Typed `GitCmd` argv builder for controlled internal plumbing
    │       ├── model.rs         # `Oid`, `WorktreeStatus`, `RefRelation`, `MergePreview`, `InProgressOp`, etc.
    │       ├── parse.rs         # Lossless NUL-delimited Git plumbing parsers
    │       ├── error.rs         # `GitError` (`thiserror`)
    │       └── repo/            # Modularized `GitRepo<R>`: `{mod, open, status, refs, merge, rebase, remote, odb}.rs`
    ├── mogit-core/              # L2: Multi-repo domain, config migration, passthrough & deploy engine (lib)
    │   └── src/
    │       ├── config/          # V5 `.mogit/config.toml` loader & open-time V0–V4 atomic migration
    │       ├── workspace_paths.rs # Single source of truth for `.mogit/*` runtime filenames
    │       ├── fs_util.rs       # Shared temp-file `write_atomic` (`write` + `sync_all` + `rename`)
    │       ├── remote_url.rs    # Shared credential redaction & 128-bit `compute_push_target_id`
    │       ├── checkpoint.rs    # Type-safe `CheckpointState` / `RepoCheckpoint` & `history.jsonl`
    │       ├── lock.rs          # `WorkspaceLock` (`.mogit/lock`) & `MigrateLock` (`.mogit/migrate.lock`)
    │       ├── topology.rs      # Repository selection (`select_repos`) & `push_tier` DAG resolution
    │       ├── concurrency.rs   # Bounded `std::thread::scope` pool (`parallel_map`)
    │       ├── ports.rs         # `EventSink` (`CoreEvent`) & `InteractionProvider` ports
    │       ├── report.rs        # `ExecutionReport`, `RepoReport`, `Issue`, `RawCommandOutput`
    │       └── ops/
    │           ├── deploy/      # Unified release engine: `{mod, plan, execute, prepare, ownership, push_tier, worktree, resume, abort, finalize}.rs`
    │           ├── passthrough/ # Universal Git passthrough & adapters: `{mod, classify, validate, adapt, execute}.rs`
    │           ├── rename/      # Batch branch rename & durable remote ledger: `{mod, ledger, remote}.rs`
    │           ├── setup.rs     # Workspace discovery & `.mogit/config.toml` bootstrap (`SetupOptions`, `run_setup`)
    │           └── exec.rs      # Multi-repo external command runner (`ExecOptions`, `run_exec`; `0 unsafe`)
    ├── mogit-tui/               # L3a: Main-screen two-zone terminal UI, pickers & unified pager (lib)
    │   └── src/
    │       ├── format/          # `{mod, ansi, board, details, summary}.rs` (single `strip_ansi` fast-path)
    │       ├── sink/            # `DualZoneEventSink`: `{mod, state, tty, plain}.rs` (`Condvar` spinner)
    │       ├── pager.rs         # `UnifiedPager` for grouped multi-repo long-output streaming
    │       └── prompt.rs        # `InquireProvider` interactive pickers & confirmations
    ├── mogit-cli/               # L3b: Strict prefix router, built-in command CLI, JSON envelope & exit codes (lib)
    │   └── src/
    │       ├── prefix.rs        # Table-driven left-to-right `OsString` prefix scanner (`CommandRoute`)
    │       ├── args.rs          # `BuiltinCommand` (`Deploy`, `Setup`, `Rename`, `Exec`) & `DeployExecutionMode` mapping
    │       ├── help.rs          # Top-level CLI help text (`Built-in Commands:`)
    │       ├── dispatch.rs      # Built-in & passthrough dispatch and exit-code mapping (`0 unsafe`)
    │       └── envelope.rs      # `JsonEnvelope` (`schema_version = 1`) & `JsonlEventSink`
    └── mock-repo/               # Dev: Real Git multi-repo/remote/worktree test harness (lib)
```

### Dependency Allow / Deny Matrix

| Crate | Allowed Internal Deps | Allowed Key External Deps | Strictly Forbidden / Removed |
| :--- | :--- | :--- | :--- |
| `mogit-git` | *(none)* | `thiserror`, `serde` *(optional)* | `color-eyre`, `eyre`, `anyhow`, `clap`, `inquire`, `indicatif`, `console`, `owo-colors`, `comfy-table`, `tokio` |
| `mogit-core` | `mogit-git` | `thiserror`, `serde`, `serde_json`, `toml` *(stdlib `File::try_lock` for lockfile)* | `color-eyre`, `eyre`, `anyhow`, `clap`, `inquire`, `indicatif`, `console`, `owo-colors`, `comfy-table`, `tokio` |
| `mogit-tui` | `mogit-core`, `mogit-git` | `thiserror`, `inquire`, `console` | `color-eyre`, `eyre`, `anyhow`, `clap`, `indicatif` *(removed/unused)*, `owo-colors`, `comfy-table`, `tokio` |
| `mogit-cli` (`[lib]`) | `mogit-core`, `mogit-tui`, `mogit-git` | `clap` *(features=["derive"])*, `serde_json` | `color-eyre`, `eyre`, `anyhow` *(forbidden in all `[lib]` crates)*, `clap_derive`, `indicatif`, `owo-colors`, `comfy-table`, `ring-buffer`, `tokio` |
| `mogit` (root `[bin]`) | `mogit-cli` | *(none beyond thin forwarding)* | Direct business logic |
| `mock-repo` | `mogit-git` *(optional)* | `thiserror`, `tempfile` | `color-eyre`, `eyre`, `anyhow`; production dependency by any non-test target |

**Concurrency & Output Isolation**: Bounded thread pool via `std::thread::scope` (`policies.concurrency`, default `4`). No `tokio`. Zero `println!` / `eprintln!` / `dbg!` inside `mogit-git` and `mogit-core`.

**Error & `unsafe` Isolation**: All `[lib]` crates (`mogit-git`, `mogit-core`, `mogit-tui`, `mogit-cli`, `mock-repo`) forbid `color-eyre` / `eyre` / `anyhow` (library errors use `thiserror` exclusively). Zero `unsafe` blocks exist in `mogit-core`, `mogit-tui`, or `mogit-cli`; all POSIX `sigaction` and process-group (`-pgid`) FFI is encapsulated solely inside `crates/mogit-git/src/sys_unix.rs`.

---

## 2. Routing Model & Command Capability Contract

### 2.1 Core Positioning: Passthrough by Default, Adapt on Demand

`mogit` exposes exactly two top-level command categories via `CommandRoute::{Builtin(BuiltinCommand), Passthrough(PassthroughArgs)}` (no extra `workspace` or `config` sub-namespaces):
1. **`mogit` Built-in Commands (4 total, `BuiltinCommand`)**: `deploy`, `setup`, `rename`, `exec`.
2. **Universal Git Passthrough + Read-Only Adapters**: Every other command (`status`, `fetch`, `switch`, `checkout`, `add`, `commit`, `merge`, `pull`, `push`, `log`, `diff`, `show`, `restore`, `rebase`, `cherry-pick`, `stash`, `branch`, `tag`, `remote`, `config`, repo-local Git aliases, or Git global flags such as `-c key=val ...`) executes directly across selected repositories with unmodified native Git `argv` and native Git semantics.

### 2.2 Strict Left-to-Right `OsString` Prefix Grammar

```text
mogit [mogit global options...] [--] <command> [command args...]
```

1. **Prefix-Only Global Options**: The global router scans `std::env::args_os()` strictly left-to-right, consuming **only** declared `mogit` global options that appear **before** `<command>`:
   - `-C, --cwd <PATH>`
   - `--profile <NAME>`
   - `--repos <LIST>` (comma-separated or repeated; empty token `""` or trailing/leading empty item like `api,` fails pre-execution with exit `4`)
   - `--exclude <LIST>` (comma-separated or repeated; empty token or unknown repo fails pre-execution with exit `4`)
   - `--json` (mutually exclusive with `--jsonl`)
   - `--jsonl` (mutually exclusive with `--json`)
   - `--non-interactive`
   - `--dry-run` (valid only for `mogit` built-in commands; rejected pre-execution with exit `4` on Git passthrough commands)
   - `-y, --yes` (applies only to `mogit` built-in confirmation prompts; never injects `--force` or answers interactive Git prompts)
   - `-v, --verbose`
   - `-h, --help` and `-V, --version` (short boolean clustering supported only for `y`, `v`, `h`, `V`).
2. **Zero Suffix Scanning**: At the first non-global token, the table-driven prefix router (`prefix.rs`) stops immediately and hands the entire remaining `Vec<OsString>` untouched to `CommandRoute::{Builtin, Passthrough}`. Suffix tokens (`--json`, `--repos`, `-C`, `-v`, etc.) appearing *after* `<command>` belong exclusively to `<command>` and are **never** scanned—not even on error paths:
   - `mogit --json status -sb` enables JSON mode and runs `git status -sb` per repo.
   - `mogit status --json` does **not** enable JSON mode; it invokes `git status --json` and reports Git's diagnostic.
   - `mogit commit -C HEAD -v` and `mogit commit -m "--json" -m ""` forward all post-command tokens verbatim to `git commit`.
   - When `--json` or `--jsonl` is set in the global prefix, any subsequent prefix error or built-in command parse error still emits a valid JSON error envelope / NDJSON `run_finished` record (exit `4`).
3. **`--` Passthrough Escape**: A standalone `--` at the end of the `mogit` global prefix consumes **only** that single `--` delimiter and forces the remaining arguments down the Universal Git Passthrough path (`CommandRoute::Passthrough`), bypassing built-in command matching (e.g., `mogit --repos core -- deploy` invokes a Git `deploy` alias; `mogit -- --no-pager log` forwards `--no-pager` to `git`; empty remainder after `--` fails with exit `4`). Downstream `--` inside `<command args...>` (e.g., `mogit add -- --repos "a b"`) is preserved untouched.
4. **Prefix `--dry-run` Rejection on Git Passthrough**: Because arbitrary Git commands cannot be safely dry-run by guessing flags and must never silently degrade into live mutations, `mogit --dry-run <git-cmd>` fails before executing any repository with exit `4` (`InvalidArguments`), directing callers to place `--dry-run` after a Git command that natively supports it (e.g., `mogit push --dry-run`) or to use `mogit --dry-run deploy`.

### 2.3 Normative Command Table

| Command | Category | Normative Contract |
| :--- | :--- | :--- |
| `deploy` | Built-in command | Cross-repo dual-track merge & tiered release workflow (`--from`, `--to`, `--flow`, `--no-fetch`, `--materialize-conflicts`, `--restore`, `--missing-branch`). Supports mutually exclusive modes: direct merge+push, `--dry-run` (isolated `DryRunOdb`, never writes/overwrites `.mogit/runs/` or `latest.json`), `--local-only` (local dual-track merge completion, replacing retired `mogit merge --from/--to`), `--prepare` (freezes candidate repos & verified target OIDs before push for external testing/approval), `--resume [--run-id <ID>]` (replacing top-level `resume`), and `--abort [--run-id <ID>]` (replacing top-level `abort`). |
| `setup` | Built-in command | `mogit setup [--scan]` (replacing retired `mogit init`). Scans workspace root (`.` if Git repo) and direct non-hidden subdirectories to generate `.mogit/config.toml` (V5, relative paths). Refuses to overwrite an existing `.mogit/config.toml` (exit `4`). |
| `rename` | Built-in command | `mogit rename` (`--from-prefix`, `--to-prefix`, `--branches`, `--delete-remote`). Batch-renames local branches by UTF-8 `chars()` prefix across selected repos, enforces `workspace.protected` (exit `3`), and records unfinished `--delete-remote` work in `.mogit/pending_renames.json` (lease-verified remote delete after pushing new branch). |
| `exec` | Built-in command | `mogit exec [--shell] [--timeout <SECS>] -- <CMD> [ARGS...]` (`manual` alias removed). Runs external processes across selected repos via direct `argv` or `sh -c` (`--shell`), optional per-repo timeout (`-pgid` kill), scrubbed `GIT_*` hook env vars, capturing `exit_code`, `stdout`, and `stderr`. |
| `<git-cmd>` | Git passthrough | Runs `git <git-cmd> [args...]` **exactly once** per selected repo at its validated worktree root with unmodified `OsString` `argv`. Optional read-only observation adapters (`status`, `switch`, `checkout`, `fetch`, `add`, `commit`, `merge`, `pull`, `push`, `log`) enrich presentation without altering Git semantics, target refs, index staging, or execution count. |

---

## 3. L1 Specification: `mogit-git` Crate

### 3.1 Runner Abstraction, Lossless Byte Streams & Isolation

```rust
#[derive(Debug, Clone)]
pub enum ExecutionMode {
    Captured { timeout: Duration },
    Interactive,
}

#[derive(Debug, Clone)]
pub struct GitInvocation {
    pub cwd: PathBuf,
    pub args: Vec<OsString>,
    pub envs: Vec<(OsString, OsString)>,
    pub stdin: Option<Vec<u8>>,
    pub mode: ExecutionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub command_display: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: Vec<u8>,
    pub stderr_bytes: Vec<u8>,
}

pub trait GitRunner: Send + Sync {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError>;
}

impl<R: GitRunner + ?Sized> GitRunner for &R { /* blanket forwarding */ }
```

**Environment & Process Isolation Rules (`runner.rs` & `sys_unix.rs`)**:
- **Single Safe Unix Signal & PGID Substrate (`sys_unix.rs`)**: Encapsulates all POSIX `sigaction` signal handlers (`SIGINT`, `SIGTERM`, `SIGKILL`), active child process-group (`-pgid`) lifecycle tracking, `INHERITED_GIT_HOOK_ENVS` scrubbing, joined pipe-reader threads, and streaming child execution—shared across `ProcessGitRunner`, `mogit-core::ops::exec`, and terminal Git passthrough so downstream crates remain `0 unsafe`.
- **Inherited environment scrubbing**: Both internal plumbing and user Git passthrough scrub inherited `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_COMMON_DIR`, and hook pathspec variables so child Git processes never leak into a parent repository or foreign index.
- **Internal controlled plumbing (`ExecutionMode::Captured`)**:
  - `stdin`: `Stdio::null()` when `None`, or piped, written, and closed when `Some(bytes)`.
  - Forces `GIT_TERMINAL_PROMPT=0`, `GIT_ASKPASS=`, `SSH_ASKPASS=`, `SSH_ASKPASS_REQUIRE=never`, `GCM_INTERACTIVE=never`, `GIT_PAGER=cat`, `LC_ALL=C`, `LANGUAGE=C`, `GIT_EDITOR=true`, `VISUAL=true`, `EDITOR=true`, and `GIT_SSH_COMMAND=ssh -o BatchMode=yes` (when unset).
- **User Git passthrough in captured / machine mode**:
  - Scrubs inherited `GIT_*` hook variables and disables credential prompts and pagers (`GIT_TERMINAL_PROMPT=0`, `GIT_ASKPASS=`, `SSH_ASKPASS=`, `SSH_ASKPASS_REQUIRE=never`, `GCM_INTERACTIVE=never`, `GIT_PAGER=cat`, `GIT_SSH_COMMAND=ssh -o BatchMode=yes`).
  - Preserves user locale (does **not** force `LC_ALL=C`).
  - Sets `GIT_EDITOR=false`, `GIT_SEQUENCE_EDITOR=false`, `VISUAL=false`, `EDITOR=false` so commands requiring an interactive editor (e.g. `commit` without `-m` in machine mode) fail explicitly rather than silently succeeding with an unedited/default buffer via `true`.
  - Preserves raw `stdout_bytes` and `stderr_bytes` up to the output boundary before UTF-8 conversion.
- **Foreground interactive mode (`ExecutionMode::Interactive`)**:
  - Used in human TTY mode for interactive Git sessions (`add -p`/`-i`, `checkout -p`, `restore -p`, `reset -p`, `stash -p`, `rebase -i`/`--continue`, `commit` without message flags, `tag -a`/`-s` without `-m`/`-F`, etc.).
  - Releases TUI board / raw mode, runs serially one repository at a time inheriting `stdin`/`stdout`/`stderr`, and avoids double-forwarding terminal `SIGINT` when the foreground child already receives the terminal signal.
- **Timeouts & Two-Stage `Ctrl-C`**:
  - Default captured timeouts: `60s` local, `120s` network (`fetch`, `pull`, `push`, `ls-remote`, `clone`). On timeout: kill child process group (`-pgid`), drain pipes with bounded post-exit wait, return `GitError::Timeout`.
  - Spawned captured children run in `process_group(0)`. The 1st `SIGINT`/`SIGTERM` forwards once to active `-pgid`s, stops dispatching new work, and waits cooperatively (restoring only worktrees temporarily switched by `deploy` before re-raising for exit `130`); a 2nd `Ctrl-C` immediately sends `SIGKILL` to all active `-pgid`s and halts cleanup.
- Expose `FakeGitRunner` under `#[cfg(any(test, feature = "test-utils"))]` for zero-disk unit tests.

### 3.2 `GitCmd`, `Oid`, `GitRepo<R>`, and `GitError`
- **`GitCmd`**: Compile-time typed argv builder for internal controlled plumbing (`deploy`, `rename`, read-only snapshot observation), enforcing option-before-pathspec ordering via debug assertions. User Git passthrough never re-tokenizes or rebuilds user `Vec<OsString>` through `GitCmd` or a shell.
- **`Oid(String)`**: Validated 40-char SHA-1 (or 64-char SHA-256) lowercase hex newtype (`#[serde(transparent)]`) with `.short()` (8 chars).
- **`GitRepo<R: GitRunner = ProcessGitRunner>` (`repo/{mod, open, status, refs, merge, rebase, remote, odb}.rs`)**: `GitRepo::open(path, runner)` resolves `--show-toplevel`, `--git-dir`, and `--git-common-dir` via `git rev-parse`, natively supporting linked worktrees (where `.git` is a file). `repo/odb.rs` provides RAII `ScratchDir` for temporary scratch files/indices and `DryRunOdb` for isolated `--dry-run` object databases.
- **Minimum Git version**: `check_git_version(runner)` requires `git >= 2.38.0`; else returns `GitError::UnsupportedGitVersion`.

### 3.3 Single-Repo Plumbing Primitives (Used by `deploy`, `rename` & Read-Only Snapshots)

1. **`status(&self) -> Result<WorktreeStatus, GitError>`**:
   - Runs `git status --porcelain=v2 --branch --untracked-files=all -z` with `GIT_OPTIONAL_LOCKS=0` (never refreshes `.git/index` mtime or writes locks).
   - Parses branch headers, tracked/untracked/unmerged entries, and `.git` marker files (`rebase-merge`/`rebase-apply`, `MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `BISECT_LOG`).
2. **`compare_refs(&self, source: &str, target: &str) -> Result<RefRelation, GitError>`**:
   - Resolves `<source>^{commit}` and `<target>^{commit}`, handles `Same`, `merge-base --all` (`Unrelated` on exit `1`), and `rev-list --left-right --count <source>...<target>` (`AlreadyMerged`, `FastForwardable`, `Diverged`).
3. **`preview_merge(&self, target: &str, source: &str) -> Result<MergePreview, GitError>`**:
   - Compares `<target>^{tree}` against `git merge-tree --write-tree --name-only -z <target> <source>` (`Clean`, `CleanNoTreeChange`, or `Conflict { files }`).
4. **`merge_no_worktree(&self, opts: NoWorktreeMergeOpts) -> Result<MergeCommitOutcome, GitError>`**:
   - Hard guard via `git symbolic-ref -q HEAD` rejecting if `target_branch` is checked out; executes `merge-tree --write-tree --no-messages` -> `commit-tree` (2 parents) -> CAS `update-ref refs/heads/<target_branch> <new_oid> <old_oid>` -> `diff --numstat -z`.
5. **Release & Rename Primitives**:
   - `merge_worktree`, `merge_continue`, `merge_abort`, `commit_parents`, `fetch_remote`, `fast_forward_local_branch`, `rebase`, `rebase_continue`, `rebase_abort`, `switch`, `diff_check`, `push`, `list_local_branches`, `rename_branch`, `delete_remote_branch`.

---

## 4. L2 Specification: `mogit-core` Crate

### 4.1 Single Config File (`.mogit/config.toml`, V5), Shared Primitives, Migration & Policy Scope Boundary

All `mogit` metadata lives under `<workspace_root>/.mogit/` (registered in `workspace_paths.rs` as the single source of truth across `config`, `lock`, `checkpoint`, `ops/rename`, and status `.mogit/` path filtering):
- `.mogit/config.toml` — single configuration file (static topology, policies, `[flows]`, and `[state]`), persisted via `fs_util::write_atomic`.
- `.mogit/runs/<run_id>.json` & `.mogit/runs/latest.json` — persisted `deploy` checkpoints & reports (`fs_util::write_atomic`).
- `.mogit/lock` — exclusive workspace write lockfile (`std::fs::File::try_lock()` / `try_lock_shared()`).
- `.mogit/migrate.lock` — blocking advisory lockfile (`std::fs::File::lock()`) serializing concurrent open-time V0–V4 → V5 config migrations.
- `.mogit/history.jsonl` — append-only built-in workflow run audit summary.
- `.mogit/pending_renames.json` — durable ledger for unfinished `rename --delete-remote` operations (`ops/rename/ledger.rs`), using `remote_url::compute_push_target_id` over `redact_url_credentials(push_url)` so HTTPS PAT/token rotation never invalidates pending remote cleanups.

**Core Operations Surface (`crates/mogit-core/src/ops/`)**:
- **`ops/deploy/`** (`DeployOptions`, `DeployExecutionMode`, `run_deploy`, `run_resume`, `run_abort`): Unified cross-repo dual-track merge & tiered release engine (`{mod, plan, execute, prepare, ownership, push_tier, worktree, resume, abort, finalize}.rs`), replacing legacy `ops/merge.rs` (`MergeRunOptions`) and `ops/{push,resume,abort}.rs` (with retired standalone `run_push` removed while preserving full on-disk recovery compatibility for legacy `"merge"`, `"push"`, and `"deploy"` checkpoints).
- **`ops/passthrough/`** (`{mod, classify, validate, adapt, execute}.rs`): Universal Git passthrough argument classifier (`InspectedGitCommand::is_adapted`), worktree validator (`CoreError::InvalidWorkspaceRepo`), read-only before/after observation adapters, and concurrent/single-repo completion helpers (retired legacy standalone `ops/{commit,switch,fetch,status}.rs` modules are removed).
- **`ops/rename/`** (`{mod, ledger, remote}.rs`): Batch UTF-8 prefix branch renaming, `workspace.protected` enforcement, and unified lease-verified remote publish + `--force-with-lease` delete flow.
- **`ops/setup.rs`** (`SetupOptions`, `run_setup`, replacing legacy `ops/init.rs` / `run_init`): Workspace repository scanning and `.mogit/config.toml` bootstrap.
- **`ops/exec.rs`** (`ExecOptions`, `run_exec`): Bounded multi-repo external command execution built on `mogit-git`'s safe process-group and environment-scrubbing primitives (`0 unsafe`).

**Config Discovery & Automatic Open-Time Migration (`V0..=V4` → `V5`)**:
1. Walk upward from `-C/--cwd` (or current dir), preferring `.mogit/config.toml` (V5).
2. Fall back to legacy root `config.toml` **only** when TOML matches verified legacy `mogit` signature keys (`modules` array + `version` in `V0..=V4` or `main_branch`/`main`), ensuring unrelated business/application `config.toml` files are never claimed, modified, or deleted.
3. Workspace root is always derived from config file location. When a verified legacy `V0..=V4` root `config.toml` is opened:
   - **Normal opens (`dry_run == false`)**: `load_workspace_config` first probes `.mogit/lock` (`WorkspaceLock::check_unlocked_if_exists` via `try_lock_shared`, failing exit `5` if an exclusive writer holds `.mogit/lock`), then serializes concurrent migrators via a blocking lock on `.mogit/migrate.lock` (`MigrateLock`), double-checks under `migrate.lock` whether `.mogit/config.toml` was already created by a concurrent `mogit` process (loading it and removing any remaining verified legacy `config.toml`), otherwise transforms `V0 -> V1 -> V2 -> V3 -> V4 -> V5` purely (preserving `repos`, `protected`, MRU `used_branches`, and synthesizing pure-data `[flows.prod] steps = [{ from = main, to = prod }]` when `prod != main`), atomically writes `.mogit/config.toml`, removes the legacy root `config.toml` (**without** creating `config.toml.bak`), and returns `ConfigSource::DotMogit` (`config_source = ".mogit/config.toml"`).
   - **Dry-run opens (`dry_run == true`)**: transforms `V0..=V4 -> V5` purely in memory with zero disk writes (neither creating `.mogit/` nor deleting `config.toml`).

#### Normative Configuration Scope Boundary Table

| Configuration Setting | Universal Git Passthrough Path | `mogit` Built-in Commands (`deploy`, `rename`, etc.) |
| :--- | :--- | :--- |
| `[[repos]]`, `[profiles]`, `tags`, `default_profile`, `policies.concurrency` | Selects repositories, deterministic order, and bounded thread concurrency | Shared across all multi-repo operations |
| `workspace.default_remote`, per-repo `remote`, `workspace.main`, `default_branch` | **Ignored** — never overrides native Git remote/upstream config or user `argv` | Used by `deploy` and `rename` to resolve target remotes and default branches |
| `workspace.protected`, `depends_on`, `push_tier`, `policies.tier_delay_secs` | Selection order remains deterministic, but **no** branch block, tier barrier, or delay is applied to native `push` | Enforces branch protection (`rename`), ascending `push_tier` barriers, inter-tier delays, and lower-tier failure halting (`deploy`) |
| `missing_branch`, `dirty_worktree`, `merge_strategy`, `no_worktree_merge`, `no_tree_change`, `push_noop`, `rejected_push`, `merge_editor`, `restore`, `[flows]` | **Ignored** — never alters native `git fetch`, `git switch`, `git merge`, or `git push` | Governs `deploy` preflight, dual-track merge, rebase-retry, and worktree restoration |
| `[state]` (`used_branches`, `last_source`, `last_target`, `last_profile`) | **Never mutated** by read-only queries or generic Git passthrough | Updated atomically on `.mogit/config.toml` (V5) only after eligible interactive built-in operations |

### 4.2 Universal Git Passthrough Executor & Read-Only Adapters

1. **Repository Selection**:
   - Fixed before launching any user command. When `--repos` is passed without `--profile`, selects from all `[[repos]]` (bypassing `workspace.default_profile`). When both `--profile` and `--repos` are passed, takes their intersection, then removes `--exclude`. Empty tokens, unknown repo names, unknown profiles, or an empty resulting set fail pre-execution (exit `4`) without falling back to all repos.
2. **Worktree Root & Deduplication Guards**:
   - Resolves each selected repo's actual worktree root via `rev-parse --show-toplevel` (compatible with linked worktrees).
   - Rejects missing directories, configured plain subdirectories that fall inside a parent Git repo (`canonical(toplevel) != canonical(configured_dir)`), and duplicate `[[repos]]` entries pointing to the same canonical worktree root.
3. **Scope & Migration Safety Guards**:
   - Rejects prefix `--dry-run` on Git passthrough commands (exit `4`).
   - Rejects unescaped `init --scan` (exit `4`, pointing to `mogit setup --scan`); prompts interactively or rejects in machine mode (exit `4`) when unescaped `init` or `clone` targets `> 1` selected repos.
   - Rejects `config --global` / `config --system` across `> 1` selected repos (exit `4`) to prevent global lock contention.
   - Appends actionable migration hints when Git fails on retired commands (`resume` -> `mogit deploy --resume`, `abort` -> `mogit deploy --abort`, `manual` -> `mogit exec`, or legacy config migration subcommands -> automatic V0–V4 open-time migration).
4. **Lock Probing & Zero-Write Non-Pollution**:
   - Probes `WorkspaceLock::check_unlocked_if_exists(&workspace_root)` (exit `5` if an active `mogit` write process currently holds `.mogit/lock`), **never** creating `.mogit/` or `.mogit/lock`.
   - Permitted even when an active paused `deploy` checkpoint (`latest.json` with `resumable = true`) exists, so users and agents can run `status`, `diff`, `add`, `merge --continue`, or external verification commands.
   - Never creates or mutates `.mogit/runs/*.json`, `latest.json`, `history.jsonl`, or `[state]`, and never leaves newly created runtime files that `mogit add .` in a root repo (`path = "."`) could accidentally stage.
5. **Three Depths of Read-Only Observation Adapters**:
   - **Depth 0 (Generic Passthrough)**: Runs `git <argv...>` once per repo, records `exit_code`, `stdout`, `stderr` in `repos[*].raw_outputs`, and preserves partial per-repo outcomes without attempting synthetic cross-repo rollback.
   - **Depth 1 (Command-Aware Snapshots)**: Recognizes subcommands (`switch`, `checkout`, `fetch`, `add`, `commit`, `merge`, `pull`, `push`) to compare optional read-only before/after snapshots (`RepoSnap`, OID movement, distinguishing branch switch from `checkout -- <path>` file restore). Snapshot errors never re-run write commands or fabricate success.
   - **Depth 2 (Flag-Aware Structured Presentation)**: Recognizes safe prefix flags (e.g., bare `mogit status` renders the multi-repo Top Board, filters `.mogit/` runtime paths from its summary only, and surfaces paused `deploy` hints; explicit flags like `status -sb` or `status -z` fall back to exact Git output).
   - **Piped `stdin`**: When `!stdin.is_terminal()` and the Git command reads `stdin` (`-` or `--stdin`), forwards raw bytes for `selected.len() == 1` and rejects `selected.len() > 1` with exit `4`.

### 4.3 `deploy` Release Engine (`ops/deploy/`), `DeployExecutionMode`, `--local-only`, `--prepare` & Checkpoints

Uniform algorithm across all routes and branches (zero `if prod` special-casing), configured via `DeployOptions` and algebraic `DeployExecutionMode::{DryRun, LocalOnly, Prepare, Direct { auto_confirm_push }}`:

1. **Scope, Lock & Preconditions (`deploy/plan.rs`)**:
   - Filter repos in deterministic `(effective_push_tier, config_order)` order.
   - Except in `DeployExecutionMode::DryRun`, acquire `.mogit/lock` and verify no unfinished `resumable = true` checkpoint blocks a new run (else exit `5`, `WorkspaceLocked` / `RunPaused`).
   - Open all selected repos, reject active `InProgressOp` (exit `3`), and snapshot `initial_branch` and `worktree_dirty`.
2. **Concurrent Fetch, Target Sync & Read-Only Preview (`deploy/plan.rs`)**:
   - Run `fetch_remote(remote, true)` unless `--no-fetch` (in `DryRun`, fetch into isolated `DryRunOdb` without mutating real refs).
   - Resolve `source` (selecting newer of local vs `<remote>/<from>`, blocking exit `3` if diverged; applying `missing_branch = skip|fail`, blocking exit `3` if missing across all selected repos) and sync local `target` against `<remote>/<target>` (blocking exit `3` on `TargetDivergedFromRemote`).
   - Compute `compare_refs` + `preview_merge`: `Skip(AlreadyMerged)`, `Block(UnrelatedHistories)`, `no_tree_change` policy, `MergeNoWorktree` (when `no_worktree_merge && current_branch != Some(target)`), `MergeWorktree`, or `ConflictPredicted { files }`.
3. **Execution Mode Semantics & Stop Points (`deploy/{execute, prepare, push_tier, worktree, finalize}.rs`)**:
   - **`DeployExecutionMode::DryRun` (`--dry-run`)**: Never mutates refs/worktrees and **never** writes or overwrites `.mogit/runs/*.json` or `latest.json` (even on predicted conflict exit `2` or blocker exit `3`). Simulates multi-step `--flow` virtually.
   - **Blocker / Conflict Gate**: Any `Blocked` repo exits `3` with zero mutations. Any `ConflictPredicted` repo exits `2` with zero mutations unless interactive confirmation or `--materialize-conflicts` is given—in which case **only conflicted repos** (after verifying clean worktrees) persist a checkpoint carrying the effective `restore_policy` (`opts.restore.unwrap_or(policies.restore)`) and switch to `target` into `MERGE_HEAD` (`PausedForIntervention`, exit `2`), leaving clean repos untouched.
   - **`DeployExecutionMode::LocalOnly` (`--local-only`)**: Executes dual-track merges (`merge_no_worktree` + `merge_worktree`), restores any switched worktrees per effective `restore_policy`, verifies two-parent & containment invariants, persists a completed non-resumable report (`push_intent = false`, `resumable = false`), and exits `0`. If paused on materialized conflict, `deploy --resume` inherits `local_only` and finishes locally without pushing.
   - **`DeployExecutionMode::Prepare` (`--prepare`, Two-Step External Verification)**:
     - Completes the merge phase, freezes this step's push candidate set, verified target commit OIDs (`validated_push_oid` / `new_target_oid` stored as `Option<mogit_git::Oid>`), and credential-redacted 128-bit remote push target identity (`push_target_id` via `remote_url::compute_push_target_id`), and restores switched worktrees.
     - If the candidate push set is empty, completes immediately (`resumable = false`, exit `0`) without expanding scope.
     - Otherwise persists checkpoint with `prepare_mode = true`, `awaiting_external_check = true`, `checkpoint.resumable = true` and exits `0` before pushing.
     - **Conflict-to-Prepare Barrier**: If `deploy --prepare` paused on a materialized merge conflict (`awaiting_external_check = false`, exit `2`), the first `deploy --resume` (even under `-y` or `--json`) advances **only** to merge completion and stops at `awaiting_external_check = true` (`resumable = true`, exit `0`)—never bypassing external inspection.
     - **Pre-Push Approval Re-Verification**: When `deploy --resume` runs on an `awaiting_external_check = true` checkpoint, `mogit` re-verifies each candidate repo's `push_target_id`, target ref, that local `target` still equals `validated_push_oid` (no amend or extra commits), and that the remote target (`PreparedRemoteState`) has not advanced/diverged requiring rebase. Any drift invalidates approval and stops (`Blocked` exit `3` / `Failed` exit `1`) without rebasing or pushing unapproved commits. In multi-step `--flow --prepare`, each step pauses independently.
   - **`DeployExecutionMode::Direct { auto_confirm_push }` & Ordered Tier Push**:
     - Candidate set holds strictly repos from **this run** where `action == Merged` OR (`action == Skipped(AlreadyMerged)` and local `target` is ahead of `<remote>/<target>` or already synchronized with a configured remote under `push_noop = "always"`). An explicit no-op push pins the synchronized target OID and follows the same prepare, approval, tier delay and failure barriers as a changed target. It does not create an empty commit. Repos skipped for `MissingSourceBranch` with unrelated unpushed drafts on `target` are excluded; remote-less repositories consistently record `PushStatus::SkippedNoRemote` across both `auto_confirm_push: true` (`-y` / machine mode) and interactive `Yes` confirmation.
     - Prompts for pre-push confirmation in interactive TTY (auto-confirmed when `auto_confirm_push` is `true`).
     - Pushes in ascending `push_tier` order (bounded concurrency within tier, `tier_delay_secs` between tiers, lower-tier failure halts higher tiers). On `NonFastForward` (non-`--prepare` runs) with `rejected_push == RebaseMergesOnce` and no locally rewritten remote history, performs one `rebase --rebase-merges`, verifies parents, and retries push once (pausing exit `2` on rebase conflict).
     - Restores switched worktrees, verifies invariants, writes `.mogit/runs/<run_id>.json`, `latest.json`, and `history.jsonl`, releases `.mogit/lock`, and exits `0`.
4. **`deploy --resume` & `deploy --abort` (`deploy/{ownership, resume, abort}.rs`)**:
   - Shared ownership-verified (`MERGE_HEAD`, `rebase-merge`/`rebase-apply`, reflog author, `.gitattributes`-aware conflict-marker scan) recovery of `.mogit/runs/<run_id>.json` (default `latest.json`; malformed state files surface `CoreError::StateParse`), retaining 100% on-disk JSON wire compatibility for existing `"merge"`, `"push"`, and `"deploy"` checkpoints and workspace directory copies.
   - `deploy --abort` verifies remote publication live (`ls-remote`) and **never** hard-resets or force-pushes already-published commits, unreachable remotes, or extra user commits added outside the run (`aborted_skipped_already_pushed` / `already_pushed_cannot_auto_rollback`).

---

## 5. L3 Specification: `mogit-cli` & `mogit-tui`

### 5.1 CLI Command Surface

```text
mogit [GLOBAL_OPTIONS...] [--] <COMMAND> [ARGS...]
```

**Global Prefix Options** (must precede `<COMMAND>`):
`-C/--cwd <PATH>`, `--profile <NAME>`, `--repos <LIST>`, `--exclude <LIST>`, `--json`, `--jsonl`, `--non-interactive`, `--dry-run`, `-y/--yes`, `-v/--verbose`, `-h/--help`, `-V/--version`.

**Built-in Commands** (`BuiltinCommand` in `args.rs`, rendered under `Built-in Commands:` in `mogit --help`):
- `mogit deploy [--from <REF> --to <REF> | --flow <NAME>] [--no-fetch] [--materialize-conflicts] [--restore original|source|none] [--missing-branch skip|fail] [--local-only | --prepare | --resume | --abort] [--run-id <ID>]`
- `mogit setup [--scan]`
- `mogit rename [--from-prefix <P>] [--to-prefix <R>] [--branches <LIST>] [--delete-remote]`
- `mogit exec [--timeout <SECS>] [--shell] -- <CMD> [ARGS...]`

**Universal Git Passthrough**:
- `mogit [GLOBAL_OPTIONS...] [--] <GIT_COMMAND_OR_ALIAS_OR_GIT_FLAG> [GIT_ARGS...]`

### 5.2 Mode Auto-Detection, Raw Byte Streams & Unified Paging

Machine mode activates when: `args.json || args.jsonl || args.non_interactive || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() || std::env::var_os("CI").is_some()`.
- **Human mode**: Wires `mogit-tui` (`DualZoneEventSink`, `InquireProvider`, `UnifiedPager`, and `format_error_line` error rendering — zero `color-eyre` in `mogit-cli`; workspace config is loaded once inside `mogit-core` while `DualZoneEventSink` expands column width dynamically on `WorkspaceReady`). Note that piping `stdout` alone (e.g., `mogit log -10 | cat`) disables output paging/ANSI without bypassing interactive confirmation prompts when `stdin` and `stderr` are TTYs.
- **Machine mode**: Writes only valid JSON (`--json`/`--jsonl` via `envelope.rs`, propagating non-`BrokenPipe` `stdout` write errors such as `ENOSPC`/`EIO`) or zero-ANSI plain text (`--non-interactive`) to `stdout`.
- **Single-Repo Lossless `-z` / Binary Output**: When `selected.len() == 1` in plain/human stdout mode and the command emits NUL-delimited (`-z`/`--null`) or binary data (e.g., `cat-file blob`), `mogit` writes `stdout_bytes` directly to `stdout` with zero headers, zero ANSI, zero added newline, and zero lossy UTF-8 conversion. In `--json`/`--jsonl` (or multi-repo raw binary), invalid UTF-8 bytes return an explicit error rather than silent `U+FFFD` replacement (valid UTF-8 containing `\0` serializes losslessly as `\u0000`).
- **`log` & Long-Output Commands** (`log`, `diff`, `show`, `reflog`, `shortlog`, `blame`, `grep`):
  - Passes `GIT_PAGER=cat` to child Git processes (executed via `mogit-git`'s safe streaming process-group runner).
  - Bare `mogit log` across `> 1` repos in an interactive TTY offers a repository selector (`All repositories` or `<repo> (<branch>)`) via the injected `&dyn InteractionProvider`; single-repo `mogit --repos <r> log` uses native Git paging directly.
  - Multi-repo long output in a TTY streams sequentially grouped by repo through at most **one** unified pager (`mogit-tui::pager::UnifiedPager`, `$PAGER` or `less -FRX`), stopping remaining repos and reaping child processes immediately on `q` / `BrokenPipe`.
  - Piped `stdout` (`mogit log -10 | cat`) streams sequential grouped plain text with clean `BrokenPipe` exit; `--json`/`--jsonl` captures per-repo `raw_outputs` without selectors or pagers.

### 5.3 Exit Code Contract

| Code | `mogit` Built-in Commands (`deploy`, `setup`, `rename`) | Generic Git Passthrough & `exec` |
| :---: | :--- | :--- |
| `0` | Succeeded, clean `--dry-run` plan, or `deploy --prepare` checkpoint frozen | All selected repositories exited with `0` |
| `1` | Unrecoverable execution error (Git/IO/network/timeout/config failure) | One or more selected repositories exited non-zero or failed to spawn/complete (exact per-repo exit codes preserved in `repos[*].raw_outputs`) |
| `2` | `deploy` recoverable pause (predicted or materialized merge/rebase conflict) | *(Not emitted as a `mogit` pause code; raw Git exit `2` maps to overall `1` with raw `exit_code: 2` in `raw_outputs`)* |
| `3` | Zero-mutation preflight/policy block (dirty worktree, diverged ref, unrelated history, protected branch, invalidated `--prepare` approval) | *(Not emitted by passthrough)* |
| `4` | Invalid/missing prefix or built-in command arguments, or missing non-interactive required input | Invalid `mogit` global prefix, invalid repo filter, prefix `--dry-run` rejection, multi-repo `stdin`, or multi-repo `init`/`clone`/`config --global` guard |
| `5` | `.mogit/lock` contention or active paused `deploy` checkpoint requiring `deploy --resume` / `deploy --abort` | Active `.mogit/lock` held by another running `mogit` write process (paused `deploy` checkpoints do **not** block Git passthrough) |
| `130` | Interrupted by `SIGINT` / `SIGTERM` | Interrupted by `SIGINT` / `SIGTERM` |

### 5.4 Unified JSON Envelope (`schema_version = 1`) & NDJSON (`--jsonl`)

`--json` emits a single `JsonEnvelope` object; `--jsonl` streams one compact JSON object per line (`repo_finished`, `warning`, `run_finished`). Multi-step `deploy --flow` runs emit a `run_finished` event per executed/paused step in `--jsonl` (while `--json` outputs the final executed or stopped step's envelope).

```json
{
  "schema_version": 1,
  "command": "deploy",
  "run_id": "20261215-151500-9f2a",
  "status": "succeeded",
  "exit_code": 0,
  "workspace": {
    "root": "/abs/path/to/workspace",
    "config_source": ".mogit/config.toml",
    "profile": "default"
  },
  "summary": { "total": 2, "succeeded": 1, "skipped": 1, "conflicted": 0, "failed": 0 },
  "repos": [
    {
      "name": "core",
      "path": "/abs/path/to/workspace/core",
      "included": true,
      "push_tier": 0,
      "before": { "branch": "feature/x", "oid": "1111...", "dirty": true, "detached": false, "upstream": "origin/feature/x", "ahead": 0, "behind": 0, "in_progress": null, "dirty_files": ["src/wip.rs"] },
      "after":  { "branch": "feature/x", "oid": "1111...", "dirty": true, "detached": false, "upstream": "origin/feature/x", "ahead": 0, "behind": 0, "in_progress": null, "dirty_files": ["src/wip.rs"] },
      "merge_mode": "no_worktree",
      "action": "merged",
      "push_status": "not_requested",
      "prev_target_oid": "aaaa...",
      "new_target_oid": "bbbb...",
      "merge_parents_count": 2,
      "diff_stat": { "files": 2, "insertions": 42, "deletions": 7 },
      "changed_files": ["src/a.rs", "src/b.rs"],
      "conflict_files": [],
      "compare": null,
      "detail": null,
      "issues": [],
      "raw_outputs": []
    }
  ],
  "issues": [],
  "checkpoint": { "path": ".mogit/runs/20261215-151500-9f2a.json", "resumable": true }
}
```

*(Note on `command`: `mogit deploy`—including `--local-only` and `--prepare`—emits `"command": "deploy"`; `mogit deploy --resume` emits `"command": "resume"`—or `"deploy"` if it advances directly into a subsequent `--flow` step; `mogit deploy --abort` emits `"command": "abort"`.)*

For generic Git passthrough (e.g., `mogit --repos core,api --json log -n 1 --oneline` or `mogit --repos core --json probe`) and `exec`, each `RepoReport` populates `raw_outputs`:

```json
{
  "label": "probe",
  "command": "git probe",
  "exit_code": 0,
  "stdout": "/abs/path/to/workspace/core\n",
  "stderr": ""
}
```

Pre-execution `CoreError` / CLI prefix errors under `--json` or `--jsonl` emit the exact same `JsonEnvelope` schema with `"status": "failed"`, `"repos": []`, and populated `"issues"`.

### 5.5 `mogit-tui` Specification: Main-Screen Two-Zone Output

> **Core Principle**: Never dump heavy box-drawing tables (`comfy-table`, rounded borders, multi-card panels) into terminal scrollback, and never switch to Alternate Screen.

- **Top Repo Board (`sink/tty.rs` & `format/board.rs`, TTY human mode for short concurrent tasks & `deploy`)**: Fixed 1 physical row per selected repo + `────` divider, CJK display-width clamped (`clamp_single_line`) to terminal columns/rows so soft-wrapping never shifts cursor rows. Spinner wakeups use `Condvar::wait_timeout` (`stop_spinner`) so short commands exit with zero polling lag, and board presentation consumes typed `CoreEvent` / display metadata without fragile English substring scraping.
- **Bottom Rolling Log, Unified Pager & Prompt Zone (`format/{details, summary}.rs`, `pager.rs`, `prompt.rs`)**: Surfaces interactive `inquire` pickers (displaying `[coverage/total]` and prioritizing `protected` + MRU `state.used_branches`, highlighting `last_source` / `last_target` in `deploy`), `UnifiedPager` grouped streaming for multi-repo long output, operator-clickable conflict file paths, raw Git diagnostics, and copy-pasteable recovery hints (`mogit deploy --resume --run-id <id>` / `mogit deploy --abort --run-id <id>`).
- **Non-TTY & `--non-interactive` fallback (`sink/plain.rs` & `format/ansi.rs`)**: Disables cursor redraws and strips all ANSI escape sequences via the single unified `strip_ansi` fast-path (shared with `mogit-cli/src/envelope.rs`), emitting clean deterministic plain-text lines.
