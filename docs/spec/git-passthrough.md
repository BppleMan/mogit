# 多仓 Git 参数透传与按需适配

> 设计依据与差分验收规范 · 2026-12 · 已落地
>
> [使用指南](../../README.md)与[技术架构规格](architecture.md)定义当前现行契约。本文记录“默认透传、按需适配”架构的设计依据、旧入口迁移对照与真实 Git 差分验收矩阵（对应测试套件见 [git_passthrough_differential.rs](../../tests/git_passthrough_differential.rs)）。

**默认透传，按需适配。** 熟悉 Git 的用户把命令开头的 `git` 换成 `mogit`，加上选仓条件，就能在多个仓库执行原本的操作。需要免检出合并、跨仓确认、分层推送或断点恢复时，显式使用 `deploy`。

| 开发任务 | 阅读入口 |
| --- | --- |
| 第一次接手，先跑一个能证明目标的例子 | [开发起点](#1-开发起点) → [实施顺序](#9-实施顺序) |
| 修改 CLI 或增加 Git 适配 | [参数路由](#2-参数路由) → [命令迁移表](#3-命令迁移表) → [执行器与适配器](#4-执行器与适配器) |
| 处理终端、日志和脚本 | [终端与分页](#5-终端与分页) → [机器输出与退出码](#6-机器输出与退出码) |
| 迁移发布和恢复 | [发布流程](#7-发布流程) → [检查点与恢复](#8-检查点与恢复) |
| 评审、合入和交接 | [差分验收](#10-差分验收) → [已落地的边界决策](#11-已落地的边界决策) |

## 1 开发起点

### 已确定的方向

1. 对外只有 **Git 命令** 和 **mogit 自有命令**（`deploy`、`setup`、`rename`、`exec` 共 4 个）。工作区初始化与 `deploy` 同级，无需额外的 `workspace` 命名空间；历史 V0–V4 根配置在打开时自动迁移至 `.mogit/config.toml`。
2. Git 命令共用通用执行器。整条命令或某个选项尚未适配时，用户仍能使用它。Git 负责解释参数、各仓配置、别名以及报错。
3. 每层只消费自己认识的连续前缀，遇到不认识的内容立即停止。全局参数放在命令前，命令后的同名选项属于该命令。
4. 常用 Git 命令可声明展示所需的参数，提供结构化摘要、看板或交互。适配器不得改变提交范围、目标引用、推送对象或执行次数。
5. 同名命令遵循 Git 语义。`add` 和 `commit` 分离，跨仓发布策略归 `deploy`，恢复能力跟随创建状态的流程。

下文的模块划分、适配顺序及各模式语义已按确认方案落地：自有命令定为 `deploy`（含 `--local-only`、`--prepare`、`--resume`、`--abort`）、`setup`、`rename`、`exec`，历史根 `config.toml`（V0–V4）在打开时自动原子迁移至 `.mogit/config.toml` 并清理旧文件。破坏性变更按[协作规范](../../AGENTS.md)确认后切换。

### 可立即运行的基线

从源码根目录执行。使用[现有 playground](../../crates/mock-repo/examples/playground.rs) 创建一次性工作区和本地裸远端，在两个测试仓分别定义一个 `mogit` 从未注册过的别名。每次使用新临时目录，避免重置已有试验数据。

```bash
cargo build --locked -p mogit --bin mogit
lab="$(mktemp -d)"
cargo run --locked -p mock-repo --example playground -- "$lab"
ws="$lab/workspace"
test -f "$ws/.mogit/config.toml" || exit 1
bin="$PWD/target/debug/mogit"

"$bin" -C "$ws" --repos core,api --json status
git -C "$ws/core" config --local alias.probe 'rev-parse --show-toplevel'
git -C "$ws/api"  config --local alias.probe 'rev-parse --show-toplevel'
git -C "$ws/core" probe
git -C "$ws/api" probe
"$bin" -C "$ws" --repos core,api --json probe
```

重构前的旧版白名单 CLI 会拒绝未注册的 `probe` 与 `log --oneline -2`（返回 `4`）。

**通用透传执行器落地后，最后一条命令在无需注册 `probe` 的情况下直接成功：** JSON 恰好包含 `core` 和 `api` 各自的结果，`admin` 与 `gateway` 未执行。再把 `api` 的别名改成 `rev-parse --abbrev-ref HEAD`，两仓各自按自身 `.git/config` 解析别名。这个场景同时验证了路由、选仓、工作目录、原生配置和结果归属。

### 哪些现有行为会影响用户

| 实际场景 | 当前行为 | 目标约束 |
| --- | --- | --- |
| 同一文件先暂存版本 A，再改成 B | `commit -m` 缺少清单时退出 4，指定文件清单后提交了 B | 普通 `commit -m` 提交 A，工作树保留 B |
| 两仓切分支，第二仓的目标被其他 worktree 占用 | 第一仓可能成功，第二仓失败 | 逐仓报告结果，不能承诺跨仓原子性 |
| `core` 有源分支，`api` 缺源但目标上有未推草稿 | 一次 `deploy` 只更新 `core`。旧版 `merge` 后独立 `push --branch test` 会同时更新 `api` | 发布从计划到推送一直持有同一份候选集合 |
| 免检出合并完成，开发者仍在功能分支 | 工作目录的 `HEAD` 和目标提交不同 | 测试和批准绑定目标 OID，不能只在当前目录跑测试 |

## 2 参数路由

```text
mogit [mogit 全局参数...] <命令> [命令参数...]
```

### 解析规则

1. 从 `args_os()` 取得原始参数。全局层从左向右读取已声明的选项及其值。遇到首个不属于全局层的参数，连同这个参数一起交出全部剩余内容。禁止从尾部再挑出 `--json`、`--repos`、`-C` 或 `-v`。
2. 只读取剩余内容的第一个参数来路由。命中自有命令就交给其完整的 clap 语法。否则走 Git 路径。若第一个参数为 `-c` 等 Git 全局选项，整段转发，不越过未知值搜索自有命令。
3. 已适配的 Git 命令可从命令名之后识别连续的已知参数。读到未知参数、无法确定的组合短选项或 `--` 就停止。**识别 Git 参数只产生展示信息，原始 Git 参数仍要传递。** 未知后缀可能改变输出格式，无法保证正确时用通用展示。
4. `mogit` 负责自己已声明的选项缺值、冲突、选仓错误和自有命令语法。Git 命令拼错、Git 选项缺值、非法组合均保留 Git 自己的诊断。禁止因自有命令解析失败而转去运行同名 Git 别名。
5. 成功、失败、帮助和版本路径共用同一条边界。前缀已开启 JSON 时，后续解析错误仍生成相应错误信封。命令参数里出现 `--json` 时，连报错路径也不能切换输出模式。

```text
原始 argv
  └─ 只消费 mogit 全局前缀
       ├─ 自有命令 → 完整解析 → 对应工作流
       └─ Git 参数切片
            ├─ 有适配器 → 只读识别 → 可选快照和展示计划
            └─ 其余情况 → 通用展示
                 两者都在选中仓库执行相同的 Git 请求
```

以 `mogit --repos core,api --json commit -m "修复问题" --amend` 为例。全局层消费前三项，Git 收到 `["commit", "-m", "修复问题", "--amend"]`。即使适配器只认识 `-m`，也保留它和 `--amend` 的原始顺序。不要拼 shell 字符串、重新分词、裁剪空白、对路径做有损编码或替用户改写 pathspec。

### 参数归属用例

| 输入 | 预期 |
| --- | --- |
| `mogit -C /work --json status -sb` | 从 `/work` 找配置。每仓执行 `git status -sb`，结果交给 JSON 层 |
| `mogit commit -C HEAD -v` | `-C HEAD` 与 `-v` 均归 Git |
| `mogit commit -m "--json" -m ""` | 两个 `-m` 及其值原样保留，包括空字符串 |
| `mogit status --json` | 执行 `git status --json`，由 Git 判断是否合法 |
| `mogit -v push --dry-run origin main` | 前置 `-v` 归 `mogit`，`--dry-run` 归 Git |
| `mogit deploy --dry-run` | `deploy` 自己解释发布预演 |
| `mogit add -- --repos "a b"` | `--` 和两个路径都传给 Git |
| `mogit --repos api -c color.ui=never status -v` | 从 `-c` 起整段转发，后面的 `-v` 不开启 mogit 详细模式 |
| `mogit --json status --future-option --repos api` | Git 收到完整后缀，`--repos api` 不改变已选仓库 |
| `mogit --json deploy --typo` | 自有命令参数错误，在执行前返回 JSON 错误 |
| `mogit --repos "" push`、`mogit --repos api, push` | 选仓失败，任何仓库都不推送 |
| `mogit exec -- tool --json` | `exec` 保留自己的分隔符语法，外部程序收到 `--json` |

### 容易混淆的边界

- 当 Git 别名与自有命令重名时，在全局前缀末尾用独立的 **`--`** 跳过自有命令匹配，例如 `mogit --repos core -- deploy` 指向 Git 别名，`mogit -- --no-pager log` 指向 Git 全局参数。路由层仅移除这一个分隔符，`add -- <path>` 不受影响。
- **预演不能退化为实跑。** 普通 Git 使用 `push --dry-run` 等原生写法。前置 `mogit --dry-run` 遇到通用 Git 命令时在执行前明确拒绝（退出码 `4`），提示将参数放到支持它的 Git 命令后。不可静默丢弃，也不可猜测任意 Git 命令都支持该选项。
- **`mogit --help`** 列出自有命令、选仓方式和透传示例。`mogit log --help` 归 Git。`-y` 不得给 Git 添加强制参数或自动替交互式 Git 回答问题。

## 3 命令迁移表

重构前的旧入口曾定义 13 个顶层命令及 `checkout`、`manual` 两个别名，现已按下面的职责完成迁移收拢（自有命令仅保留 `deploy`、`setup`、`rename`、`exec`，不能为了兼容旧参数而让 Git 同名命令继续执行旧工作流）。

| 旧版入口 | 现行入口与示例 | 既有能力的去向 |
| --- | --- | --- |
| `status` | `status`、`status -sb`、`status --porcelain=v2 -z` | 默认保留多仓看板。`--fetch` 拆为显式 `fetch` 后再查状态。冲突预测归 `mogit --dry-run deploy` |
| `fetch` | `fetch`、`fetch origin`、`fetch --all --prune` | 删除默认强加的 `--prune` 和自选远端。原 `--ff-only` 的本地分支快进留给 `deploy` 内部 |
| `switch` | `switch -c feature/x`、`switch -`、`switch --detach HEAD` | 由 Git 判断工作树能否切换 |
| `checkout` 别名 | `checkout -b feature/x`、`checkout -- src/lib.rs` | 独立传给 Git，恢复文件的操作绝不显示成切换分支 |
| `commit` | `add -- <path>`、`commit -m <msg>` | 移除普通提交中的文件清单、自动暂存、重命名补全和为此引入的索引回滚。显式 `-a`、路径、`--only`、`--amend` 由 Git 解释 |
| `merge` | `merge feature/x`、`merge --ff-only origin/main`、`merge --continue` | 合入各仓当前 HEAD。`--from/--to`、`--flow`、`--no-fetch`、`--missing-branch`、`--materialize-conflicts`、`--restore` 归 `deploy` |
| `push` | `push`、`push origin HEAD`、`push -u origin feature/x` | 目标由 Git 的 upstream、`push.default`、remote 和 refspec 决定。原 `--branch`、`--only-if-ahead`、`--always` 不再支配普通推送 |
| `deploy` | `deploy --from feature/x --to test`、`deploy --flow release` | 统一承载双轨合并、`--local-only`、`--prepare` 发布候选冻结、确认、分层推送和策略性恢复，详见第 7 节 |
| `resume` | `deploy --resume [--run-id <id>]` | 普通 Git 操作回归原生后，跨仓恢复统一收拢至 `deploy --resume`（兼容恢复旧检查点） |
| `abort` | `deploy --abort [--run-id <id>]` | 只回滚归属本次流程且能证明未发布的结果 |
| `rename` | `rename --from-prefix feature/ --to-prefix review/` | 保留批量改名、受保护分支和独立重试记录。单分支改名走 `branch -m` |
| `init` | `setup --scan` | 扫描已有仓库，创建 `.mogit/config.toml`；释放原生 `init` 名称并对旧 `init --scan` / 多仓 `init` 提供安全护栏 |
| `config migrate` | 打开时自动迁移 | 验证历史配置签名后加锁原子写入 `.mogit/config.toml` 并删除旧根 `config.toml`（`--dry-run` 仅内存转换）。`config user.name` 等交给 Git |
| `exec` | `exec -- cargo test` | 保留直接 argv、显式 `--shell`、可选 `--timeout`，外部程序默认不限时 |
| `manual` 别名 | 已移除 | 调用失败时给出 `mogit exec` 迁移提示 |

`pull`、`restore`、`rebase`、`cherry-pick`、`stash`、`branch`、`tag`、`remote`、`diff`、`show` 等从通用路径起步。`merge --squash` 是 Git 选项，不新增独立的 `mogit squash` 工作流。

### 提交时如何处理每仓不同的文件

以下为目标调用。先看已有暂存内容，按仓选择路径，再核对即将提交的差异。只有每个选中仓的暂存内容都属于本次提交时，才执行最后一行。

```bash
mogit --repos core,api diff --cached
mogit --repos core add -- src/a.rs
mogit --repos api add -- src/b.rs
mogit --repos core,api diff --cached
mogit --repos core,api commit -m "同步接口定义"
```

`add` 一个已部分暂存的文件会改变暂存版本。只想提交已有暂存内容时跳过 `add`。存在无关暂存内容时先核对提交范围，不能把上面的示例机械地替换成 `add -A`，也不能把显式路径提交当成保留部分暂存的通用办法。CLI 允许 Git 合法语法，Agent 仍须守住用户授权的文件范围。

### 合并与推送的可观察边界

- `merge feature/x` 不额外 fetch、不替换为较新的远端源、不切目标、不强制 `--no-ff`、不自动回切。冲突保留在对应仓库，由 Git 继续处理。
- 普通 `push` 不套用发布层级、等待、领先筛选或自动变基。拒推后报告 Git 的原始原因，不能改写本地历史再推一次。`push -u`、`--tags`、`--force-with-lease` 等显式参数仍交给 Git。
- 批量执行前的范围限制与允许执行后的 Git 语义分开讨论。不能因某个操作风险较高就把它换成另一条命令，也不能把未识别命令默认为只读。

## 4 执行器与适配器

### 沿用现有分层

| 模块位置 | 职责与分层落地实现 |
| --- | --- |
| [CLI 入口](../../crates/mogit-cli/src/lib.rs)、[前缀路由](../../crates/mogit-cli/src/prefix.rs) | 表驱动左向右前缀扫描一次消费全局参数，正常路由、错误信封与帮助输出共用同一结果，绝不重扫命令名之后的尾部参数 |
| [命令分派](../../crates/mogit-cli/src/dispatch.rs) | 拆分为 4 个自有命令（保留完整 clap 定义）与通用 Git 请求（携带原始 `Vec<OsString>`）两条分支 |
| [配置](../../crates/mogit-core/src/config/mod.rs)、[选仓](../../crates/mogit-core/src/topology.rs)、[并发](../../crates/mogit-core/src/concurrency.rs)、[透传执行器](../../crates/mogit-core/src/ops/passthrough/mod.rs) | 复用 `load_workspace_config`、`select_repos`、`parallel_map`，在 `ops/passthrough/` 集中完成选仓、仓根校验、只读适配与逐仓汇总 |
| [单仓进程](../../crates/mogit-git/src/runner.rs)、[仓库操作](../../crates/mogit-git/src/repo/mod.rs) | 复用 `GitInvocation { cwd, args, envs, stdin, mode }`、`GitRunner` 与 `GitRepo::open`。底层 `GitCmd` 服务内部受控调用，用户 `argv` 原样传递 |
| [结果](../../crates/mogit-core/src/report.rs)、[事件](../../crates/mogit-core/src/ports.rs)、[信封](../../crates/mogit-cli/src/envelope.rs) | 通用结果先保留每仓 `raw_outputs` 事实，再转换成 `RepoReport`、`ExecutionReport` 和事件。展示失败不改变已完成的 Git 操作结果 |
| [终端输出](../../crates/mogit-tui/src/sink/mod.rs)、[格式化](../../crates/mogit-tui/src/format/mod.rs)、[统一分页](../../crates/mogit-tui/src/pager.rs)、[选择器](../../crates/mogit-tui/src/prompt.rs) | 主屏双区看板、普通文本、交互输入与多仓统一分页器归界面层；核心层通过 `EventSink`、`InteractionProvider` 通信 |

保留根薄入口和 `cargo install --path .`。系统 Git 下限为 2.38。`mogit-core` 与 `mogit-git` 保持无 UI 依赖、无直接终端输出。库错误继续用 `thiserror`，并发使用有界 `std::thread::scope`。首次实现无需新增 crate 或为每个 Git 命令建一个模块。

### 一次通用请求的执行顺序

1. 从 `-C` 或当前目录向上发现工作区，优先读 `.mogit/config.toml`；若命中已验证历史签名的 V0–V4 根 `config.toml`，非 `--dry-run` 调用加锁原子自动迁移至 `.mogit/config.toml` 并删除旧文件（`--dry-run` 仅在内存迁移，零写盘）。`setup` 扫描命令有自己的引导路径，不要求预先存在配置。
2. 在启动用户命令前固定选仓结果。仅给 `--repos` 时从全部配置仓中选取，不套默认 profile。显式 `--profile` 与 `--repos` 取交集，再应用 `--exclude`。保留未知仓名、空项、无效 profile 校验。空集合绝不能退回全仓。
3. 逐仓从实际仓根执行，兼容 linked worktree。目录缺失、普通子目录落入父仓、多个配置项指向同一工作树时，必须避免误操作或重复写入。用户路径相对于各仓根目录解释。
4. 选择并发、前台交互、长输出或原始字节处理方式。普通任务复用 `parallel_map` 并按选仓顺序汇总。现有 `select_repos` 按有效层级和配置顺序排序，这个顺序不要求普通 Git 命令执行发布层级等待或失败阻断。
5. 需要时读操作前快照。每仓只发起一次用户命令。可选的只读观察、版本检查和仓根校验要与用户命令区分。读取快照失败时不得捏造结果或重跑写命令。
6. 记录每仓完成、未启动、失败或中断的事实。保留成功仓的副作用，不为模拟跨仓原子性而补发 `reset`、`checkout` 或反向推送。

[工作区锁](../../crates/mogit-core/src/lock.rs)与[检查点](../../crates/mogit-core/src/checkpoint.rs)解决不同问题。`WorkspaceLock::acquire` 会创建并写入 `.mogit/lock`，`check_unlocked_if_exists` 只探测既有锁。只读请求不得为显示状态而写锁、历史或配置。工作区根本身为仓库时，还要验证普通 `add .` 不会因执行器新建的文件而意外暂存运行数据。未知别名的副作用和锁策略见第 11 节。

### 配置的适用范围

| 配置 | 通用 Git 路径 | 自有命令 |
| --- | --- | --- |
| `repos`、`profiles`、标签和 `policies.concurrency` | 选仓和并发上限 | 多仓操作共用 |
| `workspace.default_remote`、各仓 `remote`、默认分支 | 不代替 Git 配置或用户指定的目标 | 供发布、改名等按需选择目标 |
| `protected`、`depends_on`、`push_tier`、`tier_delay_secs` | 选仓顺序可以稳定，普通推送不套用发布屏障 | 保护分支、控制发布顺序和失败传播 |
| `merge_strategy`、`no_worktree_merge`、`rejected_push`、`restore`、`[flows]` | 不覆盖 Git 默认行为 | 保留发布策略与流程恢复 |
| `[state]` | 只读查询不更新交互历史 | 仅在合适的交互操作后按现有 V5 保存规则更新 |

两条路径都要验证继承的 `GIT_DIR`、`GIT_WORK_TREE`、`GIT_INDEX_FILE` 和 pathspec 相关变量不会把操作引向父仓或其他索引。不得把 `exec` 的 `--shell` 拼接逻辑用于 Git 请求。

### 适配的三个深度

| 深度 | 需要知道什么 | 典型实现 |
| --- | --- | --- |
| 通用透传 | 无需理解 Git 子命令 | 逐仓保存 stdout、stderr、退出状态，输出带仓库归属的结果 |
| 只识别命令 | 哪些执行前后事实有用 | `switch` 比较前后分支与 detached 状态，`commit` 比较提交及树，`fetch` 比较实际变化的远端跟踪引用 |
| 识别部分参数 | 当前输出能否可靠解析 | 默认 `status` 可复用 porcelain v2 解析。遇到用户格式、未知组合或冲突选项，保留本次 Git 的输出 |

建议用简单的命令匹配返回可选展示计划。输入为只读 argv，输出描述需要哪些快照、如何读结果、是否允许格式化。计划无需持有执行权限。没有适配器时直接运行，后续新增适配器只增加展示测试和必要的差分用例。

- 首批建议优先做 `status`、`switch`、`fetch`、`commit`、`merge`、`pull`、`push`、`log`。推送时只在已知实际远端和引用时展示 OID 区间。多 refspec 不能简化成当前分支一行成功。
- 第二批可覆盖 `add` 的暂存变化、`checkout` 的分支和路径区分、`branch` 的覆盖度、`diff` 的分页与统计、`rebase` 的冲突状态。`stash` 等先用通用展示。
- `status` 是首个深度适配样板。当前 `GitRepo::status` 固定使用 `--porcelain=v2 --branch --untracked-files=all -z`。可用于默认看板的结构化查询，不能覆盖 `-s`、`--ignored`、`-z` 或用户配置选择。保留 `GIT_OPTIONAL_LOCKS=0`。现有 [repo_status_clean_mogit](../../crates/mogit-core/src/ops/mod.rs) 的运行文件过滤限于自身摘要，原始输出不删路径。
- `emit_workspace_ready` 可能额外读取所有仓的状态。只在界面需要且无法复用已有结果时取快照。机器模式、原始输出和长文本命令不为看板重复扫描。解析结果不确定时保留原诊断，禁止靠匹配本地化文案判定推送成功。

## 5 终端与分页

命令需要哪些终端能力，和能否美化输出分开判断。没有适配器的 Git 别名也可能读 stdin、启动编辑器或输出二进制内容。

| 场景 | 建议执行方式 | 验收重点 |
| --- | --- | --- |
| `status`、普通 `fetch` 等短任务 | 有界并发，按仓更新主屏看板 | 仓库行稳定，错误详情可回滚查看，结束后恢复光标 |
| `log`、`diff`、`show`、`reflog` | 串行流式输出或有界缓存，按仓分组 | 长输出不交错、不截断、不把所有历史读进内存 |
| `add -p`、交互提交、`rebase -i` | 释放看板和 raw mode，每次只允许一个前台会话读取终端 | 编辑、取消和中断都回收终端，输入不会落到另一个仓 |
| `commit -F -`、`apply -` 等读管道的命令 | 单仓保留输入。多仓分发语义单独确认 | 防止并发抢读、后续仓只读到 EOF，或误把同一补丁应用到所有仓 |
| `status -z`、`ls-files -z`、二进制 blob | 原始数据与展示文本分路 | 单仓原始数据不混入仓名、ANSI、换行或摘要，不做有损 UTF-8 转换 |
| 未识别命令、Git 别名 | 保留完整参数，交互终端下建议保守串行 | 不猜测语法，不私自加 `--no-edit`、`--quiet`、`--porcelain` 等选项 |

现有 [runner](../../crates/mogit-git/src/runner.rs) 的 `Captured` 路径会设置 `GIT_PAGER=cat`、`GIT_EDITOR=true` 等变量，默认关闭 stdin，收集管道后以 `String::from_utf8_lossy` 转换。`Interactive` 路径继承三条标准流，返回的 stdout/stderr 为空。前者不能直接承担无损输出，后者不能假定已捕获内容或具备与前者相同的整组信号处理。

建议把原始字节流保留到输出边界，再决定如何生成文本摘要。交互编辑可复用 `InteractionProvider` 或协调前台 Git，具体方式以能编辑消息、保留 rebase 待办、能取消且不误提交为准。机器模式禁止凭证提示、编辑器和分页器阻塞。需要人工输入而没有安全输入来源时，应明确失败，不能以空编辑器代替用户确认。

### log 的首期候选体验

| 输入 | 拟议行为 |
| --- | --- |
| 终端中运行 `mogit log`，选中多仓 | 先列仓名和当前分支，可选一仓或全部 |
| `mogit --repos core log` | 单仓直接使用 Git 日志体验，不再选仓 |
| `mogit --repos core,api log -10` | 一个分页器，按仓分组，每仓独立取 10 条 |
| `mogit log --oneline -5`、`mogit log --graph` | 显式查询直接分组，各仓保留自己的条数、提交图和格式 |
| `mogit --json log -10` | 每仓一份结果，无选择器或分页器 |
| `mogit log -10 \| cat` | stdout 为管道，按仓稳定输出纯文本，不启动选择器或分页器 |

多仓统一分页时关闭各子 Git 的独立分页器。可先顺序读取，后续再评估临时文件或有界缓冲。用户按 `q` 或下游提前关闭管道时停止继续取数并回收子进程。不给无参数 `log` 私加条数上限。多仓标签页会引入搜索和滚动维护成本，按时间聚合的 `timeline` 会改变 `-N` 和提交图的解释，两者暂缓。

### 中断与现有终端约定

- 保留主屏回滚、上方仓库状态和下方详情。以 80 列及以上验证中文宽度、制表符、长报错和提示框退出。发布选分支默认高亮上次的源与目标。
- 分别判断 stdin、stdout、stderr。当前 `is_machine_mode` 不因单独重定向 stdout 关闭所有交互。`log | cat` 关闭分页的规则不能顺带让 `deploy | cat` 跳过推前确认。
- 首次 Ctrl-C 让子进程组收到一次中断，停止派发新工作，协作等待。不因首次中断增加延时强杀。二次 Ctrl-C 立即强杀仍活动的子进程组，含组长已结束的后代，停止新清理操作。
- 核查 `process_group(0)`、活动进程组登记、`with_interrupt_cleanup` 和 `reraise_interrupt_if_needed` 在捕获、前台、raw mode 三条路径的差异。前台进程已收到终端信号时避免重复转发。仅发布流程恢复自身临时切换且无在途冲突的仓库。
- 保留内部 Git 本地 60 秒、网络 120 秒的超时基线和 `exec` 的独立策略。新增长输出、未知命令及等待用户输入时的计时规则待定。非交互执行仍需超时保护。

## 6 机器输出与退出码

### 保留原始事实和汇总两层

- **每仓结果**记录仓名、是否执行、Git 退出状态、stdout、stderr，以及能可靠获得的前后状态。进程未启动、超时、信号结束与 Git 主动返回非零要能区分。保留 Git 诊断正文，显示命令与错误时处理凭证和控制字符。避免把快照以外的用户数据写进历史记录。
- **请求汇总**复用 [ExecutionReport](../../crates/mogit-core/src/report.rs) 与 [JsonEnvelope](../../crates/mogit-cli/src/envelope.rs)。通用 Git 文本结果可优先用 `repos[].raw_outputs[]` 的 `label`、`command`、`exit_code`、`stdout`、`stderr`。不要拿辅助快照的退出码代替主命令，也不要承诺现有所有命令都填充了该字段。
- **`--json`** 一次输出一份合法信封，`--jsonl` 每行独立可解析，沿用 `repo_finished`、`warning`、`run_finished`。原始分仓文本不能直接混入 JSON stdout。`--non-interactive` 关闭提示、动画和 ANSI。原始二进制在 JSON 中的编码方式待定，不得伪装成无损字符串。
- **多步流程**目前通过 `run_merge_steps_inner` 返回最后执行或停止的步骤，JSONL 可出现多个 `run_finished`。调用方要按步骤保存结果，不能从最后一个信封推断前几步都没执行。需要整条 flow 的聚合报告时单独评审协议。

### 当前退出码与迁移注意事项

| 整体码 | 当前含义 | 调用方必须再核对 |
| --- | --- | --- |
| `0` | 成功或预演完成 | `status`、每仓 `action`、`push_status`。取消推送也可能保留本地合并 |
| `1` | 执行失败 | 哪些仓已完成，失败发生在执行前、执行中还是恢复阶段 |
| `2` | 冲突或需要介入 | 预测、已物化合并、变基冲突或其他仓待处理。不能直接运行默认 abort |
| `3` | 前置条件或策略阻断 | 何时阻断、哪些仓或先前步骤已有副作用 |
| `4` | mogit 参数或交互输入错误 | 前缀、选仓、自有命令参数。未知 Git 选项由 Git 报错 |
| `5` | 写锁占用或已有暂停流程 | 区分正在运行和可恢复检查点，禁止自行删锁 |
| `130` | 中断 | 已完成的提交或推送仍需核验，外层 shell 也要感知中断 |

原生 Git 的退出码与此表分开保存。例如 `diff --exit-code` 的 `1` 可表示存在差异，某个别名返回 `2` 也不代表产生了发布检查点。对完成调度的通用命令，建议全部成功返回 `0`，存在非零结果返回 `1`，中断优先返回 `130`，同时完整保留各仓原始码。具体映射、`--prepare` 停点和任何 Envelope v1 扩展需在公开前定稿。

## 7 发布流程

### 当前调用关系与迁移边界

在 [dispatch.rs](../../crates/mogit-cli/src/dispatch.rs) 中，高级跨仓合并与分层发布所有权统一归入 [ops/deploy/mod.rs](../../crates/mogit-core/src/ops/deploy/mod.rs)（通过 `DeployExecutionMode::{DryRun, LocalOnly, Prepare, Direct}` 与 [push_tier.rs](../../crates/mogit-core/src/ops/deploy/push_tier.rs) 编排），普通 `merge` 和 `push` 则走原生 Git 透传路径。发布引擎直接复用单仓 Git 原语，不通过拼接两条公开 CLI 来组合成发布，从而保证从规划、审核冻结到推送始终持有同一份候选仓库集合、已批准提交与剩余步骤。

```text
选仓、确定路线 → 同步与预检 → 合并预演
  ├─ 有阻断 → 标明止步点与已发生的变化
  ├─ 预测冲突 → 停止，或按授权仅物化冲突仓 → 解决后恢复
  └─ 可执行 → 双轨合并 → 校验目标 → 形成待推候选
       ├─ 本地完成 → 按策略恢复工作树并结束
       ├─ 等待外部检查 → 记录仓库与 OID，停在推送前
       └─ 已批准 → 分层推送 → 核验远端与工作树 → 下一步或结束
```

### 发布各阶段的目标与保护

1. **制定计划**时使用 `--from` 和 `--to`、交互所选分支对或 `[flows]`。保留缺失分支策略、`--no-fetch`、源目标分叉检查、目标快进条件、无树变化策略和跨仓预检。预演使用隔离对象库，后一步读取前一步的虚拟结果。实跑的 fetch 可能已更新跟踪引用，报告应说明已发生的变化。
2. **选择合并方式**时先检查目标分支的检出状态。能安全免检出时，复用 `merge-tree --write-tree`、`commit-tree`、带旧 OID 校验的 `update-ref`。目标已检出时按工作树路径处理。保留其他 worktree 占用检查、冲突按需物化、源提交包含关系和相应合并策略的父节点检查。
3. **确定待推仓库**时区分本次合并、已包含源但本地领先、缺源跳过、无变化、无远端、已推送、失败、已放弃和拒推。现有直接发布可包含 `AlreadyMerged + ahead_of_remote`。展示这个集合及各仓待推区间，不能把所有 `skipped` 一律纳入或排除。无远端时明确记录跳过或失败，不能报告推送成功。
4. **每一步推送前**核对目标身份，按仓库和目标 OID 记录确认。换仓、改提交、变基产生新 OID 时，旧确认不覆盖新内容。已拒绝或放弃的仓不得因为恢复、配置变化或下一步重新选仓而再次进入发布范围。
5. **分层推送**依照 `depends_on` 和 `push_tier`，层内有界并发，按 `tier_delay_secs` 控制层间等待，低层失败时阻止更高层。推送固定的提交到目标 ref，核对实际写入的远端。已成功的仓与待重试的仓分别记录。
6. **遇到拒推**时，只有发布策略可决定是否执行一次保留合并拓扑的变基重试。保留 `ff_only` 禁止变基、历史改写检查、冲突暂停和恢复原分支逻辑。严格审核过的提交发生变化时回到审核停点。不得把重试后不同的提交当作原批准结果。
7. **完成前**核验合并结果、实际远端引用和工作树恢复情况。保留每步报告和剩余步骤。分支推送成功只说明 Git 端的结果，外部测试和实际环境状态由调用方单独确认。

### 发布运行模式及停止位置

| 调用方式 | 本地结果 | 推送与恢复 |
| --- | --- | --- |
| `mogit --dry-run deploy` | 仅在隔离对象库预演 | 不更新真实引用，不生成可恢复的发布，不改写上一运行 |
| `mogit deploy --local-only` | 高级本地双轨合并成功即完成 | 不推送（`resumable = false`）。若合并中途遇冲突，恢复后仍以本地完成为终点 |
| `mogit deploy --prepare` | 合并后冻结本步候选与目标 OID，等待外部检查 | 不推送（`resumable = true`）。通过本步检查后执行 `deploy --resume` 推送，拒绝时可 `deploy --abort` 安全放弃 |
| `mogit deploy` | 完成合并和推送前预览 | 直接发布路径（人类 TTY 下推前确认，`-y` 或机器模式下自动按层推送） |
| `mogit deploy --resume/--abort [--run-id <id>]` | 读取指定运行检查点 | 继承原意图、候选与作用域，继续可执行步骤或仅撤回允许撤回的未发布结果 |

`--local-only` 复用发布引擎完成纯本地免检出双轨合并，避免额外引入第二套合并生命周期；`--prepare` 解决需要先外部测试/审批再推送的两步门禁需求，两者互斥。

### 外部检查与发布必须指向同一提交

`deploy --prepare` 的标准两步验证工作流如下：

```bash
mogit -C "$ws" --json --repos core,api deploy --from feature/x --to test --prepare
# 保存本步 run_id 和逐仓候选，在隔离工作区检出对应 OID 并完成检查
mogit -C "$ws" --json deploy --resume --run-id "$run_id"
```

- **准备阶段**保存本步运行标识、原选仓条件、仓库、实际推送目标身份、目标 ref、源 OID、目标旧值、新目标 OID 和变更摘要。远端身份避免明文凭证。候选为空时结束，不发起默认全仓推送。
- **执行检查**时需注意，免检出合并后原工作目录可能仍在功能分支。调用方应在每仓对应的 `new_target_oid` 上验证，记录实际通过的 OID。`mogit` 只管理 Git 身份与停点，不硬编码测试命令或项目环境。
- **继续推送**要求运行已处于等待检查状态，且调用方已批准本步。若原先停在冲突，恢复只推进到本次准备完成，不能一次跨过审核。`--json`、`-y` 或解决冲突本身均不能替代外部检查。
- **推送前**重新核对仓库、实际远端、目标 ref 和 OID。目标被追加、amend、远端先行或需要变基时停止，重新规划并验证变化后的结果。多步 flow 建议每步独立检查，前一步批准不能覆盖下一步。
- **推送后**逐仓比较批准 OID 与实际远端目标，记录成功、未执行和失败。外部检查拒绝后仅在授权下按指定运行中止，不回滚已发布结果。

## 8 检查点与恢复

### 谁创建状态，谁负责恢复

| 操作 | 继续或重试 | 放弃 |
| --- | --- | --- |
| 原生合并 | `mogit --repos core merge --continue` | `mogit --repos core merge --abort` |
| 原生变基 | `mogit --repos core rebase --continue` | `mogit --repos core rebase --abort` |
| 原生拣选提交 | `mogit --repos core cherry-pick --continue` | `mogit --repos core cherry-pick --abort` |
| 跨仓发布 | 指定运行的 `deploy --resume` | 指定运行的 `deploy --abort` |
| 批量改名 | 核验 `.mogit/pending_renames.json` 后重跑原命令 | 由改名流程报告已完成与未完成项，不交给发布回滚 |

历史独立 `push` 在变基冲突或发生本地变更时曾写检查点或更新前序合并记录的回滚基线；现已在 [push_tier.rs](../../crates/mogit-core/src/ops/deploy/push_tier.rs)、[resume.rs](../../crates/mogit-core/src/ops/deploy/resume.rs) 和 [abort.rs](../../crates/mogit-core/src/ops/deploy/abort.rs) 中完整保留对遗留 `"merge"`、`"push"`、`"deploy"` 三类磁盘检查点的向后兼容收尾能力，普通 Git 透传请求不再创建、借用或覆盖发布检查点。

### 必须随引擎迁移的保护

| 情形 | 实现与验证要求 |
| --- | --- |
| 预演、阻断和旧运行 | `run_id` 出现在报告中不等于存在可恢复文件。核对 `checkpoint`、归属、`resumable` 和 `zero_mutation`。预演返回 2 后不能对默认 `latest.json` 执行回滚 |
| 待执行或失败 | 区分 `planned_action`、`state`、`execution_stage` 和 `push_status`。`NotStarted` 不接管手工合并。未完成的 `MaterializeConflict` 要先处理，禁止越过它直接推送 |
| 合并与变基归属 | 核对目标分支、HEAD、`MERGE_HEAD`，或变基的 `head-name`、`orig-head`、`onto`。只看仓库里有没有在途操作、只比较提交数量都不足以证明归属 |
| 冲突标记 | 持久化原冲突路径并保留并集。检查暂存 blob 或实际目标提交，按同一版本的属性读取标记宽度。重复恢复、切回功能分支不能漏检，CRLF 与行尾空白不应误报 |
| 部分恢复和拒推 | 当前过滤范围与原范围取交集。保留 `confirmed_push_oid`、`push_declined`、`remaining_steps`、`no_fetch` 和缺失分支策略。其他仓仍待处理时保留恢复入口 |
| 中断和重试 | 低层失败不能跳过中间仓，已成功的仓不重复推送。中止受锁或临时故障阻断时保留已完成进度及剩余状态 |
| 回滚保护 | 通过 [verify_remote_publication](../../crates/mogit-core/src/ops/deploy/abort.rs) 等路径验证发布状态。已推送、无法核实远端、含用户新增提交或路径有冲突时保留现场。不得静默硬重置或强推 |
| 路径与工作树 | 复制工作区后按当前根目录重新定位。覆盖检查包括未跟踪、忽略、重命名原路径、目录前缀和符号链接。只恢复本次切换过的工作树 |
| 远端改名 | [ops/rename/mod.rs](../../crates/mogit-core/src/ops/rename/mod.rs) 保留保护分支、远端身份、分支切换后重新解析 push URL、旧分支祖先关系、新分支核验和带 lease 删除。仅明确要求 `--delete-remote` 时进入远端删除路径 |

## 9 实施顺序

各阶段均要能单独验证。先在测试中走通新路径，等对外行为和迁移方案确认后再切换入口。阶段编号仅用于这次重构，历史 V5 的里程碑留在[归档](../archive/README.md)。

| 阶段 | 工作内容 | 完成标志 |
| --- | --- | --- |
| 1. 固定边界 | 把第 2 节转成表驱动测试，列出所有受影响的帮助、脚本、Skill 和旧检查点 | 能在不启动 Git 的情况下断言前缀、原始后缀、命令归属和错误输出模式 |
| 2. 打通通用路径 | 打通前缀解析、未知命令、选仓、单仓执行、逐仓结果和普通文本及 JSON 输出 | 第 1 节 `probe` 通过，陌生 Git 选项保留 Git 错误，未选仓不执行 |
| 3. 隔离发布逻辑 | 将合并规划、推送候选、分层、重试和恢复归入发布引擎 | 现有发布安全测试继续通过，普通命令不依赖发布状态机 |
| 4. 迁移 Git 同名命令 | 先做 `status` 与 `switch` 的适配，再做 `fetch`、`add/commit`、`merge/push`。并行验证前台交互、长输出和 `log` | 同一 Git 输入在适配前后结果一致，显式输出格式可直通，写操作只发生一次 |
| 5. 收拢自有命令 | 按已确认的命名和模式迁移发布入口、工作区辅助能力和旧检查点 | 旧运行有可验证的收尾路径，准备、取消、恢复和拒推不扩大操作范围 |
| 6. 切换调用方 | 更新帮助、错误提示、README、Skill、协议示例与测试 | 用户和 Agent 均能从文档完成日常操作和一次带冲突的发布演练 |

### 第一个实现任务可以直接从这里开始

- 在 [CLI 单元测试](../../crates/mogit-cli/src/lib.rs) 增加原始 argv 用例。把前缀解析结果与未消费切片一起返回，避免再次从字符串推断参数。测试未知短选项、重复值、空值、非 UTF-8、`--` 和参数值恰好等于全局开关。
- 在 [E2E 测试](../../tests/e2e_scenarios.rs) 复用 `MockWorkspace::builder()`、`run_mogit_json`，构造 `core`、`api` 和一个排除仓。两个 Git 别名产生可区分的输出，排除仓用计数文件证明没有执行。先复现当前失败。
- 在分派层接入一个通用 Git 请求。在核心层复用 `RepoFilter`、`RunnerRef`、`parallel_map` 和 `finish_report`。单独统计用户请求，区分版本探测和仓根检查。可在 `mogit-git` 单元测试中用 [FakeGitRunner](../../crates/mogit-git/src/runner.rs) 记录 cwd 与 argv。跨 crate 测试使用它时只在测试依赖开启 `test-utils`。
- 再加一个失败仓，验证 stderr 和原始退出状态可查。使用同一二进制重跑同一测试，最后复跑原有 `deploy` 冒烟用例。这个任务不需要改写合并算法、设计日志 TUI 或迁移配置。

### 切换前逐一清理调用方

| 现有调用或文案 | 迁移要求 |
| --- | --- |
| `mogit status --json`、`mogit push --repos core` | 将全局参数前移。尤其是旧的后置选仓参数，迁移前不得假设仍能限制范围 |
| `commit --files-json/--files-file` | 改为逐仓核对索引与路径、按需暂存、再核对后提交。移除旧入口时同步更新 [Agent 规则](../../skills/mogit/SKILL.md) |
| `merge --from … --to …` 后独立 `push --branch …` | 明确需要高级本地完成、等待审核还是直接发布。不能简单替换成另一个全仓 `push` |
| `mogit resume`、`mogit abort`、`Not pushed` | 对应 [CoreError](../../crates/mogit-core/src/lib.rs)、[passthrough/execute.rs](../../crates/mogit-core/src/ops/passthrough/execute.rs)、[发布收尾](../../crates/mogit-core/src/ops/deploy/finalize.rs)、[看板](../../crates/mogit-tui/src/sink/mod.rs)和[摘要](../../crates/mogit-tui/src/format/summary.rs)。提示可直接复制，保留运行 ID 和选仓限制 |
| 工作区初始化、旧配置迁移 | 初始化切换为 `mogit setup --scan`（旧 `mogit init` 不得在升级后悄悄变成多仓重初始化）；历史 V0–V4 根 `config.toml` 改为打开时加锁自动迁移至 `.mogit/config.toml` 并清理旧文件，移除独立迁移子命令 |
| [CLI 参考](../../skills/mogit/references/cli-reference.md)、[JSON 参考](../../skills/mogit/references/json-protocol.md)、[配置参考](../../skills/mogit/references/config-and-topology.md) | 示例取自真实调用，逐行解析 NDJSON。说明哪些策略只对发布生效、何时持锁，以及哪类调用会生成检查点 |

Agent 迁移须区分查看状态、修改本地、推送、远端删除和回滚的授权。仅要求解决冲突时不能自动续推剩余步骤。旧版 `workspace.push_hint_repos` 只是构造提示的辅助信息，空数组表示没有待推项，省略字段也不等于授权推送所有仓库。

## 10 差分验收

### 以真实 Git 建立对照

使用 [mock-repo](../../crates/mock-repo/src/lib.rs) 构造两组起点相同、远端互相独立的临时仓库。一组逐仓执行 `git -C <repo> <argv...>`，另一组通过 `mogit` 选择相同仓库。固定 Git 配置、身份、时间与初始引用。任何推送或删除测试均在临时裸远端中执行。

| 比较对象 | 核对方式 |
| --- | --- |
| 工作树和索引 | 比较 `git status --porcelain=v2 -z`、`git ls-files --stage -z`、`git diff --cached --binary` 与工作树内容。另查未跟踪和被忽略文件是否还在 |
| HEAD、提交和引用 | 核对当前分支或 detached 状态、提交树、父节点、消息、各分支与远端跟踪引用。元数据无法固定时比较结构和内容，避免仅按新提交哈希判错 |
| 远端 | 直接读取各临时裸仓的 refs，分别核对源和目标。不要仅凭本地跟踪引用或终端成功文案判定 |
| 执行事实 | 对比逐仓退出状态、诊断、钩子次数、是否有在途操作、未选中仓库是否未动。原始输出按字节比较，美化输出按事实和顺序比较 |
| mogit 自身状态 | 核查配置、锁、`runs`、`latest.json`、`history.jsonl` 和改名记录。只读调用不写工作区，原生命令不污染发布状态 |

### 最低场景集

| 编号 | 构造 | 必须观察到 |
| --- | --- | --- |
| A1 | 两个仓同名不同定义的 Git 别名，另有排除仓 | 各执行一次，结果正确归仓，未注册也能工作 |
| A2 | 未知 Git 命令、已适配命令的未知参数、参数值为 `--json` | Git 报错保留，成功和错误路径都不重扫后缀 |
| A3 | `--profile`、`--repos`、`--exclude` 组合，空 token、错误默认 profile | 选择结果符合第 4 节，非法过滤条件没有用户命令被执行 |
| A4 | 路径含空格、前导连字符、前后空白、方括号、非 UTF-8 和独立 `--` | argv 无损，Git pathspec 与直接调用相同 |
| G1 | 同一文件部分暂存，另有无关暂存项，分别测 `commit -m`、`-a` 和显式路径 | 提交树、剩余索引和工作树与 Git 对照一致 |
| G2 | 提交钩子失败、提交后中断、输出无法解析 | 无第二次提交，已完成提交不因恢复旧索引而被抵消 |
| G3 | 脏树但无覆盖、目标被其他 worktree 占用、`checkout -- <path>` | 按 Git 结果保留修改，逐仓反映部分成功，恢复路径不切分支 |
| G4 | 两仓 fetch 配置不同，有陈旧远端跟踪引用 | 默认行为各自生效，无额外 prune 或本地分支移动 |
| G5 | 各仓当前分支不同，`merge` 有快进、冲突及原生继续或中止 | 不额外同步和回切，不写发布检查点 |
| G6 | 不同 upstream、无参推送、显式 refspec、非快进拒绝、`push --dry-run` | 远端与 Git 对照一致，失败不触发本地变基 |
| T1 | `log` 单仓、多仓、`--graph`、管道、提前退出、长历史 | 同时最多一个分页器，每仓独立限量，回收所有子进程 |
| T2 | 真 PTY 下 `add -p`、编辑器、raw mode 选择器、Bash 循环和管道 | 单一输入所有者，首次中断协作等待，二次整组结束，终端可继续使用 |
| T3 | `-z`、二进制、无色输出、JSON 参数错误、JSONL 多步与混合失败 | 原始数据无插入，机器协议可解析，逐仓原始状态可追溯 |
| D1 | 缺源仓有独立草稿，另一仓已包含源且领先，另测空候选 | 仅批准的仓和 OID 被推送，空集不扩大 |
| D2 | 免检出合并后工作树仍在源分支，检查后目标或远端移动 | 验证实际目标提交，批准失效后停止推送新内容 |
| D3 | 多步发布首步已推，后一步预测冲突。另测仅预演且已有旧记录 | 不误撤前一步或旧记录，只有正确运行可继续 |
| D4 | 物化中断、反复恢复、局部拒推、人工合并、用户追加提交 | 不越过待处理仓，不误接管或删除用户工作，其他仓仍可恢复 |
| D5 | 低层成功、中间层失败、高层待推，随后恢复或放弃 | 不漏中间仓、不重复推低层、不越级，已发布引用受保护 |
| D6 | 旧版三类检查点、工作区副本、改名后 push URL 改变 | 保留可恢复性，不碰原工作区，不向变化后的远端误删分支 |

### 现有测试如何迁移

历史基线有 221 项 Rust 测试和 74 项独立验收场景。旧脚本涉及旧名称、目录和 CLI，仅作场景来源。把仍适用的关键场景落入仓库测试，避免依赖某台机器的临时路径。不要把保留旧接口的断言当成新产品目标，也不要删除它背后的安全断言。

- [单仓 Git 集成测试](../../crates/mock-repo/tests/mogit_git_integration.rs)保留真实 Git、临时对象库、linked worktree、字节和路径用例。
- [核心集成测试](../../crates/mogit-core/tests/m2_core_integration.rs)将隐式暂存、强制快进等旧行为按新归属拆开，保留选仓、配置、改名、进程和数据保护。
- [合并引擎测试](../../crates/mogit-core/tests/m3_merge_engine.rs)保留免检出合并、依赖分层、变基、部分失败、归属和回滚保护。独立推送的高级恢复用例迁给发布或旧检查点兼容测试。
- [二进制 E2E](../../tests/e2e_scenarios.rs)增加第 2 节和上表的差分测试。原有 `round3_p1_3`、`round3_p1_4`、`case_31` 等真终端与进程组测试继续运行。同步更新旧参数位置和帮助文本断言。

各阶段在仓库根目录执行以下检查，并核对两个底层 crate 的运行时依赖树没有引入 UI、CLI、异步运行时或禁用错误库。

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo tree -p mogit-git -e normal
cargo tree -p mogit-core -e normal
git diff --check
```

## 11 已落地的边界决策

以下关键边界决策已在现行架构（详见 [architecture.md](architecture.md)）中定稿落地：

| 领域 | 边界问题 | 现行落地契约 |
| --- | --- | --- |
| 前缀与转义 | 自有命令与 Git 别名重名、两类全局参数冲突 | 采用第 2 节的前置 `--` 强制直通 Git；命令名之后的未知参数自然透传，绝不重扫尾部 |
| 预演与检查点隔离 | 前置 `--dry-run`、未知命令的锁和暂停流程保护 | 对通用 Git 命令传前置 `--dry-run` 执行前报错（退出 `4`）；区分活动写锁（`.mogit/lock`）与暂停检查点，暂停期间允许 `status`/`diff`/`add` 等通用 Git 操作 |
| 多仓高影响操作 | `init`、`clone`、`config --global` 与仓根校验 | `init --scan` 拦截提示 `setup --scan`；多仓未转义 `init`/`clone`（机器模式退出 `4`，交互需确认）与多仓 `config --global/--system`（退出 `4`）均在执行前保护 |
| 机器协议与字节流 | 聚合退出码、二进制输出、stdin、多仓原始流边界 | 通用路径保留逐仓 `raw_outputs` 原始退出码，单仓支持 `-z`/二进制无损直出与管道 `stdin` 转发（多仓 `stdin` 退出 `4`） |
| 交互与统一分页 | 裸 `log` 选仓、前台编辑器接管与信号中断 | 多仓 TTY 裸 `log` 提供选仓器并共用单一 `UnifiedPager`；交互式 Git 释放看板串行接管前台 TTY；首次 `Ctrl-C` 协作等待，二次整组 `SIGKILL` |
| 发布与两步验证 | `--local-only`、`--prepare`、审核放行信号、旧运行恢复路径 | 单一 `deploy` 引擎统一承载，`--prepare` 冻结候选与目标 OID 并在 `deploy --resume` 推前重验防漂移，同时兼容恢复旧版三类检查点 |
| 自有命令精简与迁移 | `setup`、旧配置自动迁移、`manual`、`squash` | 自有命令收敛为 `deploy`、`setup`、`rename`、`exec` 四个；历史 V0–V4 根 `config.toml` 在非 `--dry-run` 打开时加锁原子迁移至 `.mogit/config.toml` 并清理旧文件 |

重构完成后，用户能直接运行尚未适配的 Git 命令，常用命令的行为经得起逐仓 Git 对照。发布报告能说明**哪些仓库的哪些提交获批、实际推送了什么、哪些工作还可以安全恢复**。
