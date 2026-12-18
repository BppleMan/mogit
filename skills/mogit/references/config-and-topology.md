# `mogit` 工作区配置、策略作用边界、依赖拓扑与锁/检查点参考

## 一、配置发现、引导与历史配置打开自动迁移规则

从运行起始目录（当前目录或前置 `-C <PATH>`）逐级向上查找，命中即确定 `<workspace_root>`：

1. **优先**：`<dir>/.mogit/config.toml`（V5 配置，`<workspace_root> = <dir>`）。
2. **历史根配置自动迁移**：`<dir>/config.toml`（仅当 TOML 同时满足历史 `mogit` 签名键——包含 `modules` 数组且含 `version = "V0".."V4"` 或 `main_branch`/`main` 时才会认领，**绝不误读或误删业务项目自己的 `config.toml`**）。
   - **常规打开（非 `--dry-run`）**：先探测 `.mogit/lock` 无活动排他写锁（若被占用返回退出码 `5`），随后通过阻塞式 `.mogit/migrate.lock` 串行协调并发迁移进程（锁下二次检查防竞态），将历史 V0–V4 配置经纯函数链路转换为 V5 模型（完整保留仓库拓扑、受保护分支、MRU `used_branches`，并在 `prod != main` 时合成纯数据路由 `[flows.prod]`），原子写入 `.mogit/config.toml`，随后直接删除旧根目录 `config.toml`（**不产生 `config.toml.bak` 备份文件**），使 V5 能力与 `[state]` 持久化立即可用。
   - **预演模式（前置 `--dry-run`）**：仅在内存中完成 V0–V4 → V5 转换，不创建 `.mogit/`、不写 `.mogit/config.toml`、不删除原 `config.toml`，严格保持零写盘语义。
3. **全新工作区初始化**：未找到配置时会提示执行 `mogit -C <dir> --json setup --scan` 自动扫描一级 Git 仓库并生成 `.mogit/config.toml`。

---

## 二、配置对两类命令的严格作用边界

**核心原则**：通用 Git 透传路径遵循 100% 原生 Git 语义；`.mogit/config.toml` 中的发布/保护策略只作用于 `mogit` 自有命令（`deploy`、`rename`），绝不暗中篡改普通 `mogit fetch`、`mogit switch`、`mogit merge` 或 `mogit push` 的目标与行为。

| 配置字段 | 通用 Git 透传路径（`fetch` / `switch` / `merge` / `push` 等） | `mogit` 自有命令（`deploy` / `rename` / `exec`） |
| :--- | :--- | :--- |
| `[[repos]]`、`[profiles]`、`tags`、`workspace.default_profile`、`policies.concurrency` | 控制选仓过滤、稳定展示顺序与有界并发线程数上限 | 所有多仓操作共用 |
| `workspace.default_remote`、单仓 `remote`、`workspace.main`、`default_branch` | **不生效**——不覆盖各仓 `.git/config` 中的 `upstream`/`push.default` 或用户显式传入的远端与分支 | 供 `deploy` 与 `rename` 解析目标远端及默认主干分支 |
| `workspace.protected`、`depends_on`、`push_tier`、`policies.tier_delay_secs` | 仅保持选仓结果顺序稳定；普通 `mogit push` **不套用**分层屏障、层间等待或受保护分支拦截 | `rename` 拦截受保护分支改名；`deploy` 按 `push_tier` 升序分层推送、执行 `tier_delay_secs` 等待并在低层失败时阻断高层 |
| `missing_branch`、`dirty_worktree`、`merge_strategy`、`no_worktree_merge`、`no_tree_change`、`push_noop`、`rejected_push`、`merge_editor`、`restore`、`[flows]` | **不生效**——不给 `fetch` 强加 `--prune`/`--ff-only`，不给 `merge` 强加 `--no-ff` 或切分支，不在 `push` 拒推后自动 `rebase` | 完整驱动 `deploy` 的跨仓预检、免检出双轨合并、拒推变基重试、工作树还原与多步发布路由 |
| `[state]`（`used_branches` / `last_source` / `last_target` / `last_profile`） | 只读查询与通用 Git 透传**绝不改写** | 仅在 `.mogit/config.toml`（V5）下完成自有交互操作后原子更新 |

---

## 三、`.mogit/config.toml`（V5）Schema 与 `deploy` 策略详解

```toml
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod", "test", "uat"]

[policies]
missing_branch = "skip"              # "skip" | "fail"
dirty_worktree = "fail"              # "fail" | "stash"
merge_strategy = "no_ff"             # "no_ff" | "ff" | "ff_only"
no_worktree_merge = true             # bool
no_tree_change = "warn_skip"         # "warn_skip" | "merge" | "fail"
push_noop = "only_if_ahead"          # "only_if_ahead" | "always"
rejected_push = "rebase_merges_once" # "rebase_merges_once" | "fail"
merge_editor = "none"                # "none" | "interactive"
restore = "original"                 # "original" | "source" | "none"
concurrency = 4                      # >= 1
tier_delay_secs = 0                  # deploy 分层推送相邻批次间隔秒数

[[repos]]
name = "core"
path = "core"                        # 相对工作区根目录路径；单仓工作区可为 "."
tags = ["default"]
push_tier = 0
depends_on = []
# default_branch = "master"
# remote = "origin"

[profiles.default]
include_tags = ["default"]
# exclude_tags = []
# include_repos = []
# exclude_repos = []

[flows.prod]
steps = [
  { from = "master", to = "prod" }
]
```

`push_noop = "always"` 让 `deploy` 对已包含源提交且与远端同步的目标也执行一次普通推送，沿用审核、分层延迟与失败阻断。它不会制造空提交，也不会纳入缺少源分支的仓库。默认 `only_if_ahead` 跳过已同步的目标。只有实际存在的推送层之间才等待。

### `[policies]` 对 `mogit deploy` 编排的关键影响

| 字段 | 默认值 | 对 `deploy` 运行的影响 |
| :--- | :---: | :--- |
| `no_worktree_merge` | `true` | 当子仓当前检出分支 `!= target`、`merge_strategy = "no_ff"` 且预演无冲突时，直接在 Git 对象库创建双父合并提交并 CAS 更新 `refs/heads/<target>`，**即使当前功能分支有未提交脏文件也不会报错或触碰工作树**。若子仓当前恰好停在 `target` 分支上，则走工作树合并（此时要求工作树干净）。 |
| `missing_branch` | `"skip"` | 部分子仓未参与某个功能分支时，默认标为 `skipped`（`missing_source_branch`），且**严禁将这些缺源仓目标分支上可能存在的无关未推草稿纳入本次推送候选集**；若所有选中仓均找不到源分支则以退出码 `3` 阻断。可通过 `deploy --missing-branch fail` 临时收紧。 |
| `no_tree_change` | `"warn_skip"` | 源分支提交不是目标分支祖先，但合并后目录树与目标完全一致（如已 cherry-pick）时：`"warn_skip"` 记录警告并跳过；`"merge"` 仍创建双父合并提交；`"fail"` 以退出码 `3` 阻断。 |
| `rejected_push` | `"rebase_merges_once"` | 直接 `deploy` 推送遭遇 `NonFastForward` 时：若 reflog 未检测到本地曾重写远端历史且 `merge_strategy != "ff_only"`，自动拉取并在干净工作树下执行单次 `git rebase --rebase-merges <remote>/<target>` 保留双父拓扑后重推。**注意**：在 `deploy --prepare` 外部审核模式下，远端前移导致需要变基会使已批准的 `new_target_oid` 失效并直接阻断停止（退出码 `3`/`1`），绝不擅自变基推送未经审核的新 OID！ |
| `restore` | `"original"` | 凡在 `deploy` 期间因 `HEAD == target`、冲突物化或推送变基而切换过工作树的仓库，收口时自动切回操作前分支。 |

---

## 四、依赖拓扑与 `push_tier` 分层推送规则

1. **有效层级推导**：
   - 每个仓库初始层级为配置的 `push_tier`（未填默认为 `0`）。
   - 若配置了 `depends_on = ["core", ...]`，自动执行三色 DFS 推导：
     `effective_push_tier = max(push_tier, max(dep.effective_push_tier + 1))`。
   - 存在未知依赖名或循环依赖时，直接返回退出码 `4`（`invalid_arguments`）。
2. **排序与分层屏障**：
   - 选仓列表始终按 `(effective_push_tier, 配置原始顺序)` 稳定排序。
   - 在 `mogit deploy`（及 `deploy --resume` 推送阶段）中，严格按 `effective_push_tier` 升序逐层推送：同层内按 `policies.concurrency` 并发推送；相邻层之间按 `tier_delay_secs` 等待；**只要低层（如 `tier 0` 公共库）出现任何推送失败或变基冲突，高层（`tier 1+` 下游服务）立即停止推送**。

---

## 五、`.mogit/` 运行期文件、写锁探测与检查点归属

排查退出码 `5`（`workspace_locked`）或检查未完结流程时，可只读检查 `<workspace_root>/.mogit/`（**切勿手工篡改或直接删除活跃检查点**）：

| 文件路径 | 职责与读写边界 |
| :--- | :--- |
| `.mogit/lock` | 基于操作系统文件锁（`File::try_lock` / `try_lock_shared`）的工作区写互斥锁。仅 `deploy`（非 `--dry-run`）与 `rename`（非 `--dry-run`）会调用 `acquire` 创建并持有排他写锁；**只读命令、通用 Git 透传及旧配置自动迁移前均只调用 `check_unlocked_if_exists` 探测既有排他锁，绝不创建 `.mogit/lock`**。 |
| `.mogit/migrate.lock` | 首次打开历史 V0–V4 根 `config.toml` 执行自动迁移时使用的阻塞式串行迁移锁（`File::lock`），防止多个并发只读或透传进程同时迁移产生竞态（与 `.mogit/lock` 隔离，且在根仓库 `path = "."` 状态摘要中同样作为运行态文件过滤）。 |
| `.mogit/runs/<run_id>.json` 与 `latest.json` | **仅归 `mogit deploy` 所有**（同时向后兼容恢复旧版遗留的 `"merge"` / `"push"` / `"deploy"` 检查点）。`deploy --dry-run` 与通用 Git 命令绝不写入或覆盖这些文件。当 `"resumable": true`（停在冲突解决或 `--prepare` 待外部检查）时，新的 `deploy` / `rename` 会以退出码 `5` 拦截，需通过 `mogit -C <ws> --json deploy --resume [--run-id <ID>]` 或 `deploy --abort [--run-id <ID>]` 收口；**在此期间通用 Git 命令（如 `status`、`diff`、`add`、`merge --continue`）完全放行，不被检查点阻断**。 |
| `.mogit/history.jsonl` | 自有工作流运行结束追加一行的只读审计摘要；通用 Git 透传与只读命令不写入。 |
| `.mogit/pending_renames.json` | `mogit rename --delete-remote` 在推送新分支与带租约删除远端旧分支之间维护的持久化幂等账本。中断后重跑原 `mogit rename ...` 命令即可幂等续完远端清理（不由 `deploy --abort` 回滚）。 |
