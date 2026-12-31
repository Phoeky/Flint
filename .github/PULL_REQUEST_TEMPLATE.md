## Summary
- What changed and why?

## Scope
- [ ] Rust (`crates/*`)
- [ ] Protocol (`crates/protocol` + regenerated `apps/desktop/lib/generated/protocol.dart`)
- [ ] Flutter Desktop (`apps/desktop`)
- [ ] Docs / CI / Packaging

## Verification
Paste exact commands run and results:
- `cargo fmt --all -- --check`:
- `cargo clippy --workspace --all-targets --locked -- -D warnings`:
- `cargo test --workspace --locked`:
- `dart format --output=none --set-exit-if-changed lib test`:
- `flutter analyze`:
- `flutter test`:

## Safety & Hygiene Check
- [ ] No real API keys, tokens, credentials, or personal local paths in code, tests, or screenshots.
- [ ] No bypassed permission checks, snapshots, or Stop Hook assertions.
- [ ] No hand-edits to `apps/desktop/lib/generated/protocol.dart`.
