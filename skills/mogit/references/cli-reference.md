# `mogit` CLI 路由、自有命令与 Git 透传完整参考

本文档列出 `mogit` 的严格前缀参数路由契约、4 个自有命令完整语法以及通用 Git 透传/适配器的精确行为与安全护栏。要求系统 `git >= 2.38.0`。

---

## 一、严格前缀语法与全局选项

```text
mogit [mogit 全局参数...] [--] <命令> [命令参数...]
```

### 1. 左向右前缀解析铁律
- 全局路由层从 `args_os()` 左向右只读取下方声明的 `mogit` 全局选项（布尔短选项组合仅支持 `-y`、`-v`、`-h`、`-V`）。
- 遇到首个不属于全局选项的参数（包括命令名、`-c key=val`、`--no-pager` 等 Git 顶层选项）时**立即停止**，将连同该参数在内的剩余 `Vec<OsString>` 完整移交自有命令解析器或通用 Git 执行器。
- **绝不向后扫描尾部参数**：命令名之后出现的 `--json`、`--repos`、`-C`、`-v` 等全部归属该命令本身，连报错路径也不会切换输出模式：
  - `mogit -C <ws> --json status -sb` → 开启 JSON 模式，每仓执行 `git status -sb`。
  - `mogit status --json` → **不开启** JSON 模式，执行 `git status --json` 并返回 Git 的报错。
  - `mogit commit -m "--json" -m ""` → 两个 `-m` 及空字符串原封不动传给 `git commit`。
  - `mogit -C <ws> --json deploy --typo` → 前缀已开启 `--json`，自有命令参数错误以合法 JSON 错误信封返回（退出码 `4`）。
- **前置独立 `--` 强制直通 Git**：在全局前缀末尾放一个独立的 `--`，仅消费这一个分隔符并强制后续参数走 Git 透传路径（跳过自有命令匹配）：
  - `mogit -C <ws> --repos core --json -- deploy` → 调用 `core` 仓中名为 `deploy` 的 Git alias。
  - `mogit -C <ws> --json -- --no-pager log -3` → 执行 `git --no-pager log -3`。
  - 前置 `--` 后若无任何参数，直接返回退出码 `4`。命令内部的 `--`（如 `mogit --repos core add -- --repos "a b"`）完整保留给 Git。

### 2. 全局前缀选项表

| 前缀选项 | 说明 |
| :--- | :--- |
| `-C, --cwd <PATH>` | 以 `<PATH>` 为起始目录逐级向上查找 `.mogit/config.toml`（若命中历史 V0–V4 根 `config.toml`，非 `--dry-run` 打开时自动原子迁移至 `.mogit/config.toml` 并清理旧文件）。 |
| `--profile <NAME>` | 使用 `.mogit/config.toml` 中 `[profiles.<NAME>]` 的筛选规则；未知 profile 返回退出码 `4`。 |
| `--repos <LIST>` | 指定目标仓库名（逗号分隔如 `a,b` 或重复传参）。**严禁空项**（如 `--repos ""`、`--repos api,` 返回退出码 `4`，任何仓都不执行）。未同时传 `--profile` 时直接从全量 `[[repos]]` 选取（跳过 `workspace.default_profile`）；同时传 `--profile` 与 `--repos` 时取交集。 |
| `--exclude <LIST>` | 从已选集合中排除指定仓库名（空项、未知仓名或过滤后集合为空均返回退出码 `4`，绝不退回全仓）。 |
| `--json` | 开启机器模式，向 `stdout` 输出单条 `schema_version = 1` JSON Envelope。与 `--jsonl` 互斥。 |
| `--jsonl` | 开启机器模式，向 `stdout` 按行流式输出 NDJSON 事件（`repo_finished` / `warning` / `run_finished`）。与 `--json` 互斥。 |
| `--non-interactive` | 禁用交互提示与终端光标刷新，在 `stdout` 输出零 ANSI 转义符的纯文本。 |
| `--dry-run` | **仅适用于 `mogit` 自有命令**（`deploy` / `setup` / `rename` / `exec`）。对通用 Git 命令传前置 `--dry-run` 会在执行前直接拒绝（退出码 `4`），请改用 Git 原生写法如 `mogit -C <ws> --json push --dry-run`。 |
| `-y, --yes` | 自动确认 `mogit` 自有交互提示（如人类终端下 `deploy` 的推前确认）。**绝不**向 Git 注入 `--force` 或代答交互式 Git。 |
| `-v, --verbose` | 人类文本模式下附加打印底层 `git` 或 `exec` 的原始 `stdout`/`stderr`。 |
| `-h, --help` / `-V, --version` | `mogit --help` 展示自有命令、选仓与透传说明；`mogit log --help` 透传给 `git log --help`。 |

> **机器模式与编辑器隔离**：满足 `--json`、`--jsonl`、`--non-interactive`、`stdin` 非终端、`stderr` 非终端或存在环境变量 `CI` 任一条件时自动进入机器模式。机器模式下用户 Git 透传进程会剥离宿主 `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE` 等钩子污染变量，关闭凭证与分页阻塞（`GIT_TERMINAL_PROMPT=0`、`GIT_PAGER=cat`、`GIT_SSH_COMMAND=ssh -o BatchMode=yes`），并设置 `GIT_EDITOR=false` / `GIT_SEQUENCE_EDITOR=false` / `VISUAL=false` / `EDITOR=false`（同时保留用户 locale），确保缺少提交说明等需人工编辑的命令立即明确失败，绝不以空编辑器静默提交。

---

## 二、4 个 `mogit` 自有命令详细契约

### 1. `mogit deploy`（跨仓双轨合并、外部验证门禁、分层推送与恢复）

```bash
# 直接发布 / 本地完成 / 准备待检
mogit -C <ws> --json [-y] [--dry-run] deploy (--from <SRC> --to <DST> | --flow <NAME>) \
  [--no-fetch] [--materialize-conflicts] [--restore original|source|none] \
  [--missing-branch skip|fail] [--local-only | --prepare]

# 恢复或安全回滚检查点（替代已退役的顶层 mogit resume / mogit abort）
mogit -C <ws> --json deploy --resume [--run-id <ID>]
mogit -C <ws> --json deploy --abort  [--run-id <ID>]
```

- **路线参数**（非 `--resume`/`--abort` 的机器模式下二选一必填）：
  - `--from <REF> --to <DST>`：`--from` 支持分支名、提交引用或 `HEAD`；本地与 `<remote>/<from>` 同时存在时自动选取较新一侧，若双方分叉则以退出码 `3` 零变更阻断。
  - `--flow <NAME>`：按顺序执行 `.mogit/config.toml` 中 `[flows.<NAME>].steps` 定义的单步或多步路由。
- **合并与工作树控制选项**：
  - `--no-fetch`：跳过前置 `git fetch --prune`。
  - `--materialize-conflicts`：预测到合并冲突时，先校验冲突仓工作树干净，再**仅将冲突仓**切换到目标分支执行 `git merge --no-ff` 进入 `MERGE_HEAD` 状态并保存检查点（退出码 `2`）。不传此标志时遇冲突保证全仓零变更（退出码 `2`）。
  - `--restore original|source|none`：覆盖 `policies.restore`（默认 `original`，还原切换过工作树的仓库；后台零检出 `no_worktree` 合并全程不切工作树）。
  - `--missing-branch skip|fail`：覆盖源分支缺失策略（若所有选中仓库都缺失源分支，无论 `skip` 还是 `fail` 均返回退出码 `3`；因缺源跳过的仓库即使目标分支上有未推草稿也**绝不会**进入本次推送候选集）。
- **互斥运行与恢复模式**：
  - **默认直接发布**：完成双轨合并后，仅对本次候选集合（`Merged`、本次核验的 `AlreadyMerged + ahead_of_remote`，以及 `push_noop = "always"` 时已同步的有源仓）按 `effective_push_tier` 升序分层推送（人类终端下推前确认，`-y` 或机器模式下自动推；遇 `NonFastForward` 且 `rejected_push = "rebase_merges_once"` 且未重写远端历史时单次 `rebase --rebase-merges` 重试）。
  - **前置 `--dry-run`**：使用临时隔离对象库（`DryRunOdb`）执行完整预检与多步 `--flow` 虚拟推导，**绝不加锁，绝不创建或覆盖 `.mogit/runs/*.json` 与 `latest.json`**（即使预测冲突返回 `2` 也不会破坏既有 `latest.json`）。
  - **`--local-only`**（替代旧版 `mogit merge --from/--to`）：执行完整发布预检、免检出/工作树双轨合并、双父与包含关系校验及工作树还原后直接完成（`push_intent = false`，`checkpoint.resumable = false`，退出码 `0`）。若中途因 `--materialize-conflicts` 暂停，`deploy --resume` 继承本地完成意图，合并收口后不推送。
  - **`--prepare`**（两步外部测试/审核门禁）：
    1. 完成合并阶段并还原切换过的工作树后，冻结本步待推候选仓、各仓 `new_target_oid`（`validated_push_oid`）以及脱敏后的 128 位远端推送目标身份指纹（`push_target_id`）。
    2. 若待推候选集合为空，直接以 `resumable = false`、退出码 `0` 结束，绝不扩大为全仓推送。
    3. 若候选非空，持久化检查点（`prepare_mode = true, awaiting_external_check = true, checkpoint.resumable = true`），停在推送前并返回退出码 `0`。
    4. **冲突不越过审核停点**：若 `deploy --prepare --materialize-conflicts` 停在冲突（退出码 `2`），解决冲突后第一次 `deploy --resume`（即使带 `-y` 或 `--json`）**只推进到合并完成并停在 `awaiting_external_check = true`（退出码 `0`）**；完成外部检查后第二次执行 `deploy --resume` 才会进入推送阶段。
    5. **推前漂移重验**：批准后执行 `deploy --resume` 时，逐仓重验 `push_target_id`、目标 ref、本地目标分支是否仍等于已批准的 `validated_push_oid`（无追加提交或 `amend`），以及远端目标分支是否未前移/分叉；一旦发生偏移或需要变基改写已批准 OID，立即阻断停止（退出码 `3` / `1`），绝不推送未经验证的新提交。多步 `--flow --prepare` 每步独立停顿等待验证。
  - **`--resume [--run-id <ID>]`**：读取 `.mogit/runs/<ID>.json`（默认 `latest.json`），支持搭配 `--repos` / `--exclude` 与原运行范围取交集分批恢复，并向后兼容旧版 `"merge"` / `"push"` / `"deploy"` 检查点与工作区目录迁移。
  - **`--abort [--run-id <ID>]`**：严格核对操作归属（不误杀手工合并/变基），中止本次在途操作，将未推送本地目标分支回滚至 `prev_target_oid` 并还原 `initial_branch`；实时 `ls-remote` 核验远端发布状态，**已推送远端、远端不可达无法排除已发布或含用户新增提交的分支一律保留现场不回滚**。

### 2. `mogit setup`（替代旧版 `mogit init`）

扫描目标目录（当前目录含 `.git` 时包含 `.`，并按字母序扫描一级非隐藏子目录，跳过 `.git` / `.mogit` / `target` / `node_modules`），推断默认主干分支与远端名，生成 `.mogit/config.toml`（V5）。

```bash
mogit -C <dir> --json [--dry-run] setup --scan
```
- `.mogit/config.toml` 已存在或未发现任何 Git 仓库时返回退出码 `4`。

### 3. `mogit rename`（批量前缀重命名分支）

```bash
mogit -C <ws> --json [--dry-run] rename \
  --branches <b1,b2> \
  --from-prefix <OLD> \
  --to-prefix <NEW> \
  [--delete-remote]
```
- 机器模式下 `--branches`、`--from-prefix`、`--to-prefix` 全部必填（缺省退出码 `4`）。单分支改名可直接使用 `mogit branch -m <old> <new>`。
- 旧分支名或新分支名命中 `workspace.protected` 时以退出码 `3` 拒绝。
- `--delete-remote`：核验唯一 push URL 与远端旧分支无未合并提交，写入持久化账本 `.mogit/pending_renames.json`，**先推送新分支成功，再用 `--force-with-lease` 删除远端旧分支**（中断后重跑同一命令可幂等续完）。

### 4. `mogit exec`（跨仓执行外部命令，已移除 `manual` 别名）

```bash
mogit -C <ws> [--repos <LIST>] --json [--dry-run] exec [--timeout <SECS>] [--shell] -- <CMD> [ARGS...]
```
- 默认直接按 `argv` 启动子进程（无默认超时，自动化调用建议显式传 `--timeout <SECS>`，超时整组强杀 `-pgid`）；仅在需要管道或 shell 语法时显式传 `--shell`（`sh -c`）。
- 自动剥离宿主 `GIT_*` 钩子变量并注入非交互环境变量；各仓退出码、`stdout`、`stderr` 记录在 `repos[*].raw_outputs[0]` 中，任一仓非 `0` 时整体退出码为 `1`。

---

## 三、通用 Git 透传、只读适配与安全护栏

除上述 4 个自有命令外，其余命令均走通用 Git 执行器：在每个选中仓库的实际工作树根目录（`rev-parse --show-toplevel`，原生兼容 linked worktree）以**未修改的原始 `argv` 精确执行一次**。

### 1. 高频 Git 命令行为对照

| 命令 | 透传与只读适配行为 |
| :--- | :--- |
| `status` | 裸 `mogit status` 提供多仓实时看板（`GIT_OPTIONAL_LOCKS=0` 零写锁，摘要过滤 `.mogit/` 运行态文件，并提示未收口的 `deploy --resume`）；传显式格式选项（如 `status -sb`、`status --porcelain=v2 -z`）时原样保留 Git 输出。旧版 `--fetch` 拆为显式 `mogit fetch` 后再 `mogit status`；冲突预演用 `mogit --dry-run deploy`。 |
| `fetch` | 按各仓自身 Git 配置执行原生 `git fetch`（不强加 `--prune`，不隐式快进移动本地分支）。需要清理失效远端引用时显式传 `mogit fetch --prune` 或 `mogit fetch --all --prune`。 |
| `switch` / `checkout` | 独立透传给 Git，由 Git 判断工作树能否切换（部分仓成功、部分仓因其他 worktree 占用等原因失败时，逐仓如实报告，不伪造跨仓回滚）。只读适配器严格区分分支切换与 `checkout -- <file>` 路径恢复，恢复文件绝不误报为 `switched`。 |
| `add` / `commit` | 完全遵循原生 Git 索引（index）与工作树语义。不再要求文件清单 JSON，不做自动暂存或索引快照回滚（部分暂存文件执行 `commit -m` 只提交已暂存版本 A，工作树保留未暂存修改 B）。 |
| `merge` / `pull` | 在各仓当前检出分支（`HEAD`）执行原生合并/拉取：不自动 `fetch`、不切目标分支、不强加 `--no-ff`、不自动回切、不写 `.mogit/runs/` 检查点。冲突留在对应仓库，用 `mogit --repos <r> merge --continue` / `--abort` 处理。`merge --squash` 作为原生 Git 选项直接可用。 |
| `push` | 目标完全由 Git 的 `upstream`、`push.default`、显式 remote 与 refspec 决定：不套用 `push_tier` 分层屏障/等待、不按 `only_if_ahead` 过滤、拒推后不自动 `rebase` 重试、不写发布检查点。支持原生 `push -u`、`push --dry-run`、`push --force-with-lease`。 |
| `log` / `diff` / `show` | 子 Git 设 `GIT_PAGER=cat`；人类 TTY 下裸 `mogit log`（多仓）提供选仓器，多仓长输出共用最多**一个**统一分页器（按 `q` 立即停止后续取数并回收子进程）；管道（`mogit log -5 \| cat`）顺序输出分组纯文本；`--json` 按仓收集至 `raw_outputs`。 |

### 2. 作用域、输入输出与迁移安全护栏

- **仓根与重复工作树校验**：仓库目录缺失、配置路径只是普通子目录而意外落入父 Git 仓库（`canonical(toplevel) != canonical(configured_dir)`），或两个 `[[repos]]` 指向同一实际工作树根目录时，在执行前直接拒绝报错，防止误改父仓或同一工作树被重复写入。
- **零写锁探测与不污染保证**：通用 Git 路径只通过 `check_unlocked_if_exists` 探测是否正有另一写进程持有 `.mogit/lock`（被锁时返回 `5`），**绝不创建 `.mogit/`、`.mogit/lock`、`runs/`、`latest.json`、`history.jsonl`，绝不改写 `[state]`**；存在暂停的 `deploy` 检查点时**允许**运行通用 Git 命令。工作区根本身为仓库（`path = "."`）时，`mogit add .` 不会因执行器产生新运行文件而误暂存。
- **旧命令升级防护**：
  - 未加前置 `--` 转义的 `mogit init --scan` 直接以退出码 `4` 拦截并提示改用 `mogit setup --scan`；
  - 未加前置 `--` 转义的 `mogit init` 或 `mogit clone` 命中多于 1 个选中仓库时，交互终端下要求确认，机器模式下直接以退出码 `4` 拒绝，防止旧脚本误将多仓批量重初始化；
  - `mogit config --global ...` 或 `--system ...` 命中多于 1 个选中仓库时以退出码 `4` 拒绝（避免并发争抢全局配置锁，提示改用 `--repos <单仓>` 或直接运行 `git config --global`）；
  - 调用已退役的 `mogit resume`、`mogit abort`、`mogit manual` 或旧版配置迁移子命令触发 Git 失败时，保留退出码 `1` 并附带迁移提示（`mogit deploy --resume`、`mogit deploy --abort`、`mogit exec`，以及历史 V0–V4 `config.toml` 打开即自动迁移说明）。
- **管道 `stdin` 护栏**：当 `stdin` 非终端且命令读取标准输入（如 `commit -F -`、`apply -`、`--stdin`）时，**仅在选中单仓（`selected.len() == 1`）时原样转发字节流**；选中多仓时在执行前以退出码 `4` 拒绝，防止多仓并发争抢 `stdin` 或把单仓补丁误打到所有仓库。
- **单仓 `-z` / 二进制无损输出**：当选中单仓（`selected.len() == 1`）且在普通文本/终端模式下运行 `-z`/`--null` 或二进制输出命令（如 `mogit --repos core status --porcelain=v2 -z`、`mogit --repos core cat-file blob <oid>`）时，`stdout` 直接写出原始字节流——**零仓名标题、零 ANSI、零额外换行、零有损 UTF-8 替换**。在 `--json` / `--jsonl` 模式下，若 `stdout` 含非法 UTF-8 二进制字节则明确报错（合法 UTF-8 中的 `\0` 会无损编码为 JSON `\u0000`）。
