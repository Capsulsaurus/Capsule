---
title: Performance
description: How speed and memory are measured, when an optimisation may land, and why there are no numbers here yet
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:4c63139607058a286774c6724aa57d9f7176cd6726d1aa0806f3a54d9f843673
governs:
  - xtask/src/bench_apps.rs
  - capsule-library/src/import/progress.rs
  - capsule-sdk/src/events.rs
---

Performance work invites claims that nobody can check. This page fixes what is measured and what a change has to show. It
holds no targets: **nothing has been measured**, and no document may quote a figure until a recorded run stands behind it.

## Design

The measure that matters to a person is the time from starting an import to seeing the photos, and then to knowing that
they are safe. It is taken per asset, from the moment the importer admits it.

```mermaid title="The measured chain, per asset"
flowchart LR
  t0[Admitted]:::client --> thumb[First local thumbnail]:::accent
  t0 --> sealed[Sealed and signed]:::client
  sealed --> custody[Server custody verified]:::server
  custody --> remote[Seen on a second device]:::server
```

Rust times the stages. The app times decoding, frames and memory, which Rust cannot see in its host process. Metrics stay
on the device: a page in each client shows them, and nothing uploads them.

## Rules

:::rules[Measurement]{complete}

M1. An optimisation that adds code, a dependency or a setting lands with a measured comparison: the same build with and
without it, on one profile, interleaved, with median, p95 and spread, and a gain above the noise.

M2. Results are p50 and p95 per source format. A mean hides the slow tail that a person notices.

M3. Stage times come from an injected monotonic clock, so tests replay them.

M4. A result names its harness, build, hardware profile and library size. Results from different profiles are not
compared.

M5 (planned #1392). No client uploads a metric, and none carries an analytics or crash-reporting service.

M6. The system allocator stays until a profile and a soak show another one winning. An arena or pool needs a hot path
named by a profile.

M7 (planned #1485). Import and transfer emit a timed event per stage, with no plaintext in it and no cost when nobody
listens.

M8. The server hashes passwords and stored bytes on the blocking pool, not on an async worker. What a single request carries whole, a manifest or a metadata blob, is bounded in size and hashed in place.

:::

## Validation

`xtask/src/bench_apps.rs` compares an app with a committed baseline and refuses a result from another profile. Nothing
enforces :rule[M8] today.

## Gaps

- No baseline is recorded: [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
- No workspace crate has a benchmark, and the scale benchmark does not exist:
  [#1465](https://github.com/Capsulsaurus/Capsule/issues/1465).
- The local thumbnail waits for the whole commit: [#1486](https://github.com/Capsulsaurus/Capsule/issues/1486).
- The Apple app still contains a telemetry uploader, against :rule[M5]:
  [#1392](https://github.com/Capsulsaurus/Capsule/issues/1392).
