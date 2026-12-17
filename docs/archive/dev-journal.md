# `mogit` 重构开发历程与可审计工程日志

> 本文档完整记录 `mogit` 从旧版单体 CLI 演进为分层多仓库 Git 引擎（同时服务人类 Gradle 风格交互终端与 AI Agent 纯 JSON CLI）的**任务拆解、实现思路与架构权衡、重点难点攻克实录、可审计验收证据**以及各阶段子 Agent 轨迹索引。
>
> 相关规范文档：[AGENTS.md](../../AGENTS.md) · [architecture.md](../spec/architecture.md) · [milestones.md](./milestones.md) · [progress.md](./progress.md)

---

## 全局架构与核心不变量

### 1. 分层依赖拓扑（硬隔离红线）

```mermaid
flowchart TB
    BIN["mogit (根薄入口: src/main.rs -> ExitCode)"]
    CLI["crates/mogit-cli (clap / JSON Envelope v1 / 退出码 0..5 / 仅人类模式安装 color-eyre)"]
    TUI["crates/mogit-tui (Gradle 双区主屏输出: indicatif + inquire + console / 仅 thiserror)"]
    CORE["crates/mogit-core (零 UI · 零业务 / Config V5 & V0-V4 迁移 / std::thread::scope / 双轨合并 / 仅 thiserror)"]
    GW["crates/mogit-git (零 UI · 强类型单仓 Git CLI 封装 / 非交互隔离+超时 / 仅 thiserror)"]
    MOCK["crates/mock-repo (仅 dev-dependencies / 真实多仓+bare remote+worktree 测试夹具 / 仅 thiserror)"]

    BIN --> CLI
    CLI --> TUI
    CLI --> CORE
    CLI --> GW
    TUI --> CORE
    TUI --> GW
    CORE --> GW
    CORE -. "dev-only" .-> MOCK
    BIN -. "dev-only (E2E)" .-> MOCK
```

### 2. 双轨合并决策状态机

```mermaid
flowchart TD
    S0["Scope & .mogit/lock & InProgressOp 前置检查"] --> S1["并发 fetch + target 与 remote/target 同步"]
    S1 --> S2{"source_ref 存在?"}
    S2 -- "否 (skip)" --> SKIP1["Skipped(MissingSourceBranch) · 绝不推送"]
    S2 -- "否 (fail)" --> BLK1["Blocked (exit 3) · 零变更"]
    S2 -- "是" --> S3["compare_refs(source, target)"]
    S3 -- "Same / AlreadyMerged" --> SKIP2["Skipped(AlreadyMerged) · 绝不推送"]
    S3 -- "Unrelated" --> BLK2["Blocked (exit 3) · 零变更"]
    S3 -- "FastForwardable / Diverged" --> S4["preview_merge(target, source) via git merge-tree"]
    S4 -- "Conflict" --> C1{"--materialize-conflicts?"}
    C1 -- "否" --> PAUSE1["PausedForIntervention (exit 2) · 零变更"]
    C1 -- "是 (仅冲突仓干净)" --> PAUSE2["仅冲突仓切 target 进 MERGE_HEAD + 落盘 resumable checkpoint (exit 2)"]
    S4 -- "CleanNoTreeChange" --> NTC["按 policies.no_tree_change (warn_skip / merge / fail) 处理"]
    S4 -- "Clean" --> M1{"no_worktree_merge 且 HEAD != target?"}
    M1 -- "是" --> NW["零工作区合并: merge-tree + commit-tree + CAS update-ref (脏树无损)"]
    M1 -- "否 (HEAD == target)" --> WT["Worktree 合并: 验净树 + git merge --no-ff"]
    NW --> PUSH["按 push_tier 升序分层推送 + NonFastForward(rebase --rebase-merges) 单次自愈"]
    WT --> PUSH
    PUSH --> RESTORE["通用状态守恒: 恢复切过工作区的仓回 initial_branch + 校验不变量"]
```

---

## M0 复盘与思考实录：Workspace Skeleton & Cleanup

### 1. 任务拆解
- **清理冗余与破坏性负担**：删除旧版 `ring-buffer/`、根目录旧 `mogit-git/` 与 `mock-repo/`、`src/` 下旧库代码（`lib.rs` / `cli.rs` / `output.rs` / `util.rs` / `core/`），移除 `squash` 子命令、`deploy --prod` 特判、直接依赖 `clap_derive` 与重边框表格库 `comfy-table`。
- **建立分层工作区骨架**：在保留根目录极薄二进制包 `mogit`（确保 `cargo install --path .` 习惯不变）的前提下，建立 `crates/{mogit-git,mogit-core,mogit-tui,mogit-cli,mock-repo}` 五个成员 crate，并统一 Rust 2024 + Cargo `resolver = "3"`。
- **立住契约类型与隔离护栏**：在各 crate 落地初始 `thiserror` 错误枚举、CLI 规范命令面（保留 `checkout` / `deploy` / `manual` 兼容别名）以及 `RecentList<T>` 替代 `ring-buffer`。

### 2. 实现思路与架构权衡
- **为什么根 `main()` 返回 `std::process::ExitCode` 而非 `color_eyre::Result<()>`**：
  - 旧版 `fn main() -> color_eyre::Result<()>` 有两个致命缺陷：一旦出错退出码一律塌缩为 `1`（无法表达 `2`=冲突暂停、`3`=策略阻断、`4`=缺参、`5`=锁冲突），且会在人类或机器模式下向输出流打印 ANSI traceback。改为 `fn main() -> ExitCode { mogit_cli::run() }` 后，`color-eyre` 仅在 `!is_machine_mode(&cli)` 时安装，退出码与 stdout JSON 纯净度从入口层面即得到保证。
- **为什么用 25 行 `RecentList<T>` 取代独立 `ring-buffer` crate**：
  - `mogit` 仅需「去重 + 置顶 MRU + 上限截断（30 条）」的有序分支记忆列表，内置于 `mogit-core` 零额外依赖且支持直接 `serde` 序列化。
- **零新增外部网络依赖约束**：
  - 锁文件与并发全部优先评估 Rust 1.94 标准库能力（如 `std::fs::File::try_lock()`、`std::thread::scope`、`std::io::IsTerminal`），确保整个重构周期在离线沙箱环境下可稳定编译验收。

### 3. 重点、难点与攻克实录
- **难点：`color-eyre` 隐式拉入 `owo-colors` 污染下层依赖树**
  - 通过 `cargo tree -i owo-colors` 发现 `color-eyre v0.6.5` 自身依赖 `owo-colors v4.2.1` 与 `color-spantrace`。若任何底层 lib crate 依赖 `color-eyre`，都会直接触发 `AGENTS.md` 与 `milestones.md` 的依赖隔离红线。
  - **解决方案**：彻底将 `color-eyre` 从 `mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo` 移除，全部改为 `thiserror`，仅保留在 `mogit-cli`（且禁止直接 `use color_eyre::owo_colors`）。验证 `console`、`indicatif`、`inquire` 的传递依赖树，确认均不引入 `owo-colors` 或 `eyre`。
- **难点：保留根目录 `config.toml` 只读兼容测试基线**
  - 仓库根目录自带真实历史 V4 `config.toml`，M0 全程严禁修改它，并在每个阶段通过 `git diff config.toml` 核验零变更。

### 4. 可审计验收证据（M0）
- `cargo fmt --all -- --check`：通过（0 差异）
- `cargo clippy --workspace --all-targets -- -D warnings`：通过（0 警告）
- `cargo test --workspace`：通过（7 passed, 0 failed：`mogit-git` 1、`mogit-core` 1、`mogit-tui` 1、`mogit-cli` 3、`mock-repo` 1）
- 依赖隔离检查：`mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo` 的 `cargo tree` 禁用匹配均为 0；`mogit -e normal` 不含 `mock-repo` / `ring-buffer` / `comfy-table`；`crates/mogit-git` 与 `crates/mogit-core` 无 `println!` / `eprintln!` / `dbg!`。

---

## M1 复盘与思考实录：`mogit-git` + `mock-repo`

### 1. 任务拆解
- **`crates/mogit-git` 模块化重构与全原语落地**：
  - `error.rs`：纯 `thiserror` 强类型 `GitError` 枚举，覆盖版本不满足、非仓库、超时、认证/网络分类、引用不存在、游离 HEAD、脏工作区、目标分支已检出、合并/变基冲突、NonFastForward、CAS 引用冲突与解析错误。
  - `runner.rs`：实现 `ExecutionMode`（`Captured { timeout }` / `Interactive`）、`GitInvocation`、`GitOutput`、`GitRunner`、`ProcessGitRunner`（非交互环境隔离 + 管道防死锁 + 10ms 轮询超时强杀）以及 `#[cfg(any(test, feature = "test-utils"))]` 下的确定性内存替身 `FakeGitRunner`。
  - `cmd.rs` 与 `model.rs`：强类型 `GitCmd` 参数构建器（非空 pathspecs 自动补齐 `--`）、校验 40/64 位小写十六进制的 `Oid` 新类型，以及全部可选 `serde` 领域模型（`InProgressOp`、`WorktreeStatus`、`RefRelation`、`MergePreview`、`DiffStat`、`NoWorktreeMergeOpts`、`MergeCommitOutcome`、`MergeOpts`、`PushOpts`、`NameStatusEntry`）。
  - `parse.rs` 与 `repo.rs`：实现 `check_git_version`（强制 `>= 2.38.0`）、原生支持 linked worktree 的 `GitRepo::open`、`status`（`--porcelain=v2 --branch -z` + `.git` 标记探测 `in_progress`）、四步 `compare_refs`、`preview_merge`、零工作区对象库合并 `merge_no_worktree` 及完整工作区/远端同步原语。
- **`crates/mock-repo` 真实 Git 集成测试夹具升级**：
  - 公共构建器全部返回 `Result<_, MockRepoError>`（零 `.unwrap()` / `panic!()`），自动配置 `user.name`、`user.email`、`commit.gpgsign = false`、`tag.gpgsign = false` 并显式 `git init -b`。
  - 实现 `MockRepo`、`MockWorkspaceBuilder`、`MockWorkspace`：支持本地 `file://` bare remote、`advance_remote_branch`（确定性构造 `NonFastForward`）、`create_conflict_pair`（同行合并冲突）、`add_worktree`（linked worktree）、`create_orphan_branch`、UTF-8 中文分支与含空格路径、以及 V0（无 `version` 字段）至 V4 遗留 `config.toml` 与 V5 `.mogit/config.toml` 生成器。
- **双轨测试覆盖**：在 `crates/mogit-git` 编写零落盘 `FakeGitRunner` + `ProcessGitRunner` 单元测试，在 `crates/mock-repo/tests/mogit_git_integration.rs` 编写端到端真实 Git 集成测试（规避 `mogit-git` 与 `mock-repo` 的循环依赖）。

### 2. 实现思路与架构权衡
- **管道防死锁与超时回收 (`std::thread::scope`)**：
  - 子进程输出超过 OS pipe 缓冲区（通常 64KB）且主线程阻塞等待子进程退出时会死锁；若同时向 `stdin` 写入大内容（如 `commit-tree -F -`），串行写也存在潜在互锁。`ProcessGitRunner::run` 在 `std::thread::scope` 中并行启动 `stdout` / `stderr` 读取线程与（有输入时的）`stdin` 写入线程（写完立即 drop 关闭管道触发 EOF），主线程每 `<= 10ms` 轮询 `child.try_wait()`；超时则 `child.kill()` + `child.wait()` 后合流读取线程并返回 `GitError::Timeout`。
- **`GitRepo::open` 兼顾虚拟路径单元测试与真实磁盘错误**：
  - 不在调用 `runner.run()` 前做 `path.exists()` 短路（否则 `FakeGitRunner` 使用 `/virtual/repo` 虚拟路径会失败）；仅在 `runner.run()` 返回 `SpawnFailed(NotFound)` 且 `!path.exists()`，或 Git 返回退出码 `128` / `not a git repository` 时映射为 `GitError::NotAGitRepo`。
- **macOS `/var` → `/private/var` 路径规范化**：
  - macOS 上 `TempDir::new()` 返回 `/var/folders/...`，而 `git rev-parse --path-format=absolute --show-toplevel` 解析符号链接返回 `/private/var/folders/...`。`MockRepo` 与 `MockWorkspace` 在初始化目录后统一执行 `fs::canonicalize`，确保夹具路径与 `GitRepo::toplevel()` 在 macOS / Linux 上严格相等。
- **将真实 Git 集成测试放在 `crates/mock-repo/tests/mogit_git_integration.rs`**：
  - `mock-repo` 依赖 `mogit-git`（复用 `ProcessGitRunner`、`Oid`、`GitError`、`GitRepo`），若 `mogit-git` 再将 `mock-repo` 加为 `dev-dependencies` 会引入 Cargo 循环依赖或双版本编译开销；将联合集成测试放在 `mock-repo/tests/` 既保持依赖图严格单向无环，又能用 `cargo test --workspace` 一次性覆盖所有真实 Git 原语。

### 3. 重点、难点与攻克实录
- **难点 1：Porcelain v2 `-z` 与 `diff --numstat -z` / `--name-status -z` 的无损解析**
  - 普通 `split_whitespace()` 在含空格或中文文件名场景下必然破坏路径。我们在 `parse.rs` 中严格按 Git 规范分字段计数切分：Porcelain v2 普通条目 `1 ` 用 `splitn(9, ' ')`、重命名条目 `2 ` 用 `splitn(10, ' ')` 并额外消费紧随其后的 NUL 原始路径 token（避免把旧路径误解析为下一条记录）、冲突条目 `u ` 用 `splitn(11, ' ')`、未跟踪 `? ` 用 `strip_prefix("? ")`；`diff --numstat -z` 识别重命名时第三个 `\t` 后为空串的格式并连续消费 `<old>\0<new>\0`，同时对二进制文件 `-\t-\t` 仅计入文件数而不解析整数。
- **难点 2：远端错误分类优先级与 `clippy::too_many_arguments` 修复**
  - SSH 公钥认证失败时 Git 同时输出 `Permission denied (publickey).` 与 `fatal: Could not read from remote repository.`，若先匹配网络错误关键词会把鉴权失败误判为 `NetworkError`。因此在 `classify_remote_error` 中严格按 `NonFastForward`（仅 push）→ `AuthFailed` → `NetworkError` → `CommandFailed` 顺序分类。
  - 首次运行 `cargo clippy --workspace --all-targets -- -D warnings` 时触发了 `clippy::too_many_arguments`（8/7 参数），随即将分散的 `(cmd, exit_code, stdout, stderr)` 重构为直接传入 `out: GitOutput`，参数降至 5 个且无需 `#[allow(...)]`。
- **难点 3：`preview_merge` 缺失 `source` 引用时的错误语义**
  - 实测复盘发现 `preview_merge` 仅预先 `resolve_tree(target)`，当 `source` 不存在时 `git merge-tree` 以退出码 `128` 输出 `Not a valid object name`，若直接透传会落入 `CommandFailed`。在不增加额外 Git 子进程的前提下，对 `stderr` 匹配 `not a valid object name` 映射为 `GitError::RefNotFound`。
- **难点 4：历史 V0–V4 配置契约对齐**
  - 通过只读检视 `HEAD:src/core/config/config_v{0..4}.rs`，确认 V0 不含 `version` 字段且键名为 `main_branch`/`prod_branch`，V1/V2 使用 `need_fetch_branches`，V3 改名为 `protected_branches`，V4 改为 `main`/`prod`/`protected`/`used_branches`。据此编写 `MockWorkspace::write_legacy_config_v0..v4`，为 M2 配置迁移测试提供完全保真的夹具。

### 4. 可审计验收证据（M1）
- **格式与静态检查**：
  - `cargo fmt --all -- --check`：通过（0 差异）
  - `cargo clippy --workspace --all-targets -- -D warnings`：通过（0 警告）
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`：通过（验证 `mogit-git` 的 `serde` 与 `test-utils` 特性零警告）
- **测试通过总数：`35 passed; 0 failed; 0 ignored`**（`cargo test --workspace`）：
  - `mogit-git` 单元测试（19 passed）：
    - `cmd::tests::{builds_flags_options_and_pathspecs, empty_pathspecs_does_not_insert_separator}`
    - `model::tests::oid_validates_sha1_and_sha256_and_rejects_invalid`
    - `parse::tests::{parses_various_git_version_strings, parses_status_porcelain_v2_z_with_utf8_spaces_and_renames, parses_diff_numstat_z_with_renames_and_binary_files, parses_diff_name_status_z_with_renames_and_copies, parses_merge_tree_clean_no_change_and_conflict, classifies_remote_errors_with_auth_precedence}`
    - `runner::tests::{process_runner_isolates_non_interactive_env_and_allows_overrides, process_runner_kills_command_on_timeout, process_runner_pipes_stdin_and_closes_eof, fake_runner_records_invocations_and_replays_responses}`
    - `repo::tests::{check_git_version_accepts_2_38_and_rejects_2_37, compare_refs_handles_all_five_relations_via_fake_runner, merge_no_worktree_rejects_checked_out_target_branch, merge_no_worktree_executes_object_db_sequence_and_cas_update, push_maps_non_fast_forward_error, merge_no_worktree_maps_cas_failure_to_ref_update_conflict}`
  - `mock-repo` 单元测试（2 passed）：
    - `tests::{creates_temporary_workspace_directory, builds_multi_repo_workspace_with_bare_remotes}`
  - `mock-repo/tests/mogit_git_integration.rs` 真实 Git 集成测试（9 passed，系统 `git 2.54.0`）：
    - `real_git_version_meets_minimum_requirement`
    - `open_handles_normal_repo_linked_worktree_and_non_git_dir`
    - `compare_refs_covers_all_five_relations_including_orphan_branch`
    - `preview_merge_detects_clean_clean_no_tree_change_and_conflict`
    - `merge_no_worktree_succeeds_while_dirty_on_feature_and_guards_checked_out_target`
    - `status_and_diffs_handle_utf8_spaced_paths_renames_and_binary_files`
    - `worktree_merge_conflict_continue_abort_and_push_non_fast_forward_recovery`
    - `mock_workspace_writes_v0_through_v5_config_fixtures`
    - `merge_no_worktree_conflict_leaves_refs_unchanged_and_rebase_conflict_aborts_cleanly`
  - 既有基线测试（5 passed）：`mogit-cli`（3）、`mogit-core`（1）、`mogit-tui`（1）
- **依赖隔离与红线检查**：
  - `mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo` 禁用依赖 `cargo tree` 均为 0 匹配；`mogit -e normal` 不含 `mock-repo` / `ring-buffer` / `comfy-table` / `tokio`（0 匹配）。
  - `grep -rnE 'println!|eprintln!|dbg!' crates/mogit-git crates/mogit-core`：0 匹配。
  - `git diff config.toml`：空（根目录 `config.toml` 零变更）。

---

## M2 复盘与思考实录：`mogit-core` Config V5 & Core Primitives

### 1. 任务拆解
- **Config V5 单文件模型与纯函数式 V0–V4 兼容迁移（`crates/mogit-core/src/config/`）**：
  - `config/v5.rs`：落地 `ConfigV5`、`WorkspaceConfig`、`PoliciesConfig`（全部策略枚举与规范默认值：`missing_branch = skip`、`dirty_worktree = fail`、`merge_strategy = no_ff`、`no_worktree_merge = true`、`no_tree_change = warn_skip`、`push_noop = only_if_ahead`、`rejected_push = rebase_merges_once`、`merge_editor = none`、`restore = original`、`concurrency = 4`、`tier_delay_secs = 0`）、`RepoConfig`、`ProfileConfig`、`FlowConfig` / `FlowStep` 与 `StateConfig`（`used_branches` 上限 30 MRU）。
  - `config/legacy.rs` 与 `config/migrate.rs`：完整实现 `ConfigV0..ConfigV4` 结构体与纯函数式链式迁移 `V0 -> V1 -> V2 -> V3 -> V4 -> V5`（零磁盘写入、零 Git 调用、零交互提示、零 `current_dir()`、零无边界 `modules[0]` 索引）；自动推导唯一 `RepoConfig.name`（支持 `.` 及重名子路径消歧）、按纯数据规则在 `prod != main` 时合成 `[flows.prod]`，并通过 `RecentList::from_mru(30, ...)` 保序去重 `used_branches`。
  - `config/mod.rs`：实现向上逐级发现 `discover_config`（`.mogit/config.toml` 优先，其次按签名键严格识别历史根 `config.toml`，跳过无关应用的 `config.toml`）、`load_workspace_config`、`save_v5_atomic`（`<file>.tmp.<pid>.<seq>` + `sync_all()` + 原子 `rename`）、仅在 V5 源时写回状态的 `save_state_if_v5`，以及支持预览与落盘备份（`config.toml -> config.toml.bak`）的 `migrate_legacy_config`。
- **独占工作区锁、有界并发与拓扑排序（`lock.rs` / `concurrency.rs` / `topology.rs`）**：
  - `lock.rs`：基于 Rust 1.94 标准库 `std::fs::File::try_lock()` 零新增依赖实现 `WorkspaceLock::acquire`（写入 PID、竞争映射为 `CoreError::WorkspaceLocked`、Drop 释放）与 `check_unlocked_if_exists`（不创建 `.mogit/` 目录的前提下检测既有锁争用）。
  - `concurrency.rs`：基于 `std::thread::scope` + `AtomicUsize` 实现 `parallel_map`，严格限制线程数为 `concurrency.max(1).min(items.len())` 并保持输入顺序确定性输出。
  - `topology.rs`：实现 `select_repos`（三色 DFS 计算 `depends_on` 派生 `push_tier`、拦截未知依赖与环依赖、`profile` / `--repos` / `--exclude` 过滤，按 `(effective_push_tier, original_index)` 稳定排序）。
- **结构化报告模型与端口抽象（`report.rs` / `ports.rs`）**：
  - `report.rs`：落地面向 `ExecutionReport`（Schema v1）的全部 `Serialize`/`Deserialize` 领域模型（`OverallStatus`、`WorkspaceSummary`、`SummaryCounts`、`RepoSnap`、`MergeMode`、`RepoAction`、`PushStatus`、`IssueSeverity`、`IssueCode`、`Issue`、`RawCommandOutput`、`CompareInfo`、`RepoReport`、`CheckpointMeta`、`ExecutionReport`）。
  - `ports.rs`：落地 `CoreEvent`、`EventSink` / `NoopEventSink`、`InteractionError`、`BranchChoice`、`InteractionProvider` / `NonInteractiveProvider`，并在 `CoreError` 中增加 `Interaction(#[from] InteractionError)` 以便上层 CLI 将非交互缺参精确映射为退出码 `4`。
- **核心多仓操作原语（`crates/mogit-core/src/ops/`）**：
  - 实现基于泛型 `&R`（`R: GitRunner + ?Sized`）的 `status`（纯只读 + `--fetch` / `--compare`）、`fetch`（并发 `--prune` + `--ff-only` 且严守 `workspace.protected` 护栏）、`switch`（前置净树/缺分支双阶段校验 + `skip|fail` + 交互回退 + 仅 V5 写回 `[state]`）、`commit`（拒绝空消息/空映射/通配符 `.` / `-A` / `--all`、显式暂存 + `diff_check(false)` & `diff_check(true)` 冲突标记拦截）、`rename`（UTF-8 `chars()` 安全 `common_prefix` + `workspace.protected` 阻断护栏）、`init`（扫描根 `.` 与直系子仓库生成相对路径 V5 配置且拒绝覆盖）、`exec`（`argv` 与 `--shell` 确定性顺序执行并透传非零退出码）以及 `config migrate` 报告封装。

### 2. 实现思路与架构权衡
- **用零成本适配器 `RunnerRef<'a, R>` 解除 `R: Clone` 约束**：
  - `GitRepo::open` 按值持有 `R: GitRunner`，若在并发多仓操作中要求调用方传入 `R: Clone`，会限制测试替身或 `&dyn GitRunner` 的直接复用。我们在 `ops/mod.rs` 内置极薄的 `struct RunnerRef<'a, R: GitRunner + ?Sized>(&'a R)` 实现 `GitRunner`，使所有 `ops::run_*` 函数仅需借用 `runner: &R` 即可并发打开多个 `GitRepo`。
- **无第三方时间库实现规范 `run_id`（`YYYYMMDD-HHMMSS-xxxx`）**：
  - 在不向 `Cargo.lock` 引入 `chrono` / `uuid` / `rand` 的红线约束下，采用 `std::time::SystemTime` 配合 Howard Hinnant 的 civil-from-days 纯整数日期换算与进程 PID + 原子序号混淆生成 4 位十六进制后缀，直接对齐 `architecture.md` §5.4 的格式规范。
- **只读与 `--dry-run` 严格不污染历史工作区目录**：
  - 历史 V0–V4 工作区根目录下仅有 `config.toml` 而无 `.mogit/`。因此 `load_workspace_config`、`run_status`（未传 `--fetch`）与 `run_config_migrate(write = false)` 全程零落盘；mutating 命令的 `--dry-run` 仅调用 `WorkspaceLock::check_unlocked_if_exists`（当 `.mogit/lock` 已存在时及时报锁冲突，不存在时不创建 `.mogit/`），从而同时满足场景 #13（零目录污染）与场景 #14（锁争用检测）。
- **显式 `--repos` 与默认 `profile` 的过滤语义**：
  - 当用户未指定 `--profile` 但显式指定 `--repos` 时，跳过 `default_profile` 的标签过滤，直接从全量配置仓中按 `--repos` 选取（若同时传 `--profile` 与 `--repos` 则取交集），避免用户显式点名一个非默认 tag 的仓库时被隐式过滤掉。

### 3. 重点、难点与攻克实录
- **难点 1（真实集成测试捕获的深层缺陷）：`git status` 默认折叠未跟踪子目录导致 UTF-8 嵌套路径丢失（Scenario #12）**
  - **现象**：首次运行 `m2_core_integration` 时，其余 9 个集成测试全部一次通过，唯独 `scenario_12_utf8_chinese_branches_and_spaced_filenames` 失败，断言报错：`expected exact UTF-8 path in ["文档 目录/"]`。
  - **根因**：`git status --porcelain=v2 --branch -z` 默认行为等价于 `-u normal`，会将新创建的整个未跟踪子目录折叠为 `"文档 目录/"` 而非展开其内的 `"文档 目录/开发 笔记.txt"`。这不仅导致 `mogit status --json` 无法向 AI Agent 暴露新建目录内的精确文件路径，还会导致紧随其后的 `mogit commit --files-json` 在核对 `dirty_files` 时误判该文件无变更！
  - **攻克**：双端纵深修复——一方面在 `crates/mogit-git/src/repo.rs` 的 `GitRepo::status()` 中补充 `--untracked-files=all`，确保 Porcelain v2 无损返回每个未跟踪文件的精确路径；另一方面在 `crates/mogit-core/src/ops/commit.rs` 中额外支持对以 `/` 结尾的目录条目做前缀匹配作为防御性兜底。修复后 `scenario_12` 一次性全链路通过（`status` → `commit` → `rename` 均精确识别 UTF-8 与空格路径）。
- **难点 2：`clippy::suspicious_open_options` 捕获锁文件截断竞态隐患**
  - 首次运行 `cargo clippy --workspace --all-targets -- -D warnings` 时，在 `lock.rs` 的 `OpenOptions::new().create(true).read(true).write(true)` 上触发了 `clippy::suspicious_open_options`。
  - 审视后确认此处必须显式使用 `.truncate(false)`（绝不能 `.truncate(true)`），因为若在 `try_lock()` 成功之前就截断文件，竞争失败的进程会清空当前持锁进程的 PID 信息；仅在 `try_lock()` 返回 `Ok(())` 后再调用 `file.set_len(0)` 写入本进程 PID，彻底消除竞态。
- **难点 3：`finish_report` 参数膨胀与闭包生命周期推断**
  - `ops/mod.rs` 的 `collect_branch_choices` 排序键闭包最初因返回借用 `&str` 触发了编译器高阶生命周期推断错误，改为独立具名内部函数 `choice_sort_key` 后自然通过生命周期省略规则；同时将 `finish_report` 的 `(status, exit_code)` 合并为元组 `outcome: (OverallStatus, u8)`，消除 `clippy::too_many_arguments`（7/7 参数，零 `#[allow]`）。
- **难点 4：Workspace 增量元数据缓存陈旧排查**
  - 首次执行 `cargo check --workspace` 时出现 `mogit_git` 旧 M0 导出缓存残留，执行 `cargo clean -p mogit-git` 后立即恢复正常编译，说明跨里程碑切换 feature 组合时若出现异常符号缺失应及时清理目标 crate 的增量 `.rmeta`。

### 4. 可审计验收证据（M2）
- **格式与静态检查**：
  - `cargo fmt --all -- --check`：通过（0 差异）
  - `cargo clippy --workspace --all-targets -- -D warnings`：通过（0 警告）
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`：通过（0 警告）
- **测试通过总数：`60 passed; 0 failed; 0 ignored`**（`cargo test --workspace`）：
  - `mogit-core` 新增/更新单元测试（16 passed）：
    - `tests::{recent_list_deduplicates_promotes_and_caps_capacity, recent_list_from_mru_preserves_first_seen_order_and_caps}`
    - `config::v5::tests::{policies_defaults_match_spec, state_config_records_mru_and_caps_at_30}`
    - `config::migrate::tests::{pure_migration_v0_with_empty_modules_never_panics, migration_disambiguates_duplicate_module_basenames_and_dot_root}`
    - `config::tests::{discover_skips_unrelated_config_toml_and_finds_parent_dot_mogit, save_state_if_v5_never_modifies_legacy_root_config}`
    - `lock::tests::{check_unlocked_does_not_create_dot_mogit_dir, exclusive_lock_blocks_contending_acquire_and_check_until_dropped}`
    - `concurrency::tests::{parallel_map_preserves_order_and_respects_concurrency_bound, parallel_map_handles_empty_and_zero_concurrency}`
    - `topology::tests::{derives_tiers_from_depends_on_and_sorts_deterministically, rejects_dependency_cycles_and_unknown_dependencies, applies_profile_repos_and_exclude_filters}`
    - `ops::rename::tests::common_prefix_is_utf8_char_boundary_safe`
  - `mogit-core/tests/m2_core_integration.rs` 真实 Git 多仓集成测试（10 passed，覆盖 Scenarios #12、#13、#14 及全部核心原语）：
    - `scenario_12_utf8_chinese_branches_and_spaced_filenames`
    - `scenario_13_legacy_v0_to_v4_readonly_and_explicit_migrate_write`（含实测只读加载本仓库真实根 `config.toml`）
    - `scenario_14_workspace_lock_contention`
    - `topology_depends_on_tier_derivation_and_cycle_rejection`
    - `status_compare_and_fetch_ff_only_respects_protected_branches`
    - `switch_missing_branch_skip_vs_fail_and_dirty_worktree_guard`
    - `commit_explicit_staging_rejects_wildcards_and_diff_check_conflict_markers`
    - `rename_enforces_protected_branch_guardrail`
    - `init_scans_workspace_and_refuses_overwrite`
    - `exec_runs_argv_and_shell_deterministically_and_propagates_nonzero_exit`
  - 既有测试全量回归通过（34 passed）：`mogit-git`（19）、`mock-repo` 单元（2）、`mock-repo/tests/mogit_git_integration.rs`（9）、`mogit-cli`（3）、`mogit-tui`（1）
- **依赖隔离与红线检查**：
  - `mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo` 的 `cargo tree` 禁用依赖检查均为 `0` 匹配；`cargo tree -p mogit -e normal` 不含 `mock-repo` / `ring-buffer` / `comfy-table` / `tokio`（`0` 匹配）。
  - `grep -rnE 'println!|eprintln!|dbg!' crates/mogit-git crates/mogit-core`：`0` 匹配。
  - `git diff config.toml`：空（根目录历史 V4 `config.toml` 零变更）；`crates/mogit-core/Cargo.toml` 零新增外部 crate。

---

## M3：双轨合并引擎、检查点与分层推送（`Dual-Track Merge Engine & Checkpoints`）

### 1. 任务拆解

- **检查点与审计日志持久化（`crates/mogit-core/src/checkpoint.rs`）**：
  - 定义 `CheckpointState`、`RepoCheckpoint`、`PlannedRepoAction`、`RepoCheckpointState`、`HistoryEntry` 全量 `Serialize`/`Deserialize` 模型。
  - 实现原子落盘 `save_checkpoint`（`.tmp.<pid>.<seq>` + `sync_all` + `rename` 同步写入 `.mogit/runs/<run_id>.json` 与 `.mogit/runs/latest.json`）、`load_checkpoint`、`load_latest_checkpoint_if_exists`、`has_active_resumable_run`（严格零副作用，缺失时不创建 `.mogit/`）及追加式 `append_history`（`.mogit/history.jsonl`），并校验 `run_id` 防止路径穿越。
- **共享分层推送与独立 `push` 引擎（`crates/mogit-core/src/ops/push.rs`）**：
  - 抽象 `execute_tiered_push` 共享内核，供 `merge`、`resume` 与独立 `push` 复用：按 `effective_push_tier` 升序分批（`BTreeMap<u32, Vec<usize>>`），批内 `parallel_map` 有界并发推送，批间按 `tier_delay_secs` 延迟；若低层 tier 出现冲突或失败则立即阻断高层依赖仓库推送。
  - 实现 `RejectedPushPolicy::RebaseMergesOnce`：`NonFastForward` 拒绝后自动 `fetch` → 检查干净工作树 → 切至目标分支（标记 `switched_worktree = true`）→ `git rebase --rebase-merges <remote>/<target>` → 冲突则暂停并持久化可恢复检查点（退出码 `2`），成功则校验合并提交父母数（`parents.len() == 2`）并单次重试推送（标记 `PushStatus::RebasedAndPushed`）。
  - 实现独立 `run_push`：支持 `--branch`、`PushNoopPolicy::OnlyIfAhead` / `Always`、`--set-upstream`、`--dry-run` 及状态守恒还原。（*历史注：M3 初版曾支持无参自动发现最近合并目标分支；后续 V5 正式语义已收敛为：无参 `mogit push` 始终只推各仓当前检出分支，推送指定目标分支请显式传 `mogit push --branch <target>`。*）
- **双轨合并引擎（`crates/mogit-core/src/ops/merge.rs`）**：
  - 统一实现 `run_merge`（零 `if prod` 业务特判，纯数据 `[flows]` 多步路由与 `--from`/`--to` 或交互选择同等处理）：
    1. 作用域过滤、锁获取（`dry_run && no_fetch` 走只读锁探测）、未完成可恢复检查点拦截（`WorkspaceLocked`，退出码 `5`）、前置 `InProgressOp` 检查。
    2. 并发 `fetch`、本地目标分支初始化/快进同步与分叉拦截（`TargetDivergedFromRemote`）、三级 `source_ref` 解析（`refs/heads/` → `refs/remotes/` → 通用 rev）与 `MissingBranchPolicy` 策略。
    3. 并发只读 `compare_refs` + `preview_merge` 图与树预览，按 `NoTreeChangePolicy`（`WarnSkip`/`Fail`/`Merge`）和双轨判定选择 `MergeNoWorktree`（`HEAD != target` 且 `NoFf`）或 `MergeWorktree`（`HEAD == target` 或显式退化）。
    4. 变更前闸门（Blocker 退出码 `3`；冲突默认零变更退出码 `2`，`--materialize-conflicts` 仅校验冲突仓干净工作树并仅切出冲突仓落盘 `MERGE_HEAD` 与可恢复检查点，非冲突仓完全不动）。
    5. 并发执行双轨合并、按策略决策推送、分层推送与 Step 7 普遍状态守恒（仅还原 `switched_worktree == true` 的仓库，绝不触碰 `NoWorktree` 仓库工作树）+ 三项不变量校验（`all_merges_two_parent` / `all_contained` / `all_restored`）。
- **检查点恢复与安全回滚（`crates/mogit-core/src/ops/{resume,abort}.rs`）**：
  - `run_resume`：前置检验全部 `PausedConflict` 仓均无残留 `unmerged_files`（否则保持 `resumable = true` 返回退出码 `2`）→ 自动识别 `Merging` / `Rebasing` / 已提交状态执行 `merge --continue` / `rebase --continue` → 并发补完 `Pending` 仓 → 按 `push_intent` 分层推送未推仓库 → 普遍状态守恒与不变量校验 → 收口 `resumable = false`。
  - `run_abort`：中止在途 merge/rebase → 对已移动但**未推送**的本地目标引用执行安全回滚（当前检出用 `reset --hard`，非检出用 CAS `update-ref`）→ 对**已推送**仓库（依据 `push_status` 或远端跟踪分支祖先关系双重判定）严禁重置或强推，输出 `RepoAction::AbortedSkippedAlreadyPushed` 与 `IssueCode::AlreadyPushedCannotAutoRollback` 告警 → 还原全部切出工作树并收口 `resumable = false`。
- **真实 Git 端到端集成验收（`crates/mogit-core/tests/m3_merge_engine.rs`）**：
  - 使用 `mock-repo` 编写 12 组真实 Git 多仓集成测试，完整覆盖规格书 Scenarios #1–#11 以及 `--dry-run`、非交互缺失参数与 `RebaseConflict` 后 `resume` 全链路。

### 2. 实现思路与架构权衡

- **检查点状态机与本地 `mogit merge` 非阻塞语义**：只有产生真实需要人工/Agent 介入的冲突现场（物化 `MERGE_HEAD` 冲突或推送重试触发的 `RebaseConflict`）才将 `checkpoint.resumable` 置为 `true`；正常的本地 `mogit merge` 以 `status = Succeeded, resumable = false, push_intent = false` 收口，确保紧随其后的独立 `mogit push` 或新的 `mogit merge` 不会被误拦。
- **两步法（本地 `mogit merge` → `mogit push --branch <target>`）的目标分支衔接**：由于 `mogit merge` 在 `HEAD != target` 场景下走零检出 `NoWorktree` 轨道，合并后所有仓库仍停留在 `feature` 分支（甚至带有脏文件）。（*历史注：M3 初版曾尝试让无参 `mogit push` 自动猜上次合并目标分支；为避免用户日常执行 `mogit push` 时误推其他分支，V5 正式协议已改为无参 `mogit push` 固定推当前检出分支，两步法发布统一使用显式 `mogit push --branch <target>`。*）
- **推送重试 `rebase --rebase-merges` 后的不变量适配**：当 `RejectedPushPolicy::RebaseMergesOnce` 触发 `git rebase --rebase-merges <remote>/<target>` 时，Git 会在新的远端 tip 之上重放侧分支提交并重建合并提交 `M'`，导致 `M'` 的第二父提交是重写后的新 OID，而非原始 `source_oid`（故 `merge-base --is-ancestor <source_oid> <M'>` 为假）。我们在 `RepoCheckpoint` 中记录 `rebased_on_push_retry = true`，在 Step 7 `verify_merge_invariants` 中对该类仓库改验 `commit_parents == 2`（并在测试中直接断言 `parents[0] == remote_tip` 且 `parents.len() == 2`），既不误报又严格守住合并拓扑语义。
- **零外部依赖扩展**：全部检查点原子写、时间戳、分层延迟、JSONL 历史日志与并发执行均基于 Rust 标准库与既有 `serde`/`serde_json`，`crates/mogit-core/Cargo.toml` 零新增依赖。

### 3. 重点、难点与攻克实录

1. **真实 Git 内部状态陷阱：`rebase --rebase-merges` 冲突时 `MERGE_HEAD` 与 `rebase-merge/` 共存导致误判（L1 根因修复）**
   - **现象**：在新增测试 `merge_dry_run_preconditions_and_rebase_conflict_resume` 验证「推送触发 `RebaseConflict` → 人工解决冲突 → `mogit resume`」链路时，`run_resume` 意外返回退出码 `1`，错误显示 `git merge --continue` 成功在 detached HEAD 上生成提交，随后 `git switch` 报 `exit 128`，且 `after` 快照显示仓库仍处于 `InProgressOp::Rebasing`！
   - **根因定位**：`git rebase --rebase-merges` 在重放待办清单中的 `merge -C <commit> <label>` 指令并遭遇冲突时，会调用底层 merge 引擎并在 `.git/` 下同时留下 `rebase-merge/` 与 `MERGE_HEAD` 两个标记文件。然而 `crates/mogit-git/src/repo.rs` 中 `GitRepo::detect_in_progress()` 原本先检查 `MERGE_HEAD` 再检查 `rebase-merge`/`REBASE_HEAD`，导致在途操作被错误识别为 `InProgressOp::Merging`，进而让 `resume` 错误调用 `git merge --continue` 而非 `git rebase --continue`（同理也会影响 `abort` 对 `rebase-merges` 冲突的判定）。
   - **修复方案**：调整 `GitRepo::detect_in_progress()` 的检测优先级，将 `REBASE_HEAD` / `rebase-merge` / `rebase-apply` 置于 `MERGE_HEAD` 之前并补充规范注释。修复后，不仅 `resume` 正确执行 `git rebase --continue` 并完成推送与分支还原，`abort` 也能精确调用 `git rebase --abort`。
2. **真实 Git 1 秒时间戳粒度导致的 Cherry-Pick SHA-1 碰撞偶现失败（Scenario #6 测试确定性加固）**
   - **现象**：首次单跑 `m3_merge_engine` 时 `scenario_06_cherry_pick_clean_no_tree_change_policies` 通过，但在全量 `cargo test --workspace` 高速并发执行时偶现失败——`warn_skip` 分支未出现 `IssueCode::NoTreeChange`。
   - **根因定位**：`feature` 与 `prod` 原本共享完全相同的初始父提交；当 `commit_file` 与紧随其后的 `cherry_pick` 落在**同一个 Unix 秒**内执行时，两次提交拥有完全一致的 parent、tree、author/committer 身份与秒级时间戳，Git 计算出**完全相同的 SHA-1 OID**，使 `compare_refs` 命中 `RefRelation::Same`（走 `AlreadyMerged` 跳过）而非 `Diverged` + `CleanNoTreeChange`！
   - **修复方案**：在 `prod` 上先提交一个独立文件再执行 `cherry_pick`，确保两条历史在图拓扑上必然分叉（不同 parent、不同 OID）而合并树完全等价，彻底消除墙钟秒边界抖动。
3. **Scenario #9 双子场景与全真实 Git 已推送保护验证**
   - **难点**：既要验证未推送本地合并的 CAS `update-ref` 回滚，又要验证「部分仓已推送远端 + 后续仓冲突」时 `abort` 严拒回滚已推送仓。
   - **攻克**：Sub-case B 利用 `push_tier = 0`（`r1`）与 `push_tier = 1, depends_on = ["r1"]`（`r2`）构造 100% 真实 Git 分层推送：`r1` 正常合并并推送至 bare remote，`r2` 推送遭遇 `NonFastForward` 并在 `rebase --rebase-merges` 中触发真实 `RebaseConflict` 暂停；随后调用 `run_abort`，实测 `r2` 完整中止 rebase、回滚本地 `prod` 并还原回 `feature`，而 `r1` 触发 `RepoAction::AbortedSkippedAlreadyPushed` + `IssueCode::AlreadyPushedCannotAutoRollback` 且远端与本地提交纹丝不动。
4. **Rust 2024 `clippy::collapsible_if` 适配**
   - `verify_merge_invariants` 初版嵌套了三层 `if let`，`cargo clippy --workspace --all-targets -- -D warnings` 提示改用 Rust 2024 `let`-chains 折叠；重构后默认特性与 `--all-features` 双重 clippy 均零警告通过。

### 4. 可审计验收证据

- **格式化与静态检查**：
  - `cargo fmt --all -- --check`：exit `0`
  - `cargo clippy --workspace --all-targets -- -D warnings`：exit `0`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`：exit `0`
- **测试通过总数：`75 passed; 0 failed; 0 ignored`**（`cargo test --workspace`）：
  - `mogit-core` 单元测试新增 3 项（共 19 passed）：
    - `checkpoint::tests::has_active_resumable_run_never_creates_dot_mogit`
    - `checkpoint::tests::save_load_and_resumable_roundtrip`
    - `checkpoint::tests::append_history_writes_valid_jsonl_lines`
  - `mogit-core/tests/m3_merge_engine.rs` 真实 Git 集成测试新增 12 项（12 passed，完整覆盖 Scenarios #1–#11 + 进阶场景）：
    - `scenario_01_zero_checkout_merge_while_dirty_on_feature`
    - `scenario_02_head_equals_target_fallback_to_worktree_merge`
    - `scenario_03_partial_repo_missing_source_branch_skip_and_fail_policies`
    - `scenario_04_already_merged_skip_even_when_target_has_newer_commits`
    - `scenario_05_unrelated_histories_orphan_branch_blocked`
    - `scenario_06_cherry_pick_clean_no_tree_change_policies`
    - `scenario_07_predicted_conflict_halts_pre_mutation`
    - `scenario_08_materialize_conflict_and_resume_restores_all_repos`
    - `scenario_09_abort_safety_and_already_pushed_protection`
    - `scenario_10_two_step_no_push_and_standalone_tiered_push`
    - `scenario_11_push_non_fast_forward_rebase_merges_once_and_flow_route`
    - `merge_dry_run_preconditions_and_rebase_conflict_resume`
  - 既有测试全量回归通过（44 passed）：`mogit-git`（19）、`mogit-cli`（3）、`mogit-core/tests/m2_core_integration.rs`（10）、`mogit-tui`（1）、`mock-repo` 单元（2）、`mock-repo/tests/mogit_git_integration.rs`（9）
- **依赖隔离与红线检查**：
  - `mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo` 的 `cargo tree` 禁用依赖检查均为 `0` 匹配；`cargo tree -p mogit -e normal` 不含 `mock-repo` / `ring-buffer` / `comfy-table` / `tokio`（仅存在 `clap` 内部传递的 `clap_derive` proc-macro，零直接依赖）。
  - `grep -rnE 'println!|eprintln!|dbg!' crates/mogit-git crates/mogit-core`：`0` 匹配。
  - `git diff config.toml`：空（根目录历史 V4 `config.toml` 零变更）；未新增任何外部 crate。

---

## M4: `mogit-cli` + Gradle 风格双区 `mogit-tui` + 全部 15 个端到端验收场景

### 1. 任务拆解

- **Gradle 风格主屏幕双区终端 UI（`crates/mogit-tui`）**：
  - `format.rs`：实现 100% 确定性、基于 `writer: &mut impl std::io::Write` + `use_color: bool` 的上区事实流格式化器（`format_repo_settled`、`format_run_summary`、`format_error_line`）。严禁任何 `comfy-table` 或重型边框字符（`╔═╗`/`┌─┐`），`use_color == false` 时严格零 `\x1b` 转义符；覆盖 `Merged`（含 `no-worktree`/`worktree`、短 OID 区间、`+ins -del`、最多 8 个变更文件 + `... (+N more)` 溢出摘要及推送行 `↑`）、`Pushed`、`Skipped`（含 `NoTreeChange` 告警）、`ConflictPredicted`/`PausedConflict`（直出精确冲突路径）、`Blocked`/`Failed`、`Ok`/`Switched`/`Fetched`/`Committed`/`Renamed`/`Executed`/`Aborted`/`AbortedSkippedAlreadyPushed`/`Planned`，以及 `--verbose` 原始 Git 输出附加。
  - `sink.rs`：实现 `DualZoneEventSink`（实现 `mogit_core::EventSink`）：TTY 模式下基于主屏幕 `indicatif::MultiProgress` 渲染无边框下区实时进度条（每活跃仓 1 行），仓库收口时移除对应 spinner 并通过 `mp.println()` 写入上区滚动历史；`RunFinished` 与 `Drop` 及交互前 `clear_live_zone()` 彻底清除下区瞬态行；非 TTY 模式下自动关闭 `MultiProgress`，退化为纯文本零 ANSI 事实流，并提供 `new_plain` 便于缓冲区单元测试。
  - `prompt.rs`：实现 `InquireProvider`（实现 `mogit_core::InteractionProvider`），每次交互提示前自动调用 `clear_live_zone()` 防止进度条与菜单重叠；分支单选/多选以 `<branch>  [<coverage>/<total>]` 展示覆盖度并启用 Vim 模式与 10 行分页；精确映射 `OperationCanceled`/`OperationInterrupted` 至 `InteractionError::Cancelled`。
- **完整 CLI、JSON Envelope v1、JSONL 流式输出与退出码 `0..=5`（`crates/mogit-cli`）**：
  - `envelope.rs`：定义符合 `docs/spec/architecture.md` §5.4 的 `JsonEnvelope`（`schema_version = 1`）、`JsonlEventSink`（每事件 1 行紧凑 JSON，线程安全无交错、零 ANSI）及防御性 `strip_ansi`。
  - `dispatch.rs`：对接全部 12 个子命令（`init`、`status`、`fetch`、`switch`/`checkout`、`commit`、`merge`/`deploy`、`push`、`resume`、`abort`、`rename`、`exec`/`manual`、`config migrate`）至 `mogit-core`；执行 Git 子命令前调用 `mogit_git::check_git_version(&ProcessGitRunner)`；`commit` 严格解析 `--files-json` / `--files-file` 为 `BTreeMap<String, Vec<String>>`（缺省即返回退出码 `4`）；建立 `CoreError` 至退出码 `0..=5` 与 `IssueCode` 的精确映射。
  - `lib.rs`：使用 `Cli::try_parse_from`（绝不调用 `Cli::parse()`），即便参数解析阶段报错，只要原始参数（`--` 之前）含 `--json`/`--jsonl` 亦在 `stdout` 输出合法 `schema_version = 1` JSON 错误信封（退出码 `4`、零 `\x1b`）；严格执行机器模式判定，仅在人类交互模式下调用一次 `color_eyre::install()`。
- **15 个必过真实二进制端到端验收场景（`tests/e2e_scenarios.rs`）**：
  - 在根包 `Cargo.toml` 的 `[dev-dependencies]` 引入 `mock-repo` 等测试依赖（保持 `mogit` 正常依赖树零污染）。
  - 全部 15 个场景均通过 `std::process::Command::new(env!("CARGO_BIN_EXE_mogit"))` 启动真实编译后的 `mogit` 子进程，对退出码、JSON v1 信封、零 ANSI `stdout` 与本地/裸远端 Git 盘上状态进行端到端断言。

### 2. 实现思路与架构权衡

- **`Cli::try_parse_from` + `inspect_raw_args` 保障最外层 JSON 契约无死角**：若直接调用 `Cli::parse()`，当外部 Agent 误传非法参数（如 `mogit deploy --prod --json`）时，`clap` 会直接将带颜色的文本错误打印到 `stderr` 并以退出码 `2` 终止，破坏 `--json` 模式下「无论成功还是错误，`stdout` 必为合法 `schema_version = 1` JSON 且参数缺失/错误为退出码 `4`」的契约。改用 `Cli::try_parse_from(&raw_args)` 并在出错时扫描 `--` 之前的原始参数提取 `--json`/`--jsonl`/`-C`/`--profile`/子命令名，彻底堵住解析层契约缺口；同时对 `--help`/`--version` 仍放行返回 `0`。
- **人类/机器模式与 `color-eyre` 隔离**：通过 `std::sync::Once` 仅在 `!is_machine_mode(&cli)` 时安装 `color_eyre`，保证 `--json` / `--jsonl` / `--non-interactive` / 非 TTY stdin / `CI` 环境下既不加载 `color-eyre` 也不向 `stdout` 泄露任何 ANSI 转义符或 Banner；在非 JSON 的机器模式下自动切换为 `NonInteractiveProvider` + 纯文本 `DualZoneEventSink`，既不阻塞等待输入也不输出光标控制序列。
- **零新增外部 Crate**：全量功能复用 `Cargo.lock` 既有依赖与 Rust 1.94 标准库（`std::io::IsTerminal`、`std::fs::File::try_lock`、`std::sync::Once`、`std::time::Instant`），未修改 `Cargo.lock` 中任何外部依赖版本。

### 3. 重点、难点与攻克实录

1. **`inquire::Editor` 特性未启用导致的编译失败与零依赖修复**
   - **现象**：首次编译 `crates/mogit-tui` 时报错 `unresolved import inquire::Editor`，原因是根 `Cargo.toml` 锁定的 `inquire = "0.9.1"` 未开启 `editor` Cargo feature（且红线严禁新增 crate 或拉取新依赖）。
   - **修复**：在 `crates/mogit-tui/src/prompt.rs` 中将 `edit_message` 改用默认特性内置的 `inquire::Text::new(prompt).with_initial_value(initial)` 实现，既完整支持预填文本交互编辑，又保持零依赖扩展与全终端兼容。
2. **`mogit-git` 领域类型字段精确对齐**
   - **现象**：`crates/mogit-tui/src/format.rs` 初版匹配 `RefRelation::Unrelated` 为单元变体，且单元测试构造 `DiffStat` 使用了 `files_changed` 字段名，编译分别提示 `E0533` 与 `E0560`。
   - **修复**：对齐 `mogit-git` 真实定义改为 `RefRelation::Unrelated { .. }` 与 `DiffStat { files, insertions, deletions }`，随即 `mogit-tui` 6 项测试全绿通过。
3. **`clippy::large_enum_variant` 消除与零拷贝优化**
   - **现象**：运行 `cargo clippy --workspace --all-targets -- -D warnings` 时，`crates/mogit-cli/src/envelope.rs` 的 `JsonlRecord` 枚举因 `RunFinished { envelope: JsonEnvelope }` 占 249B 而 `Warning` 仅占 17B，触发 `clippy::large_enum_variant` 错误。
   - **修复**：将 `RunFinished` 改为借用生命周期引用 `envelope: &'a JsonEnvelope`，既将枚举尺寸降至常数级，又避免了额外 `Box` 堆分配。
4. **Scenario #12 首次端到端运行实测验证 `rename` 非交互护栏**
   - **现象**：15 个真实二进制 E2E 场景首次运行时 14/15 一次性通过，唯独 `scenario_12_utf8_chinese_branches_and_spaced_filenames` 在执行 `mogit rename --branches fs-feature/中文一,fs-feature/中文二 --to-prefix release/ --json` 时返回退出码 `4`（预期 `0`）。
   - **根因**：`mogit-core::ops::rename` 在未提供 `--from-prefix` 时会调用 `interaction.input_text("Prefix to replace", Some(computed_prefix))`，在非交互 `--json` 模式下按规范返回 `InteractionError::NonInteractiveRequired`（退出码 `4`），说明 CLI 与 Core 的非交互护栏严丝合缝！
   - **完善**：在 Scenario #12 中显式断言 `mogit_core::common_prefix(&["fs-feature/中文一", "fs-feature/中文二"]) == "fs-feature/中文"`（精确落在 UTF-8 字符边界），并传入 `--from-prefix fs-feature/中文 --to-prefix release/版本` 完成真实二进制重命名验证；15/15 场景随后全部通过。

### 4. 可审计验收证据

- **格式化、静态检查与发布构建**：
  - `cargo fmt --all -- --check`：exit `0`
  - `cargo clippy --workspace --all-targets -- -D warnings`：exit `0`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings`：exit `0`
  - `cargo build --release`：exit `0`（验证薄根包 `cargo install --path .` 发布构建无误）
- **测试通过总数：`99 passed; 0 failed; 0 ignored`**（`cargo test --workspace`）：
  - `mogit-tui` 单元测试（6 passed，新增 5 项）：
    - `format::tests::formats_merged_repo_with_overflow_files_and_push_line`
    - `format::tests::formats_skipped_conflicted_failed_and_verbose_outputs`
    - `format::tests::formats_run_summary_and_error_line_cleanly`
    - `sink::tests::non_tty_plain_sink_emits_only_clean_fact_stream_without_ansi`
    - `prompt::tests::formats_branch_choice_with_repo_coverage`
    - `tests::writes_summary_line_into_buffer`
  - `mogit-cli` 单元测试（7 passed，新增 4 项）：
    - `envelope::tests::strip_ansi_removes_escape_sequences`
    - `envelope::tests::jsonl_sink_emits_one_valid_json_object_per_line_with_zero_ansi`
    - `envelope::tests::error_envelope_has_required_v1_schema_fields`
    - `tests::inspects_raw_args_for_json_flag_and_subcommand_before_double_dash`
    - `tests::rejects_removed_squash_subcommand`
    - `tests::rejects_removed_prod_flag_on_deploy`
    - `tests::parses_retained_aliases_and_flow_flags`
  - 根包真实二进制端到端测试 `tests/e2e_scenarios.rs`（15 passed，全量覆盖规格书 Scenarios #1–#15）：
    - `scenario_01_zero_checkout_merge_while_dirty_on_feature`
    - `scenario_02_head_equals_target_worktree_fallback`
    - `scenario_03_partial_repo_missing_source_branch_skip_and_fail`
    - `scenario_04_already_merged_skip_and_not_pushed`
    - `scenario_05_unrelated_histories_exit_3_zero_mutations`
    - `scenario_06_cherry_pick_content_equivalence_clean_no_tree_change`
    - `scenario_07_predicted_conflict_halts_pre_mutation_exit_2`
    - `scenario_08_materialize_conflict_and_resume_restores_branch`
    - `scenario_09_abort_safety_and_already_pushed_protection`
    - `scenario_10_two_step_no_push_and_standalone_tiered_push`
    - `scenario_11_push_non_fast_forward_rebase_merges_once_recovery`
    - `scenario_12_utf8_chinese_branches_and_spaced_filenames`
    - `scenario_13_legacy_v0_to_v4_readonly_compat_and_config_migrate_write`
    - `scenario_14_workspace_lock_contention_exits_5_json`
    - `scenario_15_non_interactive_stdout_purity_across_all_subcommands`
  - 既有测试全量回归通过（71 passed）：`mogit-git`（19）、`mogit-core` 单元（19）、`mogit-core/tests/m2_core_integration.rs`（10）、`mogit-core/tests/m3_merge_engine.rs`（12）、`mock-repo` 单元（2）、`mock-repo/tests/mogit_git_integration.rs`（9）
- **依赖隔离与红线检查**：
  - `cargo tree -p mogit-git | grep -E 'color-eyre|eyre|anyhow|clap|inquire|indicatif|console|owo-colors|comfy-table|tokio'`：0 匹配（CLEAN）
  - `cargo tree -p mogit-core | grep -E 'color-eyre|eyre|anyhow|clap|inquire|indicatif|console|owo-colors|comfy-table|tokio'`：0 匹配（CLEAN）
  - `cargo tree -p mogit-tui | grep -E 'color-eyre|eyre|anyhow|clap|owo-colors|comfy-table'`：0 匹配（CLEAN）
  - `cargo tree -p mock-repo | grep -E 'color-eyre|eyre|anyhow|clap|inquire|indicatif|console|owo-colors|comfy-table|tokio'`：0 匹配（CLEAN）
  - `cargo tree -p mogit -e normal | grep -E 'mock-repo|ring-buffer|comfy-table|tokio'`：0 匹配（CLEAN，`mock-repo` 仅存于 `[dev-dependencies]`）
  - `grep -rnE 'println!|eprintln!|dbg!' crates/mogit-git crates/mogit-core`：0 匹配（CLEAN）
  - `git diff config.toml`：0 行变更（根目录历史 V4 `config.toml` 零触碰）

---

## M5: 纯 CLI 集成契约与部署 Skill 衔接指南（零业务耦合参考协议）

> 本章节为外部部署 Skill、CI 流水线或 AI Agent 编排器提供纯粹的、与任何具体业务无关的 `mogit` CLI 组合协议。所有业务判断（例如变更审查、外部审批、构建触发或通知发送）均完全归属外部编排层，`mogit` 仅负责确定性的多仓库 Git 编排与结构化事实输出。

### 1. 标准多仓发布编排流水线（两步法）

外部编排器应始终传入 `--json`（一次性获取完整信封）或 `--jsonl`（流式感知单仓完成事件），并显式指定 `-C <workspace_root>`（或 `--profile` / `--repos` / `--exclude` 作用域）：

```bash
# Step 1: 同步远端并获取全仓只读状态快照（含分支、脏文件列表、领先/落后计数）
mogit -C <workspace> status --fetch --json

# Step 2: （可选）由外部编排器筛定精确文件清单后执行显式选择性提交（严禁通配符）
mogit -C <workspace> commit \
  -m "<commit-message>" \
  --files-json '{"repo-a":["path/to/file1"],"repo-b":["path/to/file2"]}' \
  --json
# 或通过临时文件传入避免命令行长度限制：--files-file /path/to/files.json

# Step 3: 执行零检出本地合并（`mogit merge` 始终只合本地不推送），获取每个仓库的 changed_files、diff_stat 与 new_target_oid
mogit -C <workspace> merge \
  --from <source-branch> \
  --to <target-branch> \
  --json
# 亦可通过配置中的纯数据路由执行：mogit -C <workspace> merge --flow <flow-name> --json
# 若无需中间停顿直接合并并分层推送，可使用：mogit -C <workspace> deploy --from <source-branch> --to <target-branch> -y --json

# Step 4: [External Hooks — 归属外部 Skill / 编排层]
# 基于 Step 3 JSON 中各仓的 repos[*].changed_files / diff_stat / new_target_oid
# 执行任意外部前置校验、人工确认或门禁检查；若决定放弃，执行：
#   mogit -C <workspace> abort --json

# Step 5: 前置门禁全部通过后，显式指定目标分支按拓扑 push_tier 升序推送领先远端的仓库
mogit -C <workspace> push --branch <target-branch> --json
```

### 2. 冲突物化、恢复与安全回滚协议

```bash
# 当 Step 3 返回退出码 2（存在预测冲突，此时所有仓库均未被修改）：
# 如需在本地工作树中展开冲突供 IDE 或 Agent 解决，显式追加 --materialize-conflicts：
mogit -C <workspace> merge \
  --from <source-branch> \
  --to <target-branch> \
  --materialize-conflicts \
  --json
# 仅冲突仓会切换至 <target-branch> 并进入 MERGE_HEAD，其余无冲突仓保持原分支不动。

# 解决完冲突文件并 git add 暂存后，执行恢复：
mogit -C <workspace> resume --json
# 若发现仍有未解决的 unmerged 文件，resume 仍返回退出码 2 并保留检查点；
# 全部解决后自动续跑剩余仓、验证两父合并提交并还原切换过的工作树至初始分支。

# 若需放弃本次未完成检查点：
mogit -C <workspace> abort --json
# 安全保证：未推送本地合并通过 CAS update-ref / reset --hard 安全回滚；
# 对已推送远端的仓库绝不执行 hard-reset 或 force-push，而是输出
# action = "aborted_skipped_already_pushed" 与 issue code = "already_pushed_cannot_auto_rollback"。
```

### 3. 确定性退出码与 JSON Envelope v1 处理矩阵

外部编排器应以**进程退出码**为主路由信号，以 `stdout` 中 `schema_version = 1` 的 JSON 字段为决策依据（`stdout` 保证零 ANSI 转义符、零工作目录横幅）：

| 退出码 | 语义分类 | 典型 `status` / `issues[].code` | 编排器标准动作 |
| :---: | :--- | :--- | :--- |
| `0` | 成功 / 干净 `--dry-run` 计划 | `succeeded` / `planned` / `aborted` | 读取 `repos[*]` 事实进入下一步 |
| `1` | 不可恢复执行错误 | `failed` / `command_failed` / `config_error` | 中止流程并向操作者上报 `issues` 与失败仓详情 |
| `2` | 可恢复冲突暂停 | `paused_for_intervention` / `conflict_predicted` / `merge_conflict` / `rebase_conflict` | 展示 `repos[*].conflict_files`；按需物化冲突 → 解决 → `resume`，或执行 `abort` |
| `3` | 前置条件或策略违规 | `blocked` / `dirty_worktree` / `unrelated_histories` / `target_diverged_from_remote` / `protected_branch_blocked` / `missing_source_branch` | 零变更退出；提示修复前置条件或调整策略参数后重试 |
| `4` | 非交互模式缺少必填参数或确认 | `failed` / `invalid_arguments` / `non_interactive_required` | 检查调用参数（补齐 `--from`/`--to`/`--files-json` 等） |
| `5` | 工作区锁竞争或存在未收口检查点 | `failed` / `workspace_locked` | 等待并发进程结束，或先对 `.mogit/runs/latest.json` 执行 `resume` / `abort` |

---

## 独立并行审计与加固闭环

为保证本次全流程重构的可审计性与边界可靠性，M4 完成后额外并行启动了 2 名只读审计子 Agent，从**架构与红线**和**15 场景验收与日志真实性**两条独立视角逐行复核源码与测试：

### 1. 审计发现与精准修复闭环

1. **架构与红线审计（Auditor A）发现 1 项真实边界缺陷并立即闭环**：
   - **问题**：当在 PTY / TTY 终端中显式传入 `--non-interactive` 或 `CI=1` 但**不带** `--json` / `--jsonl` 时，`mogit-cli` 仍构造了 `DualZoneEventSink::new(cli.verbose)`，导致其根据 `is_terminal()` 激活 `MultiProgress` 并向 `stdout` 输出 ANSI 样式字节，违反 `AGENTS.md` 对 `--non-interactive` 模式零 ANSI 的硬红线。
   - **修复**：在 `crates/mogit-tui/src/sink.rs` 新增 `DualZoneEventSink::new_plain_stdout(verbose)`（强制 `use_color = false` 且 `mp = None`，并同步将 TTY 模式下的 `MultiProgress` 显式指向 `ProgressDrawTarget::stdout()` 以统一上/下区流输出），在 `crates/mogit-cli/src/lib.rs` 中根据 `machine_mode` 分发 `new_plain_stdout` 并对 `stderr` 错误着色同样加 `!machine_mode` 守卫；新增单测 `sink::tests::plain_stdout_sink_disables_color_and_multi_progress`。
   - **其余审计项全部 PASS**：零业务耦合、6 份 `Cargo.toml` 依赖矩阵、4 个 lib crate 纯 `thiserror`、零 `println!`/`eprintln!`/`dbg!`、`ProcessGitRunner` 环境隔离与防死锁超时、`git >= 2.38.0`、`TargetBranchCheckedOut`、`abort` 已推远端保护、只读零写盘、Main Screen 无重边框 TUI、根目录 `config.toml` 未改动。

2. **15 场景与开发日志审计（Auditor B）发现 4 处 E2E 断言加固点并立即闭环**：
   - **场景 #3 加固**：在 `--missing-branch fail` 下同时校验 `r2` 的 `prod` OID 零变更；在默认 `skip` 下将 `push_status` 断言收紧为 `skipped_not_merged` 并逐一校验 `r3..r5` 裸远端 `refs/heads/prod` 未变。
   - **场景 #6 加固**：补齐 `warn_skip` 的 `severity == "warning"` 与 `push_status == "skipped_not_merged"` 断言，并在真二进制 E2E 中新增 `policies.no_tree_change = "fail"`（exit `3` 零变更）与 `"merge"`（exit `0` 两父合并并推送）的完整覆盖。
   - **场景 #7 加固**：补齐对 `r3` 的 `prod` OID 零变更校验及全部 3 仓 `in_progress.is_none()` 断言。
   - **场景 #9 加固**：将子用例 A 升级为真实 2 仓现场（`r1` 本地无工作区合并未推送 + `r2` 物化 `MERGE_HEAD` 冲突停在 `prod`），验证 `mogit abort --json` 一次性中止 `r2`（`in_progress.is_none()` 并切回 `feature`）且 CAS 回滚 `r1` 本地 `prod` 至 `prev_target_oid`；子用例 B 同步补齐 `r2` `in_progress.is_none()` 校验。
   - **场景 #10 加固**：Step 1 补齐 `base` 与 `app` 的本地 `new_target_oid` / `changed_files` 及双远端未变断言；Step 2 改用 `mogit push --jsonl` 直接验证流式 `repo_finished` 实时推送顺序严格为 `["base", "app"]`（升序 `push_tier`），并校验 `base` / `mid` / `app` 三个裸远端最终状态。
   - **日志真实性审计 PASS**：`dev-journal.md` 与 `progress.md` 中记录的每一项测试数量与实际代码 `#[test]` 逐一核对完全吻合。

### 2. 真实 PTY 终端试用前冒烟与体验修复（`mock-repo` Playground）

在提供 `target/debug/mogit` 供人工终端试用前，为 `crates/mock-repo` 新增 `MockWorkspaceBuilder::build_at` 持久化目录构建能力与 `crates/mock-repo/examples/playground.rs` 一键沙盒生成器（在 `/tmp/mogit-playground/{clean,conflict,legacy}` 生成 3 套可随时重置的真实多仓沙盒），并在真实 PTY 下冒烟时额外捕获并修复了 2 处人类交互细节：

1. **TTY 模式下 `indicatif::MultiProgress::println` 丢行修复（`crates/mogit-tui/src/sink.rs`）**：实测发现短耗时命令在 `pb.finish_and_clear()` 紧接 `mp.println()` 与 `RunFinished -> mp.clear()` 时，`indicatif 0.18` 会缓冲/丢弃尚未绘制的 `orphan_lines`，导致 TTY 下单仓事实行丢失、仅剩末尾 `Done in ...`。改为 `mp.remove(&pb)` + `mp.suspend(|| self.write_plain_bytes(&buf))` 同步刷盘至 `stdout`，实测 TTY 与非 TTY 下全部 `✓` / `↑` / `·` / `!` 事实行完整输出且零进度条残留。
2. **交互确认物化冲突前先展示冲突明细（`crates/mogit-core/src/ops/merge.rs`）**：在交互分支调用 `interaction.confirm("Materialize predicted conflicts...")` 前，通过 `CoreEvent::Warning` 先行输出每个冲突仓及其预测冲突文件列表（不引入任何 `println!`），让操作者在按 `y/N` 前明确知情。

### 3. 终态全量验收门禁实测结果

- `cargo fmt --all -- --check`：通过（exit `0`）
- `cargo clippy --workspace --all-targets -- -D warnings`：通过（0 警告）
- `cargo test --workspace`：通过（**101 passed, 0 failed, 0 ignored**：`mogit-git` 19 + `mogit-core` 19 单测 + `m2_core_integration` 10 + `m3_merge_engine` 12 + `mogit-tui` 7 + `mogit-cli` 7 + `mock-repo` 3 单测 + `mogit_git_integration` 9 + `tests/e2e_scenarios.rs` 15）
- `cargo build` / `cargo build --release`：通过（`target/debug/mogit` 已就绪，`cargo install --path .` 可直接构建安装）
- 依赖与输出隔离：`mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo` / `mogit -e normal` 的 `cargo tree` 禁用匹配均为 `0`；`crates/mogit-git` 与 `crates/mogit-core` 零 `println!`/`eprintln!`/`dbg!`；`git diff config.toml` 为空。

---

## 各阶段子 Agent 执行与审计轨迹索引

| 阶段 | 角色 | 子 Agent 对话轨迹 | 交付摘要 |
| :--- | :--- | :--- | :--- |
| **M1** | M1 Engineer (`mogit-git` & `mock-repo`) | [M1 Engineer](conversation://46f3b16a-bb57-4f64-af23-cb4b55b43c8a) | 完成 L1 单仓 Git 封装 + `mock-repo` 夹具升级（35 passed） |
| **M2** | M2 Engineer (`mogit-core` Config & Primitives) | [M2 Engineer](conversation://52c39c41-9d5f-4a96-9ab0-f138acb427cf) | 完成 Config V5 / V0–V4 纯函数迁移、`.mogit/lock`、`parallel_map` 及基础原语（60 passed） |
| **M3** | M3 Engineer (Dual-Track Merge & Checkpoints) | [M3 Engineer](conversation://25c879c3-73f5-41ac-884f-3e57da0030ba) | 完成双轨合并引擎、分级推送、`rebase_merges_once`、检查点与 `resume`/`abort`（75 passed） |
| **M4** | M4 Engineer (CLI, Dual-Zone TUI & E2E) | [M4 Engineer](conversation://3c1fedc7-693a-4036-9034-c5cc6135f4d9) | 完成 Gradle 双区 TUI、全 12 子命令 CLI / JSON v1 与 15 项 E2E 场景（99 passed） |
| **Audit A** | Architecture & Red-Line Auditor | [Architecture Auditor](conversation://aacb70a1-6b75-4d0c-b387-2ea612fe2829) | 独立审查分层/依赖/隔离/安全红线，捕获 `--non-interactive` PTY ANSI 隐患并已修复 |
| **Audit B** | 15-Scenario & Dev-Journal Auditor | [QA & Journal Auditor](conversation://8adddb46-6ee4-43b3-9b16-3e2a13cd4dcd) | 逐条审查 15 个 E2E 场景与工程日志，捕获 4 处 E2E 断言加固点并已全部闭环（100 passed） |

