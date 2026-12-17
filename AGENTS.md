# AGENTS.md — `mogit` 项目认知与协作规范

## 项目定位

`mogit` 是一个纯粹的多仓库 Git 命令行工具（Rust 2024，Cargo `resolver = "3"`），同时服务**人类交互使用**与**AI Agent 纯 CLI 调用**。

- **零业务耦合**：`mogit` 只理解 Git 与通用的多仓拓扑/策略，绝不在任何 crate、配置字段或参数中硬编码具体项目名、SQL、Jenkins/CI 或环境语义特判（如 `if prod`）。
- **兼容与演进原则**：保留根包薄入口以维持 `cargo install --path .` 习惯；对历史 V0–V4 根目录 `config.toml` 在打开时加锁原子自动迁移至 `.mogit/config.toml` 并清理旧文件（`--dry-run` 模式除外，保持零写盘内存迁移）；已明确移除 `squash` 子命令与 `ring-buffer` crate。

## 架构与依赖红线

- **分层边界**：`mogit`（根薄入口）→ `crates/mogit-cli`（CLI / JSON / 退出码）→ `{crates/mogit-tui, crates/mogit-core}` → `crates/mogit-git`；测试夹具在 `crates/mock-repo`（仅 `dev-dependencies`）。
- **UI/CLI 隔离**：`mogit-git` 与 `mogit-core` 严禁引入 `clap`、`inquire`、`indicatif`、`console`、`owo-colors`、`comfy-table`，严禁调用 `println!` / `eprintln!` / `dbg!`。
- **错误库隔离**：所有 `lib` crate（`mogit-git` / `mogit-core` / `mogit-tui` / `mock-repo`）**仅使用 `thiserror`**，禁止引入 `color-eyre`、`eyre`、`anyhow`；仅最外层 `bin` 可使用 `color-eyre`，且 `--json` / `--jsonl` / `--non-interactive` 模式下严禁向 `stdout` 输出 ANSI 转义符或 traceback。
- **轻量并发**：多仓并发使用 `std::thread::scope`（有界并发），不引入 `tokio` 等重型异步运行时。
- **安全护栏**：要求系统 `git >= 2.38.0`；非交互调用必须隔离凭证/编辑器/pager 并设超时；只读命令绝不写盘；`abort` 绝不对已推送远端的分支执行静默 hard-reset 或 force-push。

## 协作与交付规范

1. **先对齐架构与契约**：修改源码前先对齐 `docs/spec/architecture.md`，改动需同步维护 `README.md`、`docs/guide.md` 与 `skills/mogit/` 中的对应说明，不夹带无关重构。
2. **改动后必跑验收门禁**：
   ```bash
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
   并确认 `mogit-git` 与 `mogit-core` 依赖树不违反上述隔离红线。
3. **契约变更确认**：涉及 CLI 参数、JSON Envelope v1 结构、退出码或配置 Schema 的破坏性变更须先征得用户确认。

## 文档索引

- 项目门面与快速上手：`README.md`（演示素材在 `docs/assets/`）
- 人类使用与配置完整指南：`docs/guide.md`
- AI Agent 完整调用 Skill：`skills/mogit/SKILL.md`（及 `skills/mogit/references/`）
- 现行技术架构规格（API / 配置 / 双轨合并 / CLI 与终端输出协议）：`docs/spec/architecture.md`
- V5 重构历史归档（里程碑、演进记录与工程日志）：`docs/archive/`
