# 发布 mogit

CLI、内部库和 Agent Skill 使用同一个发行标签。每次发布前更新工作区版本、变动的路径依赖版本、Cargo.lock、安装示例及 Skill 的 metadata.version。保留已发布且未变动的依赖版本时，确认声明的版本下限能独立编译。

1. 在干净的发布提交上检查 CI、最低 Rust 版本、许可证和打包清单。核对目标仓库和 crates.io 所有者。不要上传测试夹具 mock-repo。
2. 依次处理 `mogit-git → mogit-core → mogit-tui → mogit-cli → mogit`。对每个新版本先执行 `cargo package --list -p <包名>` 和 `cargo publish --locked --dry-run -p <包名>`，通过后执行 `cargo publish --locked -p <包名>`。等索引可用再继续下游包。如果中断，核对注册表与已发布源码后从第一个缺失包继续。已发布版本不可覆盖。
3. 在临时安装目录执行 `cargo install --locked --version <版本> --root <目录> mogit`，用安装出的程序验证版本、JSON 状态和一个本地裸仓的 prepare、resume、重复发布。确认所有推送目标都在临时目录。
4. 为已验证的提交创建 `v<版本>` 标签。用 `git archive --format=zip --prefix=mogit/ -o mogit-skill.zip HEAD:skills/mogit` 生成 Skill，运行 `shasum -a 256 mogit-skill.zip > SHA256SUMS`，将两项附到 GitHub Release。发布说明列出版本要求、升级注意事项和固定版本安装命令。
5. 从发布标签安装 Skill，逐文件比对并检查引用。升级前确认没有待恢复的发布和本地定制的 Skill。保留上一版的标签和校验值以便重装。

## 验证依赖来源

在根 `[workspace.dependencies]` 中同时声明内部包的 `path` 和 `version`，各成员通过 `workspace = true` 继承。开发工作区使用本地源码，发布时 Cargo 将注册表包内的清单规范化为版本依赖。私有测试夹具只作开发依赖。不要用提交到仓库的全局路径覆盖替代此约定。

CI 用 `cargo metadata` 逐条检查内部依赖边。发布后在仓库外验证实际消费端，示例以 0.1.0 为准。

```sh
dir=$(mktemp -d)
cargo new --lib --vcs none "$dir/consumer"
cd "$dir/consumer"
cargo add mogit-core@=0.1.0
cargo check
cargo tree
```

确认 `Cargo.lock` 中 `mogit-core` 和间接依赖 `mogit-git` 均记录 crates.io 的 registry 来源与校验值。回到源码仓库运行 `cargo tree -p mogit`，内部依赖应显示工作区路径。直接使用源码或 Git 仓库的用户也会解析该源码树的路径依赖。
