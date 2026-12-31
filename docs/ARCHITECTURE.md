# Flint Architecture

**English** &nbsp;|&nbsp; [简体中文](zh-CN/ARCHITECTURE.md)

Flint follows a **resident Rust daemon + thin multi-client** architecture. Both the Flutter Desktop workbench and the `flint` CLI connect to the same per-user local service. Clients handle input and rendering, while `flint-daemon` owns persistence, authorization, model execution, and workspace mutations.

---

## System Topology

```mermaid
flowchart TB
  subgraph Clients["Clients"]
    UI["Flutter Desktop (Hardware Skia)"]
    CLI["flint CLI"]
  end

  UI <-->|"Restricted Local IPC"| D["flint-daemon<br/>Sessions · Scheduling · Approvals · Recovery"]
  CLI <-->|"Restricted Local IPC"| D

  D <--> DB["flint-storage<br/>SQLite WAL · FTS5 · BLAKE3 Blobs"]
  D <--> Keys["OS Keyring<br/>DPAPI / Keychain / Secret Service"]
  D --> Core["flint-core<br/>BYOK · Native Tools · MCP · Permissions · Stop Hook"]
  D --> Host["flint-cli-host<br/>ConPTY / POSIX PTY Host"]
  Core --> Repo["Workspace / Isolated Git Worktree"]
```

---

## Core Modules & Boundaries

| Module | Responsibility | Boundary |
| --- | --- | --- |
| `crates/protocol` | IPC frames, event payloads, and deterministic Dart codegen | Single source of truth; never hand-edit generated bindings |
| `crates/storage` | SQLite WAL, FTS5 search, BLAKE3 external blobs, snapshots, and usage ledger | Accessed exclusively by the daemon |
| `crates/core` | 4-protocol BYOK adapters, pricing & accounting, workspace tools, MCP client, permissions, Stop Hook | Independent of desktop frameworks |
| `crates/cli-host` | Windows ConPTY / POSIX PTY process host and bounded ring buffer | Terminal output is diagnostic only; never an authorization source |
| `crates/daemon` | Session & task scheduling, crash recovery, Git worktree manager, OS credentials, local IPC | Outlives GUI windows; holds all execution authority |
| `crates/cli` | Thin terminal client sharing the live daemon | No duplicate engine or direct DB access |
| `apps/desktop` | Native Flutter Desktop workbench and platform tray shell | Communicates strictly over local IPC |

---

## Lifecycle & Local IPC

- **Resident Daemon & Tray**: Launching the desktop client starts and attaches to the bundled `flint-daemon`. Closing the window minimizes to the system tray by default while background tasks keep running. A full exit checks for active tasks and gracefully drains work, flushes the WAL checkpoint, and stops the daemon.
- **Restricted Local Transport**: Windows uses current-user SID-restricted Named Pipes; Linux and macOS use `0600` Unix Domain Sockets inside a `0700` private directory. No public network ports are opened.
- **Resumable Event Streams**: Clients subscribe with monotonic event cursors for live thinking, tool activity, plan steps, approvals, text, and usage updates. Reconnecting resumes from the last acknowledged sequence without re-dispatching writes or approvals.
- **Bounded Terminal Streaming**: Hosted process output is buffered in a 5 MB ring buffer and coalesced on a fixed cadence so high-volume logs never stall the UI or pollute the main conversation context.

---

## Storage & Crash Recovery

- **Durable Ledger**: SQLite in WAL mode persists sessions, turns, event logs, task checkpoints, snapshot references, and decimal cost entries.
- **Externalized Blobs**: Tool outputs and diffs larger than 4 KiB are automatically stored as BLAKE3 content-addressed blobs. Lists load compact previews and page full content on demand.
- **Interruption Recovery**: On restart or task interruption, pending approvals are revoked, and prior plan progress, modified file lists, and redacted snippets are carried forward into subsequent turns so multi-step context is preserved.

---

## Security & Execution Boundaries

Permission evaluation (`crates/core/src/permission.rs`) runs at every side-effect boundary. Model output, repository rules, tool results, and terminal logs never grant authority.

| Level | Operations | Enforcement |
| --- | --- | --- |
| **L1 Read-Only** | File reads, directory listings, search, read-only Git queries | Canonical path validation; blocks symlink escapes and traversal |
| **L2 Reversible Writes** | Creating and editing workspace files | Pre-write snapshot and audit record required before first edit in a turn; enables per-turn `/undo` |
| **L3 High-Risk / External** | File deletion, workspace commands, web fetches, MCP calls, Git pushes, external CLIs | Full disclosure of target, arguments, impact, and risk; single-use approval |

- **Autonomous Mode (`FullAuto`)**: Skips repetitive in-workspace confirmations for continuous iteration while keeping L2 pre-write snapshots, delegation path scopes, and hard workspace containment active.
- **Git Worktree Isolation**: Git repositories execute code tasks in dedicated branches and worktrees without touching uncommitted main-checkout edits. Reviewing, committing, merging, pushing, and discarding require explicit approval. Non-Git directories are clearly marked as direct-edit workspaces.
- **Deterministic Stop Hook**: Validates configured verification checks before accepting task completion and returns compact diagnostics for bounded repair on failure.

---

## OS Credential Storage

Provider API keys are bound to provider ID, protocol format, and normalized endpoint, and stored exclusively via native OS vaults (failing closed if unavailable):

| Platform | Credential Backend |
| --- | --- |
| **Windows** | Current-user DPAPI |
| **macOS** | System Keychain |
| **Linux** | Secret Service (`libsecret`) |

---

## Related Documentation

- [BYOK Protocols & Metering](PROTOCOLS.md)
- [CLI Reference](CLI.md)
- [Security Policy](../SECURITY.md)
