# `mgit` Technical Architecture Specification

> Self-contained engineering specification for implementing `mgit`. All crate boundaries, error contracts, Git plumbing mappings, config migration rules, merge algorithms, CLI/JSON protocols, and TUI rendering rules below are normative.

---

## 1. Workspace Layout & Dependency Boundaries

Rust edition `2024`, Cargo `resolver = "3"`.

```text
mgit/
├── Cargo.toml                   # Workspace root + thin `mgit` binary package (`cargo install --path .`)
├── src/main.rs                  # Thin entrypoint delegating directly to `mgit_cli::run()`
├── AGENTS.md                    # Per-turn agent conventions & hard red lines
├── docs/
│   ├── guide.md                 # Human-oriented evolution & UX guide
│   └── spec/
│       ├── architecture.md      # This file: normative technical spec
│       ├── milestones.md        # M0–M5 slices, mock-repo harness & 15 acceptance scenarios
│       └── progress.md          # Living handoff state log
└── crates/
    ├── git-wrapper/             # L1: Pure single-repo Git CLI wrapper (lib)
    ├── mgit-core/               # L2: Multi-repo domain, config migration, execution engine (lib)
    ├── mgit-tui/                # L3a: Gradle-style inline dual-zone terminal UI adapter (lib)
    ├── mgit-cli/                # L3b: CLI parser, mode detection, JSON envelope, exit codes (lib)
    └── mock-repo/               # Dev: Real Git multi-repo/remote/worktree test harness (lib)
```

### Dependency Allow / Deny Matrix

| Crate | Allowed Internal Deps | Allowed Key External Deps | Strictly Forbidden |
| :--- | :--- | :--- | :--- |
| `git-wrapper` | *(none)* | `thiserror`, `serde` *(optional)* | `color-eyre`, `eyre`, `anyhow`, `clap`, `inquire`, `indicatif`, `console`, `owo-colors`, `comfy-table`, `tokio` |
| `mgit-core` | `git-wrapper` | `thiserror`, `serde`, `serde_json`, `toml`, `fs2` *(or lockfile)* | `color-eyre`, `eyre`, `anyhow`, `clap`, `inquire`, `indicatif`, `console`, `owo-colors`, `comfy-table`, `tokio` |
| `mgit-tui` | `mgit-core`, `git-wrapper` | `thiserror`, `inquire`, `indicatif`, `console` | `color-eyre`, `eyre`, `anyhow`, `clap`, `owo-colors`, `comfy-table` |
| `mgit-cli` | `mgit-core`, `mgit-tui`, `git-wrapper` | `clap` *(features=["derive"])*, `color-eyre`, `serde_json` | `clap_derive`, `owo-colors`, `comfy-table`, `ring-buffer` |
| `mgit` (root bin) | `mgit-cli` | *(none beyond thin forwarding)* | Direct business logic |
| `mock-repo` | `git-wrapper` *(optional)* | `thiserror`, `tempfile` | Production dependency by any non-test target |

**Concurrency**: Bounded thread pool via `std::thread::scope` (`policies.concurrency`, default `4`). No `tokio`.

---

## 2. Feature Disposition Contract

| Capability | Disposition | Normative Contract |
| :--- | :--- | :--- |
| `squash` | **REMOVE** | Delete subcommand, module logic, and patch generation. |
| `deploy --prod` special-casing | **REMOVE** | Delete all `if prod` branches in merge checks and branch restore. Uniform `RefRelation` + universal state conservation + data-only `[flows]`. |
| `ring-buffer` crate | **REMOVE** | Remove from workspace; replace with ~15-line ordered `RecentList<T>` inside `mgit-core`. |
| `merge` & `deploy` | **KEEP CONTRACT / CLEAN SPLIT** | Dual-track merge: read-only `compare_refs` + `preview_merge` → zero-checkout object-DB merge for clean `HEAD != target` repos; worktree `git merge` only for `HEAD == target` or explicit conflict materialization (preserving JB IDEA 3-way conflict UX). `mgit merge` is strictly local-only (never pushes); `mgit deploy` merges and pushes merged/ahead repos in ascending `push_tier` order (interactive TTY prompts before push; `-y` / non-interactive auto-pushes). Both support `--from`, `--to`, `--flow`, `--no-fetch`, `--dry-run`, `--yes`, `--restore`, `--materialize-conflicts`, `--missing-branch`, `--json`. Universal state conservation restores any switched repo to its pre-run branch on success. |
| `fetch` | **KEEP CONTRACT / UPGRADE ENGINE** | Concurrent `git fetch --prune <remote>`. Never mutates `workspace.protected`. Optional `--ff-only` updates non-checked-out local tracking branches via CAS `update-ref` (and current branch via `merge --ff-only`). No `b:b` refspec. |
| `checkout` (alias `switch`) | **KEEP CONTRACT / DECOUPLE** | Explicit branch arg, `--repos`/`--exclude`/`--profile`, `--missing-branch=skip\|fail`, `--json`. Interactive picker annotates coverage `[n/total]`. |
| `rename` | **KEEP CONTRACT / DECOUPLE** | Explicit `--branches`, `--from-prefix`, `--to-prefix`, `--delete-remote`, `--dry-run`, `--yes`, `--json`. Common prefix computed on UTF-8 char boundaries (`chars()`). Enforces `protected` guardrail. |
| `manual` (alias `exec`) | **KEEP CONTRACT / DECOUPLE** | Runs command across selected repos via explicit argv (`-- <cmd> [args...]`) or `--shell`. Preserves deterministic repo order and captures per-repo exit code, stdout, stderr. |
| `init` | **KEEP CONTRACT / DECOUPLE** | Generates `.mgit/config.toml` (V5, relative paths, no `project_dir`). Supports `--scan`/`--yes` non-interactive mode and interactive wizard via `mgit-tui`. |
| `status` | **NEW** | Concurrent read-only snapshot: HEAD/branch/detached, dirty files, `InProgressOp`, upstream ahead/behind, optional `--compare <ref>` (`RefRelation` + `MergePreview`). |
| `commit` | **NEW** | Multi-repo selective staging & commit accepting explicit file map (`--files-json` / `--files-file`). Runs `git diff --check` & `git diff --cached --check`, skips clean repos, refuses blind `git add -A` and empty commits. |
| `push` | **NEW** | Standalone multi-repo push honoring `push_tier` ordering, `only_if_ahead` default, `--set-upstream`, `--dry-run`, and `rebase_merges_once` policy on non-ff rejection. |
| `resume` / `abort` | **NEW** | Resumes or safely aborts a persisted checkpoint run (`.mgit/runs/<run_id>.json`). `abort` never resets or force-pushes already-pushed refs. |
| `config migrate` | **NEW** | Previews or atomically writes `.mgit/config.toml` from legacy root `config.toml` (backing up legacy file to `config.toml.bak`). |

---

## 3. L1 Specification: `git-wrapper` Crate

### 3.1 Runner Abstraction & Non-Interactive Isolation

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
}

pub trait GitRunner: Send + Sync {
    fn run(&self, invocation: &GitInvocation) -> Result<GitOutput, GitError>;
}
```

**Mandatory `ProcessGitRunner` isolation in `ExecutionMode::Captured`**:
- `stdin`: `Stdio::null()` when `invocation.stdin.is_none()`, or piped, written, and immediately closed when `Some(bytes)`.
- Forced environment variables (unless explicitly overridden by `invocation.envs`):
  - `GIT_TERMINAL_PROMPT=0`
  - `GIT_ASKPASS=` (empty)
  - `SSH_ASKPASS=` (empty)
  - `SSH_ASKPASS_REQUIRE=never`
  - `GCM_INTERACTIVE=never`
  - `GIT_PAGER=cat`
  - `LC_ALL=C`
  - `LANGUAGE=C`
  - `GIT_EDITOR=true`
  - `VISUAL=true`
  - `EDITOR=true`
  - When `GIT_SSH_COMMAND` is not set in host env, set `GIT_SSH_COMMAND=ssh -o BatchMode=yes`.
- Default timeouts: `60s` local, `120s` network (`fetch`, `pull`, `push`). On timeout: `child.kill()`, drain pipes with bounded post-exit wait, return `GitError::Timeout`. On `SIGINT`/`SIGTERM`: keep `git` in the terminal foreground process group (no `process_group(0)`), forward the signal (`SIGINT`/`SIGTERM`, never `SIGKILL`) to the active `git` child, block until `git` exits on its own, stop subsequent repos/tiers/steps, and exit `130`.
- Expose `FakeGitRunner` under `#[cfg(any(test, feature = "test-utils"))]` for zero-disk unit tests.

### 3.2 `GitCmd`, `Oid`, `GitRepo<R>`, and `GitError`
- **`GitCmd`**: Compile-time typed argv builder (`.flag()`, `.arg()`, `.option()`, `.pathspec()` auto-inserting `--`). Eliminate runtime `${placeholder}` template parsing.
- **`Oid(String)`**: Validated 40-char SHA-1 (or 64-char SHA-256) lowercase hex newtype with `.short()` (8 chars).
- **`GitRepo<R: GitRunner = ProcessGitRunner>`**: `GitRepo::open(path, runner)` resolves `--show-toplevel`, `--git-dir`, and `--git-common-dir` via `git rev-parse`, natively supporting linked worktrees (where `.git` is a file). No multi-repo sorting helpers belong in `git-wrapper`.
- **Minimum Git version**: `check_git_version(runner)` requires `git >= 2.38.0`; else returns `GitError::UnsupportedGitVersion`.

```rust
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git version {found} is below minimum required {required}")]
    UnsupportedGitVersion { found: String, required: String },
    #[error("not a git repository: {0}")]
    NotAGitRepo(PathBuf),
    #[error("failed to spawn git command `{cmd}`: {source}")]
    SpawnFailed { cmd: String, #[source] source: std::io::Error },
    #[error("git command timed out after {timeout_ms}ms: `{cmd}`")]
    Timeout { cmd: String, timeout_ms: u64 },
    #[error("authentication failed for `{cmd}`")]
    AuthFailed { cmd: String, stderr: String },
    #[error("network error for `{cmd}`")]
    NetworkError { cmd: String, stderr: String },
    #[error("ref not found `{reference}` in {repo}")]
    RefNotFound { repo: PathBuf, reference: String },
    #[error("repository {repo} is in detached HEAD state")]
    DetachedHead { repo: PathBuf },
    #[error("working tree is dirty in {repo}")]
    DirtyWorktree { repo: PathBuf, files: Vec<String> },
    #[error("target branch `{branch}` is currently checked out in {repo}")]
    TargetBranchCheckedOut { repo: PathBuf, branch: String },
    #[error("merge conflict in {repo}")]
    MergeConflict { repo: PathBuf, files: Vec<String> },
    #[error("rebase conflict in {repo}")]
    RebaseConflict { repo: PathBuf, files: Vec<String> },
    #[error("non-fast-forward update rejected for `{branch}` on `{remote}`")]
    NonFastForward { repo: PathBuf, remote: String, branch: String },
    #[error("CAS ref update conflict for `{reference}` in {repo}")]
    RefUpdateConflict { repo: PathBuf, reference: String, stderr: String },
    #[error("git command `{cmd}` failed (exit {exit_code:?})")]
    CommandFailed { cmd: String, exit_code: Option<i32>, stdout: String, stderr: String },
    #[error("failed to parse git output ({what}): {detail}")]
    ParseError { what: &'static str, detail: String },
}
```

### 3.3 Exact Single-Repo Primitives & Parsing Rules

1. **`status(&self) -> Result<WorktreeStatus, GitError>`**
   - Command: `git status --porcelain=v2 --branch -z`
   - Parse NUL-separated headers (`# branch.oid`, `# branch.head`, `# branch.upstream`, `# branch.ab`) and entries (`1` ordinary, `2` rename/copy consuming extra NUL original path, `u` unmerged, `?` untracked).
   - Detect `in_progress: Option<InProgressOp>` from `self.git_dir` marker files: `rebase-merge`/`rebase-apply` (`Rebasing`, intentionally ignoring stale `REBASE_HEAD` files), `MERGE_HEAD` (`Merging`), `CHERRY_PICK_HEAD` (`CherryPicking`), `REVERT_HEAD` (`Reverting`), `BISECT_LOG` (`Bisecting`).

2. **`compare_refs(&self, source: &str, target: &str) -> Result<RefRelation, GitError>`**
   - Step 1: `git rev-parse --verify <source>^{commit}` and `<target>^{commit}` (missing -> `GitError::RefNotFound`).
   - Step 2: If `source_oid == target_oid` -> `RefRelation::Same { oid }`.
   - Step 3: `git merge-base --all <source_oid> <target_oid>`:
     - Exit `0`: parse all lines into `merge_bases: Vec<Oid>`.
     - Exit `1`: return `RefRelation::Unrelated { source_oid, target_oid }` *(valid graph outcome, not an error)*.
     - Other exit: `GitError::CommandFailed`.
   - Step 4: `git rev-list --left-right --count <source_oid>...<target_oid>` *(triple-dot natively handles criss-cross multiple merge bases)* -> parse `<source_ahead>\t<target_ahead>`:
     - `source_ahead == 0` -> `RefRelation::AlreadyMerged { behind: target_ahead, merge_bases }`
     - `target_ahead == 0` -> `RefRelation::FastForwardable { ahead: source_ahead }`
     - Both `> 0` -> `RefRelation::Diverged { ahead: source_ahead, behind: target_ahead, merge_bases }`

3. **`preview_merge(&self, target: &str, source: &str) -> Result<MergePreview, GitError>`**
   - Step 1: `git rev-parse --verify <target>^{tree}` -> `target_tree_oid`.
   - Step 2: `git merge-tree --write-tree --name-only -z <target> <source>`:
     - Exit `0`: first NUL token is `merged_tree_oid`. If `merged_tree_oid == target_tree_oid` -> `MergePreview::CleanNoTreeChange { tree_oid }`, else `MergePreview::Clean { tree_oid }`.
     - Exit `1`: first NUL token is `tree_oid`; following non-empty path tokens before the message section are deduplicated & sorted into `MergePreview::Conflict { files }`.
     - Other exit -> `GitError::CommandFailed`.

4. **`merge_no_worktree(&self, opts: NoWorktreeMergeOpts) -> Result<MergeCommitOutcome, GitError>`**
   - **Hard Guard**: Run `git symbolic-ref -q HEAD`. If equal to `refs/heads/<opts.target_branch>`, return `Err(GitError::TargetBranchCheckedOut { ... })`.
   - Step 1: `git merge-tree --write-tree --no-messages <target_oid> <source_oid>` (exit `1` -> query conflict files via `--name-only -z` and return `GitError::MergeConflict`).
   - Step 2: `git commit-tree <tree_oid> -p <target_oid> -p <source_oid> [-S if opts.sign] -F -` with `stdin = opts.message.as_bytes()` -> `commit_oid`.
   - Step 3: `git update-ref -m "mgit: merge <source> into <target>" refs/heads/<target_branch> <commit_oid> <target_oid>` (CAS old_oid; failure -> `GitError::RefUpdateConflict`).
   - Step 4: `git diff --numstat -z <target_oid> <commit_oid>` -> `DiffStat` + `changed_files`.

5. **Worktree & Sync Primitives**:
   - `merge_worktree(source, MergeOpts { no_ff, no_commit, edit, message })`, `merge_continue(edit)`, `merge_abort()`.
   - `commit_parents(oid)`: `git rev-list --parents -n 1 <oid>` -> `Vec<Oid>` (tokens after commit OID).
   - `fetch_remote(remote, prune)`: `git fetch [--prune] <remote>`.
   - `fast_forward_local_branch(branch, target_oid, current_branch)`: if `current_branch == Some(branch)` -> `git merge --ff-only <target_oid>`; else verify ancestor then CAS `git update-ref refs/heads/<branch> <target_oid> <local_oid>`.
   - `rebase(onto, rebase_merges: bool)`, `rebase_continue()`, `rebase_abort()`.
   - `switch(branch)`, `stage_paths(paths)` (`git add -- <paths...>`), `diff_check(cached)` (`git diff [--cached] --check`), `commit(message)` (`git commit -F -`).
   - `diff_name_status(range)` (`-z`), `diff_numstat(range)` (`-z`).
   - `push(PushOpts { remote, refspec, set_upstream, dry_run, force_with_lease })` (maps remote `[rejected]` / `non-fast-forward` to `GitError::NonFastForward`).
   - `list_local_branches()` (`git for-each-ref --format="%(refname:short)" refs/heads`), `rename_branch(old, new)` (`git branch -m`), `delete_remote_branch(remote, branch)` (`git push <remote> --delete <branch>`).

---

## 4. L2 Specification: `mgit-core` Crate

### 4.1 Single Config File (`.mgit/config.toml`, V5) & Workspace Metadata

All `mgit` metadata lives under `<workspace_root>/.mgit/`:
- `.mgit/config.toml` — single configuration file (contains both static topology and `[state]` section; **no separate state file**).
- `.mgit/runs/<run_id>.json` & `.mgit/runs/latest.json` — persisted run checkpoints & reports.
- `.mgit/lock` — exclusive workspace lockfile.
- `.mgit/history.jsonl` — append-only run audit summary.

**Config Discovery Order** (walking upward from `--cwd` or current dir):
1. `.mgit/config.toml`
2. Legacy root `config.toml` — **only claim** when parsed TOML matches mgit signature keys (`modules` array, and either `version` in `V0..=V4` or `main_branch`/`main`).
- Workspace root is always derived from the config location (`parent(parent(".mgit/config.toml"))` or `parent("config.toml")`). No absolute `project_dir` field is stored in V5.

**`.mgit/config.toml` (version = 5) Schema** — *zero business fields*:
```toml
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod", "test", "uat"]

[policies]
missing_branch = "skip"              # "skip" | "fail"
dirty_worktree = "fail"              # "fail" | "stash" (checked only when worktree checkout is needed)
merge_strategy = "no_ff"             # "no_ff" | "ff" | "ff_only"
no_worktree_merge = true             # true = prefer object-DB merge when HEAD != target & clean
no_tree_change = "warn_skip"         # "warn_skip" | "merge" | "fail"
push_noop = "only_if_ahead"          # "only_if_ahead" | "always"
rejected_push = "rebase_merges_once" # "fail" | "rebase_merges_once"
merge_editor = "none"                # "none" | "interactive"
restore = "original"                 # "original" | "source" | "none"
concurrency = 4

[[repos]]
name = "core"
path = "core"                        # relative to workspace root; "." allowed for single-repo
tags = ["default"]
push_tier = 0                        # optional; lower tiers push first
depends_on = []                      # optional; derives push_tier > max(dep tier)
default_branch = "master"            # optional per-repo override
remote = "origin"                    # optional per-repo override

[profiles.default]
include_tags = ["default"]

# Optional pure-data named routes (no special-casing in code)
[flows.prod]
steps = [
  { from = "master", to = "prod" }
]

[state]
used_branches = ["feature/foo"]      # bounded ordered MRU, max 30 entries
last_source = "feature/foo"
last_target = "test"
last_profile = "default"
```

### 4.2 Pure Functional Config Migration (V0..V4 → V5)

`load_workspace_config(start_dir: &Path) -> Result<LoadedConfig, CoreError>`:
- Parse raw TOML into `toml::Table` first to inspect `version`:
  - Missing `version` -> deserialize as `ConfigV0`.
  - `"V0" | "V1" | "V2" | "V3" | "V4"` -> deserialize legacy version structs.
  - `5` -> deserialize `ConfigV5`.
- Execute a **pure, side-effect-free** chain `V0 -> V1 -> V2 -> V3 -> V4 -> V5`:
  - **NEVER** prompt via `inquire`, **NEVER** call `current_dir()`, **NEVER** index `modules[0]` without bounds check, **NEVER** invoke `git`, **NEVER** write to disk during load.
  - Mappings:
    - `project_dir` (V1–V4): ignored (root derived from file location).
    - `modules`: each path `p` -> `RepoConfig { name: derive_name(p), path: p, tags: ["default"], .. }`.
    - `main_branch` / `main` -> `workspace.main`.
    - `prod_branch` / `prod`: if non-empty and `!= main`, synthesize data-only `[flows.prod] steps = [{ from = main, to = prod }]`.
    - `need_fetch_branches` / `protected_branches` / `protected` -> `workspace.protected`.
    - `used_branches`, `last_feature`, `last_target` -> `state` (`RecentList` deduplicated in true MRU order, cap 30).
- **Write Rules**:
  - Read-only commands (`status`, `--dry-run`, `config migrate` without `--write`) **NEVER** write config to disk.
  - State updates (e.g. recording `used_branches` / `last_source` after interactive `switch`/`deploy`) only persist when config is already `.mgit/config.toml` (V5) and use atomic write (`<path>.tmp.<pid>` + `sync_all()` + `rename()`). Never call `std::mem::take(self)` before saving.
  - Legacy root `config.toml` is **never** modified implicitly; only `mgit config migrate --write` creates `.mgit/config.toml` and backs up root `config.toml` to `config.toml.bak`.

### 4.3 Dual-Track Merge Algorithm, State Conservation & Checkpoints

Uniform algorithm for `deploy` / `merge` across all routes and branches (zero `if prod` logic):

1. **Scope & Preconditions**:
   - Filter repos via `--profile`, `--repos`, `--exclude` in deterministic topological `push_tier` order.
   - Acquire `.mgit/lock` (conflict or active unfinished run -> `CoreError::WorkspaceLocked`, exit `5`).
   - Open all selected repos; reject if any selected repo has an active `InProgressOp`.
   - Capture each repo's `initial_branch` (or detached OID) and `worktree_dirty` snapshot.
2. **Concurrent Fetch & Target Ref Sync** (`std::thread::scope`, bounded by `policies.concurrency`):
   - Run `fetch_remote(remote, true)` unless `--no-fetch`.
   - Check `source_ref` existence: if missing -> apply `policies.missing_branch` (`skip` -> `Skipped(MissingSourceBranch)`, `fail` -> `Blocked`).
   - Compare local `target` vs `<remote>/<target>`:
     - Missing local `target` with remote present -> initialize local `target` at remote OID.
     - Local `target` strictly behind remote -> `fast_forward_local_branch`.
     - Local `target` diverged from remote -> `Blocked(TargetDivergedFromRemote)`.
3. **Concurrent Read-Only Graph & Tree Preview**:
   - Run `compare_refs(source, target)` and (when merge needed) `preview_merge(target, source)`:
     - `Same` / `AlreadyMerged` -> `PlanAction::Skip(AlreadyMerged)`.
     - `Unrelated` -> `PlanAction::Block(UnrelatedHistories)`.
     - `CleanNoTreeChange` -> apply `policies.no_tree_change` (`warn_skip` | `merge` | `fail`).
     - `Clean` -> `PlanAction::MergeNoWorktree` when `policies.no_worktree_merge && current_branch != Some(target)` else `PlanAction::MergeWorktree`.
     - `Conflict { files }` -> `PlanAction::ConflictPredicted { files }`.
   - If `--dry-run`: emit `OverallStatus::Planned`, release lock, return (exit `0` if clean, `2` if predicted conflicts, `3` if blockers).
4. **Blocker & Conflict Gate (Pre-Mutation)**:
   - Any `Blocked` repo -> exit `3` with zero mutations.
   - Any `ConflictPredicted` repo:
     - Without conflict materialization (default in pure CLI unless `--materialize-conflicts`, or declined in interactive TUI): mutate **zero** repos, return `OverallStatus::PausedForIntervention` with predicted `conflict_files` (exit `2`).
     - With conflict materialization (e.g. user confirms resolving in JB IDEA, or Agent passes `--materialize-conflicts`):
       - Verify **only the conflicted repo(s)** have clean worktrees (dirty -> `Blocked(DirtyWorktreeCannotMaterialize)`, zero switches).
       - Persist checkpoint `.mgit/runs/<run_id>.json` (initial branches, `prev_target_oid`, planned actions, push intent).
       - Switch **only conflicted repo(s)** to `target` and run `merge_worktree(source, no_ff=true, edit=false)` to enter standard `MERGE_HEAD` conflict state for JB IDEA / Agent resolution. Leave all non-conflicted repos untouched on their original branches.
       - Return `OverallStatus::PausedForIntervention` (exit `2`).
5. **Clean Execution**:
   - Persist checkpoint before mutating.
   - `MergeNoWorktree` repos: execute `merge_no_worktree` (worktree stays on `initial_branch` even if dirty). Record `prev_target_oid`, `new_target_oid`, `merge_commit_oid`, `merge_parents_count = 2`, `diff_stat`, `changed_files`.
   - `MergeWorktree` repos: verify worktree clean (if dirty & `dirty_worktree == fail`, block); switch to `target` if needed; execute `merge_worktree`; verify `commit_parents` when `no_ff`.
   - If running `merge` (local-only) or user declines/cancels push in `deploy`: restore any switched repos back to `initial_branch` (per `restore`), persist report, return exit `0` (or `130` on `Ctrl-C`), and halt any remaining `--flow` steps.
6. **Ordered Tier Push (`deploy` / `push`)**:
   - Group by `push_tier` ascending.
   - **Strict push filter**: Push ONLY repos where `action == Merged` OR (`action == Skipped(AlreadyMerged)` and local `target` is ahead of `<remote>/<target>` — fails cleanly on `NonFastForward` without rebasing historical commits). Never push up-to-date or missing-source repos. Standalone `mgit push` defaults to each repo's currently checked-out branch (`mgit push --branch <target>` pushes a specific target branch across repos).
   - Within each tier, push concurrently (bounded by `concurrency`). If `tier_delay_secs > 0` and >= 1 repo in that tier actually pushed, wait before next tier.
   - On `GitError::NonFastForward` with `policies.rejected_push == RebaseMergesOnce`: fetch remote, verify clean worktree, switch to `target`, run `rebase(<remote>/<target>, rebase_merges = true)`. On conflict -> pause checkpoint (exit `2`); on success -> verify `commit_parents.len() == 2` (when `no_ff`) and retry push once.
7. **State Conservation & Invariant Verification**:
   - Restore every repo whose worktree was switched back to `initial_branch` (when `restore == original`; never touch `MergeNoWorktree` repos).
   - Verify invariants across included repos (`all_merges_two_parent`, `all_contained`, `all_restored`).
   - Persist final report to `.mgit/runs/<run_id>.json` and `.mgit/runs/latest.json`, append summary to `.mgit/history.jsonl`, release lock, return exit `0`.
8. **`resume` & `abort`**:
   - `resume [--run-id <id>]`: For each `PausedConflict` repo, inspect `status()`; if `unmerged` non-empty -> exit `2` with remaining conflict files; if `MERGE_HEAD` present and clean -> `merge_continue(edit=false)` and verify parents; proceed through remaining merges, push, restore, and verification.
   - `abort [--run-id <id>]`: Abort active merges/rebases; for locally merged & **unpushed** repos, restore local `target` ref to `prev_target_oid` (via `update-ref` if not checked out, `reset --hard` if checked out & clean); restore all switched repos to `initial_branch`. For **already-pushed** repos, never reset or force-push; emit `IssueCode::AlreadyPushedCannotAutoRollback`.

### 4.4 Hard Error vs Execution Report & Port Traits
- **`CoreError` (`thiserror`)**: Hard pre-execution errors (`ConfigNotFound`, `ConfigParse`, `ConfigMigration`, `WorkspaceLocked`, `InvalidArguments`, `RunNotFound`, `Io`).
- **`ExecutionReport` (`Serialize`)**: Returned inside `Ok(ExecutionReport)` for all multi-repo runs even when individual repos skip, conflict, or fail, preserving complete per-repo facts (`before`, `after`, `merge_mode`, `action`, `push_status`, `prev_target_oid`, `new_target_oid`, `diff_stat`, `changed_files`, `issues`, `raw_outputs`).
- **Port Traits**:
  - `EventSink`: `fn emit(&self, event: CoreEvent)` (`RunStarted`, `RepoProgress { repo, phase }`, `RepoFinished(RepoReport)`, `Warning`, `RunFinished(ExecutionReport)`).
  - `InteractionProvider`: `select_branch`, `multi_select_branches`, `confirm`, `input_text`, `edit_message`. `NonInteractiveProvider` returns `InteractionError::NonInteractiveRequired` for all methods.

---

## 5. L3 Specification: `mgit-cli` & `mgit-tui`

### 5.1 CLI Command Surface

Global flags: `-C/--cwd <PATH>`, `--profile <NAME>`, `--repos <LIST>`, `--exclude <LIST>`, `--json`, `--jsonl`, `--non-interactive`, `--dry-run`, `-y/--yes`, `-v/--verbose`.

Subcommands:
- `mgit init [--scan] [--yes]`
- `mgit status [--fetch] [--compare <REF>]`
- `mgit fetch [--remote <NAME>] [--ff-only]`
- `mgit switch <BRANCH> [--missing-branch skip|fail]` *(alias: `checkout`)*
- `mgit commit -m <MSG> (--files-json <JSON> | --files-file <PATH>)` *(uses per-pathspec `:(literal)` magic without exporting `GIT_LITERAL_PATHSPECS` to hooks)*
- `mgit merge [--from <REF>] [--to <REF>] [--flow <NAME>] [--no-fetch] [--materialize-conflicts] [--restore original|source|none] [--missing-branch skip|fail]` *(local-only; never pushes)*
- `mgit deploy [--from <REF>] [--to <REF>] [--flow <NAME>] [--no-fetch] [--materialize-conflicts] [--restore original|source|none] [--missing-branch skip|fail]` *(merge + ordered tier push)*
- `mgit push [--branch <REF>] [--set-upstream] [--only-if-ahead | --always]` *(defaults to each repo's currently checked-out branch; pass `--branch <target>` to push a merge target branch)*
- `mgit resume [--run-id <ID>]`
- `mgit abort [--run-id <ID>]`
- `mgit rename [--from-prefix <P>] [--to-prefix <R>] [--branches <LIST>] [--delete-remote]`
- `mgit exec [--timeout <SECS>] [--shell] -- <CMD> [ARGS...]` *(alias: `manual`; no default timeout)*
- `mgit config migrate [--write]`

### 5.2 Mode Auto-Detection & `color-eyre` Boundary
Machine mode activates when: `args.json || args.jsonl || args.non_interactive || !std::io::stdin().is_terminal() || std::env::var("CI").is_ok()`.
- **Human mode**: Call `color_eyre::install()?`, wire `mgit-tui` (`DualZoneEventSink` + `InquireProvider`).
- **Machine mode**: Do **NOT** install `color-eyre`; write only valid JSON to `stdout` (zero ANSI escapes, zero working-directory banner); human diagnostic panics go to `stderr` only.

### 5.3 Exit Code Contract

| Code | Semantic Meaning |
| :---: | :--- |
| `0` | Success (or clean `--dry-run` plan) |
| `1` | Unrecoverable execution error (Git failure, network/auth, timeout, IO, partial push failure) |
| `2` | Recoverable pause / intervention required (predicted or materialized merge/rebase conflict) |
| `3` | Precondition or policy violation (dirty worktree blocking switch, unrelated histories, diverged target, protected branch block, missing branch under `fail`) |
| `4` | Missing required arguments or confirmation in non-interactive mode |
| `5` | Workspace lock or active unfinished run conflict |

### 5.4 Unified JSON Envelope (`schema_version = 1`)

```json
{
  "schema_version": 1,
  "command": "merge",
  "run_id": "20261210-151500-9f2a",
  "status": "succeeded",
  "exit_code": 0,
  "workspace": {
    "root": "/abs/path/to/workspace",
    "config_source": ".mgit/config.toml",
    "profile": "default"
  },
  "summary": { "total": 5, "succeeded": 3, "skipped": 2, "conflicted": 0, "failed": 0 },
  "repos": [
    {
      "name": "core",
      "path": "/abs/path/to/workspace/core",
      "included": true,
      "before": { "branch": "feature/x", "oid": "1111...", "dirty": true },
      "after":  { "branch": "feature/x", "oid": "1111...", "dirty": true },
      "merge_mode": "no_worktree",
      "action": "merged",
      "push_status": "pushed",
      "prev_target_oid": "aaaa...",
      "new_target_oid": "bbbb...",
      "merge_parents_count": 2,
      "diff_stat": { "files": 3, "insertions": 42, "deletions": 7 },
      "changed_files": ["src/a.rs", "src/b.rs"],
      "issues": []
    }
  ],
  "issues": [],
  "checkpoint": { "path": ".mgit/runs/20261210-151500-9f2a.json", "resumable": false }
}
```
Pre-report `CoreError` emits the exact same envelope with `"status": "failed"`, `"repos": []`, and populated `"issues"`.

### 5.5 `mgit-tui` Specification: Gradle-Style Main-Screen Dual-Zone Output

> **Core Principle**: Never dump dashboard widgets (rounded panels, heavy `comfy-table` box tables, repetitive multi-section summary/detail cards) into terminal scrollback.

- **Stay in Main Screen** (never switch to Alternate Screen so native terminal scrollback & text selection remain intact).
- **Two Clean Zones (when stdout is a TTY)**:
  1. **Lower Live-Status Zone (ephemeral, inline in-place refresh)**:
     - Backed by `indicatif::MultiProgress` (no borders, 1 compact line per active repo: e.g. `  fusu-user   merging (no-worktree)...`).
     - Eliminates concurrent output interleaving during parallel fetch/preview/merge/push without scrolling the terminal.
     - **Cleared completely (`mp.clear()`)** before prompts and when the command finishes — leaves zero transient progress noise in scrollback.
  2. **Upper Chronological Fact Stream (persistent scrollback via `mp.println()` / direct `Write`)**:
     - Emits concise, high-signal facts as repos settle — key evidence is **always visible by default** (never hidden behind `--verbose`):
       - Merged: `✓ <repo>  merged (<mode>)  <prev_short>..<new_short>  +<ins> -<del>` followed by compact indented changed file paths (inline up to ~8 files, summarize overflow).
       - Skipped: `· <repo>  skipped (<reason>)` (single quiet line).
       - Conflicted / Failed: `! <repo>  conflict` / `✗ <repo>  failed` followed directly by exact conflict file paths or core Git error.
       - Pushed: `↑ <repo>  <prev_short>..<new_short> -> <remote>/<branch>`.
     - Ends with a single crisp summary line (e.g. `Done in 3.2s: 3 merged, 2 skipped, 0 conflicts`).
- **Non-TTY plain text fallback**: Automatically disables the lower live-status zone and emits only the clean upper fact stream without cursor escapes.
- **`-v / --verbose`**: Reserved strictly for appending raw underlying `git` stdout/stderr.
- **Testability**: All fact-stream formatters accept `impl std::io::Write` for deterministic buffer snapshot tests.
- **Interactive pickers**: `Select` / `MultiSelect` display repo coverage (e.g. `feature/foo  [3/5]`) and prioritize `protected` + MRU `state.used_branches`.
