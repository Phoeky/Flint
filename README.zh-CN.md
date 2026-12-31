<div align="center">

<img src="apps/desktop/windows/runner/resources/app_icon.svg" alt="Flint" width="104" height="104" />

# Flint

**本地优先、原生渲染的双引擎 AI 编程工作台**

*常驻 Rust Daemon &middot; Hardware-Skia Flutter Desktop &middot; 同源薄 CLI*

[English](README.md) &nbsp;|&nbsp; **简体中文**

[![License: MIT](https://img.shields.io/badge/License-MIT-141414.svg?style=flat-square)](LICENSE)
[![Release: v0.1.0-alpha](https://img.shields.io/badge/Release-v0.1.0--alpha-141414.svg?style=flat-square)](https://github.com/basic409/Flint/releases)
[![Windows x64](https://img.shields.io/badge/Desktop-Windows%20x64-141414.svg?style=flat-square)](#快速开始)
[![Linux & macOS CLI](https://img.shields.io/badge/Daemon%20%26%20CLI-Win%20%7C%20Linux%20%7C%20macOS-141414.svg?style=flat-square)](#快速开始)

[架构概览](docs/zh-CN/ARCHITECTURE.md) &nbsp;&middot;&nbsp;
[BYOK 协议与计量](docs/zh-CN/PROTOCOLS.md) &nbsp;&middot;&nbsp;
[CLI 手册](docs/zh-CN/CLI.md) &nbsp;&middot;&nbsp;
[安全策略](SECURITY.md) &nbsp;&middot;&nbsp;
[贡献指南](CONTRIBUTING.md)

</div>

---

**Flint** 是一款本地优先的 AI 编程工作台，致力于兼顾原生桌面端的流畅手感与后端强制执行的安全边界。

所有会话存储、三级权限校验、写前快照、Git Worktree 隔离、模型路由与工具执行均运行在轻量常驻的 **Rust Daemon**（`flint-daemon`）中；**Flutter Desktop** 客户端（硬件 Skia 渲染，无 Electron / Chromium 开销）与 **`flint` CLI** 通过受限本地 IPC 共享同一后台服务。

---

## 核心特性

- **后端强制安全边界** — 三级权限守卫（L1 只读勘察、L2 写前快照与按轮 `/undo`、L3 单次人工审批）、Git Worktree 自动隔离与确定性验证钩子全部在 Rust 后端强制执行。
- **受控审批与自主执行** — 在输入框即可一键切换 **受控审批**（敏感操作逐次确认）与 **自主执行**（工作区内自动运行，同时保留写前快照、委派范围与越界拦截）。
- **原生支持四大 BYOK 协议** — 开箱即用 **OpenAI Chat Completions**、**OpenAI Responses**、**Anthropic Messages** 与 **Google Gemini**，支持图片附件与 `Ctrl+V` 截图粘贴、5 档思考强度与流式韧性恢复。
- **单模型与双模型编排** — 既可单模型直连，也可按会话持久化启用「主力规划 + 执行模型」协作，配套双模型上下文水位计量与清晰的分段交接视图。
- **原生桌面质感** — 极简无阴影黑白亮暗双主题（0ms 瞬切）、可折叠计划进度卡、AI 选项交互弹窗、不换行横向滚动 Diff 审查与系统托盘常驻。
- **一体化本地工具链** — 内置代码读取/编辑/Git 交付工具、审批受控的 **MCP（`stdio` 与回环 `SSE`）**、外部只读 CLI 托管，以及共享实时 Daemon 的 `flint` CLI。

---

## 系统架构

```mermaid
flowchart TB
  subgraph Clients["客户端"]
    UI["Flutter Desktop (Hardware Skia)"]
    CLI["flint CLI"]
  end

  UI <-->|"本地受限 IPC"| Daemon["flint-daemon (Tokio · 调度 · 恢复)"]
  CLI <-->|"本地受限 IPC"| Daemon

  Daemon <--> Storage["flint-storage (SQLite WAL · FTS5 · BLAKE3 Blob)"]
  Daemon <--> Creds["系统密钥库 (DPAPI / Keychain / Secret Service)"]
  Daemon --> Core["flint-core (BYOK · 工具 · MCP · 权限 · Stop Hook)"]
  Daemon --> Host["flint-cli-host (ConPTY / POSIX PTY)"]
  Core --> Repo["工作区 / 隔离 Git Worktree"]
```

| 模块 | 职责 |
| --- | --- |
| [`crates/protocol`](crates/protocol) | 线协议定义与确定性 Dart 绑定生成 |
| [`crates/storage`](crates/storage) | SQLite WAL 账本、FTS5 全文检索、BLAKE3 外置大对象与文件快照 |
| [`crates/core`](crates/core) | 四大 BYOK 适配器、计费、原生工具、MCP 客户端、三级权限与 Stop Hook |
| [`crates/cli-host`](crates/cli-host) | 有界 ConPTY / POSIX PTY 进程托管 |
| [`crates/daemon`](crates/daemon) | 常驻后台服务、会话生命周期、Git Worktree 管理、系统密钥库与本地 IPC |
| [`crates/cli`](crates/cli) | 与桌面端共享本地 Daemon 的薄 `flint` CLI |
| [`apps/desktop`](apps/desktop) | 原生 Flutter Desktop 工作台与 Win32 托盘外壳 |

完整边界说明请参阅 [架构概览](docs/zh-CN/ARCHITECTURE.md)。

---

## 快速开始

### Windows x64（桌面端 + Daemon + CLI）

1. 前往 [Releases](https://github.com/basic409/Flint/releases) 下载 **`Flint-v0.1.0-alpha-windows-x64-setup.exe`**（免管理员权限安装器）或 **`Flint-v0.1.0-alpha-windows-x64.zip`**（免安装便携包）。
2. 启动 **Flint**，桌面端会自动拉起并连接同目录的 `flint-daemon.exe`。
3. 打开 **设置（`Ctrl+,`）** 配置厂商端点与 API Key（通过 Windows DPAPI 加密保存），拉取并启用模型。
4. 在左侧栏添加任意本地项目目录，即可体验代码勘察、变更审查与按轮 `/undo`。

### Linux x86_64 与 macOS arm64（无头 Daemon + CLI）

```bash
tar -xzf Flint-v0.1.0-alpha-linux-x86_64-cli.tar.gz   # 或 macos-arm64-cli.tar.gz
cd Flint-v0.1.0-alpha-linux-x86_64-cli
./install.sh                                          # 安装至 ~/.local/bin
flint-daemon desktop-serve &
flint status
```

---

## 从源码构建

### 环境要求

- **Rust**：通过 [rustup](https://rustup.rs/) 安装 [`rust-toolchain.toml`](rust-toolchain.toml) 锁定的工具链。
- **Git**：确保 `git` 在 `PATH` 中可用。
- **Windows 桌面端**（Windows x64）：Visual Studio 2022（*使用 C++ 的桌面开发*、CMake、Windows 11 SDK）与 Flutter `3.50.x`（启用 `flutter config --enable-windows-desktop`）。

```powershell
# 1. 校验并构建 Rust 工作区（Daemon + CLI）
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked -p flint-daemon -p flint-cli

# 2. 校验并构建 Flutter Desktop 客户端（Windows x64）
cd apps/desktop
flutter pub get --enforce-lockfile
dart format --output=none --set-exit-if-changed lib test
flutter analyze
flutter test
flutter build windows --release

# 3. 打包便携发行版（可选）
cd ..\..
pwsh -NoProfile -File scripts/package-release.ps1 -Version 0.1.0-alpha -SkipBuild
```

在 Linux 或 macOS 上打包无头运行时：

```bash
bash scripts/package-unix.sh --version 0.1.0-alpha
```

---

## 常用快捷键与 CLI

<details>
<summary><strong>桌面端快捷键</strong></summary>

| 快捷键 | 功能 |
| --- | --- |
| `Ctrl + N` | 新建会话 |
| `Ctrl + K` | 全局检索与快捷命令面板 |
| `Ctrl + B` | 展开 / 收起左侧边栏 |
| `Ctrl + Alt + B` | 展开 / 收起右侧检查器 |
| `Ctrl + ,` | 打开设置 |
| `Ctrl + 1 .. 9` | 切换至最近会话 |
| `Ctrl + V` | 粘贴文本或截图附件 |
| `/` | 唤出 Slash 提示词模板 |
| `Enter` / `Shift + Enter` | 发送消息 / 换行 |
| `Esc` | 关闭弹层、选项弹窗或设置页 |

</details>

<details>
<summary><strong><code>flint</code> CLI 常用示例</strong></summary>

```bash
flint status
flint add-workspace /path/to/project
flint new 1
echo "梳理模块边界" | flint send chat-1 --text
echo "重构解析器" | flint send chat-1 --planner --full-auto --text
flint changes chat-1
flint undo chat-1 <TURN_ID> --confirm
flint export chat-1 --format markdown
```

完整命令手册见 [CLI 参考手册](docs/zh-CN/CLI.md)。

</details>

---

## 安全与贡献

- **安全边界**：信任边界、系统密钥隔离与漏洞披露流程见 [SECURITY.md](SECURITY.md)。
- **参与贡献**：开发规范与 PR 指南见 [CONTRIBUTING.md](CONTRIBUTING.md)。

---

<div align="center">

基于 [MIT License](LICENSE) 开源发布。

</div>
