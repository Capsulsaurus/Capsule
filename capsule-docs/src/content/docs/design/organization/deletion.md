---
title: Deletion and Trash
description: How a delete is signed, how long it can be undone, what a purge removes, and how a delete made offline reaches the server
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:7ec786335299b6fbf0e2607b8067c01afddafff12092a6099ab03abe2b06d12f
  basis: sha256:e780fb554b5ddcdda57f3aa0c9ab3718d6f7b952c6bb42f31dfff587618141aa
governs:
  - capsule-library/src/lifecycle/organize/trash.rs
  - capsule-sdk/src/albums/op_wire.rs
  - capsule-cli/src/remote/held.rs
  - capsule-server/src/gc
---

Deleting a photo is the one ordinary act that ends in destroyed bytes. It must be undoable for a while, finish everywhere in the end, and never happen because a clock was wrong, a message was late or a server decided to. This page is that contract.

## Threat

A server could purge early, to save space. A device clock could run ahead and expire the trash before its time. An old backup or a peer could bring back what the user destroyed. A delete made offline could reach the server before the photo it deletes, or after a restore.

The length of the window is therefore signed by the user's device, the server counts it from its own receipt of the delete, and only records that a chain of signatures orders can move an asset between states. **A signature cannot stop a hostile server from losing bytes, or from keeping them.** It makes an early loss provable ([](/design/transfer/durability/#proof-of-loss)). And a purge is not erasure from anyone who already copied the photo.

## States

```mermaid title="Deletion states"
stateDiagram-v2
  direction LR
  [*] --> Live
  Live --> Trashed: delete
  Trashed --> Live: restore, before the deadline
  Trashed --> Purged: purge (emptied, expired or immediate)
  Purged --> [*]
```

| From    | Verb    | To      | Record                                                      | Refused when                                                             |
| ------- | ------- | ------- | ----------------------------------------------------------- | ------------------------------------------------------------------------ |
| live    | delete  | trashed | a signed `delete` carrying its window                       | never; deleting a trashed asset again signs nothing and keeps its window |
| trashed | restore | live    | a signed `trash-restore`                                    | it is the deadline or later                                              |
| trashed | purge   | purged  | before the deadline, first a `delete` with a shorter window | the asset is not in the trash                                            |

:::rules[States]{complete}

S1. Deletion belongs to the library. An app calls delete, restore, purge and list, holds no retention logic, and never writes the index row.

S2. Live and trashed are derived from the asset's signed chain and never stored on their own, so rebuilding the index reproduces them. A delete that wrote only the index would never sync.

S3. Purged is recorded only by this device's own purge, or on the evidence [](/design/sync/#deletes) names. Missing bytes are never evidence: a device that syncs metadata only holds none.

S5. A photo moved to another album leaves its old one by a `delete` marked as a departure (:rule[design/organization#A4]). It is trashed, expires and can be restored like any other.

S4. A hard delete happens only when the user empties the trash, the window closes, or the user asks for it at once. A purge never skips the trash.

:::

## Retention

The server holds no keys, so the window travels in the part of the manifest it can read. The **deadline** is the moment the server received the delete plus that window, all by the server's own trusted clock.

:::rules[Retention window]{complete}

T1. The window is the time from a `delete` manifest's `timestamp` to its `retention_until`, both signed and visible to the server. It starts when the server receives the delete, so a photo deleted offline, or by a device whose clock is wrong, still has its whole window. Each delete states its own, and one that asks for none has its album's (:rule[T2]). A device date ahead of the server's changes nothing.

T2. An album keeps deleted photos for 30 days by default, or for the longer time it was made with. That is fixed when the album is made, signed into its label record ([](/design/organization/#labels)) and told to the server when it is told of the album. The first answer the server is given stands for the album's life, and one under 30 days is kept as 30.

T3. The server refuses a hard purge before the deadline, whatever its configuration, and never purges a delete that carries none.

T4. Only a `trash-restore`, or a signed `delete` of the asset's creator or the album's owner that ends sooner, changes when a purge is due. A delete by anyone else has at least its album's window (:rule[design/authorization#D4]). A checkpoint that replaced a restore counts as it, on a server that had not seen the restore (:rule[design/filesystem/server#U4]).

T5. A restore before the deadline recovers the asset and appends a record. The delete stays in the chain.

T6. A restore that reaches the server at or after the deadline is refused `409 error.upload.retention_elapsed` and writes nothing, whether or not the purge has run.

T7. A purged asset cannot be restored. A restore that meets a committed purge is refused as in :rule[T6] even if it was accepted in time, and one refused earlier leaves the asset in the trash until the purge.

:::

:::rules[Expiry on the device]{complete}

E1. Every expiry decision reads the deadline the server gave with the asset's latest `delete`: the feed carries the receipt time and the window in seconds. A device that has no deadline from the server judges a restore by the date in the record, and leaves the last word to the server. A deadline that is missing or cannot be read never expires: a late purge loses nothing, and an early one can.

E2. A device judges expiry only once a sync has drained the feed to its head, so a restore made elsewhere is applied first, and by the server's clock as that drain saw it, never its own. A clock running ahead would purge early, and the tombstone would then refuse a restore the server had accepted.

E3. A device that cannot drain the feed, or has no server, does not purge on expiry. Its trash empties only when the user empties it.

E4. A delete the server has not indexed never expires on the device, since no window is running for it. Only the user's own purge removes that asset.

E5. An asset a newer version of Capsule wrote, in the library or in the feed, is never purged by an older one, whether its window has closed or the user asks. The delete the older one can read may not be the last word: the newer record may be the restore. The asset stays in the trash until an updated app has judged the newer record, or the user drops a held entry of the feed by name (:rule[design/sync#C11]), and a late purge loses nothing. For the same reason the command-line client records no purge from an elapsed window while it holds any entry of the asset that is not judged yet. The server's own purge still counts.

:::

## Purging

:::rules[Purge]{complete}

P1. A purge before the deadline first appends the signed shorter-retention `delete`, so the server agrees that the purge is due.

P2. A purge removes the original, the sidecar, every derivative and cache entry, whatever a fetch of the original left decrypted in `.library/fetch/`, and the index row with its stack memberships. The original goes first, so a failure part way leaves the asset in the trash and not its bytes behind a missing row.

P3. The provenance chain stays and is the tombstone, with no second file. A kept chain headed by a `delete`, with no sidecar and no original, is a purge and survives an index rebuild. Any other head with a lost sidecar is damage.

P4. The workspace reads its tombstones on open, refuses any backup or peer copy of those assets, and resends a purge record whose delivery failed.

P5. A purge is recorded in `.library/purging/` before the first file goes, with the hash of the chain head it purges. The next open finishes a purge the process did not live to finish. A record that names another head is dropped, so it can never purge an asset restored, or deleted again, since. Without it the asset would be in neither the trash nor the tombstones, because a missing original alone proves nothing (:rule[S3]).

:::

## Deleting Before the Upload Finished

A photo can be deleted while it is still uploading, or before any device has uploaded it. No device should finish uploading a photo only so that its delete can follow.

:::rules[Redaction]{complete}

R1. Deleting an asset whose upload has not finished aborts this device's open sessions for it. While it is in the trash no tier of it is planned, and since each server's queue is rebuilt from the library it leaves all of them ([](/design/transfer/upload-client/#queueing-across-servers)). A restore puts it back. The command-line client does this.

R2 (planned #1698). The native apps abort open sessions in the same way.

R3. A device that learns of the delete over peering holds the asset trashed, so it uploads no create of it either.

R4. Redaction never weakens what keeps data safe: the local original stays until custody of it is confirmed or the asset is purged.

:::

## Held Records

The server never sees a lifecycle record for an asset it has not indexed. Until it has, the record waits in the asset's own chain, and travels to the user's other devices over peering.

```mermaid title="Delivering what the server lacks"
flowchart TB
    drain["Drain the feed"]:::server --> listed{"Asset listed?"}
    listed -->|no| hold["Hold"]:::store
    listed -->|yes| diff["Records after<br/>the server's head"]:::client
    diff --> late{"A restore of a delete<br/>with no window?"}
    late -->|yes| hold
    late -->|no| send["Send in chain order"]:::accent
```

:::rules[Held records]{complete}

H1. A lifecycle record goes to the server only once the feed lists the asset, whichever device uploaded it. If the create never arrives, nothing after it does.

H2. Every delivery compares the chain with the head a fresh drain names and sends exactly the records after it, in order. It sends from the provenance chain alone, so losing the upload queue, the delegation ledger or the index loses nothing, and no record is sent twice by two commands. The delegation ledger holds a copy only to know which assets wait for custody ([](/design/peering-delegation/)).

H3. An upload carries only the `create`, whatever the chain holds. The records after it are held records, sent once the uploads are done and a fresh drain lists the create.

H4. The create needs the exact metadata blob it binds, which cannot be sealed again. The first edit therefore keeps that blob beside the chain until the asset is purged. An asset edited before its first upload uploads the create with it.

H4.1. When no copy of the blob exists, which happens to assets edited by older versions, the upload is refused before a byte is sent.

H4.2. When the server already holds the create and the original, there is nothing to upload, so the push skips to the records after it.

H5. A purge keeps the held records in its tombstone, and they are sent from there once the create is indexed. The server then purges by the re-issued window.

H6. A restore made while its delete is held follows the delete in the same delivery.

H7. A held delete has no window running, however long it is held: the window starts when the server receives it (:rule[T1]). The one exception is a delete that asks for no time at all, which a purge signs. A restore of it is never sent, nor is that delete or anything after it, because the server would refuse the restore and purge the asset. The server then keeps the asset live, the library keeps every record, and a later delete of it never reaches the server either, because the chain is linked by hash.

H8. Held delivery never loses a restore: one made while its delete is held is in time whenever the two are sent, and the original stays in the library even when the records cannot be sent.

:::

## Failure handling

A session that is already finalizing when the delete aborts it completes, and the `delete` sent afterwards supersedes it. A redaction that fails is reported and the delete is still sent. A purge that fails part way is run again, and one that the process did not survive is finished on the next open (:rule[P5]).

## Validation

- States: `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_survives_a_rebuild_still_trashed_with_its_window`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_restore_at_or_after_retention_until_is_refused_and_writes_nothing`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_lost_sidecar_of_an_asset_that_was_not_purged_is_no_tombstone`.
- Expiry: `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_judges_by_the_latest_changed_at_alone`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_waits_for_the_servers_deadline`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_never_expires_a_held_delete`, `capsule-library/src/lifecycle/newer/tests.rs::an_expired_delete_of_an_asset_a_newer_version_wrote_purges_nothing`, `capsule-library/src/lifecycle/newer/tests.rs::a_purge_begun_is_not_finished_on_an_asset_a_newer_version_wrote`, `capsule-cli/src/syncstore/tests.rs::an_elapsed_window_is_no_purge_while_a_newer_record_is_held`.
- Purge: `capsule-library/src/lifecycle/organize/trash/tests.rs::an_early_purge_appends_the_signed_shorter_retention_reissue_first`, `capsule-library/src/lifecycle/organize/trash/tests.rs::an_older_backup_or_peer_copy_never_resurrects_a_purged_asset`, `capsule-library/src/lifecycle/organize/trash/tests.rs::an_interrupted_purge_is_finished_on_the_next_open`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_marker_for_another_chain_head_purges_nothing`.
- An album's window: :rule[T2]: `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_without_a_window_has_the_albums`, `capsule-core/src/sidecar/album_doc/tests.rs::the_retention_window_is_signed_and_never_under_thirty_days`, `capsule-server/tests/albums.rs::an_albums_retention_window_is_fixed_at_creation_and_never_under_thirty_days`.
- The window from receipt, and who may shorten it: `capsule-server/tests/ops.rs::a_window_runs_from_the_receipt_whatever_the_devices_clock_says`, `capsule-server/tests/ops.rs::a_members_short_window_is_the_albums_at_least`, `capsule-server/src/ledger/rebuild/tests.rs::a_rebuild_counts_a_members_window_as_the_index_did`.
- Server: `capsule-server/src/gc/tests.rs::the_purge_honours_the_signed_retention_floor`, `capsule-server/src/gc/tests.rs::a_tombstone_with_no_signed_retention_is_never_purged`, `capsule-server/src/gc/tests.rs::a_restore_between_listing_and_purge_keeps_its_bytes`, `capsule-server/tests/ops.rs::a_restore_after_the_retention_window_is_refused`.
- Redaction and held records: `capsule-cli/src/remote/tests.rs::a_delete_aborts_the_assets_open_upload_sessions_before_sending_the_delete`, `capsule-cli/src/remote/tests.rs::a_push_sends_a_purged_assets_held_records_from_its_tombstone`, `capsule-cli/src/remote/tests.rs::an_indexed_create_with_no_kept_blob_is_skipped_and_fails_once_unlisted`, `capsule-sdk/src/albums/op_wire/tests.rs::only_a_restore_of_a_held_delete_that_asks_for_no_time_is_withheld`, `capsule-sdk/src/albums/op_wire/tests.rs::a_restore_is_judged_against_the_delete_it_undoes`.
- Not tested: a real power cut. The interrupted purge is an injected failure after the original is removed.

## Gaps

Redaction in the apps [#1698](https://github.com/Capsulsaurus/Capsule/issues/1698).
