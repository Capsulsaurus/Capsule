---
paths:
  - "capsule-core/**"
---

# capsule-core

## Rules

- `capsule-core` is stateless: pure functions over values, with time, randomness and storage injected through traits. Local state (SQLite, files, the `Workspace`, hardware signers) lives in `capsule-library`; network state in `capsule-sdk`. A new exception needs a bullet with a one-line reason in the [crate docs](../../capsule-core/src/lib.rs).
- Media decoding and metadata extraction come from Rawshift (`rawshift-image` at the revision of its git `master` the root `Cargo.toml` pins, never the submodule; keep bumping that pin, and return to crates.io once Rawshift is stable) through `capsule-core::media`. Rawshift does not encode: derivatives and renditions call the gamut crates directly, at the commit Rawshift decodes with, except AVIF's encoder, whose older release is explained at its pin. Codecs in `default` are pure Rust; native code enters only through the opt-in `media-linked-codecs`, `media-avif-decode` and `media-heic-decode` features. Do not reimplement anything Rawshift does or aims to do (format sniffing, EXIF, resizing, video, hardware acceleration); fix it upstream. A format with no codec in the build is a typed `MediaError::UnsupportedFormat` for derivatives, never a silent gap, and never a reason to refuse storing the original. No HEVC decoder is linked (libheif and libde265 are LGPL-3.0): `media-heic-decode` opens the system's, for the CLI and the Linux app alone, in a process of its own (`capsule_library::decoder`). Contract: [Thumbnails](../../capsule-docs/src/content/docs/design/thumbnails.md).
- LQIP is Chromahash, imported directly and implemented once in `capsule-core::lqip`. ThumbHash is retired; neither the crate nor the npm package may return.
- The sidecar's shapes are declared once, in `sidecar_fields!` and the types it names; a designed but unbuilt key lives in `sidecar/planned.rs`. A doc comment's first paragraph is published at `/reference/metadata/`, and the rules it obeys are in [Metadata](../../capsule-docs/src/content/docs/design/metadata.md), so write it as the contract. After editing one, run `mise run metadata-schema` and commit what it changes.

## Docs

Follow:

- The pages `mise run docs-for -- <changed files>` prints. It reads each page's `governs` list, so nothing here repeats it.
- The [crate docs](../../capsule-core/src/lib.rs) — what stateless means here.

Keep current:

- [Cryptographic primitives](../../capsule-docs/src/content/docs/design/cryptography/primitives.md) — every change to `crypto/primitives.rs`, `hash`, `kdf`, `pwkdf` or `rng`.
- The [crate docs](../../capsule-core/src/lib.rs) — any new stateful exception.
