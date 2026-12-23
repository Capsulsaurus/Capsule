---
title: Filesystem
description: How Capsule structures files on disk, on the server and on clients, and what the two share
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c42a0f725b4978137377c1f0a737227144155fb2a4b186f809d1992332dc6d21
  basis: sha256:3c98e890c2a6412ae79772a808058b69383561b7dd33ba829b0d6b437f04ca31
governs:
  - capsule-server/src/blob
  - capsule-library/src/library
---

The same photo is stored twice, in two forms that must never be confused. The server holds opaque ciphertext named by its hash and never a key. A client holds keys, and keeps plaintext files a person can open. Both layouts are contracts, because recovery depends on knowing what to find where.

| Concern      | Server                                                  | Client                                        |
| ------------ | ------------------------------------------------------- | --------------------------------------------- |
| Stored form  | Opaque ciphertext blobs                                 | Plaintext media and CBOR sidecars             |
| Naming       | Ciphertext hash                                         | UUIDv7, date-bucketed                         |
| Index        | PostgreSQL, key-free, rebuildable from blobs and ledger | SQLite, migrated in place; partly rebuildable |
| Derived data | Client-generated, encrypted                             | Generated locally, evictable                  |
| Originals    | Retained while referenced                               | Present only if synced locally                |

| Page                                | Covers                                           |
| ----------------------------------- | ------------------------------------------------ |
| [](/design/filesystem/server/)      | Blob store, commit order, deletion               |
| [](/design/filesystem/ledger/)      | Owner ledger, rebuilding the index               |
| [](/design/filesystem/operations/)  | Services, clock, migrations, scrub, growth       |
| [](/design/filesystem/client/)      | Library layout, what protects it, space recovery |
| [](/design/filesystem/maintenance/) | Atomic writes, validation, repair                |

Moving bytes is [](/design/transfer/), and moving metadata is [](/design/sync/).

## Threat

Whoever reads the server's disk learns sizes, times and who shares with whom, but no photo. Whoever reads a client's disk as its user reads the photos ([](/design/filesystem/client/#threat)).

## Shared Principles

Both follow [](/design/principles/): canonical data needs no database to interpret, writes are atomic, and derived data is disposable.

:::rules[Shared by both sides]{complete}

P1. No database is needed to interpret canonical data. A client's index is rebuilt from its sidecars and chains ([](/design/filesystem/maintenance/#repair)); the server's from its stored manifests and the owner ledger together ([](/design/filesystem/ledger/#rebuild)).

:::

## Validation

`capsule-library/src/library/rebuild/tests.rs::signed_rebuild_is_idempotent` and `capsule-server/src/ledger/rebuild/tests.rs::dropping_the_index_and_rebuilding_matches_the_original_and_a_rerun_changes_nothing`.

## Gaps

None beyond those on the pages above.
