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

Those builds made AVIF and JXL. Each tier is now one JPEG (:adr[0059]). The same import with it, against a trial build
that made the preview during the import as well, as an import now does. Twelve copies each of three photographs, of 21 to 30 megapixels, three
rounds with the two taking turns, the command line's release build on the same machine at a load of 12 to 26.

| For all 36 photos                   | Median | Fastest to slowest | Processor time | Peak memory of the run |
| ----------------------------------- | ------ | ------------------ | -------------- | ---------------------- |
| Import with the thumbnail           | 5.2 s  | 5.0 to 8.0 s       | 19.8 s         | 1.9 to 2.3 GB          |
| `capsule library previews` after it | 14.3 s | 14.2 to 17.2 s     | 23.4 s         | 2.1 to 2.6 GB          |
| Import with both tiers              | 6.4 s  | 5.9 to 6.6 s       | 33.3 s         | 2.7 to 2.9 GB          |

One tier of a noisy JPEG of 24 megapixels as such a JPEG, already decoded, reduced and encoded on one core, twenty rounds
under a load of about 30: a median of 36 ms for the thumbnail and 307 ms for the preview. Converting a photo in a wider
colour space (:rule[design/thumbnails#F6]) adds 0.2 ms to the thumbnail and 20 ms to the preview.

RAW photos, 24 copies of one file at a time, on 24 cores at a load of 13 to 20, the same machine. The first two are files
of a Sony RX100 III and a Fujifilm X-T3. No camera file of more than 26 megapixels was at hand, so the last two are
uncompressed DNG files with a made-up mosaic, which spare the decoder the unpacking and have small previews. One run
with thumbnails only, and two with both tiers.

| 24 RAW photos of                     | Thumbnails only | Processor time | Both tiers     | Processor time | Peak memory, both tiers |
| ------------------------------------ | --------------- | -------------- | -------------- | -------------- | ----------------------- |
| 20 megapixels, Sony ARW              | 10.7 s          | 23.7 s         | 5.4 to 5.7 s   | 30.9 to 32.4 s | 3.3 GB                  |
| 26 megapixels, X-Trans, Fujifilm RAF | 9.6 s           | 73.3 s         | 10.5 to 11.6 s | 84.4 to 90.1 s | 3.3 GB                  |
| 24 megapixels, synthetic DNG         | 9.0 s           | 43.8 s         | 8.7 to 8.9 s   | 49.5 to 50.2 s | 3.5 to 4.0 GB           |
| 45 megapixels, synthetic DNG         | 19.7 s          | 83.0 s         | 20.1 to 22.3 s | 91.2 to 92.6 s | 5.7 to 6.1 GB           |

The 10.7 s was one slow run, not a cost of thumbnails. The preview adds 0.3 to 0.7 s of one core to a RAW photo, and
nothing measurable to the peak. At 45 megapixels the peak is above the allowance of 4 GiB
(:rule[design/import/pipeline#E8]), with the preview and without it (6.4 GB). One such photo alone took 0.7 GB.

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

An import with both tiers whose allowance is half of the available memory (:rule[design/import/pipeline#E8]), against the
fixed 4 GiB before it. The photos have 50 megapixels and were made by a program: 240 JPEGs of 14 MB, and 48 HEICs of 22 MB
that FFmpeg decoded. Release builds, two runs each with the two builds taking turns (one each for the copy), on the same
machine at a load of 3 to 10. It had 25 GB available, so the new allowance was about 12 GB. The files were in the page cache
and the disk was that of a virtual machine, so a slow disk is not measured. The memory is that of all processes, and what they share counts more
than once.

| 50 megapixels      | Photos a second, 4 GiB | Half of the memory | Cores in use | Peak memory         |
| ------------------ | ---------------------- | ------------------ | ------------ | ------------------- |
| JPEG, `--relocate` | 4.5                    | 8.0 to 8.3         | 5.5 to 14.8  | 3.8 GB, now 12.5 GB |
| JPEG, copied       | 4.3                    | 7.5                | 5.4 to 13.4  | 5.6 GB, now 11.9 GB |
| HEIC, `--relocate` | 1.4                    | 2.6 to 2.7         | 4.5 to 12.8  | 5.6 GB, now 14.4 GB |

The HEICs that nothing decoded went in at 13 photos and 280 MB a second, which is about what the one thread that seals and
writes can do on this disk.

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

Large stills, in release builds on the same machine with 31 GB of memory, on btrfs. The peak is the kernel's, the higher
of two runs. An import held such a file two or three times, and now holds it once, and of a JPEG no more than 16 MiB after
its picture. Opening the library takes 278 MiB before that. A run that copies is counted from after it, and one that
relocates with it.

| Imported                                   | Copy, before | Copy, now | Relocate, before | Relocate, now |
| ------------------------------------------ | ------------ | --------- | ---------------- | ------------- |
| JPEG of 12 megapixels with 944 MB after it | 1,846 MiB    | 169 MiB   | 1,846 MiB        | 277 MiB       |
| Four of them in one run                    | 5,482 MiB    | 526 MiB   | 5,468 MiB        | 568 MiB       |
| TIFF of 34 megapixels, 16 bits, 203 MB     | 610 MiB      | 546 MiB   | 610 MiB          | 545 MiB       |
| JPEG of 125 megapixels, 66 MB              | 1,284 MiB    | 1,284 MiB | 1,285 MiB        | 1,285 MiB     |

What is left of the TIFF and of the last JPEG is mostly pixels being decoded.

Generated photos of 200 megapixels (16,320 by 12,240), as phones write them, on the same machine at a load of 20 to 35.
Before, a JPEG went through a frame of 16 bits a sample, and photos of this size were refused. For these numbers the
limit alone was lifted. One photo on one core, release builds without link-time optimization:

| Decoded alone            | Time, before | Time, now | Peak, before | Peak, now |
| ------------------------ | ------------ | --------- | ------------ | --------- |
| JPEG, baseline, 53 MB    | 5.2 s        | 3.6 s     | 2.0 GB       | 1.4 GB    |
| The same, stored turned  | 7.4 s        | 4.2 s     | 2.4 GB       | 1.4 GB    |
| JPEG, progressive, 39 MB | 9.1 s        | 4.5 s     | 2.0 GB       | 1.4 GB    |
| HEIC, 768 tiles          | not run      | 17.3 s    | not run      | 3.2 GB    |

FFmpeg read the HEIC, which has flat tiles, and the 3.2 GB are the process that ran it. Eight such JPEGs imported in one
run took 40 s and 2.4 GB with both tiers. `capsule library previews` made their previews in 49 s with 1.9 GB.

### Opening a library

An open that lists each month's folder once, against the build before it, which listed it again for each photo. Libraries
of generated files of a few kB, opened with `capsule album default`. The release builds on the same machine, on btrfs,
with the files in memory already.

| Photos | Listed for each photo  | Listed once            | Runs of each | Load     |
| ------ | ---------------------- | ---------------------- | ------------ | -------- |
| 3,000  | 1.53 s, 1.48 to 1.65 s | 0.98 s, 0.96 to 1.02 s | 7            | 20 to 34 |
| 5,531  | 3.07 s, 2.96 to 3.72 s | 1.54 s, 1.51 to 1.57 s | 7            | 19 to 22 |
| 9,985  | 6.39 s, 6.26 to 6.41 s | 1.88 s, 1.81 to 1.98 s | 3            | 5 to 16  |
| 49,996 | 118.9 s in one run     | 7.81 s, 7.78 to 7.85 s | 3            | 4 to 25  |

Each is the median, and the fastest to the slowest. The builds took turns, except at 49,996, where the build before ran
once and at a higher load. An open runs on one core. These times hold
only while the files are in memory. A library of 249,993 photos opened in 175, 277 and 384 s, with 69 to 99 s of processor
time, so most of it was waiting, probably for the disk. A spinning disk or a network may take longer, and that is not
measured.

### Opening a library from a slow disk

An open that keeps a copy of the records (:rule[design/filesystem/client#L23]), against the build before it, which read
the files of each photo at every open. 49,996 generated photos, most with one record in their chain, opened with
`capsule album default` in release builds. The machine is virtual, with 4 processors and 3 GB of memory, and ZFS on one
disk that is held to 150 requests a second, reads and writes together.

| Open                                    | Time           | Reads               | Runs |
| --------------------------------------- | -------------- | ------------------- | ---- |
| Before, nothing in memory               | 1,257 s        | 166,028             | 1    |
| Before, again at once                   | 422 s          | 60,369              | 1    |
| Now, no copy yet, nothing in memory     | 872 and 889 s  | 120,245 and 120,531 | 2    |
| Now, with the copy, nothing in memory   | 54.1 to 55.1 s | 7,371 to 7,518      | 3    |
| Now, with the copy, the files in memory | 5.9 to 9.2 s   | 0                   | 14   |

For the opens with nothing in memory the pool was exported and imported again. The limit counts requests and knows no
seeks, so it stands in for a hard disk and is not one. A real one was not measured. Other work ran on the host. Its
load was about 90 on 24 threads for twelve of the last fourteen runs, which took 7.4 s and more, and was not recorded for
the others. The runs of now are of two builds, before and after other changes were merged, which took as long as each other. The copy takes 11.9 kB for each photo, 597 MB here, and more where photos were edited. The peak
of the memory was the same within 4 MiB before and now, with the copy and without, in one or two runs of each on a disk
without the limit.

### Memory of an open library

An open library holds the records of all its photos. The first build kept the spare room that reading a list or a text
leaves in it. The second keeps what is needed, and the third also leaves the sealed metadata in its files
([](/design/filesystem/client/#desktop-library-layout)). The libraries and the machine are those above, at a load of 6 to 43, with three
opens of each or more, taking turns. The passphrase takes 256 MiB for a moment, which hides most of what 9,985 photos
take.

| Peak memory            | With spare room | Without   | Sealed metadata left in its files |
| ---------------------- | --------------- | --------- | --------------------------------- |
| Open 9,985 photos      | 352 MiB         | 276 MiB   | 276 MiB                           |
| Open 49,996 photos     | 1,619 MiB       | 1,166 MiB | 976 MiB                           |
| For each of the 49,996 | 34 kB           | 24 kB     | 20 kB                             |

An open took no more processor time with either. At the last row, an open of 300,000 photos would take 5.7 GiB, where it
was 9.5 GiB. That is an estimate and not a run.

An import of 12,000 generated files held 22.2 kB more for each photo between the 4,000th and the 10,000th with the first
build, 18.6 kB with the second and 14.6 kB with the third. The second and the third, importing 2,000 files at the same time as each other, took the same time in three rounds.

### The start of an import

The time from the command to the first photo in the library, for 40,000 generated files that all have the same size, which
may all be copies of each other until they are read. The build before went through all of them again for each file. Three
runs of each, taking turns, with the release builds on the same machine at a load of 6 to 16.

| Going through files of one size | Median | Fastest to slowest |
| ------------------------------- | ------ | ------------------ |
| Again for each file             | 113 s  | 110 to 129 s       |
| Once                            | 2.7 s  | 2.4 to 2.7 s       |

### A dry run

A dry run that reads its files on all cores and each photo whole once (:rule[design/import/pipeline#P7]), against the
build before it, which read one file after the other, and each photo again for its date. Generated JPEGs of 20 MB, half
of them with EXIF and half without, whose picture is noise. The command line's release builds, taking turns, with 24
threads of the same processor in a virtual machine with 16 GB of memory. Its disk is virtual, on an NVMe SSD, with XFS.
The times are of the whole command, with the opening of the library.

| Photos, and builds                 | Median | Fastest to slowest | Cores in use | Read from the disk | Peak memory |
| ---------------------------------- | ------ | ------------------ | ------------ | ------------------ | ----------- |
| 200, not in memory, before         | 9.1 s  | 7.6 to 22.0 s      | 0.9          | 4.0 to 8.5 GB      | 59 MiB      |
| 200, not in memory, now            | 1.3 s  | 1.3 to 2.1 s       | 4.9          | 4.0 to 4.4 GB      | 721 MiB     |
| 50 with EXIF, in memory, before    | 1.24 s | 1.21 to 1.25 s     | 1.0          | 0                  | 59 MiB      |
| 50 with EXIF, in memory, now       | 0.12 s | 0.12 to 0.13 s     | 9.6          | 0                  | 492 MiB     |
| 50 without EXIF, in memory, before | 2.70 s | 2.18 to 2.92 s     | 0.9          | 0                  | 59 MiB      |
| 50 without EXIF, in memory, now    | 0.37 s | 0.21 to 7.34 s     | 4.4          | 0                  | 530 MiB     |

Six runs each of the 200 and seven of the others. Other work kept the load at 24 to 39 for the 200, and it rose to 26
during the last two rows, so the slowest times are those of a busy machine. The 200 photos have 4.0 GB. The build before
asked for more than that and found part of it still in memory. The new peak is the photos that are held while they are
read, within the allowance of an import.

**A hard disk was not measured.** Reads side by side can be slower there than one after the other. HEIC, RAW and video
were not timed either. A test counts what is read of each.

### A rehearsed import

The short rehearsal of `mise run rehearse-import`, once for each mode: 3,011 generated files of 19 MB, then 24 noisy
JPEGs of 24 megapixels and 2 videos of 512 MB. The release build on the same machine with 31 GB of memory, on btrfs, at
a load of about 16 to 20 from other work.

The copying import was killed 8 times and the one that moves its files 20 times. No kill lost a file that the import had
said was done, and the run after them finished. Eleven of the 20 found an original in the library whose signed chain was
not yet there, three of them with a name such as `readings.cbor`, `notes.tmp` and `README`, and the next open put each
back where it was. All 2,531 dates were right. The dates, albums, stacks, flags and stars were the same after the index
was deleted and rebuilt, and each of the 92 exported files had the bytes of its source. After each of these steps the
originals were compared with the generated files again, in their bytes, their recorded names and the endings they have in
the library. The import that moves its files left the 24 that it must not take whole and where they were, and named each
with its reason.

**Every kill is one of the process**, which keeps what the system has cached, so the rehearsal says nothing about a power
cut or a drive that is pulled out. Power cuts were tried apart from it, in a virtual machine with the library on ext4. No
original was lost in 526 cuts of an import that moves its files, 453 second cuts while the next open recovered, 40 cuts
of a copying import and 168 while a library was made. The sources had 524 and
684 files. Of the first two, 366 and 240 were on an earlier build, and the later ones on that of commit `5a7d5a334`, which
master has gone past since. Most were replayed from the recorded log of the disk, and in a part
of them the import was run on to its end. The tests that repeat this lost no original either, on commit `4c2c56600`
with 96 files, also on ext4 in a virtual machine: 20 cuts of an import that moves its files, 6 of a copying one, and one
second cut that fell inside a recovery. ZFS, a disk that says a flush is done when it is not, and a large library are
not covered: [#2045](https://github.com/Capsulsaurus/Capsule/issues/2045). A thumbnail can still be cut short:
[#2042](https://github.com/Capsulsaurus/Capsule/issues/2042).

| Step                                               | Copy    | Relocate | Peak memory, the higher |
| -------------------------------------------------- | ------- | -------- | ----------------------- |
| Import what the killed runs left                   | 24.40 s | 47.22 s  | 0.27 GiB                |
| Import the same folder again, which adds nothing   | 2.60 s  | 1.43 s   | 0.27 GiB                |
| Open the library, with its files in memory already | 2.12 s  | 1.41 s   | 0.27 GiB                |
| Check the content of every original                | 2.83 s  | 2.51 s   | 0.27 GiB                |
| Rebuild the index                                  | 7.82 s  | 17.64 s  | 0.06 GiB                |
| Import the 24 large photos, by copying in both     | 7.48 s  | 4.02 s   | 2.46 GiB                |
| Import the 2 large videos, by copying in both      | 5.89 s  | 5.76 s   | 0.27 GiB                |

The killed runs left 1,332 files to copy and 699 to move, so the first row does not compare the modes. Before the
library's version 3 and at a lower load, 1,321 files were copied in 17.13 s and 1,216 moved in 16.22 s. A later run at a load of about 8
moved 699 files in 10.63 s and rebuilt the index in 4.50 s, so the slow times above are mostly those of a busy machine.

At those rates 10 TB in 300,000 files take 1.7 days in the run that copied and 1.2 days in the one that relocated, at
0.31 s and 0.17 s a photo and 174 and 178 MiB/s for videos. Earlier runs took 1.2 to 1.6 days. **All are estimates** from generated files on this machine's local disk while other
work ran. All come from copying, because the rate is measured without `--relocate`, so they do not compare the modes. A
network share and a spinning disk with ZFS are untested.

An import of 2,000 generated files of 4 KB flushed 18,049 times when it moved them, which is 9 for each file, and 12,049
times when it copied them, which is 6. That is 2.7 million flushes for 300,000 files that are moved. If a spinning disk
takes 8 to 15 ms for each, they alone take 6 to 11 hours, which is an estimate and not a run.

At 3,000 files or fewer the 0.27 GiB in the table is the same for every command that opens the library, so it hides what
the files take. That is under [](#memory-of-an-open-library).

**The numbers for 300,000 files are not taken yet**, and those above do not stand for them: an open and its memory grow
with the library.

## Validation

`capsule-library/src/lifecycle/search/tests/scale.rs` prints the search and location numbers. It is run by hand, because
a machine under load is no judge. The import numbers come from `capsule import --stage-log`.
`capsule-core/src/media/tests.rs::measures_a_preview` prints the tiers', and
`capsule-desktop/tests/pace.rs` the Linux app's.

`capsule-library/src/lifecycle/original_names/tests.rs::a_folder_is_listed_once_for_all_its_photos` counts how often an
open and a check list a folder, and
`capsule-library/src/import/sources/tests.rs::files_of_one_size_are_not_compared_with_each_other` how many files an import
looks at to find its order. `capsule-library/src/lifecycle/held_assets/tests.rs::a_photo_takes_little_memory` bounds the
memory that each photo adds to an import and to an open library.

`mise run rehearse-import` rehearses a large import with the release build of the command line. It generates 3,000 files
of mixed kinds, or 300,000 with `-- --full`. It imports them, kills the process at eight points or more and starts it
again after each, checks the content, flags and rates photos, deletes the index and rebuilds it, and exports the picks.
It hashes the files itself, so that the library is not asked whether it is whole. Last it measures the rate on photos of
24 megapixels and large videos. It fails on a missed target of
[#1907](https://github.com/Capsulsaurus/Capsule/issues/1907): 8 GiB of memory, 60 s to open, and 7 days for 10 TB.
`-- --dir` puts it on another disk.

It does this twice, for an import that copies and for `--relocate`; `-- --mode` chooses one. It cuts the move of eleven chosen files
between the rename of the original and that of its chain, and fails if no kill found that state on the disk. A moved file
must be whole in one of its two places after each kill, and at the end be the same file on the disk and not a copy. Files that must
stay, such as `.DS_Store` and another Capsule library, have to stay whole, and the report of the moving import has to
name each. Files called `readings.cbor`, `README` or with other names that are odd for a photo have to arrive, with that
name in their record. An exported file has to have its exact imported name, or be one the report says is
renamed for a reason that holds, and a sidecar has to be beside its photo. `xtask/src/rehearse_import/check/tests.rs` tests that it finds a lost, changed or doubled
file, and `xtask/src/rehearse_import/strays/tests.rs` that it finds one the report does not name.

`xtask/src/bench_apps.rs` compares an app with a committed baseline and refuses a result from another profile. Nothing
enforces :rule[M8] today.

## Gaps

- An import of 300,000 files is not measured: [#2023](https://github.com/Capsulsaurus/Capsule/issues/2023).
- Power cuts on ZFS, on a disk that lies about flushes and in a large library are not tried:
  [#2045](https://github.com/Capsulsaurus/Capsule/issues/2045).
- No baseline is recorded: [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
- Search and location miss budgets at a million assets: [#1819](https://github.com/Capsulsaurus/Capsule/issues/1819).
- The Apple app still contains a telemetry uploader, against :rule[M5]:
  [#1392](https://github.com/Capsulsaurus/Capsule/issues/1392).
