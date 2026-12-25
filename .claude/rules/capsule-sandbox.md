---
paths:
  - "capsule-sandbox/**"
  - "mise-tasks/sandbox"
---

# capsule-sandbox

## Rules

- It depends on no other crate of this workspace, dev-dependencies included, and not on `ml-dsa`: the oracle judges them (`mise run architecture-check`).
- A fault is injected from outside the binaries under test. Never add a hook to them.
- A pass condition is never loosened to get a pass. What a scenario finds is an issue, and what it cannot check is `unchecked`.
- A new verb or flag is documented by its doc comment alone: `context` is made from it. Give a new verb its example in `src/cli/context.rs`.
- A new oracle check gets a planted defect in `Plant::ALL`.
- What podman is given in `mise-tasks/sandbox` is as narrow as it can be, and each relaxation has its reason on the Sandbox page.

## Docs

Follow:

- [Sandbox](../../capsule-docs/src/content/docs/development/sandbox.md) — the contract.
- [The Cycle](../../capsule-docs/src/content/docs/development/cycle.md) — how rounds are run and what decides them.
