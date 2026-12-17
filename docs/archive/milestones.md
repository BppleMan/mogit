# `mogit` Milestones, Testing Harness & Acceptance Criteria

> Normative execution plan and verification contract paired with `docs/spec/architecture.md`.

---

## 1. `mock-repo` Upgrade Specification

Upgrade `crates/mock-repo` into a reliable, `dev-dependencies`-only real Git integration harness:
- Replace all `.unwrap()` and `panic!()` in public builders with `Result<_, MockRepoError>` (`thiserror`).
- Auto-configure every generated repo with local `user.name`, `user.email`, and `commit.gpgsign = false`.
- Provide `MockWorkspaceBuilder` supporting:
  - Multi-repo workspaces with local bare remotes (`file://` URLs)
  - Linked Git worktrees (`git worktree add`)
  - Diverged remote target branches (to trigger `NonFastForward` on push)
  - Deterministic same-line merge conflict fixtures
  - Orphan branches (unrelated histories, `merge-base` exit code `1`)
  - UTF-8 / Chinese branch names and filenames with spaces
  - Legacy `config.toml` fixtures for V0 (no `version` tag), V1, V2, V3, and V4
- Delete legacy `#[ignore]` tests referencing machine-local paths (`/Users/bppleman/...`).

---

## 2. Mandatory End-to-End Acceptance Scenarios (15 Cases)

All 15 scenarios MUST pass via automated `mock-repo` integration tests before declaring M4 complete:

1. **Zero-checkout merge while dirty on `feature`**: 3 repos on `feature` with uncommitted dirty files; run `deploy --from master --to prod --json` -> exit `0`, all 3 use `no_worktree`, `prod` pushed with 2-parent merge commits, all 3 remain on `feature` with dirty files intact.
2. **`HEAD == target` fallback**: Repo already checked out on `prod` with clean worktree -> seamlessly executes `worktree` merge -> exit `0`.
3. **Partial repo missing source branch**: 5 repos, only 2 have `feature/x`; default `missing_branch = "skip"` -> 2 merged, 3 `Skipped(MissingSourceBranch)` and **NOT pushed** -> exit `0`; with `--missing-branch=fail` -> exit `3`, zero mutations.
4. **Already merged skip**: `feature` already ancestor of `target` even after `target` has newer commits -> `Skipped(AlreadyMerged)` and **NOT pushed** -> exit `0`.
5. **Unrelated histories**: Orphan branch vs `target` -> `RefRelation::Unrelated` -> exit `3`, zero mutations, no panic.
6. **Cherry-pick / squash content equivalence**: `feature` cherry-picked onto `target` (not ancestor, identical tree) -> `preview_merge` yields `CleanNoTreeChange`, handled per `policies.no_tree_change`.
7. **Predicted conflict halts pre-mutation**: 3 repos, repo #2 conflicts -> default run exits `2`, reports exact conflicted file in repo #2, all 3 repos remain untouched on initial branch.
8. **Materialize conflict for JB IDEA + `resume`**: Same fixture with `--materialize-conflicts` -> only repo #2 switches to `target` and enters `MERGE_HEAD` (repos #1 and #3 stay untouched); resolve file & `git add` -> `mogit resume --json` creates 2-parent merge commit, pushes, and restores repo #2 back to `feature` -> exit `0`.
9. **`abort` safety & already-pushed protection**: Repo #1 locally merged (unpushed), repo #2 conflicted -> `mogit abort` aborts repo #2, resets repo #1's local target ref to `prev_target_oid`, restores switched repos to `feature`. If repo #1 was already pushed -> `abort` refuses to reset repo #1 and reports `AlreadyPushedCannotAutoRollback`.
10. **Two-step local `merge` + standalone `push`**: `merge --from master --to prod --json` exits `0` with `changed_files` and local `new_target_oid`; subsequent `mogit push --branch prod --json` pushes only ahead repos in ascending `push_tier` order.
11. **Push non-fast-forward recovery**: Remote `target` advances before push; under `rebase_merges_once`, `mogit` runs `rebase --rebase-merges`, verifies `parents == 2`, and succeeds on retry.
12. **UTF-8 / Chinese branches & spaced filenames**: `rename` common prefix on `["fs-feature/中文一", "fs-feature/中文二"]` and `status`/`commit` on Chinese paths with spaces -> zero panic, exact paths.
13. **Legacy V0–V4 `config.toml` read-only compatibility**: Load V0 (missing `version`), V1, V2, V3, V4 fixtures -> all migrate in memory without modifying `config.toml` on disk; `mogit config migrate --write` writes `.mogit/config.toml` and backs up `config.toml` to `config.toml.bak`.
14. **Workspace lock contention**: Hold `.mogit/lock` -> concurrent `mogit merge --json` exits `5` with structured JSON error.
15. **Non-interactive stdout purity**: Every subcommand with `--json` on both success and error emits 100% valid JSON on `stdout` (`serde_json::from_str` succeeds) with zero `\x1b` ANSI bytes.

---

## 3. Quality Gate Commands

Every milestone MUST pass all commands below before being marked `done` in `docs/spec/progress.md`:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Dependency isolation assertions (must output zero matches):
```bash
cargo tree -p mogit-git | grep -E 'color-eyre|eyre|anyhow|clap|inquire|indicatif|console|owo-colors|comfy-table|tokio' || true
cargo tree -p mogit-core   | grep -E 'color-eyre|eyre|anyhow|clap|inquire|indicatif|console|owo-colors|comfy-table|tokio' || true
cargo tree -p mogit-tui    | grep -E 'color-eyre|eyre|anyhow|clap|owo-colors|comfy-table' || true
```

---

## 4. Incremental Milestones (M0 → M5)

| Milestone | Scope | Exit Gate |
| :--- | :--- | :--- |
| **M0: Workspace Skeleton & Cleanup** | Restructure workspace (`Cargo.toml` root thin bin + `crates/{mogit-git,mogit-core,mogit-tui,mogit-cli,mock-repo}`); remove `ring-buffer`, `clap_derive`, `comfy-table`, `owo-colors`, `squash` | `cargo check --workspace` passes; dependency isolation assertions pass |
| **M1: `mogit-git` + `mock-repo`** | Implement `GitRunner`, `ProcessGitRunner` (env isolation + timeout), `FakeGitRunner`, `GitRepo`, `GitCmd`, `GitError`, `check_git_version`, `status`, `compare_refs`, `preview_merge`, `merge_no_worktree`, and all worktree/sync primitives; upgrade `mock-repo` | Unit tests (`FakeGitRunner`) + real Git integration tests (`mock-repo`) pass for all primitives including worktree, orphan branch, UTF-8, and `merge-tree` conflicts |
| **M2: `mogit-core` Config V5 & Core Primitives** | `.mogit/config.toml` (V5) + pure V0–V4 migration, atomic save, `.mogit/lock`, concurrent `status`, `fetch`, `switch`, `commit`, `config migrate` | Scenarios #12, #13, #14 pass; `mogit-core` dependency isolation gate passes |
| **M3: Dual-Track Merge Engine & Checkpoints** | Full dual-track merge (`merge`/`deploy`), `push` (tier ordering + non-ff retry), `resume`, `abort`, state conservation, `ExecutionReport`, `.mogit/runs/` checkpoints | Scenarios #1–#11 pass via `mock-repo` integration tests |
| **M4: `mogit-cli` + Gradle-Style `mogit-tui` + Remaining Commands** | Complete `clap` CLI, mode auto-detection, JSON Envelope v1, exit codes `0..5`, `color-eyre` isolation, Gradle-style dual-zone `mogit-tui` (`impl Write` testable), `init`, `rename`, `exec` | Scenario #15 + TUI snapshot tests + full §3 quality gate pass; `cargo install --path .` builds cleanly |
| **M5: Deploy Skill Integration** | Streamline project deployment Skill to delegate multi-repo Git orchestration to `mogit` pure CLI (`status` / `commit` / `merge` / `push` / `resume`), keeping business judgment (SQL / Jenkins / notices) in the Skill layer | Verified end-to-end across multi-repo workspaces |
