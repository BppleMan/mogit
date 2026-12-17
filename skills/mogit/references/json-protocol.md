# `mogit` JSON Envelope v1 与流式 NDJSON 协议参考

在前置 `--json` 或 `--jsonl` 模式下（如 `mogit -C <ws> --json <命令> ...`），`mogit` 向 `stdout` 输出的所有内容均遵循 `schema_version = 1`，且经过 `strip_ansi` 净化保证不含任何 `\x1b` 转义字节。

> **前缀位置要求**：`--json` 与 `--jsonl` 必须位于 `<命令>` 之前。若写在命令名之后（如 `mogit status --json` 或 `mogit deploy --typo --json`），`mogit` **不会**进入 JSON 模式。只要前缀已开启 `--json` / `--jsonl`，后续任何前缀错误、选仓错误或自有命令语法错误也都会输出合法的错误信封。

---

## 一、`--json` 顶层信封结构（`JsonEnvelope`）

无论命令成功、跳过、冲突暂停还是前置参数报错，`stdout` 始终输出同一顶层结构。

> **顶层 `command` 字段取值约定**：
> - `mogit deploy`（含 `--dry-run`、`--local-only`、`--prepare`）输出 `"command": "deploy"`；
> - `mogit deploy --resume` 输出 `"command": "resume"`（若恢复当前步后直接推进进入多步 `--flow` 的后续步骤，最终步骤信封输出 `"command": "deploy"`）；
> - `mogit deploy --abort` 输出 `"command": "abort"`；
> - 其余自有命令与通用 Git 透传命令输出对应子命令名（如 `"setup"`、`"rename"`、`"exec"`、`"status"`、`"diff"` 等）。

### 1. `mogit deploy`（含 `--prepare` / `--local-only`）信封示例

```json
{
  "schema_version": 1,
  "command": "deploy",
  "run_id": "20261215-105500-9f2a",
  "status": "succeeded",
  "exit_code": 0,
  "workspace": {
    "root": "/abs/path/to/workspace",
    "config_source": ".mogit/config.toml",
    "profile": "default",
    "repos": ["core", "service-order"],
    "exclude": [],
    "push_hint_repos": ["core"]
  },
  "summary": {
    "total": 2,
    "succeeded": 1,
    "skipped": 1,
    "conflicted": 0,
    "failed": 0
  },
  "repos": [
    {
      "name": "core",
      "path": "/abs/path/to/workspace/core",
      "included": true,
      "push_tier": 0,
      "before": {
        "branch": "feature/order",
        "oid": "1111111111111111111111111111111111111111",
        "dirty": true,
        "detached": false,
        "upstream": "origin/feature/order",
        "ahead": 0,
        "behind": 0,
        "in_progress": null,
        "dirty_files": ["src/draft.rs"]
      },
      "after": {
        "branch": "feature/order",
        "oid": "1111111111111111111111111111111111111111",
        "dirty": true,
        "detached": false,
        "upstream": "origin/feature/order",
        "ahead": 0,
        "behind": 0,
        "in_progress": null,
        "dirty_files": ["src/draft.rs"]
      },
      "merge_mode": "no_worktree",
      "action": "merged",
      "push_status": "not_requested",
      "prev_target_oid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "new_target_oid": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "merge_parents_count": 2,
      "diff_stat": {
        "files": 2,
        "insertions": 34,
        "deletions": 5
      },
      "changed_files": ["src/order.rs", "src/model.rs"],
      "conflict_files": [],
      "compare": null,
      "detail": null,
      "issues": [],
      "raw_outputs": []
    }
  ],
  "issues": [],
  "checkpoint": {
    "path": ".mogit/runs/20261215-105500-9f2a.json",
    "resumable": true
  }
}
```

### 2. 通用 Git 透传与 `exec` 信封示例

通用 Git 命令（含仓库本地别名、`diff`、`log`、`add`、`commit`、`merge`、`push` 等）不创建发布检查点（`"checkpoint": null`），并在每个仓库的 `repos[*].raw_outputs` 中保留该仓主 Git 命令的原始事实：

```json
{
  "schema_version": 1,
  "command": "diff",
  "run_id": "20261215-110200-4c18",
  "status": "failed",
  "exit_code": 1,
  "workspace": {
    "root": "/abs/path/to/workspace",
    "config_source": ".mogit/config.toml",
    "profile": "default",
    "repos": ["core", "api"]
  },
  "summary": {
    "total": 2,
    "succeeded": 1,
    "skipped": 0,
    "conflicted": 0,
    "failed": 1
  },
  "repos": [
    {
      "name": "core",
      "path": "/abs/path/to/workspace/core",
      "included": true,
      "push_tier": 0,
      "before": null,
      "after": null,
      "merge_mode": null,
      "action": "failed",
      "push_status": "not_requested",
      "prev_target_oid": null,
      "new_target_oid": null,
      "merge_parents_count": null,
      "diff_stat": null,
      "changed_files": [],
      "conflict_files": [],
      "compare": null,
      "detail": null,
      "issues": [
        {
          "code": "command_failed",
          "severity": "error",
          "message": "git diff --exit-code exited with status 1",
          "files": []
        }
      ],
      "raw_outputs": [
        {
          "label": "diff",
          "command": "git diff --exit-code",
          "exit_code": 1,
          "stdout": "diff --git a/src/lib.rs b/src/lib.rs\n...",
          "stderr": ""
        }
      ]
    },
    {
      "name": "api",
      "path": "/abs/path/to/workspace/api",
      "included": true,
      "push_tier": 0,
      "before": null,
      "after": null,
      "merge_mode": null,
      "action": "ok",
      "push_status": "not_requested",
      "prev_target_oid": null,
      "new_target_oid": null,
      "merge_parents_count": null,
      "diff_stat": null,
      "changed_files": [],
      "conflict_files": [],
      "compare": null,
      "detail": null,
      "issues": [],
      "raw_outputs": [
        {
          "label": "diff",
          "command": "git diff --exit-code",
          "exit_code": 0,
          "stdout": "",
          "stderr": ""
        }
      ]
    }
  ],
  "issues": [],
  "checkpoint": null
}
```

> **前置硬错误信封**：当错误发生在进入单仓执行之前（如前缀/自有命令参数错误、选仓为空、找不到配置、对通用 Git 命令误传前置 `--dry-run`、工作区被锁）时，`status` 为 `"failed"`，`repos` 为 `[]`，原因位于顶层 `issues[0]`。

---

## 二、整体退出码与单仓原始退出码的两层映射

调用方必须同时检查**进程整体退出码**与**每仓 `raw_outputs` / `action`**：

1. **通用 Git 透传与 `exec`**：
   - 所有选中仓主命令退出码均为 `0` → 整体退出码 `0`（`status: "succeeded"`）。
   - 任一选中仓主命令返回非 `0`（如 `git diff --exit-code` 返回 `1` 表示有差异，或某个 Git 别名返回 `2`）或启动/超时失败 → 整体退出码统一为 `1`（`status: "failed"`），**各仓真实的 Git 退出码保存在 `repos[*].raw_outputs[0].exit_code`**。原生命令返回 `2` **绝不**代表创建了可恢复的 `deploy` 检查点！
   - 收到中断信号 → 整体退出码 `130`（中断前已完成提交或推送的仓库需逐仓核验）。
   - `mogit` 前缀/选仓/安全护栏拒绝 → 整体退出码 `4`；`.mogit/lock` 正被另一写进程持有 → 整体退出码 `5`。
2. **`mogit` 自有命令（`deploy` / `setup` / `rename`）**：
   - 使用完整语义退出码：`0`（成功 / 无阻断 `--dry-run` / `deploy --prepare` 候选冻结就绪）、`1`（执行错误）、`2`（`deploy` 预测或已物化冲突暂停）、`3`（前置或策略零变更阻断，含 `--prepare` 目标/远端漂移导致批准失效）、`4`（参数或非交互必填项缺失）、`5`（写锁冲突或存在未收口 `deploy` 检查点）、`130`（信号中断）。

---

## 三、`--jsonl` 流式事件格式（NDJSON）与多步 `--flow`

`--jsonl` 模式下每行输出一个独立可解析的紧凑 JSON 对象，通过 `"event"` 字段区分 3 类记录：

```json
{"event":"repo_finished","schema_version":1,"repo":{ "...RepoReport..." }}
{"event":"warning","schema_version":1,"message":"..."}
{"event":"run_finished","schema_version":1,"envelope":{ "...JsonEnvelope..." }}
```

- **多步 `deploy --flow` 调用注意事项**：执行包含多个 `steps` 的 `[flows.<name>]` 时，`--json` 返回最后执行或停止那一步的信封，而 `--jsonl` 可能按步骤输出多个 `"run_finished"` 事件。调用方应**逐行按步骤保存结果**，当后一步暂停或失败时，不能仅凭最后一个信封推断前面步骤未发生合并或推送。

---

## 四、关键子对象字段说明

### 1. `WorkspaceSummary`（`workspace`）
- `root` / `config_source` / `profile`：工作区绝对路径、配置来源（常规运行打开历史 V0–V4 `config.toml` 后会自动迁移为 `".mogit/config.toml"`；仅未迁移工作区的 `--dry-run` 为 `"config.toml"`）及生效 profile。
- `repos` / `exclude`：显式传入的选仓与排除列表（为空时可省略）。
- `push_hint_repos`：仅作为人类终端提示辅助字段（空数组 `[]` 表示无待推项，字段省略**绝不等于**授权推送所有仓库）。

### 2. `RepoReport`（`repos[*]`）
- `name` / `path` / `push_tier`：配置仓库名、工作树根目录绝对路径与推导后的有效推送层级。
- `before` / `after`（`RepoSnap | null`）：操作前后工作树只读快照（`branch`、`oid`、`dirty`、`detached`、`upstream`、`ahead`、`behind`、`in_progress`、`dirty_files`）。
  - `in_progress` 取值：`null` | `"merging"` | `"rebasing"` | `"cherry_picking"` | `"reverting"` | `"bisecting"`。
  - 长输出、原始二进制或未注册通用透传命令为避免额外扫描开销，`before`/`after` 可为 `null`。
- `merge_mode`：`null` | `"no_worktree"`（后台零检出对象库合并） | `"worktree"`（检出到工作树合并）。
- `prev_target_oid` / `new_target_oid`：目标引用更新前后的完整 commit SHA（在 `deploy --prepare` 下，`new_target_oid` 即外部测试必须检出验证并批准冻结的目标提交）。
- `merge_parents_count` / `diff_stat` / `changed_files` / `conflict_files`：合并父节点数、变更统计、涉及文件路径与冲突文件路径。
- `raw_outputs`：`[{ "label": "<cmd>", "command": "...", "exit_code": 0, "stdout": "...", "stderr": "..." }]`：
  - **通用 Git 透传与 `exec` 始终填充**，且严格对应用户发起的主命令（绝不用辅助只读快照的退出码替代主命令）。
  - 自有命令底层 Git 调用失败时也会附带经凭证与控制字符脱敏的诊断输出。
  - 注意：`--json` / `--jsonl` 要求文本可无损表示为 UTF-8（含 `\0` 的合法 UTF-8 会编码为 `\u0000`）；若命令向 `stdout` 输出非 UTF-8 原始二进制 blob，机器 JSON 模式会明确报错拒绝，不会静默替换为 `U+FFFD`（读取原始二进制请用单仓非 JSON 模式：`mogit -C <ws> --repos <one> cat-file blob <oid>`）。

### 3. `CheckpointMeta`（`checkpoint`）
- `path`：`.mogit/runs/<run_id>.json` 文件路径。
- `resumable`：
  - `true` 表示该 `deploy` 运行处于待恢复态——包括**冲突暂停（退出码 `2`）**或 **`deploy --prepare` 等待外部检查批准（退出码 `0`）**。此时新建 `deploy` / `rename` 会以退出码 `5` 拦截，需执行 `mogit -C <ws> --json deploy --resume --run-id <run_id>` 或 `deploy --abort --run-id <run_id>`；但**通用 Git 透传命令不受阻断**。
  - 注意：顶层出现 `run_id` **不代表**磁盘上存在可恢复检查点！`--dry-run`、`blocked`（退出码 `3`）以及通用 Git 命令均不会创建或覆盖检查点（`"checkpoint": null` 或 `"resumable": false`），严禁在 `--dry-run` 返回 `2` 后盲目对默认 `latest.json` 执行 `deploy --abort`！

---

## 五、枚举值速查表

### `OverallStatus`（顶层 `status`）
| 值 | 含义 |
| :--- | :--- |
| `"succeeded"` | 正常完成（含部分仓合理 `skipped`，或 `deploy --prepare` 合并完成并冻结候选停在推前） |
| `"planned"` | 自有命令 `--dry-run` 预演完成且无冲突/阻断 |
| `"paused_for_intervention"` | `deploy` 因预测冲突或已物化合并/变基冲突暂停（退出码 `2`） |
| `"blocked"` | 自有命令因前置条件、策略或 `--prepare` 批准漂移阻断（退出码 `3`） |
| `"failed"` | 执行期错误、通用 Git 存在非零退出仓，或参数/锁错误（退出码 `1`、`4`、`5`、`130`） |
| `"aborted"` | `mogit deploy --abort` 成功收口（退出码 `0`） |

### `RepoAction`（`repos[*].action`）
| 值 | 触发场景 |
| :--- | :--- |
| `"ok"` | `status`、`setup` 或未触发特定状态迁移的通用 Git 命令退出 `0` |
| `"merged"` | `deploy`（含 `--local-only` / `--prepare` / `--resume`）或带只读适配的原生 `merge` 完成合并 |
| `"pushed"` | 带只读适配的原生 `push` 推送完成 |
| `"switched"` | 带只读适配的原生 `switch` / 分支型 `checkout` 切换分支完成（`checkout -- <file>` 恢复路径不会标为 `"switched"`） |
| `"fetched"` | 带只读适配的原生 `fetch` 完成 |
| `"committed"` | 带只读适配的原生 `commit` 产生新提交完成 |
| `"renamed"` | `mogit rename` 分支批量重命名完成 |
| `"executed"` | `mogit exec` 外部命令以退出码 `0` 完成 |
| `"planned"` | 自有命令 `--dry-run` 下计划执行的动作 |
| `"skipped"` | 合理跳过（如 `deploy` 中 `already_merged`、`missing_source_branch` 等） |
| `"conflict_predicted"` | `deploy` 只读预演发现合并冲突（全仓未修改，退出码 `2`） |
| `"paused_conflict"` | `deploy` 已物化工作树合并冲突或推送变基冲突，等待解决后 `deploy --resume`（退出码 `2`） |
| `"blocked"` | 自有命令触发前置、策略或候选漂移拦截（退出码 `3`） |
| `"failed"` | 单仓 Git 命令或 `exec` 子进程返回非零退出码、超时或启动失败（退出码 `1`） |
| `"aborted"` | `deploy --abort` 已回滚未推送本地目标引用并还原工作树 |
| `"aborted_skipped_already_pushed"` | `deploy --abort` 核验发现该仓提交已发布至远端（或无法排除已发布），按红线保留现场拒绝回滚 |

### `PushStatus`（`repos[*].push_status`）
| 值 | 含义 |
| :--- | :--- |
| `"not_requested"` | 未请求推送（如 `deploy --local-only`、`deploy --prepare` 尚未放行推送、冲突暂停或非推送命令） |
| `"skipped_up_to_date"` | 本地目标与远端一致，按 `only_if_ahead` 跳过 |
| `"skipped_not_merged"` | 该仓未发生合并（如缺源跳过）且不在本次发布候选集中 |
| `"skipped_no_remote"` | 该仓未配置对应的 Git remote |
| `"pushed"` | 快进推送成功 |
| `"rebased_and_pushed"` | 非 `--prepare` 的 `deploy` 遇远端非快进拒绝后，单次 `rebase --rebase-merges` 重试推送成功 |
| `"failed"` | 推送失败 |

### `IssueCode`（顶层 `issues[*].code` 与单仓 `repos[*].issues[*].code`）
| 值 | 典型退出码 | 说明 |
| :--- | :---: | :--- |
| `"already_merged"` | `0` (`info`) | 源分支已是目标分支祖先，跳过合并 |
| `"missing_source_branch"` | `0` (`info`) / `3` (`error`) | 缺少源分支（取决于 `missing_branch = skip\|fail`，全仓均缺失时必为 `3`） |
| `"no_tree_change"` | `0` (`warning`) / `3` (`error`) | 提交未合入但合并结果树与目标一致（如已 cherry-pick） |
| `"conflict_predicted"` | `2` | `deploy` 只读 `merge-tree` 预演检测到冲突（附 `files`） |
| `"merge_conflict"` | `2` / `1` | `deploy` 工作树合并存在未解决冲突（退出码 `2`），或原生 `merge` 冲突（退出码 `1`） |
| `"rebase_conflict"` | `2` / `1` | `deploy` 推送变基触发冲突（退出码 `2`），或原生 `rebase` 冲突（退出码 `1`） |
| `"dirty_worktree"` | `3` | 工作树存在未提交变更，阻断 `deploy` 工作树切换或合并 |
| `"dirty_worktree_cannot_materialize"` | `3` | 请求 `deploy --materialize-conflicts` 但冲突仓本身工作树不干净 |
| `"unrelated_histories"` | `3` | `deploy` 源与目标分支无共同祖先 |
| `"target_diverged_from_remote"` | `3` | `deploy` 分支与远端分叉，或 `deploy --prepare` 已批准目标/远端发生漂移失效 |
| `"protected_branch_blocked"` | `3` | `mogit rename` 试图改写 `workspace.protected` 中的受保护分支 |
| `"diff_check_failed"` | `2` / `3` | `deploy --resume` 检测到已解决文件中仍含残留冲突标记 |
| `"non_fast_forward"` | `1` | 远端拒绝非快进推送 |
| `"already_pushed_cannot_auto_rollback"` | `0` (`warning`) | `deploy --abort` 保护提示：该仓已推送远端，拒绝自动回滚 |
| `"active_operation_in_progress"` | `3` | 仓库已处于未完成的原生 Git `merge`/`rebase`/`cherry-pick`/`bisect` 状态，阻断开启新 `deploy` |
| `"invalid_arguments"` | `4` | 前缀或自有命令参数错误、空 `--repos` 项、对 Git 透传误用前置 `--dry-run`、多仓 `stdin`/`config --global` 拦截或配置依赖环 |
| `"non_interactive_required"` | `4` | 机器模式下缺少需要交互输入的必填参数（或拦截多仓 `init`/`clone`） |
| `"workspace_locked"` | `5` | `.mogit/lock` 正被另一写进程持有，或存在 `resumable = true` 的未收口 `deploy` 检查点阻断新自有写工作流 |
| `"config_error"` | `1` | 未找到工作区配置（提示运行 `mogit setup --scan`）、TOML 解析失败或仓根/重复工作树校验失败 |
| `"command_failed"` | `1` / `130` | 底层 `git` 命令、IO、`exec` 子进程返回非零退出码、超时或被信号中断 |
