---
title: Performance
description: How speed and memory are measured, when an optimisation may land, and what has been measured so far
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:4c63139607058a286774c6724aa57d9f7176cd6726d1aa0806f3a54d9f843673
governs:
  - xtask/src/bench_apps.rs
  - xtask/src/rehearse_import.rs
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
release builds on the same machine with 31 GB of memory. The machine did little else: the load was between 1 and 8 as each
run began.

| For each photo                           | Median | Fastest to slowest | Processor time | Peak memory of the run |
| ---------------------------------------- | ------ | ------------------ | -------------- | ---------------------- |
| Import with both tiers, one at a time    | 9.7 s  | 9.7 to 9.8 s       | 9.6 s          | 2.3 GB                 |
| Import with the thumbnail, on all cores  | 2.8 s  | 2.6 to 3.1 s       | 4.9 s          | 5.4 GB                 |
| `capsule library previews`, on all cores | 1.0 s  | 1.0 to 1.1 s       | 5.9 s          | 4.8 GB                 |
| The last two together                    | 3.8 s  | 3.6 to 4.2 s       |                |                        |

Those imports made placeholders with Chromahash 0.7, which took about 4 s of one core for each photo and 80 bytes of
memory for each pixel. Chromahash 0.8 averages the photo down first. One frame at a time, already decoded, three runs
each, on the same machine while other builds kept it busy:

| Placeholder of a frame | Median, 0.7 | Median, 0.8 | Memory beside the frame, 0.7 | 0.8          |
| ---------------------- | ----------- | ----------- | ---------------------------- | ------------ |
| 24 megapixels          | 4.3 s       | 0.07 s      | 1.8 GB                       | 1 MB at most |
| 50 megapixels          | 9.0 s       | 0.13 s      | 3.8 GB                       | 1 MB at most |
| 128 megapixels         | not run     | 0.33 s      | not run                      | about 1 MB   |

The import with the thumbnail on all cores, with either. Twelve other noisy JPEGs of 24 megapixels, four rounds with the
two builds taking turns, at a load between 11 and 47 from other builds.

| For each photo | Median | Fastest to slowest | Processor time | Peak memory of the run |
| -------------- | ------ | ------------------ | -------------- | ---------------------- |
| With 0.7       | 2.7 s  | 2.4 to 3.1 s       | 4.9 s          | 5.1 to 6.4 GB          |
| With 0.8       | 0.23 s | 0.15 to 0.32 s     | 0.8 s          | 2.0 to 2.2 GB          |

In three more runs of each, half of the photos had their early thumbnail 1.0 to 1.5 s after the start, against 23 to
27 s, and the first came after 0.8 to 0.9 s, against 4.9 to 7.4 s.

The app build's 3,072 pixel preview, encoded as AVIF in pure Rust from a decoded 24 megapixel frame, on the same machine
under a load of about 30: the thumbnail alone took a median of 43 ms, and both tiers 3.2 s, in five runs each. The
preview is therefore most of what an app import costs, and a phone will be slower. It has not been measured on one.

The Linux app, from the key press to the next photo in its single view. Twenty-four noisy JPEGs of 24 megapixels, gone
through once for each pause, 23 steps each, in a window of 1920 by 1080. A release build on the same machine, at a load
between 1 and 6. A pause is the time between a photo that is shown and the next key press.

| Library, and the pause at each photo | p50    | p95    | Slowest | Peak memory |
| ------------------------------------ | ------ | ------ | ------- | ----------- |
| With previews, 250 ms or 1 s         | 0.1 ms | 0.1 ms | 0.1 ms  | 563 MB      |
| With previews, none                  | 11 ms  | 132 ms | 134 ms  | 688 MB      |
| Without previews, 250 ms or 1 s      | 0.1 ms | 0.1 ms | 0.2 ms  | 913 MB      |
| Without previews, none               | 43 ms  | 302 ms | 312 ms  | 1,076 MB    |

With a pause, the photo was decoded before the key was pressed. The time ends when the picture is handed to GTK: the test
has a display without a graphics card, so what a real screen adds is not measured. The runs share one process, whose
memory grew from run to run because the allocator keeps what was freed, so a later row's peak is above what it would have
alone. The lists of a library of 300,000 generated photos took 22 MB. Memory with that many real photos was not measured.

### A rehearsed import

The short rehearsal of `mise run rehearse-import`, once for each mode: 3,000 generated files of 19 MB, then 24 noisy
JPEGs of 24 megapixels and 2 videos of 512 MB. The release build on the same machine with 31 GB of memory, on btrfs,
while other work ran.

The copying import was killed 8 times and the one that moves its files 17 times. No kill lost a file that the import had
said was done, and the run after them finished. Eight of the 17 found an original in the library whose signed chain was
not yet there, and the next open put each back where it was. All 2,520 dates were right. The dates, albums, stacks, flags
and stars were the same after the index was deleted and rebuilt, and each of the 81 exported files had the bytes of its
source. The originals were compared with the generated files again after each of these steps. The import that moves its
files left the 27 that it must not take whole and where they were, and named each with its reason.

**Every kill is one of the process**, which keeps what the system has cached. They say nothing about a power cut or a
drive that is pulled out. The sandbox has faults for power and disks
([#1556](https://github.com/Capsulsaurus/Capsule/issues/1556)), and no rehearsal has run with them.

| Step                                               | Copy    | Relocate | Peak memory, the higher |
| -------------------------------------------------- | ------- | -------- | ----------------------- |
| Import what the killed runs left                   | 17.13 s | 16.22 s  | 0.27 GiB                |
| Import the same folder again, which adds nothing   | 1.46 s  | 1.03 s   | 0.27 GiB                |
| Open the library, with its files in memory already | 1.03 s  | 1.00 s   | 0.27 GiB                |
| Check the content of every original                | 2.14 s  | 1.98 s   | 0.27 GiB                |
| Rebuild the index                                  | 3.36 s  | 3.46 s   | 0.06 GiB                |
| Import the 24 large photos, by copying in both     | 4.67 s  | 5.67 s   | 2.58 GiB                |
| Import the 2 large videos, by copying in both      | 4.45 s  | 6.60 s   | 0.27 GiB                |

The killed runs left 1,321 files to copy and 1,216 to move, so the first row does not compare the modes.

At those rates 10 TB in 300,000 files take 1.2 days in the run that copied and 1.5 days in the one that relocated, at
0.19 s and 0.24 s a photo and 230 and 155 MiB/s for videos. An earlier run of each took 1.3 and 1.2 days, at 0.22 s and
0.19 s a photo and 201 and 207 MiB/s. **All are estimates** from generated files on this machine's local disk while other
work ran. All come from copying, because the rate is measured without `--relocate`, so they do not compare the modes. A
network share and a spinning disk with ZFS are untested.

An import of 2,000 generated files of 4 KB flushed 18,049 times when it moved them, which is 9 for each file, and 12,049
times when it copied them, which is 6. That is 2.7 million flushes for 300,000 files that are moved. If a spinning disk
takes 8 to 15 ms for each, they alone take 6 to 11 hours, which is an estimate and not a run.

How the memory of an import grows with its files is not measured. At 3,000 files or fewer the 0.27 GiB in the table is
the same for every command that opens the library, so it hides what the files take.

**The numbers for 300,000 files are not taken yet**, and those above do not stand for them: an open and its memory grow
with the library.

## Validation

`capsule-library/src/lifecycle/search/tests/scale.rs` prints the search and location numbers. It is run by hand, because
a machine under load is no judge. The import numbers come from `capsule import --stage-log`.
`capsule-core/src/media/tests.rs::measures_an_avif_preview` prints the tiers', and
`capsule-desktop/tests/pace.rs` the Linux app's.

`mise run rehearse-import` rehearses a large import with the release build of the command line. It generates 3,000 files
of mixed kinds, or 300,000 with `-- --full`. It imports them, kills the process at eight points or more and starts it
again after each, checks the content, flags and rates photos, deletes the index and rebuilds it, and exports the picks.
It hashes the files itself, so that the library is not asked whether it is whole. Last it measures the rate on photos of
24 megapixels and large videos. It fails on a missed target of
[#1907](https://github.com/Capsulsaurus/Capsule/issues/1907): 8 GiB of memory, 60 s to open, and 7 days for 10 TB.
`-- --dir` puts it on another disk.

It does this twice, for an import that copies and for `--relocate`; `-- --mode` chooses one. It cuts the move of eight chosen files
between the rename of the original and that of its chain, and fails if no kill found that state on the disk. A moved file
must be whole in one of its two places after each kill, and at the end be the same file on the disk and not a copy. Files that must
stay, such as `.DS_Store`, one that ends in `.tmp` and another Capsule library, have to stay whole, and the report of the
moving import has to name each. `xtask/src/rehearse_import/check/tests.rs` tests that it finds a lost, changed or doubled
file, and `xtask/src/rehearse_import/strays/tests.rs` that it finds one the report does not name.

`xtask/src/bench_apps.rs` compares an app with a committed baseline and refuses a result from another profile. Nothing
enforces :rule[M8] today.

## Gaps

- An import of 300,000 files is not measured: [#2023](https://github.com/Capsulsaurus/Capsule/issues/2023).
- No baseline is recorded: [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
- Search and location miss budgets at a million assets: [#1819](https://github.com/Capsulsaurus/Capsule/issues/1819).
- The Apple app still contains a telemetry uploader, against :rule[M5]:
  [#1392](https://github.com/Capsulsaurus/Capsule/issues/1392).
