---
name: bump-version
description: Hare 发版流程：工作区与子 crate 版本号变更、全量校验、commit、注释型 tag 推送与 Release workflow 触发
argument-hint: "<版本号> [发布重点] — 如 v0.1.1；发布重点为可选多行文本，写入 tag 注释"
---

# bump-version — 版本号变更与发版

变更 Hare 工作区与子 crate 版本号，运行全量格式与测试校验，提交、打注释型 tag 并推送到 GitHub 触发 Release workflow。

## 触发方式

```
/bump-version v0.1.1
/bump-version v0.2.0 重点：插件系统升级与文件搜索排序优化
```

## 执行流程

1. **前置检查 (Pre-flight Check)**：
   - 确认当前分支为 `main`（`git branch --show-current`），避免在非主分支误打 tag 或推送到 `origin main`。
   - 检查当前 Git 工作区是否干净（无未提交修改）。如果不干净，提示用户先 commit 或 stash 后再继续。
   - 解析并验证版本号格式（有效 semver，如 `X.Y.Z`，自动去除可能存在的 `v` 前缀）。
   - 确认本地与远端均不存在该 tag：`git tag -l v{version}` 与 `git ls-remote origin refs/tags/v{version}`。
   - 参数中版本号之外的内容作为「发布重点」，原样写入注释型 tag。

2. **更新版本号**：
   - 更新根目录 `Cargo.toml` 的 `[workspace.package] version = "X.Y.Z"`（`app`、`crates/hare-core`、`crates/platform-windows`、`crates/platform-linux`、`hare-cli` 与 `filesearch-*` 均继承该版本；根 `Cargo.toml` 中 `hare-platform-*` 使用纯路径依赖，随 `[workspace.package].version` 自动同步；安装包版本由 `xtask` 从 `cargo metadata` 读取，必要时也可同步 `installer/hare.iss:5` 的回退 `#define AppVersion`）。
   - 若可发布的 SDK crate（`crates/plugin-api`、`crates/plugin-protocol`、`crates/plugin-host`、`crates/plugin-sdk-rust`）有实质改动，同步更新对应 crate `Cargo.toml` 版本与根 `Cargo.toml` 的 `[workspace.dependencies]` 版本约束。
   - 按需检查 workspace 排除包（`xtask/Cargo.toml`、`plugin-template/{Cargo.toml,manifest.toml}`、`examples/plugins/{inline-smart-demo,panel-ui-demo}/{Cargo.toml,manifest.toml}`）的版本号与 SDK 依赖版本是否需要同步更新。

3. **同步 Lockfile 与全量校验**：
   - 依次执行 `AGENTS.md` 中的标准校验流程，以及被 workspace exclude 的 `xtask` 与独立插件包校验：
     ```bash
     cargo fmt --all
     cargo fmt --all -- --check
     cargo check --workspace --all-targets --all-features
     cargo clippy --workspace --all-targets --all-features -- -D warnings
     cargo test --workspace --all-features
     cargo test -p hare-core --test host_api_exposure

     # xtask（workspace exclude）
     cargo fmt --manifest-path xtask/Cargo.toml -- --check
     cargo check --manifest-path xtask/Cargo.toml --all-targets
     cargo clippy --manifest-path xtask/Cargo.toml --all-targets -- -D warnings
     cargo test --manifest-path xtask/Cargo.toml

     # 独立插件模板与示例（workspace exclude）
     for pkg in plugin-template examples/plugins/inline-smart-demo examples/plugins/panel-ui-demo; do
       cargo fmt --manifest-path "$pkg/Cargo.toml" -- --check
       cargo clippy --manifest-path "$pkg/Cargo.toml" --all-targets -- -D warnings
       cargo test --manifest-path "$pkg/Cargo.toml"
       cargo run -p hare-cli -- plugins validate "$pkg"
     done
     ```

4. **提交前确认**：
   - 运行 `git diff --stat` 展示待提交变更列表，经用户确认后再执行提交与推送。

5. **Git 提交、打 Tag 与推送**：
   - `git add -A`
   - `git commit -m "chore: 变更版本号为 v{version}"`
   - 创建注释型 tag：
     - 无发布重点：`git tag -a v{version} -m "release v{version}"`
     - 有发布重点：`git tag -a v{version} -m "release v{version}\n\n{发布重点}"`
   - 推送分支与 tag 到 `origin`（`https://github.com/1gcat/Hare`）：
     ```bash
     git push origin main v{version}
     ```
   - 推送 `v*.*.*` tag 后将自动触发 `.github/workflows/release.yml` 构建并发布 GitHub Release。
