# ADR-0003 — LQIP is Chromahash, imported directly, and ThumbHash is retired

- **Status:** accepted (amended 2026-12-29)
- **Date:** 2026-08-31
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Thumbnails — LQIP](../capsule-docs/src/content/docs/design/thumbnails.md#lqip)
- **Slices:** S-B14

## Context

The low-quality image placeholder had two implementations and no single owner. ThumbHash
stood in while Chromahash was unreleased: the `thumbhash` Rust crate sat behind
`capsule-core`'s `media` feature, and the npm `thumbhash` package decoded in
`capsule-web`'s `lazy-image.tsx`. `AGENTS.md` gated Chromahash to "after its v1 release",
and `xtask`'s architecture check forbade the crate outright.

Carrying two encodings for one signed field caused exactly the drift a hedge causes: the
docs said "chromahash/ThumbHash" in places, and the schema said something else again.

## Decision

Capsule imports **Chromahash 0.7.1** directly, never through Rawshift, and ThumbHash is
retired rather than excepted. Encode and decode live in `capsule-core::lqip`, a dedicated
module deliberately outside the retiring `capsule-core::media` stack, so one implementation
serves all three places a placeholder is produced or consumed: the import pipeline, the
native apps through the uniffi FFI, and the browser through `capsule-wasm`.

The `AGENTS.md` gate that read "after its v1 release" is **amended to 0.7.1** — the release
the project accepts as ready. A check that forbids an approved dependency has stopped
describing a decision and started blocking one, so `xtask`'s architecture check stopped
listing `chromahash` at the same time.

## Consequences

- The sidecar `lqip` format version stays `1` and `sidecar_schema` does not move. That is
  legitimate only because the migration is **total**: no persisted sidecar carries a
  ThumbHash payload, no fixture or known-answer vector pins one, and the schema always
  named the field `Lqip.chromahash` with format version 1 declared as the *chromahash*
  version. ThumbHash bytes were standing in for an unreleased dependency; they were never
  the declared encoding.
- The migration must stay total. ThumbHash payloads are shorter than 32 bytes and overlap
  the lower Chromahash tiers in length, so byte length alone cannot discriminate a stale
  one. If such a sidecar ever existed, the fix is a *new* format version, never a
  redefinition of this one.
- `thumbhash` stays in `xtask`'s retired-dependency list so it cannot return, on either
  side: the Rust crate and the npm package both go.
- The browser has no JavaScript placeholder codec and will not grow one. When it has a
  decrypted `lqip` to render, it decodes through `capsule-wasm` over the same
  `capsule-core::lqip` code.

## Amendment (2026-12-29)

Capsule moves from Chromahash 0.7.2 to **0.8.0-rc1**, and the sidecar `lqip` format version from
`1` to `2`. The record above keeps its version numbers as they were taken.

- **Why.** 0.7.2 kept ten `f64` channels of the whole frame, about 80 bytes for each pixel, which
  is 1.9 GB for a photo of 24 megapixels and most of an import's time. 0.8 averages the picture
  down to the 32 pixels a placeholder can show, row by row, before it does anything else, so its
  memory does not grow with the photo.
- **Why a new version.** The bytes differ for the same frame, and 0.8 refuses a 0.7 hash of the
  default tier. A placeholder of version `1` now shows as its `dominant_color`. Linking 0.7 as well,
  only to decode them, was refused: nothing is released, and no library with real photos exists.
- **Why a candidate.** Chromahash promises permanent decoding from 0.8.0 on, not for its
  candidates, so the requirement is exact and no update can move it unseen. If the bytes or their
  pixels change before 0.8.0, the release is format version `3` here and version `2` falls back in
  its turn. If they do not, 0.8.0 is a change of the pin alone.

## Considered and rejected

- **Averaging the photo down before Chromahash 0.7** — bounds the memory as well, but makes
  Capsule's own resize part of a signed format, and the bytes change all the same.
- **Feeding 0.7 by rows** — keeps the bytes, but it has no such interface.

- **ThumbHash on its merits** — smaller wire size, worse colour fidelity for the wide-gamut
  and HDR sources Capsule expects.
- **BlurHash** — older, blurrier, less colour-accurate. Never adopted.
- **Keeping both behind a feature flag** — the hedge that caused the doc drift above.
