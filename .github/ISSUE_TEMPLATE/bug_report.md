name: Bug Report
description: Report a bug in Flint Daemon, Desktop UI, or CLI
title: "[Bug]: "
labels: ["bug"]
body:
  - type: textarea
    id: summary
    attributes:
      label: What happened?
      description: Concise description of the bug and what you expected instead.
    validations:
      required: true
  - type: dropdown
    id: component
    attributes:
      label: Component
      options:
        - Desktop UI (Flutter)
        - Daemon / Harness / Tools (Rust)
        - CLI (`flint`)
        - Permissions / Worktree / Undo
        - Terminal / ConPTY
        - Build / Packaging
    validations:
      required: true
  - type: textarea
    id: repro
    attributes:
      label: Reproduction Steps
      description: Minimal steps to reproduce. Never paste real API keys, tokens, or private repository files.
      placeholder: |
        1. Launch flint.exe
        2. ...
    validations:
      required: true
  - type: textarea
    id: env
    attributes:
      label: Environment
      placeholder: |
        - OS: Windows 11 24H2 x64
        - Flint version / commit: v0.1.0-alpha
        - Provider / model (optional):
    validations:
      required: true
