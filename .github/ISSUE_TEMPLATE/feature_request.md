name: Feature Request
description: Propose a capability, platform adapter, or UX enhancement
title: "[Feature]: "
labels: ["enhancement"]
body:
  - type: textarea
    id: problem
    attributes:
      label: Problem or Use Case
      description: What workflow or pain point does this solve?
    validations:
      required: true
  - type: textarea
    id: proposal
    attributes:
      label: Proposed Design
      description: Describe the expected UX, CLI/protocol behavior, and any permission/security implications.
    validations:
      required: true
  - type: checkboxes
    id: checklist
    attributes:
      label: Contract Alignment
      options:
        - label: Respects local-first architecture and backend permission enforcement (see docs/ARCHITECTURE.md & SECURITY.md)
        - label: I am interested in helping implement a PR for this
