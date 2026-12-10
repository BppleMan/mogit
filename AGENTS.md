# AGENTS.md — `mgit` 项目认知与协作规范

## 项目定位

`mgit` 是一个纯粹的多仓库 Git 命令行工具（Rust 2024，Cargo `resolver = "3"`），同时服务**人类交互使用**与**AI Agent 纯 CLI 调用**。

- **零业务耦合**：`mgit` 只理解 Git 与通用的多仓拓扑/策略，绝不在任何 crate、配置字段或参数中硬编码具体项目名、SQL、Jenkins/CI 或环境语义特判（如 `if prod`）。
- **兼容与演进原则**：保留根包薄入口以维持 `cargo install --path .` 习惯；对历史 V0–V4 根目录 `config.toml` 保持无副作用只读兼容；已明确移除 `squash` 子命令与 `ring-buffer` crate。

## 架构与依赖红线

- **分层边界**：`mgit`（根薄入口）→ `crates/mgit-cli`（CLI / JSON / 退出码）→ `{crates/mgit-tui, crates/mgit-core}` → `crates/git-wrapper`；测试夹具在 `crates/mock-repo`（仅 `dev-dependencies`）。
- **UI/CLI 隔离**：`git-wrapper` 与 `mgit-core` 严禁引入 `clap`、`inquire`、`indicatif`、`console`、`owo-colors`、`comfy-table`，严禁调用 `println!` / `eprintln!` / `dbg!`。
- **错误库隔离**：所有 `lib` crate（`git-wrapper` / `mgit-core` / `mgit-tui` / `mock-repo`）**仅使用 `thiserror`**，禁止引入 `color-eyre`、`eyre`、`anyhow`；仅最外层 `bin` 可使用 `color-eyre`，且 `--json` / `--jsonl` / `--non-interactive` 模式下严禁向 `stdout` 输出 ANSI 转义符或 traceback。
- **轻量并发**：多仓并发使用 `std::thread::scope`（有界并发），不引入 `tokio` 等重型异步运行时。
- **安全护栏**：要求系统 `git >= 2.38.0`；非交互调用必须隔离凭证/编辑器/pager 并设超时；只读命令绝不写盘；`abort` 绝不对已推送远端的分支执行静默 hard-reset 或 force-push。

## 协作与交付规范

1. **先读交接状态**：每次接手任务先读 `docs/spec/progress.md`，仅按当前里程碑垂直切片推进，不夹带无关重构。
2. **改动后必跑验收门禁**：
   ```bash
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
   并确认 `git-wrapper` 与 `mgit-core` 依赖树不违反上述隔离红线。
3. **交接闭环**：完成一个里程碑或关键变更后，更新 `docs/spec/progress.md`（记录里程碑状态、提交哈希、实测结果与下一棒入口）；涉及规格偏离须先征得用户确认。

## 文档索引

- 演进意图与人机使用导读：`docs/guide.md`
- 详尽技术规格（API / 配置 / 双轨合并 / CLI 与终端输出协议）：`docs/spec/architecture.md`
- 里程碑切分与 `mock-repo` 必过验收场景：`docs/spec/milestones.md`
- 当前实施进度与跨 Agent 交接单：`docs/spec/progress.md`
