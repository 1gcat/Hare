# Hare 构建工具

`xtask` 负责构建 Hare 的安装包与便携包产物。

## 前置条件

- Rust stable，安装 `x86_64-pc-windows-msvc` / `aarch64-pc-windows-msvc` 目标。
- 构建安装包需要 Inno Setup 6，`iscc` 必须在 `PATH` 中。

## 命令

可在 `xtask` 目录内运行，或直接从仓库根目录通过 `--manifest-path xtask/Cargo.toml` 调用（`xtask` 启动后会自动定位到仓库根目录）：

```bash
# 从仓库根目录调用（推荐，也可先 cd xtask 后省略 --manifest-path）
cargo run --manifest-path xtask/Cargo.toml -- build-installer --arch x64
cargo run --manifest-path xtask/Cargo.toml -- build-installer --arch arm64

# 构建便携包（编译便携版主程序/守护进程/CLI 并打包 ZIP）
cargo run --manifest-path xtask/Cargo.toml -- build-portable --arch x64
cargo run --manifest-path xtask/Cargo.toml -- build-portable --arch arm64

# 拆步构建与打包（供 CI 缓存或调试单独阶段使用）
# 注意：标准版与便携版共用 target/<triple>/release/，必须先完成一种变体的构建与打包，再构建另一种变体
cargo run --manifest-path xtask/Cargo.toml -- build-binaries --arch x64
cargo run --manifest-path xtask/Cargo.toml -- pack-installer --arch x64

cargo run --manifest-path xtask/Cargo.toml -- build-binaries --arch x64 --portable
cargo run --manifest-path xtask/Cargo.toml -- pack-portable --arch x64

# 同时构建安装包与便携包
cargo run --manifest-path xtask/Cargo.toml -- build-all

# 清理 target 与根目录产物
cargo run --manifest-path xtask/Cargo.toml -- clean
```

`--arch` 可取 `x64`、`arm64`、`all`；默认 `all`。

## 产物

- `Hare-{version}-windows-{arch}-setup.exe`：Inno Setup 安装包，内置 `Hare.exe`（由 `hare-gpui.exe` 重命名）、`hare-fs-daemon.exe`（特权 NTFS 索引守护进程）、`bin/hare.exe`（标准版 CLI，安装时可选自动将 `{app}\bin` 加入系统 `PATH`）、`LICENSE`、`LICENSE.txt`、`THIRD_PARTY_NOTICES.md`、`PRIVACY.md`、`icons/`、`locales/`。
- `Hare-{version}-windows-{arch}-portable.zip`：解压即用，内含 `Hare_{arch}.exe`、`hare-fs-daemon.exe`、便携版 `hare.exe`、`LICENSE`、`LICENSE.txt`、`THIRD_PARTY_NOTICES.md`、`PRIVACY.md`、`icons/`、`locales/`。

安装包与便携包均由 `hare-gpui`、`hare-fs-daemon` 与 `hare-cli` 构建产物组装；便携模式通过为 `hare-gpui` 和 `hare-cli` 启用 Cargo `portable` feature 把数据目录解析到 exe 所在目录。

## 故障排除

- ARM64 构建失败：`rustup target add aarch64-pc-windows-msvc`。
- 提示 `iscc` 不存在：安装 Inno Setup 6 并重新打开终端。
