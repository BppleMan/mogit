# `mgit` Refactor Progress & Agent Handoff Log

> Every AI agent picking up work MUST read `AGENTS.md` and this file first, execute only the next milestone slice, run all quality gates in `docs/spec/milestones.md`, and update this file before concluding.

## Current Status

- **Current Phase**: `M4` completed (`mgit-cli` + Gradle-Style `mgit-tui` + All 15 Mandatory E2E Scenarios).
- **Next Milestone**: `M5: Deploy Skill Integration` *(external project-workspace Skill integration; pure CLI contract documented in `docs/spec/dev-journal.md`)*

| Milestone | Status | Commit | Verification Notes |
| :--- | :---: | :---: | :--- |
| **Spec & Docs Baseline** | `done` | *(uncommitted)* | `AGENTS.md`, `docs/guide.md`, `docs/spec/{architecture,milestones,progress}.md` written |
| **M0: Workspace Skeleton & Cleanup** | `done` | *(uncommitted)* | Restructured root thin bin + `crates/{git-wrapper,mgit-core,mgit-tui,mgit-cli,mock-repo}`; removed `ring-buffer`, `clap_derive`, `comfy-table`, direct `owo-colors`, `squash`, `--prod`; `cargo fmt`, `clippy -D warnings`, `cargo test` (7/7), and `cargo tree` isolation assertions passed |
| **M1: `git-wrapper` + `mock-repo`** | `done` | *(uncommitted)* | Implemented `git-wrapper` (`error`/`runner`/`cmd`/`model`/`parse`/`repo`, `ProcessGitRunner` env isolation + timeout + `FakeGitRunner`, `check_git_version`, linked worktree `GitRepo::open`, `status`, 5-way `compare_refs`, `preview_merge`, `merge_no_worktree`, all worktree & sync primitives) and `mock-repo` (`MockRepo`, `MockWorkspaceBuilder`, bare remotes, conflict/orphan/UTF-8/worktree & V0–V5 config fixtures); `cargo fmt`, `clippy -D warnings` (incl. `--all-features`), `cargo test --workspace` (35/35), and all isolation gates passed |
| **M2: `mgit-core` Config V5 & Core Primitives** | `done` | *(uncommitted)* | Implemented `mgit-core` Config V5 & pure V0–V4 migration (`config/{v5,legacy,migrate,mod}`), atomic save & legacy-readonly guard, stdlib `WorkspaceLock`, `parallel_map`, DAG `topology::select_repos`, structured `ExecutionReport` & port traits (`report`/`ports`), and core ops (`status`/`fetch`/`switch`/`commit`/`rename`/`init`/`exec`/`config_migrate`); upgraded `GitRepo::status` with `--untracked-files=all`; `cargo fmt`, `clippy -D warnings` (incl. `--all-features`), `cargo test --workspace` (60/60, Scenarios #12/#13/#14), and all isolation gates passed |
| **M3: Dual-Track Merge Engine & Checkpoints** | `done` | *(uncommitted)* | Implemented atomic checkpoints & history (`checkpoint.rs`), dual-track `merge` (`ops/merge.rs`), shared ascending-tier `push` with `rebase_merges_once` (`ops/push.rs`), `resume` (`ops/resume.rs`), and safe already-pushed-guarded `abort` (`ops/abort.rs`), plus fixed `GitRepo::detect_in_progress` rebase-vs-merge precedence in `git-wrapper`; `cargo fmt`, `clippy -D warnings` (incl. `--all-features`), `cargo test --workspace` (75/75, Scenarios #1–#11), and all isolation gates passed |
| **M4: `mgit-cli` + Gradle-Style `mgit-tui` + Remaining Commands** | `done` | *(uncommitted)* | Implemented Gradle-style dual-zone `mgit-tui` (`format`/`sink`/`prompt`, zero box-drawing tables, main screen only, non-TTY & `--non-interactive` plain stdout fallback), complete `mgit-cli` (`Cli::try_parse_from`, JSON Envelope v1, `--jsonl` streaming, exit codes `0..=5`, `color-eyre` human-mode isolation, all 12 subcommands + `check_git_version`), and all 15 real-binary E2E acceptance scenarios (`tests/e2e_scenarios.rs`); independent parallel QA & architecture audit findings closed; `cargo fmt`, `clippy -D warnings`, `cargo test --workspace` (100/100), `cargo build --release`, and all isolation gates passed |
| **M5: Deploy Skill Integration** | `pending` | — | Ready for external project-workspace deployment Skill integration (pure CLI protocol & exit-code matrix documented in `docs/spec/dev-journal.md`) |

---

## Locked Architectural Decisions (Do Not Re-Litigate Without User Approval)

1. **Root Binary Entrypoint**: Keep thin root package `mgit` (`src/main.rs` -> `mgit_cli::run()`) so `cargo install --path .` continues to work unchanged; place all crate implementations under `crates/`.
2. **Single Config File**: Use `.mgit/config.toml` (V5) for both static workspace config and `[state]` (no separate `state.toml`). Keep read-only backward compatibility with legacy root `config.toml` (V0–V4) without implicit rewrites.
3. **Dual-Track Merge**: Prefer zero-checkout object-DB merge (`git merge-tree --write-tree` + `commit-tree` + CAS `update-ref`) when `HEAD != target` and preview is clean; fall back to worktree `git merge` only when `HEAD == target` or when materializing a conflicted repo for JB IDEA / agent resolution.
4. **Zero Semantic Special-Casing**: No `if prod` branches; universal state conservation restores any switched repo to its pre-run branch on success. Remove `squash` and `ring-buffer`.
5. **Gradle-Style Dual-Zone Terminal Output**: Stay in main screen; lower live-status zone (`indicatif::MultiProgress`) refreshes in place during concurrent execution and clears on exit; upper fact stream writes concise high-signal results directly into terminal scrollback (no heavy `comfy-table` box layouts).
6. **Strict Error Library Boundary**: `thiserror` only in all library crates; `color-eyre` only in human mode of the binary entrypoint.

---

## Handoff Log

### 2026-12-10 — Initial Spec Baseline
- Established repository guidance and technical specifications without touching existing Rust source code.
- **Next step for incoming agent**: Start `M0` per `docs/spec/milestones.md` after user confirms readiness to modify code.

### 2026-12-10 — M0: Workspace Skeleton & Cleanup
- Rebuilt workspace layout into thin root binary `mgit` (`src/main.rs -> mgit_cli::run()`) plus 5 member crates under `crates/{git-wrapper,mgit-core,mgit-tui,mgit-cli,mock-repo}` (Rust 2024, `resolver = "3"`).
- Removed legacy `ring-buffer`, root `git-wrapper/` & `mock-repo/` directories, legacy `src/{lib,cli,output,util,core}.rs` + `src/core/`, direct `clap_derive` & `comfy-table` dependencies, `squash` subcommand, and `deploy --prod` special-casing. Preserved root `config.toml` untouched.
- Added foundational `thiserror` error types (`GitError`, `CoreError`, `TuiError`, `MockRepoError`), `RecentList<T>` in `mgit-core`, normative CLI skeleton + machine-mode `color-eyre` gating in `mgit-cli`, and baseline unit tests.
- Verified all gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (7 passed, 0 failed), zero forbidden matches in `cargo tree` for `git-wrapper` / `mgit-core` / `mgit-tui` / `mock-repo` / `mgit -e normal`, and zero `println!`/`eprintln!`/`dbg!` in `git-wrapper` & `mgit-core`.
- **Next step for incoming agent**: Execute `M1: git-wrapper + mock-repo` per `docs/spec/architecture.md` §3 and `docs/spec/milestones.md` §1 & §4.

### 2026-12-10 — M1: `git-wrapper` + `mock-repo`
- Implemented complete L1 `crates/git-wrapper` (`error.rs`, `runner.rs`, `cmd.rs`, `model.rs`, `parse.rs`, `repo.rs`, `lib.rs`): `ProcessGitRunner` (hook env stripping, forced non-interactive env vars, `std::thread::scope` deadlock-free pipe readers/stdin writer, 10ms timeout kill), `FakeGitRunner`, typed `GitCmd`, validated `Oid`, all serde-optional domain types, `check_git_version` (`>= 2.38.0`), linked-worktree-safe `GitRepo::open`, lossless `-z` parsers for Porcelain v2 status / `merge-tree` / `diff --numstat` / `diff --name-status`, 4-step `compare_refs`, `preview_merge`, `merge_no_worktree` (with checked-out target guard + CAS `update-ref`), and full worktree/sync/remote primitives.
- Upgraded `crates/mock-repo` into a panic-free `Result<_, MockRepoError>` real Git harness (`MockRepo`, `MockWorkspaceBuilder`, `MockWorkspace`) with `file://` bare remotes, `advance_remote_branch`, `create_conflict_pair`, linked worktrees, orphan branches, UTF-8/spaced fixtures, and V0–V5 config writers.
- Added 19 unit tests in `git-wrapper`, 2 unit tests in `mock-repo`, and 9 real-Git integration tests in `crates/mock-repo/tests/git_wrapper_integration.rs` (total workspace tests: 35 passed, 0 failed).
- Verified all gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` (and `--all-features`), `cargo test --workspace`, all 5 `cargo tree` isolation checks, stdio macro grep (0 matches), and `git diff config.toml` (empty).
- **Next step for incoming agent**: Execute `M2: mgit-core Config V5 & Core Primitives` per `docs/spec/architecture.md` §4.1–§4.2 & §4.4 and `docs/spec/milestones.md` §2 (#12–#14) & §4.

### 2026-12-10 — M2: `mgit-core` Config V5 & Core Primitives
- Implemented complete `crates/mgit-core` foundational layer with zero UI/business coupling and zero new external crates:
  - `config/{v5,legacy,migrate,mod}.rs`: Config V5 schema + policy defaults, pure functional `V0 -> V1 -> V2 -> V3 -> V4 -> V5` migration chain (zero disk writes/git calls/prompts), signature-verified upward config discovery, atomic V5 persistence (`<file>.tmp.<pid>.<seq>` + `sync_all` + `rename`), V5-only `save_state_if_v5`, and `migrate_legacy_config` (preview + `--write` backup to `config.toml.bak`).
  - `lock.rs`, `concurrency.rs`, `topology.rs`: stdlib `File::try_lock()` `WorkspaceLock` (`acquire` + non-creating `check_unlocked_if_exists`), `std::thread::scope` order-preserving `parallel_map`, and DAG `depends_on` `push_tier` derivation with cycle/unknown-dependency rejection and deterministic filtering.
  - `report.rs`, `ports.rs`: full serde `ExecutionReport` / `RepoReport` / `IssueCode` / `CompareInfo` / `RawCommandOutput` model plus `EventSink` / `InteractionProvider` / `NonInteractiveProvider` and `CoreError::Interaction`.
  - `ops/{mod,status,fetch,switch,commit,rename,init,exec,config_migrate}.rs`: concurrent `GitRunner`-generic operations including UTF-8 `chars()`-safe `common_prefix`, `workspace.protected` guardrails on `fetch --ff-only` and `rename`, explicit selective staging + `diff_check` conflict-marker blocking on `commit`, and `--untracked-files=all` fix in `git-wrapper::GitRepo::status` so nested untracked UTF-8 files surface accurately.
- Added 16 unit tests in `crates/mgit-core` and 10 real-Git `mock-repo` integration tests in `crates/mgit-core/tests/m2_core_integration.rs` covering Scenarios #12, #13, #14 and all M2 operations (total workspace tests: 60 passed, 0 failed).
- Verified all gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` (and `--all-features`), `cargo test --workspace`, all 5 `cargo tree` isolation checks (0 forbidden matches), stdio macro grep (0 matches), and `git diff config.toml` (empty).
- **Next step for incoming agent**: Execute `M3: Dual-Track Merge Engine & Checkpoints` per `docs/spec/architecture.md` §4.3 and `docs/spec/milestones.md` §2 (#1–#11) & §4.

### 2026-12-10 — M3: Dual-Track Merge Engine & Checkpoints
- Implemented full dual-track merge engine, checkpoint persistence, ordered tier push, and resume/abort lifecycle in `crates/mgit-core` (zero UI/business coupling, zero new external crates):
  - `checkpoint.rs`: `CheckpointState`, `RepoCheckpoint`, `PlannedRepoAction`, `RepoCheckpointState`, atomic `.mgit/runs/<run_id>.json` + `latest.json` persistence (`save_checkpoint`, `load_checkpoint`, `load_latest_checkpoint_if_exists`, non-creating `has_active_resumable_run`), and append-only `.mgit/history.jsonl` (`append_history`).
  - `ops/merge.rs`: uniform dual-track `run_merge` (zero `if prod` special-casing; pure-data `[flows]` + `--from`/`--to` + interactive picker), concurrent fetch & target sync, read-only `compare_refs`/`preview_merge`, `NoTreeChangePolicy` (`WarnSkip`/`Fail`/`Merge`), pre-mutation blocker & conflict gate (default zero-mutation exit `2`; `--materialize-conflicts` switches ONLY conflicted repos after clean check), `MergeNoWorktree` vs `MergeWorktree` execution, Step 7 universal state conservation, and post-run invariant verification (`all_merges_two_parent`, `all_contained` accounting for `rebased_on_push_retry`, `all_restored`).
  - `ops/push.rs`: shared ascending `push_tier` engine (`execute_tiered_push` + `restore_switched_worktrees`) with `RejectedPushPolicy::RebaseMergesOnce` (`rebase --rebase-merges` + 2-parent check + single retry) and standalone `run_push` (auto-discovering recent `merge --no-push` target branch when `--branch` is omitted + `OnlyIfAhead` default).
  - `ops/resume.rs` & `ops/abort.rs`: full conflict continuation (`merge --continue`, `rebase --continue`, already-committed), remaining `Pending` execution & tiered push, and safe rollback (CAS `update-ref` / `reset --hard` for unpushed local merges; strict `AlreadyPushedCannotAutoRollback` refusal for already-pushed repos).
  - Fixed real-Git edge case in `crates/git-wrapper/src/repo.rs` (`GitRepo::detect_in_progress`): prioritize `REBASE_HEAD`/`rebase-merge`/`rebase-apply` over `MERGE_HEAD` so conflicts during `git rebase --rebase-merges` (which create both markers) continue/abort via `git rebase` rather than `git merge`.
- Added 3 checkpoint unit tests in `crates/mgit-core/src/checkpoint.rs` and 12 real-Git `mock-repo` integration tests in `crates/mgit-core/tests/m3_merge_engine.rs` covering Scenarios #1–#11 plus dry-run/precondition/`RebaseConflict` resume (total workspace tests: 75 passed, 0 failed).
- Verified all gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` (and `--all-features`), `cargo test --workspace`, all 5 `cargo tree` isolation checks, stdio macro grep (0 matches), and `git diff config.toml` (empty).
- **Next step for incoming agent**: Execute `M4: mgit-cli + Gradle-Style mgit-tui + Remaining Commands` per `docs/spec/architecture.md` §5 and `docs/spec/milestones.md` §2 (#15) & §4.

### 2026-12-10 — M4: `mgit-cli` + Gradle-Style `mgit-tui` + All 15 Mandatory E2E Scenarios
- Implemented Gradle-style main-screen dual-zone terminal UI in `crates/mgit-tui` (`format.rs`, `sink.rs`, `prompt.rs`, `lib.rs`) using ONLY `thiserror` and zero new crates:
  - Deterministic `impl Write` formatters (`format_repo_settled`, `format_run_summary`, `format_error_line`) with zero heavy box-drawing characters and guaranteed zero `\x1b` escapes when `use_color == false`.
  - `DualZoneEventSink` (`indicatif::MultiProgress` borderless lower live-status zone in TTY mode cleared on `RunFinished`/`Drop`/prompts; automatic plain-text zero-ANSI fallback in non-TTY mode).
  - `InquireProvider` clearing the live zone prior to every prompt and displaying `[coverage/total]` branch coverage with vim mode and clean cancellation mapping.
- Implemented complete CLI & machine protocol in `crates/mgit-cli` (`envelope.rs`, `dispatch.rs`, `lib.rs`):
  - `Cli::try_parse_from` (never `Cli::parse()`) ensuring even CLI parse errors emit valid `schema_version = 1` JSON envelopes (exit `4`, zero `\x1b`) when `--json` or `--jsonl` is present in raw args.
  - Strict human-mode-only `color_eyre::install()` guard, unified `JsonEnvelope` v1, streaming `JsonlEventSink`, `check_git_version` gate, and all 12 subcommands wired to `mgit-core` with exact exit codes `0..=5`.
- Added root `[dev-dependencies]` (keeping `mock-repo` strictly out of `[dependencies]`) and implemented all 15 mandatory real-binary E2E acceptance scenarios in `tests/e2e_scenarios.rs` invoking `env!("CARGO_BIN_EXE_mgit")`.
- Verified all gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` (and `--all-features`), `cargo test --workspace` (99 passed, 0 failed), `cargo build --release`, all 5 `cargo tree` dependency isolation checks (0 matches), stdio macro grep (0 matches), and `git diff config.toml` (empty).
- Appended M4 engineering chapter and zero-business-coupled M5 Pure-CLI Integration Protocol to `docs/spec/dev-journal.md`.
- Ran independent parallel Architecture & Red-Line Audit + 15-Scenario & Dev-Journal Audit; closed all findings:
  - Added `DualZoneEventSink::new_plain_stdout` so `--non-interactive` / `CI=1` inside a PTY never emits ANSI escapes or `MultiProgress` to `stdout` (+1 unit test in `mgit-tui`).
  - Hardened `tests/e2e_scenarios.rs` assertions for Scenarios #3, #6 (`warn_skip`/`fail`/`merge`), #7 (`r3` OID + `in_progress`), #9 (2-repo unpushed merge + materialized `MERGE_HEAD` conflict abort), and #10 (`new_target_oid`, `changed_files`, all 3 bare remotes, `--jsonl` ascending tier execution order).
  - Re-verified full gates: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (**100 passed, 0 failed**), `cargo build --release`, all 5 `cargo tree` checks, stdio macro grep (0 matches), and `git diff config.toml` (empty).
- **Next step**: `M5: Deploy Skill Integration` in external project workspace consuming the verified `mgit` pure CLI binary (`cargo install --path .`).
