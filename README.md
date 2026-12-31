<div align="center">

<img src="apps/desktop/windows/runner/resources/app_icon.svg" alt="Flint" width="104" height="104" />

# Flint

**Local-First, Native Dual-Engine AI Coding Workbench**

*Standalone Rust Daemon &middot; Hardware-Skia Flutter Desktop &middot; Shared Thin CLI*

**English** &nbsp;|&nbsp; [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/License-MIT-141414.svg?style=flat-square)](LICENSE)
[![Release: v0.1.0-alpha](https://img.shields.io/badge/Release-v0.1.0--alpha-141414.svg?style=flat-square)](https://github.com/basic409/Flint/releases)
[![Windows x64](https://img.shields.io/badge/Desktop-Windows%20x64-141414.svg?style=flat-square)](#quick-start)
[![Linux & macOS CLI](https://img.shields.io/badge/Daemon%20%26%20CLI-Win%20%7C%20Linux%20%7C%20macOS-141414.svg?style=flat-square)](#quick-start)

[Architecture](docs/ARCHITECTURE.md) &nbsp;&middot;&nbsp;
[BYOK Protocols](docs/PROTOCOLS.md) &nbsp;&middot;&nbsp;
[CLI Reference](docs/CLI.md) &nbsp;&middot;&nbsp;
[Security](SECURITY.md) &nbsp;&middot;&nbsp;
[Contributing](CONTRIBUTING.md)

</div>

---

**Flint** is a local-first AI coding workbench designed for developers who want native desktop responsiveness without sacrificing backend-enforced safety.

All session state, permission checks, pre-write snapshots, Git worktree isolation, model routing, and tool execution live inside a lightweight **Rust daemon** (`flint-daemon`). A **Flutter Desktop** client (Hardware Skia, zero Electron/Chromium) and a thin **`flint` CLI** connect to that same daemon over restricted local IPC.

---

## Highlights

- **Backend-Enforced Safety** — Three-tier permissions (L1 read-only, L2 snapshot-before-write with per-turn `/undo`, L3 single-use approval), automatic Git worktree isolation, and deterministic verification hooks enforced strictly in Rust.
- **Supervised & Autonomous Modes** — Switch directly in the composer between **Supervised** (confirm sensitive operations) and **Full-Auto** (autonomous execution inside the workspace while preserving snapshots, scope boundaries, and workspace containment).
- **Four Native BYOK Protocols** — First-class support for **OpenAI Chat Completions**, **OpenAI Responses**, **Anthropic Messages**, and **Google Gemini**, with multimodal image attachments, reasoning effort controls, and stream recovery.
- **Single-Model & Planner–Executor Orchestration** — Run a single model directly or pair a high-capability planner with a fast executor, complete with persisted session orchestration, dual-model context meters, and clear handoff timelines.
- **Native Desktop Craft** — Pure monochrome light/dark themes with instant switching, zero drop shadows, crisp typography, collapsible plan checklists, interactive AI choice popups, non-wrapping diffs, and system-tray persistence.
- **Unified Local Ecosystem** — Built-in workspace reading/editing/Git tools, approval-gated **MCP (`stdio` & loopback `SSE`)**, audited external CLI hosting, and a full-featured `flint` CLI sharing the live daemon.

---

## Architecture

```mermaid
flowchart TB
  subgraph Clients["Clients"]
    UI["Flutter Desktop (Hardware Skia)"]
    CLI["flint CLI"]
  end

  UI <-->|"Local IPC"| Daemon["flint-daemon (Tokio · Scheduling · Recovery)"]
  CLI <-->|"Local IPC"| Daemon

  Daemon <--> Storage["flint-storage (SQLite WAL · FTS5 · BLAKE3 Blobs)"]
  Daemon <--> Creds["OS Credential Store (DPAPI / Keychain / Secret Service)"]
  Daemon --> Core["flint-core (BYOK · Tools · MCP · Permissions · Stop Hook)"]
  Daemon --> Host["flint-cli-host (ConPTY / POSIX PTY)"]
  Core --> Repo["Workspace or Isolated Git Worktree"]
```

| Crate / App | Responsibility |
| --- | --- |
| [`crates/protocol`](crates/protocol) | Wire contract and deterministic Dart code generation |
| [`crates/storage`](crates/storage) | SQLite WAL ledger, FTS5 search, BLAKE3 external blobs, and snapshots |
| [`crates/core`](crates/core) | BYOK adapters, pricing & accounting, workspace tools, MCP client, permissions, Stop Hook |
| [`crates/cli-host`](crates/cli-host) | Bounded ConPTY / POSIX PTY process host |
| [`crates/daemon`](crates/daemon) | Resident daemon, session lifecycle, Git worktree manager, OS credentials, local IPC |
| [`crates/cli`](crates/cli) | Thin `flint` CLI companion sharing the local daemon |
| [`apps/desktop`](apps/desktop) | Native Flutter Desktop workbench and Win32 tray shell |

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for system boundaries and data flow.

---

## Quick Start

### Windows x64 (Desktop + Daemon + CLI)

1. Download **`Flint-v0.1.0-alpha-windows-x64-setup.exe`** (per-user installer, no admin required) or **`Flint-v0.1.0-alpha-windows-x64.zip`** (portable) from [Releases](https://github.com/basic409/Flint/releases).
2. Launch **Flint** — the desktop client automatically starts and connects to the bundled `flint-daemon.exe`.
3. Open **Settings (`Ctrl+,`)** to configure your provider endpoint and API key (stored via Windows DPAPI), then fetch and enable models.
4. Add a local project folder from the sidebar to begin working with workspace tools, diffs, and per-turn `/undo`.

### Linux x86_64 & macOS arm64 (Headless Daemon + CLI)

```bash
tar -xzf Flint-v0.1.0-alpha-linux-x86_64-cli.tar.gz   # or macos-arm64-cli.tar.gz
cd Flint-v0.1.0-alpha-linux-x86_64-cli
./install.sh                                          # installs to ~/.local/bin
flint-daemon desktop-serve &
flint status
```

---

## Building from Source

### Prerequisites

- **Rust**: Toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml) via [rustup](https://rustup.rs/).
- **Git**: Available in `PATH`.
- **Windows Desktop Client** *(Windows x64)*: Visual Studio 2022 (*Desktop development with C++*, CMake, Windows 11 SDK) and Flutter `3.50.x` with `flutter config --enable-windows-desktop`.

```powershell
# 1. Verify and build Rust workspace (daemon + CLI)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --locked -p flint-daemon -p flint-cli

# 2. Verify and build Flutter Desktop client (Windows x64)
cd apps/desktop
flutter pub get --enforce-lockfile
dart format --output=none --set-exit-if-changed lib test
flutter analyze
flutter test
flutter build windows --release

# 3. Package release bundle (optional)
cd ..\..
pwsh -NoProfile -File scripts/package-release.ps1 -Version 0.1.0-alpha -SkipBuild
```

On Linux or macOS, package the headless runtime with:

```bash
bash scripts/package-unix.sh --version 0.1.0-alpha
```

---

## Shortcuts & CLI

<details>
<summary><strong>Desktop Keyboard Shortcuts</strong></summary>

| Shortcut | Action |
| --- | --- |
| `Ctrl + N` | New session |
| `Ctrl + K` | Global search & command palette |
| `Ctrl + B` | Toggle left sidebar |
| `Ctrl + Alt + B` | Toggle right Inspector |
| `Ctrl + ,` | Open Settings |
| `Ctrl + 1 .. 9` | Switch to recent session |
| `Ctrl + V` | Paste text or screenshot attachment |
| `/` | Trigger Slash prompt templates |
| `Enter` / `Shift + Enter` | Send message / insert newline |
| `Esc` | Dismiss popover, choice card, or overlay |

</details>

<details>
<summary><strong><code>flint</code> CLI Examples</strong></summary>

```bash
flint status
flint add-workspace /path/to/project
flint new 1
echo "Summarize module boundaries" | flint send chat-1 --text
echo "Refactor parser" | flint send chat-1 --planner --full-auto --text
flint changes chat-1
flint undo chat-1 <TURN_ID> --confirm
flint export chat-1 --format markdown
```

Full command reference: [docs/CLI.md](docs/CLI.md).

</details>

---

## Security & Contributing

- **Security**: Trust boundaries, OS credential isolation, and vulnerability disclosure are documented in [SECURITY.md](SECURITY.md).
- **Contributing**: See [CONTRIBUTING.md](CONTRIBUTING.md) for local setup, engineering guidelines, and pull request conventions.

---

<div align="center">

Released under the [MIT License](LICENSE).

</div>
