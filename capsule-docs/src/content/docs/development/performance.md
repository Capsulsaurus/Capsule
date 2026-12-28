---
title: Performance
description: How speed and memory are measured, when an optimisation may land, and what has been measured so far
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:4c63139607058a286774c6724aa57d9f7176cd6726d1aa0806f3a54d9f843673
governs:
  - xtask/src/bench_apps.rs
  - capsule-library/src/import/progress.rs
  - capsule-library/src/lifecycle/search/tests/scale.rs
  - capsule-sdk/src/events.rs
---

Performance work invites claims that nobody can check. This page fixes what is measured and what a change has to show. It
holds no targets. No document may quote a figure until a recorded run stands behind it, and a target is never moved to
fit a measurement.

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

M7. Import and transfer emit a timed event per stage, with no file name or content in it and no cost when nobody
listens. An import's times are taken where the stage happens, a transfer's when the event is received.

M8. The server hashes passwords and stored bytes on the blocking pool, not on an async worker. What a single request carries whole, a manifest or a metadata blob, is bounded in size and hashed in place.

:::

## Measured

Search and location at 100,000 and 1,000,000 assets stand beside their targets in [](/design/search/#budgets) and
[](/design/places/#budgets).

The early thumbnail of an import, against waiting for the asset. Ten JPEGs of 24 megapixels, six runs each way,
interleaved, with the command line's release build on a Ryzen 9 7900X. Other builds kept the load at 26 to 28, so the
absolute times are far above an idle machine's.

| From the start of an asset      | p50       | p95       | Samples |
| ------------------------------- | --------- | --------- | ------- |
| To its early thumbnail          | 1,225 ms  | 1,767 ms  | 60      |
| To the asset sealed and written | 24,051 ms | 33,009 ms | 60      |

Making it costs nothing that shows: a run took a median of 24.9 s per file with it and 24.1 s without, inside the
spread. No other source format was measured. A 24 megapixel PNG gets no thumbnail at all
([#1818](https://github.com/Capsulsaurus/Capsule/issues/1818)).

The two still tiers of one photo in the command line's build, JXL and AVIF together, against a preview kept at the
source's resolution, which earlier builds made. One noisy JPEG of 24 megapixels, already decoded, twenty rounds with the
three taking turns, in one release build on the same machine under a load between 9 and 22.

| Encoded                              | p50    | p95    | Fastest to slowest | Bytes   |
| ------------------------------------ | ------ | ------ | ------------------ | ------- |
| Thumbnail, 256 px                    | 48 ms  | 81 ms  | 46 to 153 ms       | 2,060   |
| Preview, 3,072 px                    | 4.1 s  | 5.7 s  | 3.9 to 6.0 s       | 57,750  |
| Preview at the source's 6,000 pixels | 16.9 s | 26.0 s | 15.4 to 26.4 s     | 222,120 |

The 24 s above were measured with previews of the source's size.

An import on all cores that leaves the preview for later, against the build before it, which made both tiers of one photo
after the other. Twelve noisy JPEGs of 24 megapixels, four rounds with the two builds taking turns, the command line's
release builds on the same machine with 31 GB of memory. Other builds and tests kept the load between 18 and 196, so
only the comparison holds, and an idle machine has not been measured.

| For each photo                           | Median | Fastest to slowest | Processor time | Peak memory of the run |
| ---------------------------------------- | ------ | ------------------ | -------------- | ---------------------- |
| Import with both tiers, one at a time    | 13.9 s | 12.4 to 22.0 s     | 12.9 s         | 2.2 GB                 |
| Import with the thumbnail, on all cores  | 3.2 s  | 2.4 to 3.4 s       | 5.6 s          | 6.0 GB                 |
| `capsule library previews`, on all cores | 1.4 s  | 1.1 to 1.7 s       | 7.1 s          | 4.4 GB                 |
| The last two together                    | 4.6 s  | 3.7 to 4.8 s       |                |                        |

Half of the photos had their early thumbnail 25 s after the start, against 77 s before. The first one came after 5.5 s,
against 0.8 s, because it now waits for its placeholder. By the stage log of a run at a load of 7, a photo's placeholder
takes about 4 s of one core, and its decoding 0.4 s.

The app build's 3,072 pixel preview, encoded as AVIF in pure Rust from a decoded 24 megapixel frame, on the same machine
under a load of about 30: the thumbnail alone took a median of 43 ms, and both tiers 3.2 s, in five runs each. The
preview is therefore most of what an app import costs, and a phone will be slower. It has not been measured on one.

## Validation

`capsule-library/src/lifecycle/search/tests/scale.rs` prints the search and location numbers. It is run by hand, because
a machine under load is no judge. The import numbers come from `capsule import --stage-log`.
`capsule-core/src/media/tests.rs::measures_an_avif_preview` prints the tiers'.

`xtask/src/bench_apps.rs` compares an app with a committed baseline and refuses a result from another profile. Nothing
enforces :rule[M8] today.

## Gaps

- The placeholder is most of an import's time and memory, and holds the import below the cores it could use:
  [#1972](https://github.com/Capsulsaurus/Capsule/issues/1972).
- No baseline is recorded: [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
- Search and location miss budgets at a million assets: [#1819](https://github.com/Capsulsaurus/Capsule/issues/1819).
- The Apple app still contains a telemetry uploader, against :rule[M5]:
  [#1392](https://github.com/Capsulsaurus/Capsule/issues/1392).
