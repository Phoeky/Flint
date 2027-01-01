# Contributing to Flint

Thank you for your interest in contributing to Flint! Flint is a local-first AI coding workbench built around a **Rust daemon**, a **Flutter Desktop** UI, and a shared **`flint` CLI**.

## Repository Layout

| Path | Responsibility | Boundary |
| --- | --- | --- |
| `crates/protocol` | Wire types and Dart code generator | Single source of truth; regenerate `apps/desktop/lib/generated/protocol.dart` rather than editing by hand |
| `crates/storage` | SQLite WAL, FTS5 search, BLAKE3 blobs, snapshots, usage ledger | Daemon-only persistence layer |
| `crates/core` | BYOK protocols, pricing, workspace tools, MCP client, permissions, Stop Hook | Independent of UI frameworks |
| `crates/cli-host` | ConPTY / POSIX PTY process host and bounded ring buffer | Diagnostic capture only; never an authorization source |
| `crates/daemon` | Resident scheduler, crash recovery, worktree manager, OS credentials, local IPC | Owns execution and authorization authority |
| `crates/cli` | Thin `flint` terminal client | Delegates all state and execution to the daemon |
| `apps/desktop` | Native Flutter Desktop workbench and platform shell | Communicates strictly over local IPC |

## Local Development

### Prerequisites
- **Rust**: Version pinned in `rust-toolchain.toml` via [rustup](https://rustup.rs/).
- **Git**: Available in `PATH`.
- **Flutter Desktop (Windows x64)**: Visual Studio 2022 (*Desktop development with C++*, CMake, Windows 11 SDK) and Flutter `3.50.x`.

### Verification Commands

```powershell
# Rust workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Protocol bindings (required whenever crates/protocol changes)
cargo run --locked -p flint-protocol --example export_dart
cargo test --locked -p flint-protocol

# Flutter desktop client
cd apps/desktop
flutter pub get --enforce-lockfile
dart format --output=none --set-exit-if-changed lib test
flutter analyze
flutter test
```

## Engineering Guidelines

1. **Preserve Security Boundaries**: Never bypass L1/L2/L3 permission checks, pre-write snapshots, Stop Hook verification, or credential redaction. Never commit or log secrets.
2. **Keep Protocol Generated**: Any wire change starts in `crates/protocol`, followed by `export_dart` and round-trip tests.
3. **Desktop UI Standards (`apps/desktop/lib/ui/`)**:
   - Keep the pure neutral monochrome palette (`R == G == B`), zero `BoxShadow`, and restrained semantic colors (reserved for diffs and high-risk approvals).
   - Prefer crisp, interruptible transitions without artificial bounce, and never wrap buttons in conditional transforms that interfere with first-click responsiveness.
   - Keep heavy parsing and I/O off the UI isolate.
4. **Honest Tests**: Do not weaken assertions, silence failures, or stub security checks to make CI pass.

## Priority Areas for Contribution

1. **Cross-Platform Controlled Execution**: Extending sandboxed workspace command execution across Linux (POSIX / Bubblewrap / Docker), macOS, and Windows / WSL2.
2. **Linux & macOS Desktop Runners**: Implementing `apps/desktop/linux` and `apps/desktop/macos` platform channels (window appearance, system tray, folder picker, clipboard images).
3. **Packaging & Distribution**: `.AppImage` / `.deb` / `.dmg` bundles, Winget, Scoop, and Homebrew formulas.
4. **Pricing & Ecosystem Adapters**: Maintaining `crates/core/src/price_book.rs` and audited MCP / external CLI integrations.

## Pull Request Standards

To keep commit history and code review consistent across contributors:

- **Title (English Conventional Commits)**: `<type>(<scope>): <concise English summary>` (<= 72 characters, no trailing period).
  - Allowed `type`: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `chore`.
  - Common `scope`: `core`, `daemon`, `storage`, `protocol`, `cli`, `cli-host`, `desktop`, `windows`, `unix`, `ci`, `docs`.
- **Branch Naming**: `<type>/<kebab-case-topic>` (e.g. `fix/windows-nsis-installer`, `feat/desktop-scroll-anchor`).
- **Language**: Default to **English** for PR titles, commit messages, and descriptions; concise **bilingual (English + 简体中文)** summaries in the PR body are welcome.
- **Structure**: Follow `.github/PULL_REQUEST_TEMPLATE.md` (`Summary`, `Scope`, `Impact & Compatibility`, `Verification`, `Checklist`) without omitting verification evidence or security checks.
- **Focused Scope**: One logical change per PR. Run applicable Rust and Flutter checks locally before pushing, update public documentation (`README.md`, `README.zh-CN.md`, `docs/`) when behavior changes, and attach screenshots or short recordings for UI changes.
