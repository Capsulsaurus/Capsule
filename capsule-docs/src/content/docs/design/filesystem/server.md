---
title: Server Filesystem
description: How the server stores blobs it cannot read, commits them without a window for loss, and deletes them only when nothing can need them
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:cff74d24d76fc3103f5d5c04e47a017925fe7db0088cec647e388af79b3d8d40
  basis: sha256:1f90b3ab72d789704e6f93fcff38658623241887eaa369cf974d00bf8142fef0
governs:
  - capsule-server/src/blob
  - capsule-server/src/gc
  - capsule-server/src/index
  - capsule-server/src/store
---

The server holds ciphertext blobs and a key-free index that maps assets to them. It can never look at a photo to decide whether it matters, whether two are alike, or whether one is damaged. So every decision about bytes must follow from their hash, their signed manifest, or a row that names them. This page covers how blobs reach the disk and how they leave it.

| Page                               | Covers                                                                              |
| ---------------------------------- | ----------------------------------------------------------------------------------- |
| [](/design/filesystem/ledger/)     | The owner ledger, rebuilding the index from it, and recovering what it cannot prove |
| [](/design/filesystem/operations/) | Required services, the clock, migrations, the integrity scrub, growth               |

## Risk

Two systems must agree, a filesystem and a database, and no transaction spans them. A crash, a full disk or a race can leave them apart in two ways, and only one is dangerous. A blob with no row wastes space. A row with no blob is a lost photo. Every rule below is arranged so that a fault produces the first and never the second, and so that a doubt keeps bytes rather than removing them.

## Blob Store Layout

```text
{blob_root}/
├── incoming/{upload_id}.bin                      # staged upload, unverified
├── blobs/{hash[0:2]}/{hash[2:4]}/{hash}.bin      # final, content-addressed, immutable
├── ledger/{owner_id}/{first_seq}.log             # owner ledger, append-only, signed
├── ledger/{owner_id}/attachments/{hash}          # documents a ledger entry names by hash
├── quarantine/                                   # objects set aside, each with a .reason.json
└── .server/lock                                  # held by the one serving process
```

The layout is a contract: rebuilding the index from blob bytes depends on it.

```mermaid title="Committing a blob"
flowchart LR
    stage["Staged bytes,<br/>fsynced"]:::client --> dirs["Create missing<br/>shard dirs"]:::store
    dirs --> rename["Rename onto<br/>the address"]:::accent
    rename --> sync["fsync the shard dir<br/>and both above it"]:::store
    sync --> ledger["Owner ledger<br/>entry, fsynced"]:::store
    ledger --> row["Index row<br/>and receipt"]:::server
```

A rename is atomic but not yet durable: the directory entry must be flushed too, and so must the entry of each directory on the way to it. Only after that may a row name the blob.

A shard directory that already exists may have been made a moment ago: `gc` in its own process prunes an empty one, and another commit makes it again. No process can know that such a directory's entry was flushed, so each commit flushes them all. It does so after the rename, because a directory that holds a file is not pruned.

:::rules[Committing]{complete}

B1. The tree is on one filesystem that meets [](#blob-root-filesystem-contract), so a commit is one rename.

B2. Commit order is: staged bytes fsynced, missing shard directories created, rename, then the shard directory, its parent and `blobs/` fsynced on every commit, and only then an index row.

B7. A blob found already at its address, by a finalization or deposit that resumes, an adoption, a re-announce or a rebuild, has its directory entries fsynced before a receipt, a drop or an index row names it. The process that renamed it may have stopped before its own flush.

B3. A commit onto an address already present renames the verified stage over the file there, which nobody has re-read since it was stored.

B4. A failed flush is never retried and fails the operation it belongs to (:rule[design/transfer#F1]).

B5. The shard path is derived from the 64-character digest. Changing the digest is a layout change, refused at compile time.

B6. Blob reads stream through a bounded buffer by positional reads. A blob is never memory-mapped.

:::

### Quarantine Retention

Quarantine is operator evidence, not user data. Two things fill it: an index rebuild, with manifests that fail structural validation, and a re-hash, with blobs whose bytes are not their address's.

:::rules[Quarantine]{complete}

Q1. A quarantined object is moved, never deleted, with its reason beside it. The reason is made durable first, so a crash leaves a reason with no object and never an object with no reason. The address then reads as bytes that are gone.

Q2. A blob that fails its re-hash or cannot be read is quarantined and recorded lost ([](/design/transfer/#repairing-a-lost-or-corrupt-blob)). Only the very file that was read is moved, so bytes that a commit put there meanwhile stay.

Q3. A quarantined blob whose address has been repaired is deleted by the first `gc --apply` 30 days or more after the repair.

Q4. Everything else stays until an operator deletes it with `capsule-server quarantine`, which lists each object with its age and whether an asset still needs it, and removes nothing without `--apply`. The server never decides that unrepaired bytes are worthless.

:::

## Blob Root Ownership

In-flight claims and chunk budgets are process memory, and boot recovery assumes that every claim it finds belongs to a process that is gone. A second server on the same root makes both false.

:::rules[One process per root]{complete}

RO1. Exactly one `serve` process owns a blob root. It takes an exclusive lock on `.server/lock` before it lists sessions and holds it for its lifetime, and a second one refuses to start.

RO2. `rebuild --apply` takes the same lock. `gc`, `purge` and `scrub` may run beside the server and do not.

:::

Scaling is therefore vertical first, then by read replicas of PostgreSQL. :adr[0025] records the alternatives.

## Blob Root Filesystem Contract

:::rules[What the filesystem must provide]{complete}

FC1. Atomic rename within the tree, replacing an existing target.

FC2. Durable `fsync` on files and directories ([](/design/transfer/#assumptions)).

FC3. Advisory file locks shared by every process and host that writes the tree.

FC4. Positional reads and writes at arbitrary offsets of an existing file.

FC5. At boot `serve` refuses a filesystem type known to break this, a probe file that a rename from `incoming/` to `blobs/` to `quarantine/` does not replace whole, and a second descriptor that can take a lock the first holds. Passing is not proof of crash safety: a probe cannot cut the power, and firmware that lies about flushes can never be detected from inside.

:::

Which filesystems qualify is the operator's checklist ([](/guides/self-hosting/#blob-directory)). Object storage is out of v1: rename-commit and file locks are two primitives it does not offer together, and an adapter would need conditional writes in place of both.

## Uniform, Opaque Blobs

An asset is a bundle of blobs, and the store does not tell them apart. Roles live in PostgreSQL, with the manifests and the owner ledger as the key-free fallback. A lifecycle write moves the provenance role to its new record and keeps the record it replaced: a device that first sees the asset later needs the whole chain back to the `create`.

:::rules[Superseded records]{complete}

U1. A superseded record stays referenced until a purge closes the asset's retention window or a checkpoint releases it, and is served byte for byte under the live record's authority.

U2. The server never compacts a chain by itself, since only a device can sign what would make earlier records unnecessary.

U3. A checkpoint ([](/design/cryptography/provenance/#checkpoints)) ends the reference of the superseded records it stands for, and the collector takes them after its window like any orphan. It is the one lifecycle write whose device signature the server checks: under the caller's published directory, with the caller as the account of the `create`. One that names or follows the wrong kind of record, or leaves out a record that its run links to, is refused and writes nothing to the index.

U4. The release is decided again in the index transaction. A checkpoint judged against another head than the row then has is stale (`409`), and one that was stale before that is not ledgered. One whose run ends in the trash is refused. An index can be behind, at a `delete` whose restore the run also holds: the checkpoint then leaves the asset live, even after the delete's window, unless the purge has run. An asset under a hold accepts the checkpoint and keeps every record, the later ones of the run included that its row had not reached and the store has. A rebuild gives up no record for a checkpoint (:rule[U5]).

U5. A release cannot be undone, so it follows only from what is proven. The server lets go of a record only after it has read that record, the `create` and the kept record before the run. What it cannot read stays referenced, and the checkpoint is still accepted, because it is already in the chain of the owner's device, which could otherwise never send another edit of that photo. A rebuild has no such proof and releases nothing: it references every record of an accepted op and of a checkpoint's run that the store still has, which costs a little storage until the next live checkpoint (:rule[design/filesystem/ledger#R16]). Neither has a re-announced row that the index had lost (:rule[design/filesystem/ledger#E7]).

:::

## Content-Addressing and Deduplication

:::rules[One object per address]{complete}

D1. A blob already present is never stored twice: one address is one file. The store is global; every reference, and every duplicate check, is owner-scoped.

D2. Whether a blob is referenced is decided by a query over committed rows, never by a stored counter. A counter that drifts low deletes a live photo.

:::

## PostgreSQL: What the Server Knows

The index holds ids of asset, owner, album and uploader; each blob's hash, role and size; the key epoch and content type; lifecycle state; the server's own `received_at` beside the client's audit-only timestamp; the client version; and provenance records.

:::rules[Index content]{complete}

P1. No plaintext capture date, dimension, EXIF field, tag or file name reaches the server. They live in the encrypted metadata blob ([](/design/cryptography/encryption/#metadata-encryption)). A guest's drop seals its file name beside the key (:rule[design/web-upload#U5]).

P2. Every content address is stored as 32 raw bytes, and the database checks the length.

P3. The owner record carries the id of the album the owner pointed their imports at ([](/design/organization/#the-default-album)). It is discovery only; a write still needs the album's write capability.

:::

## Ownership, Partitioning, and Quota

`owner_id` is the namespace every hot table carries, and the key to partition by when one instance stops sufficing. Quota is charged to the uploader, which may be someone else ([](/design/quota/)).

## Deletion and Garbage Collection

The server cannot read `is_deleted`: a delete is a signed manifest recorded on the row, and it changes state without touching bytes. Bytes leave only through the collector, in two phases. Zero references marks a blob; a later pass sweeps it if the grace window has passed and the count is still zero. The window exists because a blob whose row has not landed yet looks exactly like one whose last row just went away.

::source{file="capsule-server/src/gc/mod.rs" symbol="DEFAULT_GRACE_WINDOW"}

:::rules[Collection]{complete}

GC1. A blob is referenced by a committed row of any role, a superseded record not yet released, a live share link's own record ([](/design/share-links/#storing-the-record)), or a pulled federated album's claim ([](/design/federation/)). A trashed asset still holds its references.

GC2. Zero references marks; a sweep needs the grace window and zero again. A reference that reappears cancels the mark, and a reference that cannot be read fails the pass.

GC3. A guest drop awaiting review, and an upload session that is not terminal and declared the hash, are references too. The sessions are asked before the inbox, and the index again after both, because a reference moves in that order and is written at its new place before the old one is given up.

GC4. The sweep and a federation pull's commit exclude each other per address.

GC5. A write that is about to name an address deletes the address's mark first, and a sweep holds that mark, as a locked row, from its re-confirmation through its unlink. So the sweep is over before the write looks at the store, or it finds no mark and removes nothing. A new mark needs a new grace window. A crash leaves no lock behind. A grace window of zero gives this up for writes that open no upload session.

GC6. A mismatch is never resolved by deletion. An unreferenced blob is an orphan for the collector; a row naming a missing blob is a loud error, reported and left.

GC7. A purge happens only when the window signed into the `delete`, counted from its receipt, has passed (:rule[design/organization/deletion#T1]), and never before the server's minimum has (:rule[design/organization/deletion#T8]). A delete that signed none is never purged. The server cannot accelerate it by configuration. A takedown hold does not delay it either: the owner asked for the deletion. A hold that preserves bytes for a legal duty is a separate thing and is not built ([#1718](https://github.com/Capsulsaurus/Capsule/issues/1718)).

GC9. No blob is marked or swept while an owner ledger does not verify. A rebuild after a lost database restores nothing past the entry that fails, so the healthy blobs of the rows it left out look like orphans, and nothing on such a blob names its owner. This holds for the whole pass, which names each ledger and exits non-zero. A host without the attestation key cannot verify a signed ledger, so it collects no blob. A torn last frame does not count while the ledger still reaches its anchor, or when it is the owner's first append and no anchor exists, because nobody was told of that entry.

GC10. An operator can accept one break of one ledger, named by the owner and by how many of its entries verify: `gc --accept-ledger-break OWNER@N`. It gives up what that ledger recorded after entry N and the index does not hold, so the blobs of those photos are deleted. It is for a break no backup, no `rebuild` and no other build repairs, such as a signature by a lost attestation key. A break that has a repair cannot be accepted. The acceptance is stored nowhere, and does not cover the same ledger once it breaks at another entry.

GC8. Collection and purge report without removing unless told to apply, and log each decision with its hash and reason.

:::

## Storage Verification

The server attests what it stores without a key; the verdict, and why a collectable blob never counts as held, is [](/design/transfer/durability/).

## Manifest Envelope Validation

Every write is structurally validated before any state is persisted ([](/design/threat-model/validation/#server-side-validation-invariants)).

## On other pages

### Required Services

[](/design/filesystem/operations/#required-services)

### Server Clock

[](/design/filesystem/operations/#server-clock)

### Growth and Retention

[](/design/filesystem/operations/#growth-and-retention)

### Per-Blob Overhead

[](/design/filesystem/operations/#per-blob-overhead)

### The Owner Ledger

[](/design/filesystem/ledger/#the-owner-ledger)

### Anchor

[](/design/filesystem/ledger/#anchor)

### Concurrent appenders

[](/design/filesystem/ledger/#concurrent-appenders)

### Recovering the Index from Blobs Alone

[](/design/filesystem/ledger/)

### Rebuild

[](/design/filesystem/ledger/#rebuild)

### Sync Epoch and Client Re-Announce

[](/design/filesystem/ledger/#sync-epoch-and-client-re-announce)

## Validation

- Layout: `capsule-server/src/blob/fs/tests.rs::a_committed_blob_lives_at_its_sharded_address_and_never_at_a_flat_one`, `capsule-server/src/blob/address/tests.rs::digest_change_is_a_layout_change`.
- Crash windows: `capsule-server/tests/upload.rs::finalization_crash_between_rename_and_commit_leaves_no_dangling_reference`.
- A shard pruned by another process: `capsule-server/src/blob/fs/tests.rs::a_shard_another_process_pruned_and_made_again_is_flushed_again`, `capsule-server/src/blob/fs/tests.rs::a_shard_pruned_and_made_again_under_a_commit_is_flushed_after_the_rename`.
- A blob found in place: `capsule-server/src/blob/fs/tests.rs::claiming_a_blob_found_in_place_flushes_it_first`, `capsule-server/tests/upload.rs::a_recovered_claim_whose_blob_cannot_be_flushed_is_neither_ledgered_nor_indexed`, `capsule-server/tests/drops.rs::a_recovered_deposit_whose_blob_cannot_be_flushed_files_nothing`.
- Collection: `capsule-server/src/gc/tests.rs::an_orphan_is_marked_then_swept_after_the_window`, `capsule-server/src/gc/tests.rs::a_reference_reappearing_during_the_window_cancels_the_mark`, `capsule-server/src/gc/tests.rs::a_dangling_reference_is_reported_and_never_deleted`, `capsule-server/src/gc/tests.rs::a_claim_that_cannot_be_read_fails_the_pass_closed`.
- Collection beside a ledger that does not verify: `capsule-server/src/ledger/rebuild/tests.rs::an_accepted_break_lets_only_that_break_through`, `capsule-server/src/ledger/rebuild/tests.rs::an_interrupted_first_append_withholds_nothing`, `capsule-server/src/ledger/rebuild/tests.rs::blobs_a_rebuild_could_not_name_are_never_collected`, `capsule-server/src/ledger/rebuild/tests.rs::a_host_without_the_attestation_key_collects_no_blob_beside_a_signed_ledger`, `capsule-server/src/ledger/rebuild/tests.rs::an_interrupted_append_withholds_collection_only_below_the_anchor`.
- Released records: `capsule-server/src/index/conformance.rs::a_checkpoint_releases_the_records_it_was_judged_against`, `a_checkpoint_brings_back_an_asset_that_is_not_purged`, `a_checkpoint_releases_nothing_of_a_held_asset`, `capsule-server/src/sync/reannounce/tests.rs::a_lost_record_never_refuses_the_owners_checkpoint`, `an_index_behind_at_a_replaced_delete_brings_the_asset_back`, `a_checkpoint_never_brings_a_trashed_asset_back`.
- Purge: `capsule-server/src/gc/tests.rs::the_purge_honours_the_signed_retention_floor`, `capsule-server/src/gc/tests.rs::a_tombstone_with_no_signed_retention_is_never_purged`.
- One process, and the filesystem probe: `capsule-server/tests/binary.rs::a_blob_root_has_one_serving_process`, `capsule-server/src/blob/root/tests.rs::a_lock_that_can_be_taken_twice_is_refused`, `capsule-server/src/blob/root/tests.rs::the_filesystems_the_guide_rules_out_are_refused_and_the_supported_ones_are_not`.
- Sweep against write: `capsule-server/src/gc/conformance.rs::an_unmark_waits_for_the_sweep`, `capsule-server/src/gc/tests.rs::a_write_claims_a_marked_address_from_the_collector`, `capsule-server/tests/drops.rs::a_drop_nobody_reviewed_outlives_every_collection`, and `capsule-e2e/tests/kill_anywhere.rs`, which collects without a window beside every killed phase.
- Quarantine: `capsule-server/src/blob/fs/tests.rs::condemning_old_bytes_never_takes_the_ones_that_replaced_them`, `capsule-server/src/gc/quarantine/tests.rs::a_repaired_address_gives_up_its_damaged_bytes_after_30_days_and_no_other_does`, `capsule-server/src/gc/quarantine/tests.rs::a_prune_lists_first_and_deletes_only_what_is_old_enough`.
- Not tested: a hostile filesystem.

## Gaps

None known.
