---
paths:
  - "capsule-sdk/**"
---

# capsule-sdk

## Rules

- Clients are generated with Spargen from the committed contract, never Progenitor. Everything that parses or serializes is generated; only orchestration over generated calls is hand-written. Outside `src/net` and the place-name mirror in `places.rs`, no module names an HTTP library.
- The SDK owns network state; local state belongs to `capsule-library` and pure logic to `capsule-core` ([`capsule-core` crate docs](../../capsule-core/src/lib.rs)).
- Clients switch on the `capsule_i18n::error_codes` constants, never bare HTTP statuses; the error-code contract is in [i18n.md](i18n.md).
- `capsule-sdk/bindings-surface.json` is the committed UniFFI surface: regenerate with `mise run gen-bindings`, checked by `gen-bindings --check`.

## Docs

Follow:

- The pages `mise run docs-for -- <changed files>` prints. It reads each page's `governs` list, so nothing here repeats it.

Keep current:

- [SDK reference](../../capsule-docs/src/content/docs/reference/sdk.md) and [Rust SDK reference](../../capsule-docs/src/content/docs/reference/sdk/rust.md) — client, `ffi`, sync or upload surface changes.
- `capsule-sdk/bindings-surface.json` (`mise run gen-bindings`).
