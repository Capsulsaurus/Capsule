---
paths:
  - "capsule-app/**"
---

# capsule-app

## Rules

- `capsule-app` is what the Rust clients do with an open library, without a screen. It names no widget, terminal or argument-parser crate, and says nothing to a person: it returns values and errors, and the client words them.
- One `Session` owns a library that a screen keeps open. A write that a user is told of goes through it, and is reported saved only when it is on disk. The kill tests in `capsule-app/tests/kill.rs` hold this.
- A rule about bytes, signatures or the catalog belongs in `capsule-library`. Add it there and call it from here.

## Docs

Follow:

- The pages `mise run docs-for -- <changed files>` prints. It reads each page's `governs` list, so nothing here repeats it.
