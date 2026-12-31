# PTY Flood Benchmark

Synthetic high-throughput ConPTY / PTY stress workload for verifying bounded ring-buffer coalescing, overflow accounting, and process-tree cleanup.

Build from the repository root:

```bash
cargo build --release --locked -p pty_flood
```

| Command | Purpose |
| --- | --- |
| `pty_flood emit` | Emit 100,000 UTF-8 ANSI-colored log lines (`row-000000` .. `end-099999`) to stdout |
| `pty_flood check` | Run the workload through the bounded PTY host and verify 33 ms coalescing, 5 MB tail retention, and overflow counters |
| `pty_flood probe` | Verify UTF-8 / ANSI streaming, disconnect recovery, and non-zero exit-code propagation |
| `pty_flood cancel` / `timeout` | Verify complete child process-tree termination on cancellation and deadline expiry |

Run the automated lifecycle tests with:

```bash
cargo test --locked -p flint-cli-host -p pty_flood
```
