---
title: Export
description: The planned plaintext export of assets and albums to a folder or archives any tool can read
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c24381e8ea406a9fdea57d15ba838f3edaf5a4efb01da2014bace1af7c20e6cf
  basis: sha256:d5695e1691911bb5087ff186b84f02816620d8526182be116495da17c6ccfef2
governs:
  - capsule-library/src/import/archive.rs
---

**Of this page only [](#reading-archives) is built** ([#1382](https://github.com/Capsulsaurus/Capsule/issues/1382)). Today `capsule restore` writes decrypted originals, named by asset id, into a directory, and the only archive is the backup artifact. A user who cannot leave with their photos in ordinary files does not own them, so export is the user's own plaintext, written where they choose, in formats any tool reads. It is not a backup: it carries no keys, provenance or signatures, and Capsule does not restore from it ([](/design/backup-recovery/#backup-artifact)). Re-importing one makes new assets.

## Threat

Export crosses the boundary of everything else here: what leaves is plaintext. It can disclose more than the user meant, a home location or a hidden photo. It can write outside the chosen place if names come from metadata, and it can look complete when it is not. And **an original exported byte for byte carries whatever its file embeds**, EXIF location and camera serial included, whatever the options say.

## Trust Boundary

:::rules[What may leave]{complete planned="#1382"}

T1. The strip follows [](/design/metadata/privacy/), strict by default. Every opt-in is chosen for one export and never stored. Two presets exist: share, the strict default, and archive, which keeps every row for a user moving their own library. The report says what was stripped.

T2. An export writes no ciphertext and changes no asset, metadata or provenance. Decryption is on the device, and the server sees only the fetches a viewer would make.

T3. A remote original is verified against its content address before its plaintext is used, and every original's plaintext against its signed digest while it is written. An entry that fails is never left looking complete.

T4. Names are generated and never taken verbatim from metadata, so nothing is written outside the destination.

T5. Renditions of bytes that came from elsewhere decode only where [](/design/clients/#sandboxed-decoder) allows.

T6. Hidden assets are left out unless included for this one export. Trashed assets are never exported.

:::

## Design

One Rust implementation plans, renders, names, writes and resumes, behind the native apps, the web client and the CLI alike. Native code supplies only a **sink**: it creates an entry, writes its bytes in order, finishes or aborts it, and says whether a finished file can be reopened at an offset. A sink is a directory, a place the user picked in the system's document picker, or a browser download.

```mermaid title="Export"
flowchart LR
    opts["Options"]:::client --> plan["Plan: names, parts,<br/>refusals, warnings"]:::accent
    plan -->|run| entry["Verify, strip,<br/>write one entry"]:::client
    entry --> journal["Journal"]:::store
    journal -->|next| entry
    journal -->|last| sums["Checksums and manifest"]:::accent
```

:::rules[Planning]{complete planned="#1382"}

A1. Planning is pure over the library and the options. It fixes every entry, name, part and total, and reports refusals and warnings, before a byte is written. A run executes a plan, and a dry run is a plan alone.

A2. No client re-implements any of it. The read-only web client exports too, since an export is a read.

A3. A kind or size the build cannot produce is refused at planning and never replaced by another.

:::

## Options

The table is closed. `original` writes the imported bytes unchanged. `current` applies the user's corrections, to the sidecars and to any rendition.

| Option                | Values                                                                          | Default                      |
| --------------------- | ------------------------------------------------------------------------------- | ---------------------------- |
| Scope                 | assets, albums, a smart album or search result, a date range, the whole library | the selection                |
| Version               | `original`, `current`                                                           | `current`                    |
| Kind (`current`)      | `original`, `jpeg`, `png`, `tiff`, `jxl`                                        | `original`                   |
| Quality (JPEG)        | low, medium, high, maximum                                                      | high                         |
| Size (`current`)      | full; 640, 1280 or 2048 px long edge; a custom width, height or long edge       | full                         |
| Colour profile        | keep, sRGB                                                                      | keep                         |
| Video                 | `original`                                                                      | `original`                   |
| Paired files          | together, still only                                                            | together                     |
| Stacks                | all members, primary only                                                       | all members                  |
| Hidden assets         | excluded, included                                                              | excluded                     |
| File names            | `original`, `title`, `sequential` with a prefix, `id`                           | `original`                   |
| Subfolders            | `none`, `album`, `date` (`YYYY/MM` or `YYYY-MM-DD`), `album/date`               | `none`                       |
| Sidecars              | none, XMP, JSON, both                                                           | none                         |
| Metadata fields       | title and caption, labels, rating, people (regions)                             | all but people               |
| Location              | strip, coarse (1,000 metres), full                                              | coarse                       |
| Container             | folder, `zip`, `tar` (POSIX pax), `tgz`                                         | `zip` for more than one file |
| Split size (archives) | none, 2, 4, 10, 50 GB                                                           | 4 GB                         |

:::rules[Options]{complete planned="#1382"}

O1. The plan counts the originals that embed location, and the run warns before it starts. Removing what a file embeds needs `current` with a rendition kind, whose output carries only metadata the export wrote.

O2. A Live Photo's still and clip, and a RAW and its JPEG, form one file group: one name stem, one folder, one archive part, never split. "Still only" drops the clip, and "primary only" keeps each stack's primary.

O3. Coarse location is the grid of [](/design/metadata/privacy/#coarse-location). Strip removes location from the sidecars and, for a rendition, from the file.

O4 (planned #991). The user's exclusion zones apply to an export as to a share.

O5 (planned #1291). Where the library has edits, `current` renders them and `original` stays byte-identical.

O6 (planned #907). Video can be exported as a rendition. Until then it is exported as the original.

O7. HEIC output is not offered, because its encoders are LGPL-3.0, which a static artifact may not link (:rule[design/licensing#L1]).

:::

## File and Folder Names

:::rules[Names]{complete planned="#1382"}

N1. One plan always gives the same names. The extension comes from the content type written and never from the source name.

N2. `original` is the imported file name, or the capture time as `YYYY-MM-DD_HHMMSS` when none is recorded. The share preset always uses the capture time.

N3. `title` is the first line of the caption, or else `original`. `sequential` is the prefix with a zero-padded counter in timeline order. `id` is the asset id.

N4. A name is NFC and UTF-8. Each of `<>:"/\|?*` and every control character becomes `_`, trailing dots and spaces and Windows device names are escaped, and a component is cut to 255 bytes at a character boundary, keeping the extension. No name is absolute, contains `..` or is a link.

N5. Collisions are resolved case-insensitively in plan order: later names gain `(2)` after a space, `(3)` before the extension, shared by a file group.

N6. A folder is a sanitized album name, or a date from the effective capture time in the asset's own offset. An asset in several albums is written once in each, and the manifest records the copies.

N7. A file's modification time is its effective capture time, in a ZIP as the UTC extended timestamp and the DOS field.

:::

## Sidecars

:::rules[Sidecars]{complete planned="#1382"}

S1. A sidecar is made from the stripped copy and never from the library's own.

S2. XMP is `{stem}.xmp`, or `{name}.{ext}.xmp` where two files share a stem. It carries caption, title, labels, rating, effective capture time, location and, when kept, regions as Metadata Working Group regions.

S3. JSON is `{name}.{ext}.json`, a documented `capsule-export-sidecar/v1` object: asset id, imported and effective capture times, caption, labels, rating, location with its precision in metres, albums, stack, kept regions and the plaintext digest.

:::

## Archive Format

Archives are written with `zip`, and its directory parser reads them (:adr[0052]).

:::rules[Archives]{complete planned="#1382"}

Z1. A ZIP follows PKWARE APPNOTE 6.3.10 and is written front to back with no seek. Media is stored, sidecars and the manifest may be deflated, and every entry has a data descriptor. Entries are regular files, with no encryption, symlink or executable mode.

Z2. ZIP64 is used from the all-ones value of each field and not past it: an entry of `0xFFFFFFFF` bytes or more, a part with 65,535 entries or more, or any offset of `0xFFFFFFFF` or more.

Z3. Each part is a complete archive with its own directory, named `{name}-001.zip` and so on, and never a spanned ZIP. Sizes are decimal, so a 4 GB part fits FAT32.

Z4. A part closes before an entry or file group that would pass its size, and at 250,000 entries in any case, which bounds memory. A file group larger than the size gets its own part, which the plan reports.

Z5. One plan writes the same order, names and bytes. Only the export time in the manifest differs.

:::

## Manifest and Checksums

:::rules[Integrity record]{complete planned="#1382"}

M1. Every export carries `SHA256SUMS` in GNU coreutils format, so it can be checked without Capsule.

M2. `capsule-export.json` holds the format version, the options, the time, the part index and count and, for each entry, its path, asset id, role in its group, size, SHA-256, the provenance head it was written from and what was stripped.

M3. Both are the last entries of each part. In a folder they are written last, through a rename, so their presence means the export is complete.

:::

## Resumable Export

:::rules[Jobs]{complete planned="#1382"}

R1. A run is a job with a UUIDv7, kept in the library with its plan, options and a journal of finished entries. It can be listed, resumed and cancelled, and is deleted when finished or cancelled.

R2. A folder sink writes through a temporary name. Resume skips each journaled file whose size still matches, and removes stray temporaries.

R3. An archive sink resumes by part. A finished part is never rewritten. An unfinished one is truncated after its last finished entry where the sink allows it, and rewritten otherwise, so at most one part is lost.

R4. An entry that fails midway cannot be taken back from a streamed archive, so the part is rewritten without that asset and the asset is reported. A folder deletes the temporary.

R5. An asset that changed since planning is written as it is, with that head in the manifest. One deleted since is skipped and reported.

R6. A remote original is verified in a staging file before its entry starts. The cost is one asset of disk, and a failed fetch touches no archive.

R7. Memory is bounded by one chunk, one decode and one part's directory, whatever the size of an asset or of the export.

R8. Progress is one set of typed events for every client: planned, entry started, bytes written (at most ten a second), entry finished with its outcome, part finished with its digest, and finished.

R9 (planned #1458). Fetches run as user-requested originals, so a metered path asks first ([](/design/networking-admission/)).

R10. Cancelling stops at the next entry boundary for an archive, at once for a folder, and the job stays resumable.

R11. A full destination stops the run in a resumable state.

:::

## Command Line

:::rules[The export command]{complete planned="#1382"}

L1. `capsule export` reaches every option, and `resume`, `list` and `cancel` act on jobs. A dry run prints entries, bytes, parts, refusals and warnings, and writes nothing. The backup artifact is another command.

L2. `--json` prints one report on standard output: job, outcomes and what was stripped.

L3. Progress goes to standard error. Plain progress is a whole line every few seconds, with no spinner, cursor movement or colour, and JSON progress is one event per line.

L4. The exit status is non-zero when anything was refused or failed. A resumed job exits as an uninterrupted one would.

:::

## Reading Archives

:::rules[Hostile archives]{complete}

D1. A reader treats every archive as hostile. Names are cleaned, are only compared and shown, and never reach the file system. An entry must inflate to exactly the size and checksum the directory declares. Entries are streamed and never extracted to disk by the archive library. An encrypted entry, a link and an unknown compression method are reported, and an archive that names two entries alike is refused. The Takeout importer reads parts in place this way.

:::

## Validation

- Reading: `capsule-library/src/import/archive/tests.rs::an_entry_that_is_not_what_it_declares_is_refused`, `capsule-library/src/import/archive/tests.rs::names_never_leave_the_archive_and_never_merge`, `capsule-library/src/import/archive/tests.rs::arbitrary_bytes_never_panic`.

The export itself is not tested. The tests to write: names and parts from a plan; each preset reaching exactly its rows; a wrong digest never finished; `sha256sum -c`; ZIP64 archives read back through the reader, fuzzed, and opened by Info-ZIP, 7-Zip, bsdtar, Python, Java, Windows Explorer and macOS Archive Utility; a kill at every stage resuming to identical bytes; more bytes and more entries than memory or one part holds; and snapshots of every report.

## Gaps

Export [#1382](https://github.com/Capsulsaurus/Capsule/issues/1382), exclusion zones [#991](https://github.com/Capsulsaurus/Capsule/issues/991).
