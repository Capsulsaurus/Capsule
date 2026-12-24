# ADR-0052 — Archives are read with `zip`'s directory parser, not with `rc-zip`

- **Status:** accepted
- **Date:** 2026-12-23
- **Supersedes:** the reading half of [ADR-0018](0018-export-archives-are-written-with-zip-and-read-with-rc-zip.md)
- **Superseded by:** —
- **Contract:** [Export — Reading Archives](../capsule-docs/src/content/docs/design/export.md#reading-archives)
- **Issues:** #1449

## Context

ADR-0018 chose `rc-zip` to read ZIP archives, because every advisory against `zip` was in reading
and extraction. When the Takeout importer came to use it, `rc-zip` could not be admitted: every
release, 5.4.1 included, depends on `chrono` without a feature to turn it off. RUSTSEC-2026-0543
names every version of `chrono`, `mise run deny-check` refuses it, and the workspace had already
removed it.

The alternatives were to ignore the advisory for one crate, to write a ZIP parser in the
repository, or to use the reader of `zip`, which the export needs for writing anyway.

## Decision

`capsule-library`'s `import::archive` opens an archive with `zip::ZipArchive` and takes only its
central directory: names, sizes, checksums, offsets and flags. Capsule reads the entry bytes
itself, through `flate2`, and holds each entry to the size and CRC-32 the directory declares.
Neither `extract` nor the crate's entry readers are called. The crate is built with no default
feature, so AES and the C codecs are not in the build.

## Consequences

- One archive crate instead of two, and no exception to the `chrono` ban.
- The advisories ADR-0018 counted concern extraction to disk, links, file modes and AES. None of
  that code is reached. Parsing a hostile directory is still `zip`'s work, so an advisory there
  concerns Capsule, and the reader has property tests over damaged archives.
- The reader and the writer now share a parser, so a round trip through both proves less than it
  would through two crates. The export's compatibility tests with other tools carry that weight.
- `rc-zip` can be reconsidered if it drops `chrono`.
