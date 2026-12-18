---
name: mogit
description: >-
  在配置了 mogit 的工作区通过非交互 JSON CLI 检查多仓 Git 状态、精确提交、同步分支、编排 deploy 分层推送及恢复发布检查点。用于跨仓 Git 操作、预演和发版，项目的仓库范围与环境规则由对应部署流程指定。
license: Apache-2.0
metadata:
  version: "0.1.0"
  author: BppleMan
---

# `mogit` 多仓库 Git 编排 Skill

`mogit` 遵循**“默认透传，按需适配”**：除 `deploy`、`setup`、`rename`、`exec` 4 个自有命令外，其余所有命令均以原始 `argv` 直接在选中仓库执行原生 Git。优先用一条前置 `--json` 的 `mogit` 命令批量获取所有目标仓库的结构化事实，不要手写 `for repo in */` 循环脚本盲目切分支或拼凑输出。

先核对 `mogit --version` 和工作区根目录，确认所选仓库与用户请求一致。若缺少程序，按发行版使用 `cargo install --locked --version 0.1.0 mogit`。历史根配置在首次常规调用时会自动迁移，纯预演使用前置 `--dry-run deploy`。

## Agent 调用硬规则

1. **严格前缀语法与机器模式**：
   ```text
   mogit [mogit 全局参数...] [--] <命令> [命令参数...]
   ```
   - **所有 `mogit` 全局参数（`-C`、`--profile`、`--repos`、`--exclude`、`--json`、`--jsonl`、`--non-interactive`、`--dry-run`、`-y`、`-v`）必须写在 `<命令>` 之前**！`mogit` 遇到 `<命令>` 后立即停止解析全局参数，绝不扫描命令名之后的尾部参数（包括报错路径）。
   - 正确：`mogit -C <ws> --repos core,api --json status`、`mogit -C <ws> --repos core --json push`。
   - 错误：`mogit status --json`（会把 `--json` 传给 `git status`，不会进入 JSON 模式）、`mogit push --repos core`（`--repos` 不会限制选仓，而是传给 `git push`）。
   - 当 Git 别名与自有命令重名或需传递 Git 顶层选项时，在全局前缀末尾加独立 `--` 强制走 Git 透传（如 `mogit -C <ws> --repos core --json -- deploy`、`mogit -C <ws> --json -- --no-pager log -3`）。
   - **禁止对通用 Git 命令传前置 `--dry-run`**：`mogit --dry-run <git-cmd>` 会在执行前直接以退出码 `4` 拒绝；需要 Git 预演请后置为原生参数（如 `mogit -C <ws> --json push --dry-run`），`deploy` 等自有命令预演用 `mogit -C <ws> --json --dry-run deploy ...`。

2. **禁止依赖交互提示与编辑器**：
   - 机器模式下 `mogit` 会注入 `GIT_TERMINAL_PROMPT=0` 与 `GIT_EDITOR=false`（及 `GIT_SEQUENCE_EDITOR=false`），任何缺必填参数或试图拉起编辑器的调用（如无 `-m` 的 `commit`、`rebase -i`、缺 `--from/--to` 且无 `--flow/--resume/--abort` 的 `deploy`、缺参数的 `rename`）都会明确报错失败，绝不会挂起或用空编辑器蒙混提交。

3. **跨仓分文件提交安全纪律（严禁盲目 `add -A`）**：
   已彻底移除旧版 `commit --files-json/--files-file`，提交统一遵循原生 Git 四步暂存纪律：
   1. **先查现有暂存区**：`mogit -C <ws> --repos core,api --json diff --cached`。若目标仓库已存在与本次任务无关的暂存内容，先停下与用户核对，禁止直接夹带提交或覆盖。
   2. **按仓暂存精确授权路径**：`mogit -C <ws> --repos core --json add -- src/a.rs`。**严禁**盲目运行 `add -A`、`add --all`、`add .` 或通配符 `*`；注意对**已部分暂存**的文件再次 `add` 会用工作树新内容覆盖原暂存版本（若只想提交已有暂存版本应跳过 `add`）。
   3. **复核即将提交的完整暂存差异**：`mogit -C <ws> --repos core,api --json diff --cached`。
   4. **仅在所有选中仓的暂存区都 100% 属于本次授权范围时提交**：`mogit -C <ws> --repos core,api --json commit -m "<msg>"`。

4. **五级操作授权隔离红线**：
   Agent 必须严格区分以下 5 类不同风险等级的用户授权，不得越级自动连跑：
   - **只读探查**：`status`、`diff`、`log`、`--dry-run deploy`。
   - **本地变更**：`switch`、`add`、`commit`、原生 `merge`、`deploy --local-only`、`deploy --prepare`、`deploy --materialize-conflicts`、`setup --scan`、不带 `--delete-remote` 的 `rename`。
   - **远端推送**：`push`、直接 `deploy`、以及在 `deploy --prepare` 外部检查通过后执行 `deploy --resume`。
   - **远端删除或历史改写**：`rename --delete-remote`、`push --delete`、`push --force-with-lease`。
   - **回滚与丢弃变更**：`deploy --abort`、`merge --abort`、`rebase --abort`、`checkout -- <path>`、`restore`。
   - **特别注意**：用户仅授权“解决冲突”或“本地合并测试”时，**禁止**擅自续推远端！JSON 中的 `workspace.push_hint_repos` 仅作提示（空数组 `[]` 表示无待推项，字段省略更**不等于**授权全仓推送）。对已推送远端的分支绝不私自执行 `git reset --hard` 或 `git push --force`。

5. **谁创建状态，谁负责恢复**：
   - 只有 `mogit deploy` 会创建 `.mogit/runs/<run_id>.json` 检查点，必须通过 `mogit -C <ws> --json deploy --resume [--run-id <ID>]` 或 `mogit -C <ws> --json deploy --abort [--run-id <ID>]` 收口。
   - 原生 `mogit merge` / `rebase` / `cherry-pick` 不写发布检查点，直接用 `mogit -C <ws> --repos <r> --json merge --continue`（或 `--abort`）恢复；当工作区存在暂停的 `deploy` 检查点时，通用 Git 命令（如 `status`、`diff`、`add`）仍可正常执行以配合排障与解决冲突。

## 退出码路由表

注意区分 **`mogit` 自有命令** 与 **通用 Git 透传 / `exec`** 的退出码语义：

| 退出码 | `mogit` 自有命令（`deploy` / `setup` / `rename`） | 通用 Git 透传与 `exec` | Agent 标准处理动作 |
| :---: | :--- | :--- | :--- |
| `0` | 成功、`--dry-run` 无阻断预演完成，或 `deploy --prepare` 已冻结候选 | 所有选中仓库退出码均为 `0` | 读取 `repos[*]`（注意核对 `checkpoint.resumable`、`action`、`push_status`、`new_target_oid`） |
| `1` | 执行期错误（Git/网络/鉴权/超时/配置损坏） | 至少一个仓库返回非零或未完成（各仓真实退出码在 `repos[*].raw_outputs[0].exit_code`，如 `diff --exit-code` 的 `1`） | 逐仓检查 `repos[*].raw_outputs` 与 `issues`，区分部分成功与失败仓库（通用路径无跨仓自动回滚） |
| `2` | `deploy` 冲突暂停待介入（预测冲突或已物化的合并/变基冲突） | *（不作为顶层码返回；原生 Git 返回 2 时顶层为 `1`，原始码保留在 `raw_outputs`）* | 检查 `repos[*].conflict_files`；按授权用 `--materialize-conflicts` 展开 → 解决并 `add` → `deploy --resume`，或 `deploy --abort` |
| `3` | 前置条件或策略阻断（零变更拦截，或 `--prepare` 目标/远端偏移导致批准失效） | *（不返回）* | 根据 `issues[].code` 上报阻断原因（如分叉、脏工作区、受保护分支、候选 OID 漂移），禁止强行绕过 |
| `4` | 前缀或自有命令参数错误、缺少非交互必填项 | 前缀/选仓参数错误、前置 `--dry-run` 被拒、多仓 `stdin` 或多仓 `init`/`clone`/`config --global` 安全拦截 | 根据 `issues[0].message` 修正 CLI 参数（如前移全局参数、改用 `push --dry-run` 或限定单仓 `--repos <one>`） |
| `5` | `.mogit/lock` 被占用，或存在 `resumable = true` 的未收口 `deploy` 检查点 | 仅在 `.mogit/lock` 正被另一运行中写进程持有时返回（暂停的 `deploy` 检查点不阻断通用 Git 命令） | 读取 `.mogit/runs/latest.json` 或运行 `mogit -C <ws> --json status`，请用户确认执行 `deploy --resume` 还是 `deploy --abort` |
| `130` | 收到 `SIGINT` / `SIGTERM` 中断 | 收到 `SIGINT` / `SIGTERM` 中断 | 停止批处理并运行 `mogit -C <ws> --json status` 核验各仓已完成副作用 |

## 标准工作流配方

### 1. 只读探查与发布预演

```bash
# 查看全仓当前分支、脏文件清单、ahead/behind、在途操作与未收口 deploy 提示（零写盘）
mogit -C <ws> --json status

# 先拉取远端最新引用，再查全仓状态
mogit -C <ws> --json fetch --prune
mogit -C <ws> --json status

# 零副作用预演完整跨仓合并/发布计划（支持多步 --flow 虚拟推导，绝不加锁、绝不覆盖 latest.json）
mogit -C <ws> --json --dry-run deploy --from feature/x --to test
```

### 2. 安全按仓暂存与提交（`diff --cached` → `add` → `diff --cached` → `commit`）

```bash
# Step 1: 检查目标仓库是否已有暂存内容（发现无关暂存项时先停下确认）
mogit -C <ws> --repos core,service-order --json diff --cached

# Step 2: 按仓库精确暂存用户授权的文件路径（严禁 add -A / add .）
mogit -C <ws> --repos core --json add -- src/order.rs
mogit -C <ws> --repos service-order --json add -- src/handler.rs

# Step 3: 核对即将进入提交的完整暂存 diff
mogit -C <ws> --repos core,service-order --json diff --cached

# Step 4: 执行跨仓提交
mogit -C <ws> --repos core,service-order --json commit -m "feat(order): 同步订单状态字段"
```

### 3. 两步外部验证发版（`deploy --prepare` → 验证目标 OID → `deploy --resume`）

当合并后、推远端前需要跑测试、核查 SQL/配置变更或等待人工审批时，**一律使用 `deploy --prepare`**（不要拆成无范围绑定的全仓 `push`，以免误推缺源仓库上的无关本地草稿）：

```bash
# Step 1: 执行免检出双轨合并并冻结本次待推候选与目标提交 OID（不推送远端）
mogit -C <ws> --repos core,service-order --json deploy --from feature/x --to test --prepare

# 先检查 exit_code、逐仓 issues 和 checkpoint.resumable。没有候选时不会暂停，禁止盲目 resume。
# push_noop = "always" 也会冻结已同步的目标，不会纳入缺源仓。普通 push 不执行分层延迟。
# Step 2: 从返回 JSON 记录 run_id 与各候选仓的 new_target_oid / changed_files。
# 注意：免检出合并后当前工作目录仍在原功能分支（HEAD != test）！
# 外部编译/测试必须在各仓对应的 new_target_oid（如隔离 worktree）上执行验证。

# Step 3a: 外部检查通过且用户授权推送后，恢复该 run_id 完成分层推送
# （推送前会自动重验目标分支仍等于已批准 OID 且远端未偏移；偏移则阻断拒推）
mogit -C <ws> --json deploy --resume --run-id <run_id>

# Step 3b: 若检查未通过且用户授权撤回，安全回滚本次未推送的本地合并
mogit -C <ws> --json deploy --abort --run-id <run_id>
```

- **只需要纯本地免检出合并（无需后续续推）时**：使用 `--local-only`（合并完成即收口，`checkpoint.resumable = false`）：
  ```bash
  mogit -C <ws> --json deploy --from feature/x --to test --local-only
  ```

### 4. 一步法直接发布

用户已明确授权直接合并并推送远端（无需中间外部测试停点）时：

```bash
mogit -C <ws> --json -y deploy --from master --to prod
# 或调用 .mogit/config.toml 中配置的路由：
mogit -C <ws> --json -y deploy --flow prod
```

### 5. 冲突物化、解决与恢复 / 安全回滚

当 `deploy` 返回退出码 `2`（`action == "conflict_predicted"`，此时全仓零改动）：

```bash
# 1. 获得用户授权在本地展开冲突后（要求冲突仓当前工作树干净），显式加 --materialize-conflicts：
mogit -C <ws> --json deploy --from feature/x --to test --prepare --materialize-conflicts
# 此时仅冲突仓切到 test 进入 MERGE_HEAD 状态，无冲突仓保持原分支不动。

# 2. 解决完所有冲突文件（确保无残留冲突标记）并按仓暂存：
mogit -C <ws> --repos <conflicted_repo> --json add -- <resolved_file>

# 3. 推进当前运行：
mogit -C <ws> --json deploy --resume --run-id <run_id>
# 注意：若原运行带 --prepare，此次 --resume 只会完成合并并停在待外部验证点（exit 0, resumable = true），
# 绝不会越过审核直接推送！需完成外部检查并获推送授权后，再运行第二次 deploy --resume 才会推送。

# 4. 若放弃解决冲突，安全回滚未推送合并并还原原分支：
mogit -C <ws> --json deploy --abort --run-id <run_id>
```

### 6. 工作区引导、选仓过滤、改名与外部命令

- **工作区初始化**（历史 V0–V4 根 `config.toml` 在首次非 `--dry-run` 打开时会自动加锁原子迁移至 `.mogit/config.toml` 并删除旧文件，无需单独迁移命令）：
  ```bash
  mogit -C <dir> --json setup --scan
  ```
- **选仓过滤与日常 Git 透传**：
  ```bash
  # 显式传 --repos 且未传 --profile 时，从全量 [[repos]] 选取（跳过 default_profile）
  mogit -C <ws> --repos core,api --json switch feature/x
  mogit -C <ws> --repos core --json log -n 5 --oneline
  ```
- **批量前缀重命名分支**：
  ```bash
  mogit -C <ws> --json rename \
    --branches feat/a,feat/b \
    --from-prefix feat/ \
    --to-prefix release/ \
    --delete-remote
  ```
- **跨仓执行外部命令**（无 `manual` 别名；优先直接 argv，自动化调用建议加 `--timeout`）：
  ```bash
  mogit -C <ws> --repos core,api --json exec --timeout 120 -- cargo test --lib -- --quiet
  ```

## 参考手册按需加载

- 需要核对全局前缀解析细则、`--` 转义、4 个自有命令完整参数或通用 Git 透传安全护栏（`stdin`、`-z` 二进制流、`init`/`config` 限制）时，读取 [references/cli-reference.md](references/cli-reference.md)。
- 需要解析 JSON Envelope v1 / `--jsonl` 事件结构、通用 Git `raw_outputs`、`deploy` 检查点状态或 `RepoAction`/`PushStatus`/`IssueCode` 枚举时，读取 [references/json-protocol.md](references/json-protocol.md)。
- 需要理解 `.mogit/config.toml` 各配置字段在“通用 Git 路径 vs 自有命令”的作用边界、`depends_on` / `push_tier` 拓扑、写锁探测 vs 检查点规则时，读取 [references/config-and-topology.md](references/config-and-topology.md)。
