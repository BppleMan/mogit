# mogit 使用与配置指南

> 项目概览与快速上手见 [README](../README.md)。

`mogit` 是一个纯粹的多仓库 Git 命令行工具，设计理念为**“默认透传，按需适配”**：

- **日常 Git 原生直通**：把日常命令开头的 `git` 换成 `mogit`（加上选仓参数），即可在多个仓库并发或按序执行原生 Git 命令、Git 全局选项（如 `-c key=val`）以及各仓自定义的 Git 别名。
- **跨仓编排自有命令**：当需要**后台零检出双轨合并、外部测试审核门禁（`--prepare`）、按依赖拓扑分层推送、冲突断点续跑与安全回滚**时，显式使用 `mogit deploy`（辅以 `setup`、`rename`、`exec` 共 4 个自有命令）。
- **同时服务人类终端与 AI Agent**：人类终端留在主屏幕呈现单行仓库看板、统一分页与前台交互，不破坏终端原生回滚；脚本与 AI Agent 通过前置 `--json` / `--jsonl` / `--non-interactive` 获得零交互阻塞、零 ANSI 污染的结构化输出与确定性退出码。

---

## 核心特性

- **全量 Git 参数无损透传 + 按需只读适配**：任何未专门适配的 Git 子命令、新版本选项或仓库本地 `alias` 均可直接跨仓运行；对 `status`、`switch`、`fetch`、`commit`、`merge`、`push`、`log` 等高频命令提供只读观察适配（不改写用户 `argv`、不夹带私货参数、不重复执行写操作）。
- **后台零检出合并（`deploy`）**：当目标分支未在当前工作区检出且无冲突时，`mogit deploy` 直接在 Git 对象库（`merge-tree` + `commit-tree` + CAS `update-ref`）完成双父合并——**不切分支、不打断手头写了一半的未提交代码、不触发 IDE 重建索引**。
- **两步外部验证门禁（`deploy --prepare`）**：合并完成后冻结候选仓库与目标提交 OID（`new_target_oid`）并停在推送前，供外部跑编译测试、SQL 校验或人工评审；通过后执行 `mogit deploy --resume --run-id <id>` 精确推送已批准的提交（若本地或远端目标发生偏移则自动拦截拒推）。
- **冲突只展开出问题的仓库**：发布前全仓先做零副作用预演；遇到冲突时，可仅将发生冲突的仓库切到目标分支进入标准 `MERGE_HEAD` 状态，在 IntelliJ IDEA / VS Code 中解决后用 `mogit deploy --resume` 续跑并自动切回原分支，或用 `mogit deploy --abort` 安全撤回**未推送**的本地合并。
- **按依赖拓扑分层推送**：支持通过 `depends_on` 或 `push_tier` 定义发布推送先后顺序，低层失败自动阻断高层；历史 V0–V4 根目录 `config.toml` 在打开时自动无感升级至 `.mogit/config.toml`。

---

## 环境要求与安装

- **Git**：`>= 2.38.0`（零检出对象库合并依赖新版 `git merge-tree --write-tree`）
- **Rust**：`rustc >= 1.89`（Rust 2024 Edition）

从 crates.io 安装：

```bash
cargo install --locked --version 0.1.0 mogit
```

或在源码仓库根目录本地编译安装：

```bash
cargo install --locked --path .
```

验证安装：

```bash
mogit --version
mogit --help
```

---

## 命令行语法与严格前缀规则

```text
mogit [mogit 全局参数...] [--] <命令> [命令参数...]
```

1. **`mogit` 全局参数必须写在 `<命令>` 之前**：
   `mogit` 从左向右只消费认识的全局前缀，遇到第一个非全局参数（即 `<命令>` 或 `-c` 等 Git 全局参数）立即停止，把后续所有参数原封不动交给对应自有命令或原生 `git`。
   - 正确：`mogit --json status`、`mogit --repos core,api push`、`mogit -C /path/to/ws --repos core log -5`
   - 注意区别：`mogit status --json` 中的 `--json` 在命令名之后，会被原样传给 `git status --json`（不会开启 `mogit` 的 JSON 模式）！
2. **用 `--` 强制走 Git 透传**：
   当你的 Git 别名与 `mogit` 自有命令重名，或需要向 `git` 传递顶层全局选项时，在 `mogit` 全局前缀末尾加一个独立的 `--`：
   ```bash
   # 调用各仓名为 deploy 的 Git alias，而非 mogit deploy
   mogit --repos core -- deploy

   # 向底层 git 传递顶层选项 --no-pager
   mogit -- --no-pager log -3
   ```
   （命令内部的 `--`，如 `mogit add -- src/a.rs`，仍原样保留给 Git。）
3. **预演（`--dry-run`）不猜测、不退化为实跑**：
   - 前置 `mogit --dry-run <自有命令>`（如 `mogit --dry-run deploy ...`、`mogit --dry-run setup --scan`）用于 `mogit` 自有工作流的零副作用预演；
   - 对通用 Git 命令传入前置 `mogit --dry-run <git-cmd>` 会在**执行前直接拒绝（退出码 `4`）**，防止不支持预演的命令被误跑。需要 Git 原生预演时，请按 Git 原生写法放在子命令后，例如：`mogit push --dry-run origin main`。

### `mogit` 全局前缀选项一览

```text
-C, --cwd <PATH>         指定工作区起始目录（向上查找 .mogit/config.toml 或旧版根 config.toml）
    --profile <NAME>     按配置中的 [profiles.<NAME>] 筛选仓库
    --repos <a,b>        仅操作指定仓库（逗号分隔或重复传参；未同时传 --profile 时直接从全量仓库选取，不受 default_profile 限制）
    --exclude <c,d>      从已选集合中排除指定仓库
    --dry-run            mogit 自有命令零副作用预演（通用 Git 命令请用原生写法如 mogit push --dry-run）
-y, --yes                自动确认 mogit 自有交互提示（如 deploy 推前确认；绝不给 Git 注入 --force 或代答交互式 Git）
-v, --verbose            附带打印底层 git 或外部命令的原始 stdout/stderr
    --non-interactive    禁用交互提示与终端原地刷新，输出无 ANSI 转义符的纯文本
    --json               输出单条 JSON Envelope (schema_version = 1)
    --jsonl              按行流式输出 NDJSON 事件（repo_finished / warning / run_finished）
```

> **中断约定（`Ctrl-C`）**：按第 1 次 `Ctrl-C` 时，`mogit` 停止派发新任务、向在途子进程组转发一次中断并协作等待退出（对 `deploy` 还原临时切换过的工作树）后以退出码 `130` 结束；若子进程或 Hook 卡死，按第 2 次 `Ctrl-C` 会立即对活动子进程组发送 `SIGKILL` 强制终止。

---

## 快速开始

### 1. 初始化新工作区（`mogit setup`）

假设目录结构如下（父目录下包含多个 Git 子仓库，或父目录本身也是 Git 仓库）：

```text
my-workspace/
├── core/
├── service-order/
└── service-user/
```

在工作区根目录执行：

```bash
cd my-workspace
# 可先预演即将生成的配置
mogit --dry-run setup --scan

# 正式扫描并创建 .mogit/config.toml（已存在时拒绝覆盖）
mogit setup --scan
```

*（注：工作区初始化使用 `mogit setup --scan`，把 `init` 留给原生 Git。）*

### 2. 历史 `config.toml`（V0–V4）自动无感迁移

如果工作区根目录已有历史 `mogit` 的 `config.toml`（V0–V4），**无需手工运行任何迁移命令**：

- 运行任意常规 `mogit` 命令打开该工作区时，`mogit` 会在校验历史配置签名（绝不误碰业务项目自己的 `config.toml`）并探测 `.mogit/lock` 无排他写锁后，通过 `.mogit/migrate.lock` 串行加锁，将仓库列表、受保护分支、MRU 分支记忆及 `prod != main` 时的 `[flows.prod]` 路由原子写入 `.mogit/config.toml`（V5），并直接删除旧根目录 `config.toml`（不生成 `.bak` 残留备份文件）。
- 前置 `--dry-run` 预演模式下仅在内存中完成 V0–V4 → V5 转换，保持严格的零写盘语义。
- `mogit config ...` 直接透传给各仓库原生 `git config`。

---

## 命令总览：两类入口

### 一、4 个 `mogit` 自有命令

| 命令 | 用途 |
| :--- | :--- |
| `mogit deploy` | 跨仓双轨合并与分层发布引擎：支持直接合并推送、`--dry-run` 虚拟预演、`--local-only` 纯本地合并完成、`--prepare` 推前冻结候选等待外部测试、`--resume [--run-id <ID>]` 断点续跑、`--abort [--run-id <ID>]` 安全回滚未推送合并 |
| `mogit setup [--scan]` | 扫描当前目录及一级子目录中的 Git 仓库，生成 `.mogit/config.toml`（V5） |
| `mogit rename` | 按前缀批量重命名本地分支（受 `protected` 保护，可选 `--delete-remote` 配合持久化账本安全推送新分支并带租约删除远端旧分支） |
| `mogit exec` | `mogit exec [--shell] [--timeout <SECS>] -- <CMD> [ARGS...]`，在选中仓库根目录下批量执行任意外部命令 |

### 二、通用 Git 透传与只读适配

除上述 4 个自有命令外，**所有 Git 命令与仓库本地别名**均直接在选中仓库执行原生 Git：

| 常用示例 | 行为说明 |
| :--- | :--- |
| `mogit status` / `mogit status -sb` | 裸 `mogit status` 展示多仓实时单行看板（`GIT_OPTIONAL_LOCKS=0` 零写锁）；带显式格式参数（如 `-sb`、`--porcelain=v2 -z`）时保留 Git 原始输出 |
| `mogit fetch` / `mogit fetch --all --prune` | 按各仓自身 Git 配置拉取远端，不强加 `--prune` 或隐式移动本地分支 |
| `mogit switch <branch>` / `mogit checkout -- <file>` | 遵循原生 Git 分支切换与路径恢复语义（恢复文件不会误报为切换分支） |
| `mogit add -- <path>` + `mogit commit -m "<msg>"` | 遵循原生 Git 暂存区（index）与提交语义，支持部分暂存、`-a`、`--amend`、交互提交与 `add -p` |
| `mogit merge <branch>` / `mogit push` | 原生合入各仓当前 `HEAD` / 按 Git `upstream` 与 `push.default` 原生推送（不建发布检查点、不套用发布分层或自动变基） |
| `mogit log` / `mogit diff` / `mogit show` | 多仓 TTY 下裸 `mogit log` 可选单仓或全部，长输出通过单一统一分页器按仓分组浏览（按 `q` 立即停止后续取数并回收子进程） |
| `mogit rebase` / `stash` / `branch` / `config` / `<alias>` | 原样透传给各仓 Git；交互式命令（如 `rebase -i`）自动释放看板并按仓串行接管前台终端 |

---

## 常见工作流指南

### 1. 查看状态、日志与日常分支操作

```bash
# 查看多仓看板（当前分支、脏文件、远端 ahead/behind、在途操作与待恢复的 deploy 提示）
mogit status

# 使用原生精简格式查看指定仓库
mogit --repos core,service-order status -sb

# 拉取远端更新
mogit fetch --prune

# 批量创建或切换功能分支
mogit switch -c feature/payment
mogit switch feature/payment

# 查看最近提交日志（多仓统一分页；管道下自动输出纯文本）
mogit --repos core,service-order log --oneline -5
```

### 2. 跨仓按路径精确暂存与提交（`add` + `commit`）

不同仓库修改了不同文件时，按原生 Git 习惯先检查已有暂存区、按仓暂存路径、核对暂存差异后再统一提交：

```bash
# 1. 先检查目标仓库是否已有暂存内容
mogit --repos core,service-order diff --cached

# 2. 按仓库暂存各自需要提交的路径
mogit --repos core add -- src/order.rs
mogit --repos service-order add -- src/handler.rs tests/order_test.rs

# 3. 核对即将提交的精确差异
mogit --repos core,service-order diff --cached

# 4. 跨仓统一提交（部分暂存文件中未暂存的工作区修改会按 Git 原生语义完整保留在工作树）
mogit --repos core,service-order commit -m "feat(order): 对齐订单状态枚举"
```

### 3. 跨仓合并与分层发布（`mogit deploy`）

`mogit deploy` 专职负责跨仓免检出双轨合并、发布候选隔离、分层推送与恢复，提供 4 种运行模式与 2 个恢复动作：

```bash
# 模式 A：零副作用预演（支持多步 --flow 虚拟推导，绝不写锁、绝不覆盖已有检查点）
mogit --dry-run deploy --from feature/payment --to test
mogit --dry-run deploy --flow prod

# 模式 B：直接合并并按 push_tier 升序推送（终端交互下推前展示摘要待确认；前置 -y 可免确认直接推）
mogit deploy --from feature/payment --to test
mogit -y deploy --flow prod

# 模式 C：纯本地双轨合并（合并并恢复工作树后立即结束，绝不推送远端）
mogit deploy --from feature/payment --to test --local-only

# 模式 D：两步外部审核/测试门禁（合并后冻结候选仓库与目标 OID，停在推送前）
mogit --json --repos core,service-order deploy --from feature/payment --to test --prepare
```

#### 两步外部验证（`deploy --prepare` → 外部检查 → `deploy --resume`）要点

1. **冻结候选集与目标提交**：`deploy --prepare` 完成双轨合并后，会在检查点中记录本次候选仓库、远端目标指纹与每仓合并后的 `new_target_oid`（缺源跳过的仓库即使目标分支上有无关本地草稿也**绝不会**混入候选集）。
2. **针对 `new_target_oid` 执行验证**：由于后台零检出合并不会切换当前开发目录（工作树仍停在你的 `feature/*` 分支），外部跑单元测试、集成验证或代码审查时，应在临时 worktree 或隔离环境中检出各仓报告的 `new_target_oid` 进行验证。
3. **批准推送或安全放弃**：
   ```bash
   # 验证通过：重新核对各仓目标分支仍指向已批准的 OID 且远端未发生偏移后，按层推送
   mogit deploy --resume --run-id <run_id>

   # 验证未通过：安全撤回本次未推送的本地合并
   mogit deploy --abort --run-id <run_id>
   ```
   > **冲突不跨过审核停点**：若 `deploy --prepare --materialize-conflicts` 中途遇到合并冲突（退出码 `2`），解决冲突后第一次执行 `mogit deploy --resume` **只会推进到合并完成并停在待外部验证状态**（即使传了 `-y` 或 `--json` 也不会越过外部检查直接推送）；完成外部验证后再次执行 `mogit deploy --resume` 才会真正推送远端。

### 4. 冲突物化、断点续跑与安全回滚（`deploy --resume` / `deploy --abort`）

`deploy` 修改任何仓库前会先做全仓只读 `merge-tree` 预演：

1. **发现预测冲突时**：
   - 终端交互模式下会列出冲突仓库和冲突文件，询问是否展开到工作区；
   - 非交互模式下默认**全仓零变更停住**（退出码 `2`），仅在显式传入 `--materialize-conflicts` 时展开冲突。
2. **在 IDE 中解决冲突并续跑**：
   - 展开后，**只有发生冲突的仓库**会切到目标分支并进入标准 `MERGE_HEAD` 状态（冲突仓本身工作区须干净），其余无冲突仓库保持原状；
   - 在 IDE 中解决冲突并暂存（如 `mogit --repos <冲突仓> add -- <文件>`，此时通用 Git 命令不受暂停检查点阻断）；
   - 回到终端续跑：
     ```bash
     mogit deploy --resume
     ```
   - `mogit` 会核验冲突标记已清理且双父提交合法，补完剩余合并与推送，并把临时切过分支的仓库切回原分支。
3. **放弃并安全回滚**：
   ```bash
   mogit deploy --abort
   ```
   - 自动核对操作归属、中止本次在途 `merge` / `rebase`，将**未推送**的本地目标分支回滚到操作前提交并恢复原分支。
   - **安全红线**：通过实时核验远端发布状态，对于**已推送到远端**的分支、远端不可达无法排除已发布的分支，或用户在暂停期间手工追加的提交，`deploy --abort` **绝不**执行静默 `reset --hard` 或 `push --force`，而是保留现场并明确提示。
   - *（注：普通原生 `mogit merge` / `mogit rebase` 产生的冲突不创建发布检查点，请直接使用原生 `mogit --repos <仓> merge --continue` / `merge --abort` 处理。）*

### 5. 批量重命名分支与跨仓执行外部命令（`rename` / `exec`）

```bash
# 交互勾选多个本地分支，提取公共前缀并批量改名（受保护分支禁止改名；单分支改名可直接用 mogit branch -m）
mogit rename

# 命令行直接指定前缀改名，并同步推送新分支、带租约校验删除远端旧分支
mogit rename \
  --branches feat/202612-order,feat/202612-pay \
  --from-prefix feat/202612- \
  --to-prefix release/v2.4- \
  --delete-remote

# 在指定仓库执行任意外部命令（-- 之后为直接 argv，不经 shell 转义）
mogit --repos core,service-order exec -- cargo check --quiet

# 需要管道或 shell 语法时显式加 --shell，并可设单仓超时秒数
mogit exec --shell --timeout 60 -- "git tag --points-at HEAD"
```

---

## 配置文件说明（`.mogit/config.toml`）

`mogit` 从当前目录（或前置 `-C` 指定目录）向上查找 `.mogit/config.toml`（若命中已验证签名的历史 V0–V4 根目录 `config.toml`，非 `--dry-run` 调用会自动加锁将其迁移为 `.mogit/config.toml` 并清理旧文件），工作区根目录由配置文件位置自动推导，不存储硬编码绝对路径。

### 配置对两类命令的作用边界

为了确保普通 Git 命令拥有 100% 可预期的原生语义，`.mogit/config.toml` 中的策略严格区分作用范围：

| 配置项 | 通用 Git 透传路径（`fetch` / `merge` / `push` 等） | `mogit` 自有命令（`deploy` / `rename` / `exec`） |
| :--- | :--- | :--- |
| `[[repos]]`、`[profiles]`、`tags`、`default_profile`、`policies.concurrency` | 控制选仓、稳定顺序与有界并发上限 | 多仓操作共用 |
| `workspace.default_remote`、单仓 `remote`、`workspace.main`、`default_branch` | **不覆盖**各仓自身 Git 配置或用户传入的远端/引用 | 供 `deploy`、`rename` 按需解析目标远端与主干分支 |
| `workspace.protected`、`depends_on`、`push_tier`、`policies.tier_delay_secs` | 选仓排序稳定，但普通 `mogit push` **不套用**分层屏障、层间等待或分支拦截 | 保护分支禁止改名（`rename`），控制分层推送顺序、等待与低层失败阻断（`deploy`） |
| `missing_branch`、`dirty_worktree`、`merge_strategy`、`no_worktree_merge`、`no_tree_change`、`push_noop`、`rejected_push`、`merge_editor`、`restore`、`[flows]` | **不覆盖**原生 `git fetch`、`git switch`、`git merge` 或 `git push` 行为 | 驱动 `deploy` 预检、免检出双轨合并、拒推变基重试与工作树还原 |
| `[state]`（`used_branches` / `last_source` / `last_target` / `last_profile`） | 只读查询与通用 Git 命令**绝不改写** | 仅在 V5 配置下完成自有交互操作后原子更新 |

### 完整配置示例

```toml
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
# 受保护分支：禁止被 mogit rename 改名
protected = ["master", "prod", "test", "uat"]

[policies]
missing_branch = "skip"              # "skip" | "fail"（deploy 源分支缺失策略）
dirty_worktree = "fail"              # "fail" | "stash"（仅 deploy 需要切工作树时生效）
merge_strategy = "no_ff"             # "no_ff" | "ff" | "ff_only"
no_worktree_merge = true             # true = HEAD != target 且无冲突时走后台零检出对象库合并
no_tree_change = "warn_skip"         # "warn_skip" | "merge" | "fail"
push_noop = "only_if_ahead"          # "only_if_ahead" | "always"
rejected_push = "rebase_merges_once" # "rebase_merges_once" | "fail"（非 --prepare 的 deploy 拒推重试策略）
merge_editor = "none"                # "none" | "interactive"
restore = "original"                 # "original" | "source" | "none"（deploy 切换工作树后的分支还原策略）
concurrency = 4                      # 多仓并发线程数上限
tier_delay_secs = 0                  # deploy 分层推送相邻 tier 之间的等待秒数

[[repos]]
name = "core"
path = "core"                        # 相对工作区根目录的路径；单仓工作区可填 "."
tags = ["default", "backend"]
push_tier = 0                        # 数字越小越先推送

[[repos]]
name = "service-order"
path = "service-order"
tags = ["default", "backend"]
depends_on = ["core"]                # 自动推导有效 push_tier >= max(依赖仓 tier) + 1
# default_branch = "main"            # 可选：覆盖该仓默认主干分支（供 deploy 等使用）
# remote = "origin"                  # 可选：覆盖该仓远端名（供 deploy / rename 使用）

[profiles.default]
include_tags = ["default"]
# 也支持 exclude_tags / include_repos / exclude_repos

# 预设发布路由（纯数据配置，供 mogit deploy --flow <name> 调用，支持单步或多步串联）
[flows.prod]
steps = [
  { from = "master", to = "prod" },
]

[flows.promote-all]
steps = [
  { from = "uat", to = "master" },
  { from = "master", to = "prod" },
]

# 交互历史记忆（由 mogit 自有交互操作自动更新，最多保留 30 条 MRU 分支）
[state]
used_branches = ["feature/payment"]
last_source = "feature/payment"
last_target = "test"
last_profile = "default"
```

`push_noop = "always"` 让 `deploy` 对已包含源提交且与远端同步的目标也执行一次普通推送，沿用审核、分层延迟与失败阻断。它不会制造空提交，也不会纳入缺少源分支的仓库。默认 `only_if_ahead` 跳过已同步的目标。只有实际存在的推送层之间才等待。

### `.mogit/` 目录结构与 `.gitignore` 建议

通用 Git 透传命令与只读命令绝不会创建或污染 `.mogit/` 运行态文件。若你的工作区根目录本身也是一个 Git 仓库，建议在根目录 `.gitignore` 中忽略 `deploy` / `rename` 运行期状态文件：

```gitignore
.mogit/lock
.mogit/migrate.lock
.mogit/runs/
.mogit/history.jsonl
.mogit/pending_renames.json
.mogit/*.tmp.*
```

---

## AI Agent 接入与配套 Skill

`mogit` 原生面向 AI Agent（Claude Code、Codex、Antigravity、Cursor 等）设计了纯非交互 JSON / NDJSON 协议：

- **前置开启机器模式**：传入 `mogit -C <ws> --json <命令> ...` 时，`stdout` 保证只输出无 ANSI 转义符的 `schema_version = 1` JSON 信封（即便前置选项或自有命令参数写错，也会返回合法的 JSON 错误信封）。
- **两层退出码契约**：
  - **通用 Git 透传与 `exec`**：所有选中仓库退出 `0` 则整体返回 `0`；任一仓库返回非零则整体返回 `1`（各仓原始 Git 退出码、`stdout`、`stderr` 完整保留在 `repos[*].raw_outputs` 中，例如 `diff --exit-code` 的 `1`）；前缀/安全护栏参数错误返回 `4`；活动写锁占用返回 `5`；信号中断返回 `130`。
  - **`mogit` 自有工作流（`deploy` / `setup` / `rename`）**：`0` 成功、预演完成或 `--prepare` 冻结就绪 / `1` 执行错误 / `2` `deploy` 冲突暂停待介入 / `3` 前置条件或策略阻断（零变更，或 `--prepare` 批准失效） / `4` 参数缺失或非法 / `5` 写锁占用或存在待收口 `deploy` 检查点 / `130` 信号中断。

仓库内置了完整的 AI Agent Skill 包（[skills/mogit/SKILL.md](../skills/mogit/SKILL.md)），涵盖严格前缀路由、按仓精确暂存提交纪律、`deploy --prepare` 两步验证发版、冲突物化恢复、权限分级红线及完整参考手册。可软链或复制到你的全局或项目级 Skill 目录：

```bash
# 示例：软链到个人全局 ~/.agents/skills 目录，供所有多仓项目共享
mkdir -p ~/.agents/skills
ln -s "$(pwd)/skills/mogit" ~/.agents/skills/mogit
```

---

## 更多文档

- AI Agent 调用规范与参考手册：[skills/mogit/SKILL.md](../skills/mogit/SKILL.md)
- 现行技术架构与分层契约规格：[docs/spec/architecture.md](spec/architecture.md)
- 多仓 Git 参数透传设计与差分验收矩阵：[docs/spec/git-passthrough.md](spec/git-passthrough.md)
- 仓库协作与开发红线：[AGENTS.md](../AGENTS.md)
- V5 重构历史归档记录：[docs/archive/](archive/README.md)

---

## 开源协议

本项目基于 [Apache-2.0](../LICENSE) 协议开源。
