# `mogit` 演进与重构开发导读

> 这份文档面向开发者本人（也帮助新接手的 Agent 快速对齐意图），聚焦**演进方向、能力版图、体验变化和落地节奏**。详尽的实现契约与验收用例见 `docs/spec/architecture.md` 与 `docs/spec/milestones.md`。

---

## 一、出发点：继承顺手的心智，打开人机共用的边界

`mogit` 从 2025 年 4 月至今稳定服役了一年七个月，它的核心对外承诺——多仓一键切分支、一键同步远端、一键合并推送、批量重命名、批量跑命令、配置跨版本平滑兼容——已经过长期实战验证。

这次重构**不是推翻原版重来，而是面向下一阶段的架构升级**：
- **以前**：工具主要服务熟知边界的作者本人，人脑天然承担了避雷、判断和兜底；
- **以后**：既让你自己手用得更无感、信息更直白，也**敢放心把 `mogit` 交给 AI Agent 用**，并从容应对项目结构的变化起伏。

核心策略是**做减法、提抽象**：
- **`mogit` 保持纯粹**：只管 Git 与多仓结构，绝不掺杂具体业务（SQL、Jenkins、具体项目名）；
- **能力更通用**：覆盖更多场景、兜底更多未知、结构化报告问题；
- **人机各得其所**：同一套零 UI 内核，上面挂两副表现层——人走轻量分区交互终端，Agent 走纯净 JSON 纯 CLI。

```mermaid
flowchart TB
    subgraph Top["上层使用者"]
        H["你（终端交互）"]
        A["AI Agent / 轻量部署 Skill"]
    end

    subgraph L3["L3 表现层（彻底解耦）"]
        TUI["mogit-tui<br/>Gradle 风格主屏双区（上方流式事实 + 底部临时原地刷新）"]
        CLI["mogit-cli<br/>显式参数 / 零交互 / 纯净 JSON / 语义退出码"]
    end

    subgraph L2["L2 多仓引擎：mogit-core（零 UI · 零业务）"]
        CORE["拓扑与 .mogit/config.toml 演进 · 并发调度 · 双轨合并与状态守恒 · 结构化报告"]
    end

    subgraph L1["L1 底层封装：mogit-git（纯粹单仓 Git CLI 库）"]
        GW["强类型调用 · 机器格式解析 · 非交互/超时护栏 · thiserror 语义错误"]
    end

    H --> TUI --> CORE --> GW
    A --> CLI --> CORE
```

---

## 二、功能版图：继承、精简、升级与补齐

### 1. 稳定继承（对外承诺不变，解耦交互与纯 CLI）
- **`init`**、**`checkout`（`switch`）**、**`fetch`**、**`rename`**、**`manual`（`exec`）**、**`deploy`（`merge`）**：原有顺手的使用心智全部保留，并补齐参数化纯 CLI、子集过滤（只操作部分仓）与结构化输出。
- **老配置无缝兼容**：根目录现有的 `config.toml`（V0–V4）继续开箱即读、绝不在只读运行时默默改写；仅在显式执行 `mogit config migrate --write` 时迁移到 `.mogit/config.toml`。
- **安装习惯不变**：仓库根目录保留极薄的 `mogit` 入口包，继续支持 `cargo install --path .`。

### 2. 主动精简（去掉不合群的负担）
- **砍掉 `squash`**：单仓历史重写更适合 IDE 或原生 `git rebase -i`，砍掉后多仓工具边界更干净、安全感更高。
- **去掉 `--prod` 语义特判**：不再在代码里按分支/环境走不同逻辑分支，所有 `A -> B` 合并统一走同一套规则。
- **清理闲置依赖**：移除 `ring-buffer`、`clap_derive`、`comfy-table`、`owo-colors`。

### 3. 五项真正改变体验的底层升级

1. **合并引擎跃迁：能不动工作区就不动，真冲突仍无缝回 JB IDEA**
   - 动手前全仓先用 `git merge-tree --write-tree` 做零副作用预演，提前看清哪些仓已合过、哪些仓干净、哪些仓注定冲突。
   - **无冲突且不在目标分支的仓（90%+ 场景）**：走对象库合并（`merge-tree` + `commit-tree` + CAS `update-ref`），**完全不切分支、不惊动 JB IDEA 重建索引、哪怕手头 `feature` 有未提交脏代码也纹丝不动**。
   - **真撞上冲突的仓（少数场景）**：先原地停住报出冲突文件；需要你在当前已打开的 JB IDEA 里解决时，**只把冲突的那 1 个仓**切到目标分支进标准 `MERGE_HEAD` 冲突态，用熟悉的 IDEA 三方弹窗点完后再继续并切回原分支，其余无冲突仓全程不动工作区。
   - **通用状态守恒**：凡切过工作区的仓，正常结束后一律恢复到操作前原本所在分支——原本依赖 `--prod` 的“发完 `master -> prod` 回到 `feature`”变成所有合并的天然默认契约。

2. **彻底告别“心虚”的底层抽象**
   - **共同祖先 & 是否合并过**：在 `mogit-git` 拆为“提交图拓扑关系（穷举 `Same / AlreadyMerged / FastForwardable / Diverged / Unrelated`）”和“树内容预演（`Clean / CleanNoTreeChange / Conflict`）”两个纯只读原语，所有边界状态由 Rust `enum` 穷举守门。
   - **`thiserror` 与 `color-eyre` 严格隔离**：所有 `lib` crate 只用 `thiserror`；只有最外层 `bin` 在人类终端模式下用 `color-eyre`，JSON 模式严禁混入 ANSI 彩色报错。

3. **单文件收拢：`.mogit/config.toml` + `.mogit/` 统一元目录**
   - 不拆分多份配置文件，项目配置与少量个人交互记忆统一收在工作区内的 **`.mogit/config.toml`**（通过清晰分区保持可读性，去掉硬编码绝对路径 `project_dir`），运行检查点与锁文件同放 `.mogit/` 下，让工作区根目录保持整洁。

4. **Gradle 风格主屏双区终端输出（放弃大边框表格）**
   - 留在主屏幕缓冲区（不切备用全屏），拆成两个清晰分区：
     - **下方临时原地刷新区**：并发执行期间每仓 1 行无边框实时跳动状态（`fetching` / `previewing` / `merging` / `pushing`），不滚屏、不交错，跑完自动擦除不残留；
     - **上方流式结果区**：直接沉淀进终端原生 scrollback，默认露出你真正想看的高信息密度干货（合并方式、`prev..new` 短 SHA、具体改动文件、冲突路径与核心报错、推送 ref 推进），随时可回滚、可复制；`--verbose` 仅用于查看原始 `git` 输出。

5. **补齐 3 个极简通用原语，顺畅承接部署 Skill**
   - **`status`**：并发只读全景（分支、脏状态、分叉、未完成操作、可选目标对比预演）。
   - **`commit`**：接收显式文件清单的多仓安全提交（禁盲目 `add -A`）。
   - **`push` + 阶段停顿（纯本地 `merge` / `resume` / `abort`）**：允许上层在合并后、推送前自然插入任意动作（如部署 Skill 自行处理业务 SQL）。

---

## 三、两个真实场景走查

### 场景 A：你自己日常开发，中途顺手发 `master -> prod`
1. 你在 `feature/foo` 上写代码，手里还有未提交草稿，JB IDEA 正开着。
2. 敲 `mogit deploy --flow prod`（或直接 `mogit deploy` 交互选 `master -> prod`）：
   - 底部 5 行实时原地刷新并发 fetch 与预演进度；
   - 3 个有更新且无冲突的仓直接走**零 checkout 对象库合并**，2 个已合过的仓安静跳过；
   - 上方流式区立刻亮出那 3 个仓的 `prev..new` 短 SHA 和改动文件清单，确认后只推这 3 个仓；
   - 跑完底部进度区擦除消失——**JB IDEA 零闪烁，你依然稳稳在 `feature/foo`，脏草稿毫发无损**。
3. 若某 1 仓预演冲突：工具原地停住并列出冲突文件，你确认后**只切那 1 仓**进标准 `MERGE_HEAD` 态，回开着的 JB IDEA 用三方弹窗解决完，敲 `mogit resume` 推送并自动恢复回 `feature/foo`。

### 场景 B：AI Agent 通过精简后的部署 Skill 发版
1. `mogit status --fetch --json`：1 次并发拿齐全部子仓状态、脏文件与分叉，替代零碎探测脚本。
2. Agent 专注审查 diff 与生成 commit message，调 1 次 `mogit commit --files-json ... --json`。
3. `mogit merge --from <feat> --to test --json`：秒级完成多仓本地合并并返回逐仓新旧 SHA 与变更文件列表；部署 Skill 自行判断是否需先跑前置 SQL，完事再调 1 次 `mogit push --branch test --json` 分层推送，并把结构化 SHA 直接交下游验证。
4. 遇未知或冲突：`mogit` 返回确定性非零退出码与结构化诊断，Agent 看得懂现场、不盲目乱动。

---

## 四、渐进落地节奏（M0 → M5）

按 6 个独立可编译、测试全绿的垂直里程碑推进；在 M4 验收前，本机已安装的旧版 `mogit` 完全不受影响：

| 阶段 | 核心内容 | 可验证成果 |
| :--- | :--- | :--- |
| **M0 骨架整理** | 建立 `crates/*` 结构 + 根薄入口，移除 `ring-buffer`/`squash`/`comfy-table`/`clap_derive` | 空骨架编译通过 + 依赖隔离检查通过 |
| **M1 `mogit-git` + `mock-repo`** | 单仓 Git 封装（含 `compare_refs` / `preview_merge` / `merge_no_worktree` / 非交互护栏）+ 升级 `mock-repo` | 单测 + 真实临时 Git 仓集成测试全绿 |
| **M2 `mogit-core` 配置与基础原语** | `.mogit/config.toml`（V5）与 V0–V4 无副作用兼容迁移、工作区锁、并发 `status` / `fetch` / `switch` / `commit` | 老 `config.toml` 无损只读测试与基础原语全绿 |
| **M3 双轨合并与事务恢复** | 无工作区优先合并、冲突按需物化、状态守恒、分级 `push`、`resume` / `abort` | 覆盖脏树无感合并、冲突进 IDEA、断点续跑、安全回滚等端到端测试全绿 |
| **M4 CLI + Gradle 风格 TUI 贯通** | `mogit-cli`（JSON / 退出码 / `color-eyre` 隔离）+ `mogit-tui` 双区渲染 + `init` / `rename` / `exec` | 15 个端到端验收场景与全部质量门禁全绿，可 `cargo install --path .` 切换 |
| **M5 部署 Skill 瘦身整合** | 用新版 `mogit` 纯 CLI 重构部署 Skill，实现多工作区共享 | 部署流程大幅瘦身与提速 |
