# ADR-0038 — The metadata schemas in the docs are generated from the Rust types

- **Status:** accepted (amended 2026-12-22)
- **Date:** 2026-12-01
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Developer Documentation § Rules](../capsule-docs/src/content/docs/design/developer-docs.md#rules)
- **Issues:** —

## Context

`design/metadata.md` wrote the sidecar's shapes by hand and `SidecarV1` declared each field four
times. They had drifted: the page named `caption_lww`, `rating_lww` and a top-level
`superseded_captions` that no sidecar has ever carried, and drew unimplemented keys as live ones.

## Decision

The Rust types own every shape. One macro table expands to the sidecar's struct, encoder, decoder
and description; nested types are described by `schemars` from their own serde attributes and doc
comments, behind a feature no shipped build enables. `xtask` writes the description with the hash
of every source file, and the docs build refuses to publish when a hash or a rendered table does
not match. Where the page and the code disagreed, the code won, because its bytes are the signed
ones.

## Consequences

- Any edit to a schema source, even to a function body, needs `mise run metadata-schema`.
- A planned shape is Rust that only the description compiles, until it is implemented.
- `schemars`' `preserve_order` stays off: it would reorder every committed JSON artifact in the
  workspace. Declaration order is read from serde instead.

Roads not taken:

- **A spec-first IDL (CDDL) with generated Rust.** A second language to learn and a code generator
  to own, for a format one implementation writes.
- **Rendering at build time with no committed tables.** GitHub, `llms.txt`, the link checks and the
  audit digest would no longer see the text.

## Amendment (2026-12-22)

The tables are no longer committed in `design/metadata.md`. They are the generated page
`/reference/metadata/`, rendered at build time from the committed description, so the design page
holds only rules and nobody takes its tables for the source. Search, `llms.txt` and the link checks
read the generated page. GitHub shows the description and the Rust types instead.
