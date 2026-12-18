<div align="center">

![mogit](https://raw.githubusercontent.com/BppleMan/mogit/main/docs/assets/banner.svg)

[![CI](https://github.com/BppleMan/mogit/actions/workflows/ci.yml/badge.svg)](https://github.com/BppleMan/mogit/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/mogit.svg)](https://crates.io/crates/mogit)
[![docs.rs](https://docs.rs/mogit-core/badge.svg)](https://docs.rs/mogit-core)
![Rust 1.89+ (2024)](https://img.shields.io/badge/rust-1.89%2B%20(2024)-orange.svg)
![Git >= 2.38](https://img.shields.io/badge/git-%3E%3D%202.38-F05032.svg)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**默认无损透传 Git · 后台零检出双轨合并 · 人机双模一体的多仓库 Git 编排器**

[核心亮点](#核心亮点) · [快速上手](#快速上手) · [前缀路由](#前缀路由) · [实战工作流](#实战工作流) · [配置](#配置) · [AI Agent](#ai-agent) · [架构与文档](#架构与文档)

</div>

<div align="center">

![mogit zero-checkout deploy demo](https://raw.githubusercontent.com/BppleMan/mogit/main/docs/assets/hero-deploy.svg)

*`core` 与 `order-svc` 在 `feat/payment` 上保留未提交脏代码（`wip_fx.rs`、`wip_refund.rs`），直接后台完成跨仓对象库双父合并并按 `core → auth-svc → order-svc` 分层推送——**零 `stash`、零切分支、零 IDE 重建索引**（[原始 asciinema 录像](https://raw.githubusercontent.com/BppleMan/mogit/main/docs/assets/hero-deploy.cast)）。*

</div>

---

## 核心亮点

`mogit` 遵循**“默认透传，按需适配”**：把日常命令开头的 `git` 换成 `mogit`，即可跨多仓并发或串行执行完整原生 Git；当需要后台零检出合并、推前验证门禁、拓扑分层推送与断点恢复时，交给 `mogit deploy`。

| 场景痛点 | 手写循环脚本 / 传统重型多仓工具 | `mogit` |
| :--- | :--- | :--- |
| **日常 Git 覆盖率** | 参数拼接脆弱、交互式 `add -p` / `rebase -i` 卡死，或自造子命令集吞参数、篡改默认语义 | **默认无损透传**：除 4 个自有命令外，任意 Git 子命令、`-c key=val` 与仓库本地 `alias` 原样直通 |
| **提测合并打断开发** | 强制干净工作树，逐仓 `stash → checkout → merge → 切回`，触发 IDE 全量重建索引 | **后台零检出合并**：`HEAD != target` 且无冲突时直写对象库（`merge-tree` + `commit-tree` + CAS `update-ref`），脏代码纹丝不动 |
| **多仓冲突与推前审核** | 中途报错留在半成品现场，或全仓盲目切分支、合并与远端推送强绑无隔离验证点 | **外科手术式冲突 & `--prepare` 门禁**：冲突仅展开问题仓进 `MERGE_HEAD`；`--prepare` 冻结候选集与目标 OID 待外部测试，漂移自动拒推 |
| **微服务依赖顺序** | 靠人脑记发布顺序手工分批 `git push`，或粗暴拦截日常普通 `git push` | **拓扑分层推送**：`deploy` 按 `depends_on` / `push_tier` 升序推送，低层失败阻断高层；普通 `mogit push` 保持 100% 原生语义 |
| **人类终端与 AI 协同** | 文本刷屏淹没报错、全屏 TUI 吞没终端原生回滚，或 ANSI 转义符污染自动化管道 | **人机双模一体**：主屏双区单行看板 + 统一分页器；前置 `--json` / `--jsonl` 提供零阻塞 `schema_version = 1` 信封与确定性双层退出码 |

---

## 快速上手

### 1. 安装

要求系统 **Git `>= 2.38.0`**（零检出对象库合并依赖 `git merge-tree --write-tree`）；源码编译需 **Rust `>= 1.89`**（2024 Edition）。

```bash
# 从 crates.io 安装
cargo install --locked --version 0.1.0 mogit

# 或在源码仓库根目录编译安装
cargo install --locked --path .
```

### 2. 30 秒接管多仓工作区

```bash
cd your-workspace

# 1. 扫描当前目录及一级子目录中的 Git 仓库，生成 .mogit/config.toml
#    （支持前置 --dry-run 预演；配置已存在时拒覆写；把 init 留给原生 Git）
mogit setup --scan

# 2. 查看全仓实时单行看板（GIT_OPTIONAL_LOCKS=0 零写锁）
mogit status

# 3. 像用原生 git 一样跨仓切分支、拉取、查日志
mogit switch -c feat/payment
```

> **老工作区（V0–V4 根 `config.toml`）零操作无感升级**：无需执行任何迁移命令。常规 `mogit` 命令打开工作区时，会先校验历史配置签名（绝不误碰业务项目自身的 `config.toml`）并探测 `.mogit/lock` 无排他写锁，随后通过 `.mogit/migrate.lock` 串行加锁将拓扑、`protected`、MRU 分支及 `prod != main` 时的 `[flows.prod]` 原子写入 `.mogit/config.toml`（V5）并删除旧文件（零 `.bak` 残留）。`--dry-run` 下仅做纯内存转换零写盘；`mogit config ...` 原样透传给 `git config`。

---

## 前缀路由

`mogit` 采用无歧义的**严格左向右前缀解析器**，绝不向后猜测或回扫你的 Git 参数：

```text
mogit  --repos core,api  --json  [--]  status -sb
│      └───────┬──────────────┘  └─┬┘  └────┬───┘
│              │                   │        └─► 3. 原样交给自有命令或 git
│              │                   └─► 2. 可选独立 --：强制直通原生 Git
│              └─► 1. mogit 全局前置参数（左向右消费，遇首个非前置项即停）
└─► 顶层入口（连报错路径也绝不回扫命令名之后的尾部参数）
```

- **前置即全局，后置归命令**：`mogit --json status -sb` 开启 JSON 模式并在各仓跑 `git status -sb`；而 `mogit status --json` 会把 `--json` 原样传给 `git status`（**不会**开启 `mogit` JSON 模式）。
- **独立 `--` 强制直通 Git**：当仓库 Git `alias` 与自有命令同名，或需传 Git 顶层选项时，在前置末尾加 `--`，如 `mogit --repos core -- deploy`、`mogit -- --no-pager log -3`（命令内部的 `--` 如 `mogit add -- src/a.rs` 仍保留给 Git）。
- **预演 `--dry-run` 绝不静默退化**：前置 `mogit --dry-run <自有命令>` 用于零副作用预演；对通用 Git 命令传前置 `mogit --dry-run push` 会在**执行前直接拒绝（退出码 `4`）**，原生预演请后置为 `mogit push --dry-run origin main`。

<details>
<summary><strong>展开查看：全部全局前置选项速查表与两段式 Ctrl-C 中断契约</strong></summary>

| 前置选项 | 作用说明 |
| :--- | :--- |
| `-C, --cwd <PATH>` | 以 `<PATH>` 为起点向上查找 `.mogit/config.toml`（或已验证签名的旧版根 `config.toml`） |
| `--profile <NAME>` | 按 `[profiles.<NAME>]` 筛选仓库；与 `--repos` 同时传入时取交集 |
| `--repos <a,b>` | 仅操作指定仓库（逗号分隔或重复传参；禁止空项；未传 `--profile` 时从全量 `[[repos]]` 选取，跳过 `default_profile`） |
| `--exclude <c,d>` | 从已选集合中排除指定仓库（未知仓名或排除后为空直接退出码 `4` 拒绝） |
| `--dry-run` | `mogit` 自有命令（`deploy` / `setup` / `rename` / `exec`）零副作用预演 |
| `-y, --yes` | 自动确认 `mogit` 自有交互提示（如 `deploy` 推前确认；绝不给 Git 注入 `--force` 或代答交互式 Git） |
| `-v, --verbose` | 人类终端模式下附带输出底层 `git` 或 `exec` 的原始 `stdout` / `stderr` |
| `--non-interactive` | 禁用交互提示与终端光标原地刷新，输出零 ANSI 转义符的纯文本 |
| `--json` / `--jsonl` | 输出单条 `schema_version = 1` JSON Envelope / 按行流式输出 NDJSON 事件（二者互斥） |
| `-h, --help` / `-V, --version` | 查看 `mogit` 顶层帮助或版本号（`mogit log --help` 则原样透传给 `git log --help`） |
| `--` | 结束 `mogit` 前置参数，强制将后续参数交给通用 Git 透传执行器 |

> **两段式中断（`Ctrl-C`）**：第 1 次 `Ctrl-C` 停止派发新任务、向在途子进程组（`-pgid`）转发信号并协作等待退出（`deploy` 自动还原临时切换过的工作树），以退出码 `130` 结束；若子进程或 Hook 卡死，第 2 次 `Ctrl-C` 立即向活动子进程组发送 `SIGKILL` 强制终止。

</details>

---

## 实战工作流

### 1. 命令全景：4 个自有命令 + 全量原生 Git 透传

| 入口类别 | 命令与核心契约 |
| :--- | :--- |
| **`mogit deploy`** | 跨仓双轨合并与分层发布：`(--from <REF> --to <REF> \| --flow <NAME>)`、`--no-fetch`、`--materialize-conflicts`、`--restore original\|source\|none`、`--missing-branch skip\|fail`，支持直接发布、`--dry-run`、`--local-only`、`--prepare`、`--resume [--run-id <ID>]`、`--abort [--run-id <ID>]` |
| **`mogit setup`** | `mogit setup [--scan]`：扫描当前目录与一级非隐藏子目录中的 Git 仓库，生成 `.mogit/config.toml`（V5） |
| **`mogit rename`** | `mogit rename [--branches <b1,b2>] [--from-prefix <OLD>] [--to-prefix <NEW>] [--delete-remote]`：受 `protected` 保护的批量前缀改分支，配合持久化账本先推新分支再带租约删远端旧分支 |
| **`mogit exec`** | `mogit exec [--timeout <SECS>] [--shell] -- <CMD> [ARGS...]`：跨仓执行外部进程（默认直接 `argv` 启动并剥离宿主 `GIT_*` 钩子变量） |
| **原生 Git 透传** | 其余所有命令直通各仓原生 Git（支持 linked worktree）：裸 `status` 渲染零写锁单行看板（带 `-sb`/`-z` 保留原样）；`switch`/`checkout` 精确区分切分支与恢复文件；多仓 `log`/`diff`/`show` 共用单一统一分页器（按 `q` 立即停取回收）；交互式 `rebase -i`/`add -p` 自动释放看板按仓串行接管终端；单仓管道 `stdin` 与 `-z` 二进制流无损直传 |

### 2. 跨仓按路径精确暂存与提交

不同仓库修改了不同文件时，按原生 Git 四步法精准提交（未暂存的工作区脏改动完整保留在原地）：

```bash
mogit --repos core,order-svc diff --cached     # 1. 确认无无关旧暂存
mogit --repos core add -- src/money.rs         # 2. 按仓暂存目标路径
mogit --repos order-svc add -- src/pay.rs src/hook.rs
mogit --repos core,order-svc diff --cached     # 3. 复核即将提交的差异
mogit --repos core,order-svc commit -m "feat(pay): 对齐金额与支付回调"
```

### 3. 双轨合并、两步验证与冲突救援（`mogit deploy`）

`mogit deploy` 对所有分支与路由采用统一确定性算法（零环境名特判）：

```text
mogit deploy (--from <SRC> --to <DST> | --flow <NAME>)
  │
  ├─ [1] Preflight : fetch --prune + compare_refs + merge-tree 只读预演
  │   ├─ Blocked   ──► Exit 3 : 分叉 / 无关历史 / 需切树但工作区脏 (零变更)
  │   └─ Conflict  ──► Exit 2 : 默认全仓零变更；传 --materialize-conflicts
  │                             时仅冲突仓切入 MERGE_HEAD，解决后 --resume
  │
  ├─ [2] Dual-Track Merge
  │   ├─ HEAD != target ──► merge-tree -> commit-tree -> CAS update-ref
  │   │                     后台零检出对象库双父合并，不切分支、不动脏文件
  │   └─ HEAD == target ──► 工作树合并，完成后按 restore 策略还原分支
  │
  └─ [3] Mode & Tiered Push
      ├─ --dry-run    ──► 隔离 DryRunOdb 虚拟推导，零写锁、不改检查点
      ├─ --local-only ──► 纯本地双轨合并完成即收口 (resumable = false)
      ├─ --prepare    ──► 冻结候选仓与 new_target_oid，停在推前 (Exit 0)
      │   ├─ Approved ──► deploy --resume : 重验无漂移后按层推送
      │   └─ Aborted  ──► deploy --abort  : 仅撤回未推合并，绝不强推远端
      └─ Direct       ──► 按 push_tier 升序分层推送 (低层失败阻断高层)
```

```bash
# 零副作用预演（支持多步 --flow 虚拟推导，不加锁、不改 latest.json）
mogit --dry-run deploy --from feat/payment --to test

# 直接双轨合并并按依赖分层推送（终端下推前确认；前置 -y 免确认直推）
mogit deploy --from feat/payment --to test
mogit -y deploy --flow prod

# 纯本地双轨合并（合并还原后立即收口，绝不推远端）
mogit deploy --from feat/payment --to test --local-only

# 两步外部审核门禁：冻结候选仓与 new_target_oid -> 隔离测试通过后续推
mogit --repos core,order-svc deploy --from feat/payment --to uat --prepare
mogit deploy --resume --run-id <run_id>   # 或 deploy --abort --run-id <id>
```

#### 外科手术式单仓冲突展开与一键续跑

预演发现冲突时（非交互模式默认零变更停住，显式传 `--materialize-conflicts` 才展开），**只有冲突仓库**（如 `pay-svc`）会切到目标分支进入标准 `MERGE_HEAD` 状态，其余无冲突仓库原封不动；解完冲突执行 `mogit --repos pay-svc add -- src/checkout.rs` 后，`mogit deploy --resume` 一键补完合并推送并自动切回原分支：

<div align="center">

![mogit conflict rescue demo](https://raw.githubusercontent.com/BppleMan/mogit/main/docs/assets/conflict-rescue.svg)

*3 仓发版仅 `pay-svc` 冲突 → 仅展开单仓 → 暂存后 `--resume` 一键续推并自动切回 `feat/pay`（[原始 asciinema 录像](https://raw.githubusercontent.com/BppleMan/mogit/main/docs/assets/conflict-rescue.cast)；暂停期间通用 Git 命令仍可自由执行）。*

</div>

> **两条硬核安全红线**：
> 1. **冲突绝不越过 `--prepare` 审核停点**：若 `deploy --prepare --materialize-conflicts` 遇冲突暂停（退出码 `2`），解完冲突后的**第 1 次** `deploy --resume`（即使传了 `-y` 或 `--json`）也**只会完成合并并停在待外部验证点**（退出码 `0`，`resumable = true`）；外部在隔离 worktree 验证各仓 `new_target_oid` 通过后，执行**第 2 次** `deploy --resume` 才会重验无漂移并推送。
> 2. **`deploy --abort` 绝不重置已推分支**：回滚前核对操作归属并实时 `ls-remote` 检查远端发布状态。对**已推送远端**、远端不可达无法排除已发布，或含用户手工追加提交的分支，**绝不静默 `reset --hard` 或 `push --force`**，一律保留现场并提示。（原生 `mogit merge` / `rebase` 冲突不写检查点，直接用 `mogit --repos <仓> merge --continue` / `--abort`。）

### 4. 批量前缀改分支与跨仓外部命令（`rename` / `exec`）

```bash
# 交互勾选分支按公共前缀改名；或非交互改名并先推新分支、再带租约删远端旧分支
mogit rename
mogit rename \
  --branches feat/202612-order,feat/202612-pay \
  --from-prefix feat/202612- \
  --to-prefix release/v2.4- \
  --delete-remote

# 跨仓执行外部命令（默认直接 argv；管道显式加 --shell，支持超时 -pgid 强杀）
mogit --repos core,order-svc exec -- cargo check --quiet
mogit exec --shell --timeout 60 -- "git tag --points-at HEAD"
```

---

## 配置

`mogit` 从当前目录（或 `-C` 目录）向上查找 `.mogit/config.toml`，工作区根目录由配置位置自动推导，不存硬编码绝对路径。核心拓扑只需几十行即可表达：

```toml
version = 5

[workspace]
default_profile = "default"
default_remote = "origin"
main = "master"
protected = ["master", "prod", "test", "uat"] # 禁止被 mogit rename 改名

[[repos]]
name = "core"
path = "core"
tags = ["default", "backend"]
push_tier = 0                                 # 数字越小越先推送

[[repos]]
name = "auth-svc"
path = "auth-svc"
tags = ["default", "backend"]
depends_on = ["core"]                         # 自动推导 tier >= 1

[[repos]]
name = "order-svc"
path = "order-svc"
tags = ["default", "backend"]
depends_on = ["core", "auth-svc"]             # 自动推导 tier >= 2

[profiles.default]
include_tags = ["default"]

[flows.prod]
steps = [{ from = "master", to = "prod" }]    # mogit deploy --flow prod
```

<details>
<summary><strong>展开查看：完整 [policies] 默认值、配置作用边界表与 .gitignore 建议</strong></summary>

### 1. `[policies]` 与 `[state]` 完整字段默认值

```toml
[policies]
missing_branch = "skip"              # "skip" | "fail" (源分支缺失策略)
dirty_worktree = "fail"              # "fail" | "stash" (需切工作树时生效)
merge_strategy = "no_ff"             # "no_ff" | "ff" | "ff_only"
no_worktree_merge = true             # HEAD != target 无冲突走后台零检出合并
no_tree_change = "warn_skip"         # "warn_skip" | "merge" | "fail"
push_noop = "only_if_ahead"          # "only_if_ahead" | "always"
rejected_push = "rebase_merges_once" # "rebase_merges_once" | "fail"
merge_editor = "none"                # "none" | "interactive"
restore = "original"                 # "original" | "source" | "none"
concurrency = 4                      # 多仓有界并发线程上限
tier_delay_secs = 0                  # deploy 相邻 push_tier 等待秒数

[state]
# 由自有交互操作自动维护（最多 30 条 MRU 分支）；通用 Git 命令绝不改写
used_branches = ["feat/payment"]
last_source = "feat/payment"
last_target = "test"
last_profile = "default"
```

`push_noop = "always"` 让 `deploy` 对已包含源提交且与远端同步的目标也执行一次普通推送，沿用审核、分层延迟与失败阻断。它不会制造空提交，也不会纳入缺少源分支的仓库。默认 `only_if_ahead` 跳过已同步的目标。只有实际存在的推送层之间才等待。

*（单仓 `[[repos]]` 还支持可选 `default_branch = "main"`、`remote = "origin"` 覆盖；`[profiles.<name>]` 支持 `include_tags` / `exclude_tags` / `include_repos` / `exclude_repos`；`[flows.<name>].steps` 支持多步串联。）*

### 2. 配置对“通用 Git 透传”与“自有命令”的作用边界

| 配置项 | 通用 Git 透传路径（`fetch` / `merge` / `push` 等） | `mogit` 自有命令（`deploy` / `rename` / `exec`） |
| :--- | :--- | :--- |
| `[[repos]]`、`[profiles]`、`tags`、`default_profile`、`concurrency` | 控制选仓、稳定顺序与有界并发上限 | 多仓操作共用 |
| `default_remote`、单仓 `remote`、`workspace.main`、`default_branch` | **不覆盖**各仓自身 Git 配置或用户传入的远端/引用 | 供 `deploy`、`rename` 解析目标远端与主干分支 |
| `protected`、`depends_on`、`push_tier`、`tier_delay_secs` | 普通 `mogit push` **不套用**分层屏障、层间等待或分支拦截 | 保护分支禁改名（`rename`）；控制分层推送顺序与低层阻断（`deploy`） |
| `[policies]` 合并推送策略与 `[flows]` | **不干预**原生 `git fetch`、`switch`、`merge`、`push` | 驱动 `deploy` 预检、双轨合并、拒推变基重试与工作树还原 |
| `[state]` 交互记忆 | **绝不改写** | 仅在 V5 配置下完成自有交互操作后原子更新 |

### 3. 工作区根仓库 `.gitignore` 建议

通用 Git 透传与只读命令绝不会创建 `.mogit/` 运行态文件；若工作区根目录本身也是 Git 仓库，建议忽略运行态文件（保留 `.mogit/config.toml`）：

```gitignore
.mogit/lock
.mogit/migrate.lock
.mogit/runs/
.mogit/history.jsonl
.mogit/pending_renames.json
.mogit/*.tmp.*
```

</details>

---

## AI Agent

`mogit` 原生为 Claude Code、Codex、Antigravity、Cursor 等 AI Agent 提供**零交互阻塞、零 ANSI 污染**的纯 CLI 协议：

- **确定性机器模式**：前置 `--json`、`--jsonl` 或 `--non-interactive`（及非 TTY / `CI` 环境）自动注入 `GIT_TERMINAL_PROMPT=0`、`GIT_PAGER=cat`、`GIT_EDITOR=false`——缺必填参数或需拉起编辑器的命令立即明确报错，绝不挂起或静默空提交；前置参数报错亦返回合法 JSON 错误信封。

### 安装 Agent Skill

[标准 Skill 目录](skills/mogit/SKILL.md) 包含入口、代理元数据和三份参考手册。可用支持 Agent Skills 的客户端安装。

```bash
npx skills add BppleMan/mogit --skill mogit -g
```

要与 CLI 固定在同一发行版本，可在 Codex 中使用内置安装器。

```bash
python3 "${CODEX_HOME:-$HOME/.codex}/skills/.system/skill-installer/scripts/install-skill-from-github.py" \
  --repo BppleMan/mogit --ref v0.1.0 --path skills/mogit
```

离线安装可从 [GitHub Release](https://github.com/BppleMan/mogit/releases) 下载 `mogit-skill.zip`，核对 `SHA256SUMS`，将解压后的整个 `mogit/` 目录放入客户端的 skills 目录。只安装一份，升级时保留自己的修改。维护者见[发布流程](docs/releasing.md)。

### 双层退出码契约

| 退出码 | `mogit` 自有命令（`deploy` / `setup` / `rename`） | 通用 Git 透传与 `exec` |
| :---: | :--- | :--- |
| `0` | 成功、`--dry-run` 无阻断预演完成，或 `deploy --prepare` 候选已冻结 | 所有选中仓库退出码均为 `0` |
| `1` | 执行期错误（Git / 网络 / 鉴权 / 超时 / 配置损坏） | 至少一仓非零（各仓真实退出码与输出在 `repos[*].raw_outputs`） |
| `2` | `deploy` 冲突暂停待介入（预测冲突或已物化冲突） | *（不作为顶层码；原生 Git 返回 2 时顶层为 `1`）* |
| `3` | 前置条件或策略零变更阻断（分叉、脏树、`protected` 分支、`--prepare` 漂移失效） | *（不返回）* |
| `4` | 前置参数或自有命令参数错误、缺少非交互必填项 | 前置/选仓错误、前置 `--dry-run` 被拒、多仓 `stdin` 或 `init`/`clone`/`config --global` 拦截 |
| `5` | `.mogit/lock` 被占用，或存在 `resumable = true` 的待收口 `deploy` 检查点 | 仅在 `.mogit/lock` 正被另一运行中写进程持有时返回（暂停检查点不阻断通用 Git 命令） |
| `130` | 收到 `SIGINT` / `SIGTERM` 中断 | 收到 `SIGINT` / `SIGTERM` 中断 |

<details>
<summary><strong>展开查看：JSON Envelope v1（schema_version = 1）真实输出示例</strong></summary>

`mogit --json --repos core deploy --from feat/payment --to uat --prepare --no-fetch`（`--jsonl` 则按行流式输出 `repo_finished` / `warning` / `run_finished`）：

```json
{
  "schema_version": 1,
  "command": "deploy",
  "run_id": "20261217-081220-20f7",
  "status": "succeeded",
  "exit_code": 0,
  "workspace": {
    "root": "/path/to/pay-platform",
    "config_source": ".mogit/config.toml",
    "profile": "default",
    "repos": [
      "core"
    ],
    "push_hint_repos": []
  },
  "summary": {
    "total": 1,
    "succeeded": 1,
    "skipped": 0,
    "conflicted": 0,
    "failed": 0
  },
  "repos": [
    {
      "name": "core",
      "path": "/path/to/pay-platform/core",
      "included": true,
      "push_tier": 0,
      "before": {
        "branch": "feat/payment",
        "oid": "528617fbd2a6d3de4f33e3f9b38f33d548698755",
        "dirty": true,
        "detached": false,
        "upstream": "origin/feat/payment",
        "ahead": 0,
        "behind": 0,
        "in_progress": null,
        "dirty_files": [
          "src/wip_fx.rs"
        ]
      },
      "after": {
        "branch": "feat/payment",
        "oid": "528617fbd2a6d3de4f33e3f9b38f33d548698755",
        "dirty": true,
        "detached": false,
        "upstream": "origin/feat/payment",
        "ahead": 0,
        "behind": 0,
        "in_progress": null,
        "dirty_files": [
          "src/wip_fx.rs"
        ]
      },
      "merge_mode": "no_worktree",
      "action": "merged",
      "push_status": "not_requested",
      "prev_target_oid": "5bd8865c8b1e19fb6e930675e8709c3ae9495c5d",
      "new_target_oid": "8a7568d96a24137945a934a5017b396768dac90a",
      "merge_parents_count": 2,
      "diff_stat": {
        "files": 1,
        "insertions": 2,
        "deletions": 0
      },
      "changed_files": [
        "src/money.rs"
      ],
      "conflict_files": [],
      "compare": {
        "target_ref": "uat",
        "relation": {
          "kind": "fast_forwardable",
          "ahead": 1
        },
        "preview": {
          "kind": "clean",
          "tree_oid": "9cc35e8173ea19dc59919ba528ecaa5ee3a4bafd"
        }
      },
      "detail": "merged `feat/payment` into `uat`",
      "issues": [],
      "raw_outputs": []
    }
  ],
  "issues": [],
  "checkpoint": {
    "path": ".mogit/runs/20261217-081220-20f7.json",
    "resumable": true
  }
}
```

</details>

---

## 架构与文档

`mogit` 采用严格分层的工作区架构（轻量有界线程池 `std::thread::scope`，零 `tokio`；所有库 crate 仅使用 `thiserror`，POSIX 信号与进程组 FFI 严格收敛于 `mogit-git` 单一边界）：

```text
mogit (root bin)
  └──► mogit-cli     : 左向右前缀路由 / 4 个自有命令 CLI / JSON Envelope v1
         ├──► mogit-tui  : 主屏双区看板 (1 仓 1 行) / 选择器 / 统一分页器
         └──► mogit-core : V5 配置与自动迁移 / 透传适配 / deploy 发布引擎
                └──► mogit-git : Git 进程组信号隔离 / 零检出 ODB 底层原语
```

- 人类使用与配置完整指南：[docs/guide.md](docs/guide.md)
- AI Agent 调用规范与主手册：[skills/mogit/SKILL.md](skills/mogit/SKILL.md)（参考手册：[CLI 与透传护栏](skills/mogit/references/cli-reference.md) · [JSON 协议](skills/mogit/references/json-protocol.md) · [配置与拓扑](skills/mogit/references/config-and-topology.md)）
- 现行技术架构与分层契约规格：[docs/spec/architecture.md](docs/spec/architecture.md)
- 多仓 Git 参数透传设计与差分验收矩阵：[docs/spec/git-passthrough.md](docs/spec/git-passthrough.md)
- 仓库协作与工程红线规范：[AGENTS.md](AGENTS.md)
- V5 架构重构历史归档：[docs/archive/README.md](docs/archive/README.md)

---

## 开源协议

本项目基于 [Apache-2.0](LICENSE) 协议开源。
