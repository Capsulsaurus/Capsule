---
title: Library Maintenance and Atomic Writes
description: How a client's library survives a crash, what it checks about itself, and what it may and may not repair
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:39d94bd88e5873e4ec1eaf609c269274701937aefabc6aab8b10bbd50fd7ce0c
  basis: sha256:8e21c5501bd143542207bb5af6eb69270922e820d49d73c3e4d12fc62a0a1f01
governs:
  - capsule-library/src/library/scrub.rs
  - capsule-library/src/library/rebuild.rs
  - capsule-library/src/lifecycle/import.rs
  - capsule-library/src/lifecycle/unanchored.rs
  - capsule-library/src/sidecar_io.rs
  - capsule-library/src/utils
---

A photo library lives for decades on disks that fail, under apps that are killed mid-write. A client must never leave a half-written photo behind, must find damage it did not cause, and must not "repair" its way into deleting the last good copy. One rule governs all of it: **ephemeral data is rebuilt silently; irreplaceable data is never destroyed to resolve an inconsistency.**

## Risk

A crash between two files of one photo. A row for a file that is gone, or a file with no row. A sidecar nobody can parse. An original whose bytes silently changed.

Most of the last two is not built. A client does not re-hash its originals (:rule[C1]), so nothing finds bit rot in a local original, and it does not set damaged files aside (:rule[R5]): they are reported and left where they are. An index rebuild verifies no signature, because it holds no key; `verify_asset` does that when a workspace opens the asset.

## Atomic Writes and Crash Recovery

Every write that must not tear stages a temporary file on the destination filesystem, flushes it, renames it into place and flushes the directory. That covers every file replaced as a whole: signed artifacts, key files, label records, receipts and the library's own state. The order of the renames carries the rest of the argument.

```mermaid title="Writing one asset"
flowchart LR
    original["Original staged, hashed,<br/>renamed"]:::client --> sidecar["Sidecar renamed"]:::client
    sidecar --> blob["Sealed metadata<br/>blob renamed"]:::client
    blob --> chain["Provenance chain<br/>renamed last"]:::accent
    chain --> dir["Directory<br/>flushed"]:::store
    dir --> row["Index row"]:::server
```

The chain anchors an asset, so it lands last. A crash before it leaves a sidecar that the next open reports, never a chain that claims an asset whose files are missing.

:::rules[Client writes]{complete}

A1. A signed artifact is staged beside its target, flushed and renamed. All of an asset's artifacts are staged before any is renamed, in the order sidecar, metadata blob, chain.

A2. An imported original is copied and hashed as it is copied, and renamed only if it matches the signed digest. The copy on disk is re-read before a Move-mode source is deleted (:rule[design/transfer/durability#W1]). It is never a hard link to its source.

A3. A rewrite of an asset's files commits as one bundle. What it replaces is recorded durably before the first rename, and removing that record is the commit. A failure puts the replaced versions back at once, and opening the library does so after a crash. While a record cannot be settled, no asset is rewritten.

A4. An edit of several members of a stack commits every sidecar and chain it touches as one such bundle, or none.

A5. An asset's index rows are written after its files are durable, in one transaction. A bulk import commits them in bounded batches, each asset a savepoint, and a batch commits before any source is released.

A6. Opening a workspace re-indexes, from its sidecar, any bundle on disk that has no row.

:::

The server's order is [](/design/transfer/upload/#finalization-and-integrity): no index row without a committed blob, and no receipt without custody. Neither side publishes anything before its integrity is verified. On startup each scrubs its own incomplete work.

## Scrubbing

:::rules[Debris]{complete}

S1. On opening, at most once per interval, a client removes `.tmp` files under `media/` older than an age floor, so it never races a write in flight. It does not log each removal yet.

S2. Every open removes what an interrupted import of in-memory bytes left in `.library/staging/`. Those are plaintext copies of photos that no command lists. The library lock is held, so no import is writing there, and the caller that staged the bytes still had them.

:::

## Self-Validation

### Structural Validation (Cheap, at Startup)

:::rules[Structure]{open="checks beyond what opening and rebuilding make"}

L1. Opening refuses a library whose version is missing or whose catalog is newer than the build, and changes nothing.

L2. A sidecar that does not decode as the signed shape is reported and skipped, never indexed and never touched. A sidecar whose chain is missing or unreadable is reported and left, and never indexed: nothing then says whether the photo was in the trash, and a guess could show it again.

L3 (planned #1595). At startup every original has a sidecar and chain, every sidecar parses, names its own file, and carries a valid signature from a directory device, every chain walks from `create` to head, and every cache entry refers to a known asset. A break is surfaced, never skipped. Date-bucket drift after a capture-date correction is expected and not a fault.

:::

### Content Validation (Expensive, Scheduled)

:::rules[Content]{complete}

C1 (planned #1595). Each local original is re-hashed against the plaintext digest its signed sidecar names. Nothing else detects silent rot of an original.

C2 (planned #1595). This never runs at startup. It runs idle, on power, unmetered, throttled, on a rolling cadence, or on demand.

:::

## Server-Side Integrity Scrub

The server's equivalent is [](/design/filesystem/operations/#integrity-scrub).

## Repair

:::rules[Repair]{complete}

R1. Irreplaceable data is never removed without the user's explicit confirmation.

R2 (planned #1595). A cache entry of no known asset is deleted. Stale temporary files already are (:rule[S1]).

R3. A bundle without a row is re-indexed from its sidecar and chain. Losing the whole index rebuilds it the same way, idempotently: rows, user tags, trash state and stacks. Index-only state is lost, so a rebuild is never a way to change schemas.

R4. An asset whose original is not on this device is not a fault. It opens, is listed, edited and trashed as any other, and whatever needs the bytes is refused by name. A backup or an export to another device needs every original: it checks first, names each one that is not here, and writes nothing.

R5 (planned #1595). An original with no sidecar, a sidecar that will not parse and one whose signature fails are kept byte for byte in quarantine with the reason, and shown. The current sidecar is fetched first, and nothing is overwritten.

R6 (planned #1595). A corrupt or missing original that the server holds is fetched again and its derivatives regenerated. If this was the only copy, that is shown loudly.

R7. Every repair is logged.

:::

## Deduplication

Two other layers remove duplicates elsewhere: the server's, over ciphertext ([](/design/filesystem/server/#content-addressing-and-deduplication)), and the import's ([](/design/transfer/upload/#deduplication-and-merge)). This one is for byte-identical originals already inside one library, whose ciphertexts differ because album keys differ.

:::rules[Intra-library deduplication]{complete planned="#1597"}

D1. The key is the plaintext digest. It never acts on merely similar images and is not stacking ([](/design/organization/#asset-stacking)).

D2. The user chooses; nothing is merged automatically.

D3. The survivor takes the union of albums and tags, the highest rating and the earliest timestamps. The other is soft-deleted with a signed record, so it is reversible.

:::

## Validation

- Write order: `capsule-library/src/lifecycle/unanchored/tests.rs::a_failure_before_the_chain_rename_leaves_a_reported_chainless_sidecar`, `capsule-library/src/lifecycle/unanchored/tests.rs::a_failure_before_the_sidecar_rename_leaves_nothing_unanchored`.
- Bundle rewrites: `capsule-library/src/lifecycle/commit/tests.rs::a_crash_between_renames_is_undone_on_open`, `capsule-library/src/lifecycle/commit/tests.rs::a_failed_edit_puts_every_file_back`, `capsule-library/src/lifecycle/commit/tests.rs::a_stack_edit_is_all_or_none`, `capsule-library/src/lifecycle/commit/tests.rs::an_unreadable_record_refuses_edits_and_stays`.
- Rebuild: `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_is_idempotent`, `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_recovers_trash_state_and_album_from_the_provenance_chain`, `capsule-library/src/library/rebuild/tests.rs::an_unsigned_sidecar_is_skipped_not_indexed`, `capsule-library/src/library/rebuild/tests.rs::a_rebuild_does_not_index_a_sidecar_without_a_readable_chain`.
- Index batches: `capsule-library/src/db/driver/tests.rs::a_batch_commits_once_and_a_failed_scope_inside_it_rolls_back_alone`.
- Debris: `capsule-library/src/library/scrub/tests.rs::test_scrub_keeps_files_newer_than_cutoff`, `capsule-library/src/library/scrub/tests.rs::opening_removes_an_interrupted_imports_plaintext_and_no_other_staging`.
- Whole-file writes: `capsule-library/src/utils/paths/tests.rs::a_durable_write_that_cannot_stage_leaves_the_old_file`.
- Not tested: a real power cut, and a disk that returns damaged bytes.

## Gaps

Content validation, quarantine and re-fetch are [#1595](https://github.com/Capsulsaurus/Capsule/issues/1595) and deduplication [#1597](https://github.com/Capsulsaurus/Capsule/issues/1597). Near-duplicate review, a different feature, is [#1289](https://github.com/Capsulsaurus/Capsule/issues/1289).
