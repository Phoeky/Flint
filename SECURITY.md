# Security Policy

Flint is designed around **explicit user control**, **backend-enforced permission boundaries**, and **OS-managed secret isolation**.

## Trust Boundaries

1. **Three-Level Backend Permissions (`crates/core`, `crates/daemon`)**
   - **L1 (Read-Only)**: Bounded reads and search inside registered, canonicalized workspace roots. Symlinks, directory junctions, and path traversal are resolved against real filesystem targets.
   - **L2 (Snapshot-Protected Writes)**: Every first modification in a turn persists a pre-write snapshot and audit record before touching disk, enabling lossless per-turn `/undo`. Writes fail closed if snapshotting fails.
   - **L3 (Single-Use Human Approval)**: Deletions, out-of-workspace reads, external CLI launches, MCP registrations, and Git write/push operations require explicit approval disclosing the exact target, arguments, impact, and risk. Model output, repository files, and terminal text are never treated as authorization sources.
   - **Full-Auto Scope**: Enabling autonomous mode skips repetitive in-workspace L3 confirmations while continuing to enforce pre-write snapshots, delegation scopes, and hard workspace-escape blocks.

2. **Local-Only IPC**
   - Windows uses current-user SID-restricted Named Pipes; Unix uses `0700` private directories and `0600` Unix Domain Sockets. No public network ports are opened.
   - Desktop and CLI clients never access SQLite directly, run shell commands, or make permission decisions.

3. **OS Credential Storage**
   - Provider API keys are stored exclusively via native OS vaults: **Windows DPAPI**, **macOS Keychain**, and **Linux Secret Service**, bound to provider identity, protocol format, and normalized endpoint.
   - Credentials never enter event logs, diffs, session exports, or frontend payloads. If the OS vault is unavailable, operations fail closed rather than falling back to plaintext.

4. **Git Worktree Isolation**
   - Git repositories execute code tasks in dedicated branches and worktrees without overwriting uncommitted edits in the main checkout. Completed worktrees are never auto-merged or auto-deleted.

## Supported Versions

| Version | Status |
| --- | --- |
| `0.1.x-alpha` | Active security maintenance on `main` |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report privately through **GitHub Security Advisories** (`Security` → `Report a vulnerability`) with:
- Affected component (`crates/core`, `crates/daemon`, `crates/cli-host`, `crates/protocol`, or `apps/desktop`)
- Operating system and reproduction steps
- Minimal sanitized proof-of-concept inputs (never include live API keys or private repository data)

We aim to acknowledge reports within 48 hours and coordinate remediation before public disclosure.
