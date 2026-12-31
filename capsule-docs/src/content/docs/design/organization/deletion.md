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

A server could purge early, to save space. A device clock could run ahead and expire the trash before its time. An old backup or a peer could bring back what the user destroyed. A delete made offline could reach the server before the photo it deletes, or after a restore. A thief with a copied device could sign a delete that asks for no time at all.

The length of the window is therefore signed by the user's device, the server counts it from its own receipt of the delete and never under its own minimum, and only records that a chain of signatures orders can move an asset between states. **A signature cannot stop a hostile server from losing bytes, or from keeping them.** It makes an early loss provable ([](/design/transfer/durability/#proof-of-loss)). And a purge is not erasure from anyone who already copied the photo.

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

T1. The window is the time from a `delete` manifest's `timestamp` to its `retention_until`, both signed and visible to the server. It starts when the server receives the delete, so a photo deleted offline, or by a device whose clock is wrong, still has its whole window. Each delete states its own, and one that asks for none has its album's (:rule[T2]). The server keeps the photo at least as long as :rule[T8] says. A device date ahead of the server's changes nothing.

T2. An album keeps deleted photos for 30 days by default, or for the longer time it was made with. That is fixed when the album is made, signed into its label record ([](/design/organization/#labels)) and told to the server when it is told of the album. The first answer the server is given stands for the album's life, and one under 30 days is kept as 30.

T3. The server refuses a hard purge before the deadline, whatever its configuration, and never purges a delete that carries none.

T4. Only a `trash-restore`, or a signed `delete` of the asset's creator or the album's owner that ends sooner, changes when a purge is due. A delete by anyone else has at least its album's window (:rule[design/authorization#D4]), and one by anybody has at least the server's minimum from its own receipt (:rule[T8]). A checkpoint that replaced a restore counts as it, on a server that had not seen the restore (:rule[design/filesystem/server#U4]).

T5. A restore before the deadline recovers the asset and appends a record. The delete stays in the chain.

T6. A restore that reaches the server at or after the deadline is refused `409 error.upload.retention_elapsed` and writes nothing, whether or not the purge has run.

T7. A purged asset cannot be restored. A restore that meets a committed purge is refused as in :rule[T6] even if it was accepted in time, and one refused earlier leaves the asset in the trash until the purge.

T8. The server keeps every deleted asset for its own minimum, 7 days unless the operator sets another (`MIN_DELETE_RETENTION_DAYS`), whoever deletes it and whatever window the delete asks for. Whoever copied a device can sign as its owner, so a window the client chooses protects nothing. The owner's other devices see the delete and have that long to restore. Every way to delete meets it in one computation of the deadline. The ledger keeps the minimum that applied to each delete, so a changed setting moves no deadline that is running, and a rebuild reaches the same one. An operator may set it to nothing, for a user who needs the storage back, and the server then warns at every start that it did.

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

P1. A purge before the deadline first appends the signed shorter-retention `delete`, so the server frees the space as soon as its minimum has passed (:rule[T8]). One after the deadline does so only if the asset was edited in the trash, because the kept chain has to end with a `delete` (:rule[P3]). The device's own copy goes at once. What the server still holds until then can be fetched and restored by another device that has not purged it.

P2. A purge removes the original, the sidecar, every derivative and cache entry, whatever a fetch of the original left decrypted in `.library/fetch/`, and the index row with its stack memberships. The original goes first, so a failure part way leaves the asset in the trash and not its bytes behind a missing row.

P3. The provenance chain stays and is the tombstone, with no second file. A kept chain headed by a `delete`, with no sidecar and no original, is a purge and survives an index rebuild. Any other head with a lost sidecar is damage. A photo in the trash that lost its sidecar and its original leaves the same files, so an open takes it for purged and no copy of it is accepted (:rule[P4]). `capsule library check` still reports it as lost: the window of its last `delete` is open, which no purge leaves (:rule[P1]), or its sealed metadata or its row in the index is there, which a purge removes. A repair can bring it back to the trash from that metadata. If only the chain is left, the index was deleted and made again since, and the window has ended or the clock is before that `delete`, nothing tells the two apart, and nothing is reported.

P4. The workspace reads its tombstones on open, refuses any backup or peer copy of those assets, and resends a purge record whose delivery failed.

P5. A purge is recorded in `.library/purging/` before the first file goes, with the hash of the chain head it purges. The next open finishes a purge the process did not live to finish. A record that names another head is dropped, so it can never purge an asset restored, or deleted again, since. Without it the asset would be in neither the trash nor the tombstones, because a missing original alone proves nothing (:rule[S3]).

P6. Emptying the trash purges what the trash shows, and what a move left behind (:rule[S5]) of a photo that is then nowhere but in the trash. Otherwise emptying would only bring that to light, with the original still on the disk. What a move left of a photo that is live in another album stays. Emptying asks no server. An asset that cannot be purged is reported, and the others go. One whose files cannot be read is reported before anything goes, and is left whole.

P7. The command-line client names the number of assets and the bytes before it empties the trash, and goes on only when the user agrees or said so beforehand. The bytes are those of the files that are gone afterwards: an original that another entry of the photo still names is not counted. A snapshot of the file system, or a source cloned at import, can keep the space in use. The client says so, because it cannot see either.

P8. A purge leaves the import records as they are, so the path a purged asset was imported from and the SHA-256 of its bytes stay on this device (:rule[design/filesystem/client#L12]). A record is the history of a run and not a part of the asset: it answers which source files became photos that were thrown away. The user can delete the file of a run from `.library/imports/`, and no photo is affected.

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

H7. A held delete has no window running, however long it is held: the window starts when the server receives it (:rule[T1]). The one exception is a delete that asks for no time at all, which a purge signs. A restore of it is never sent, nor is that delete or anything after it, because a server without a minimum (:rule[T8]) would refuse the restore and purge the asset, and the device does not know whether its server has one. The server then keeps the asset live, the library keeps every record, and a later delete of it never reaches the server either, because the chain is linked by hash.

H8. Held delivery never loses a restore: one made while its delete is held is in time whenever the two are sent, and the original stays in the library even when the records cannot be sent.

:::

## Failure handling

A session that is already finalizing when the delete aborts it completes, and the `delete` sent afterwards supersedes it. A redaction that fails is reported and the delete is still sent. A purge that fails part way is run again, and one that the process did not survive is finished on the next open (:rule[P5]).

## Validation

- :rule[S1]: an app's delete, restore, purge and listing go through the library, which hands back the window and whether a restore is still in time. `capsule-sdk/src/ffi/tests.rs::ffi_trash_verbs_delete_restore_and_purge_through_signed_records`, `capsule-swift/Modules/CapsuleCatalogFFI/Tests/FFIManagedWorkspaceTests.swift::trashEntryCarriesTheJudgement`. No test shows that an app keeps out of the index itself. The catalog it is given has no call that writes the trash.
- :rule[S2]: a rebuilt index has the asset in the trash again, with its window. `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_recovers_trash_state_and_album_from_the_provenance_chain`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_survives_a_rebuild_still_trashed_with_its_window`.
- :rule[S3]: a missing original, a missing sidecar and a delete served without its record are no purge. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_trashed_asset_whose_original_is_not_here_is_no_tombstone`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_lost_sidecar_of_an_asset_that_was_not_purged_is_no_tombstone`, `capsule-cli/src/syncstore/tests.rs::a_delete_served_without_a_manifest_stays_in_trash`.
- :rule[S4]: a purge of an asset outside the trash is refused and removes nothing. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_restore_or_purge_of_an_asset_outside_the_trash_is_refused`.
- :rule[S5]: what a move leaves behind is in the trash, expires like the rest and can be restored. `capsule-library/src/lifecycle/entries/tests.rs::a_departed_asset_is_shown_in_the_trash_only_when_it_is_the_last_entry`.
- :rule[T1]: the window runs from the receipt, whatever the device's clock says. `capsule-server/tests/ops.rs::a_window_runs_from_the_receipt_whatever_the_devices_clock_says`.
- :rule[T2]: the album's window is signed, told to the server, fixed at the first answer and never under 30 days. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_without_a_window_has_the_albums`, `capsule-core/src/sidecar/album_doc/tests.rs::the_retention_window_is_signed_and_never_under_thirty_days`, `capsule-sdk/src/albums/tests.rs::a_push_tells_the_server_the_albums_window`, `capsule-server/tests/albums.rs::an_albums_retention_window_is_fixed_at_creation_and_never_under_thirty_days`.
- :rule[T3]: a purge waits for the deadline, and a delete with none is never purged. `capsule-server/src/gc/tests.rs::the_purge_honours_the_signed_retention_floor`, `capsule-server/src/gc/tests.rs::a_tombstone_with_no_signed_retention_is_never_purged`.
- :rule[T4]: only the creator, the owner, a restore or a checkpoint past one moves a deadline. `capsule-server/src/index/retention/tests.rs::only_the_creator_and_the_owner_go_under_the_albums_window`, `capsule-server/src/index/retention/tests.rs::a_second_delete_shortens_and_never_extends`, `capsule-server/tests/ops.rs::a_members_short_window_is_the_albums_at_least`, `capsule-server/src/gc/tests.rs::a_restore_clears_the_retention_floor`, `capsule-server/src/index/conformance.rs::a_checkpoint_brings_back_an_asset_that_is_not_purged`, `capsule-server/src/sync/reannounce/tests.rs::a_rebuild_past_a_replaced_restore_keeps_the_asset_live`, `capsule-server/src/ledger/rebuild/tests.rs::a_rebuild_counts_a_members_window_as_the_index_did`.
- :rule[T5]: a restore recovers the asset, and the chain is then create, delete, restore. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_restore_before_retention_until_recovers_the_asset`, `capsule-library/src/lifecycle/upload/tests.rs::a_bundle_carries_the_create_record_after_a_delete_and_a_restore`, `capsule-server/tests/ops.rs::a_delete_then_restore_round_trips_through_the_feed`.
- :rule[T6]: a late restore has the typed `409` and writes nothing, before the purge and after it. `capsule-server/tests/ops.rs::a_restore_after_the_retention_window_is_refused`, `capsule-server/src/index/conformance.rs::a_restore_after_the_retention_window_is_refused`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_restore_at_or_after_retention_until_is_refused_and_writes_nothing`.
- :rule[T7]: a restore stamped in time that meets a purged row is refused, and one refused earlier leaves the asset to its purge. `capsule-server/src/index/conformance.rs::a_restore_after_the_retention_window_is_refused`, `capsule-server/src/gc/tests.rs::a_restore_after_the_window_is_refused_and_the_purge_proceeds`. One that lands before the purge does keeps its bytes: `capsule-server/src/gc/tests.rs::a_restore_between_listing_and_purge_keeps_its_bytes`.
- :rule[T8]: nobody goes under the minimum, on either store, through the op route or in a rebuild. `capsule-server/src/index/retention/tests.rs::nobody_goes_under_the_servers_minimum`, `capsule-server/src/index/conformance.rs::nobody_deletes_under_the_servers_minimum`, `capsule-server/tests/ops.rs::a_delete_that_asks_for_no_time_leaves_the_servers_minimum`, `capsule-server/src/ledger/rebuild/tests.rs::a_rebuild_counts_the_servers_minimum_as_the_index_did`, `capsule-server/src/config/tests.rs::a_deleted_photo_is_kept_for_seven_days_unless_the_operator_says_otherwise`, `capsule-server/tests/binary.rs::a_low_minimum_for_deleted_photos_is_warned_of_at_every_start`.
- :rule[E1]: the deadline is the receipt and the length, and without a readable one nothing expires. `capsule-sdk/src/sync/tests.rs::a_trash_deadline_is_the_receipt_and_the_length`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_waits_for_the_servers_deadline`, `capsule-cli/src/remote/tests.rs::a_trash_run_refuses_locally_what_it_already_knows_without_signing`, `capsule-cli/src/remote/held/tests.rs::a_restore_is_too_late_once_the_servers_window_closed_or_it_purged`.
- :rule[E2]: expiry is judged at the head of the feed and by the server's clock. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_judges_by_the_latest_changed_at_alone`, `capsule-cli/src/syncstore/tests.rs::a_restore_on_a_later_page_beats_a_deadline_passed_on_the_device_clock`.
- :rule[E3]: with no drain nothing is expired, however late the device's clock is. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_judges_by_the_latest_changed_at_alone`, `capsule-sdk/src/ffi/tests.rs::ffi_expired_trash_is_gated_on_a_drain_and_judged_by_the_server_clock`.
- :rule[E4]: a delete the server has not indexed never expires, and the user's own purge still removes the asset. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_retention_sweep_never_expires_a_held_delete`.
- :rule[E5]: an asset a newer version wrote is purged by neither the sweep nor the user, until its entry is dropped by name or the server says it purged. `capsule-library/src/lifecycle/newer/tests.rs::an_expired_delete_of_an_asset_a_newer_version_wrote_purges_nothing`, `capsule-library/src/lifecycle/newer/tests.rs::a_purge_begun_is_not_finished_on_an_asset_a_newer_version_wrote`, `capsule-cli/src/syncstore/tests.rs::an_elapsed_window_is_no_purge_while_a_newer_record_is_held`, `capsule-cli/src/syncstore/tests.rs::a_held_entry_is_dropped_by_name_and_nothing_else_is`.
- :rule[P1]: an early purge signs the shorter window first, and it is sent. `capsule-library/src/lifecycle/organize/trash/tests.rs::an_early_purge_appends_the_signed_shorter_retention_reissue_first`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purge_after_an_edit_in_the_trash_ends_with_a_delete`, `capsule-sdk/src/ffi/ops/tests.rs::an_early_purge_delivers_its_reissued_delete`.
- :rule[P2]: nothing of the asset is left but its chain, and the original goes before the sidecar and the row. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purge_leaves_no_original_derivative_or_cache_file_and_keeps_provenance`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purge_removes_what_a_fetch_of_the_asset_left_even_when_it_is_interrupted`, `capsule-library/src/db/driver/tests.rs::purge_asset_leaves_no_stack_or_cover_row_naming_it`, `capsule-library/src/lifecycle/organize/trash/tests.rs::an_interrupted_purge_is_finished_on_the_next_open`.
- :rule[P3]: the kept chain alone is the tombstone, through a rebuild, and any other lost sidecar is damage. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purged_asset_stays_gone_after_a_reopen_and_a_rebuild`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_lost_sidecar_of_an_asset_that_was_not_purged_is_no_tombstone`, `capsule-library/src/lifecycle/integrity/tests.rs::a_purged_photo_is_no_damage`.
- :rule[P4]: tombstones are read on open, refuse older copies, and keep the record to send again. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purge_records_a_tombstone_and_keeps_the_reissue_retrievable_across_a_reopen`, `capsule-library/src/lifecycle/organize/trash/tests.rs::an_older_backup_or_peer_copy_never_resurrects_a_purged_asset`, `capsule-cli/src/remote/tests.rs::a_push_sends_a_purged_assets_held_records_from_its_tombstone`.
- :rule[P5]: the next open finishes a purge that was begun, and drops the record of one that names another head. `capsule-library/src/lifecycle/organize/trash/tests.rs::an_interrupted_purge_is_finished_on_the_next_open`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_marker_for_another_chain_head_purges_nothing`. The interruption is an injected failure after the original is removed. A real power cut is not tested.
- :rule[P6]: what a move left goes with the photo and not before, no server is asked, and one failure stops nothing. `capsule-library/src/lifecycle/organize/trash/tests.rs::emptying_takes_what_a_move_left_only_with_the_photo_itself`, `capsule-cli/tests/json_contract.rs::trash_json_lists_restores_and_empties_without_a_server`, `capsule-cli/src/trash/tests.rs::an_asset_that_cannot_be_purged_leaves_the_run_partial`, `capsule-cli/src/trash/tests.rs::an_asset_that_cannot_be_sized_stops_neither_the_listing_nor_the_others`.
- :rule[P7]: the bytes named are the bytes freed, a shared original counts with its last entry, and without an answer nothing goes. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purge_frees_the_bytes_it_was_sized_at`, `capsule-library/src/lifecycle/organize/trash/tests.rs::an_original_two_albums_share_is_freed_with_the_second_entry`, `capsule-cli/src/trash/tests.rs::the_question_names_the_count_and_the_bytes`, `capsule-cli/tests/json_contract.rs::trash_json_lists_restores_and_empties_without_a_server`.
- :rule[P8]: a purge changes no byte of a record, which still names the asset, and a library whose record was deleted opens with its photos. `capsule-library/src/import/record/tests.rs::a_purge_leaves_the_record_as_it_was`.
- :rule[R1]: a delete aborts the asset's open sessions and no other's, a push plans nothing of a trashed asset, and a restored one is planned again. `capsule-cli/src/remote/tests.rs::a_delete_aborts_the_assets_open_upload_sessions_before_sending_the_delete`, `capsule-cli/src/remote/tests.rs::a_trashed_asset_is_skipped_by_a_push`, `capsule-cli/src/remote/tests.rs::a_push_sends_a_live_assets_records_after_its_indexed_create`.
- :rule[R3]: a delete heard from a peer puts the asset in the trash, where no push plans it. `capsule-library/src/lifecycle/backup/tests.rs::a_delete_heard_from_a_peer_holds_the_asset_in_the_trash`, `capsule-cli/src/remote/tests.rs::a_trashed_asset_is_skipped_by_a_push`.
- :rule[R4]: the trash keeps the original until the purge, and only confirmed custody releases one earlier. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_keeps_the_original_until_the_purge`, `capsule-library/src/library/storage_verify/tests.rs::destructive_paths_gate_on_custody`.
- :rule[H1]: a record of an asset the feed does not list is held. `capsule-sdk/src/albums/op_wire/tests.rs::an_asset_the_server_has_not_indexed_is_held`, `capsule-cli/src/remote/tests.rs::a_delete_of_an_asset_the_server_has_not_indexed_is_held`, `capsule-cli/src/remote/tests.rs::a_live_assets_records_wait_for_its_create_to_be_indexed`.
- :rule[H2]: exactly the records after the server's head go, in order, once, and none when the feed cannot be read. `capsule-sdk/src/albums/op_wire/tests.rs::an_indexed_asset_is_sent_the_stretch_after_the_servers_head`, `capsule-cli/src/remote/tests.rs::a_push_sends_a_held_delete_once_the_create_is_indexed`, `capsule-cli/src/remote/tests.rs::an_unreadable_feed_sends_nothing_and_fails_transiently`.
- :rule[H3]: a bundle carries the create, whatever follows it, and the rest goes once the create is listed. `capsule-library/src/lifecycle/upload/tests.rs::a_bundle_carries_the_create_record_after_a_delete_and_a_restore`, `capsule-cli/src/remote/tests.rs::a_push_sends_a_live_assets_records_after_its_indexed_create`.
- :rule[H4]: the first edit keeps the blob the create binds, and the create uploads with it. `capsule-library/src/lifecycle/provenance/tests.rs::the_first_edit_keeps_the_create_blob_and_later_writes_leave_it`, `capsule-library/src/lifecycle/upload/tests.rs::an_edited_assets_bundle_carries_the_blob_its_create_binds`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purge_leaves_no_original_derivative_or_cache_file_and_keeps_provenance`.
- :rule[H4.1]: with no copy of that blob there is no upload to begin. `capsule-library/src/lifecycle/upload/tests.rs::a_create_whose_blob_no_copy_answers_is_refused`, `capsule-cli/src/remote/tests.rs::an_indexed_create_with_no_kept_blob_is_skipped_and_fails_once_unlisted`.
- :rule[H4.2]: a create the server holds is skipped, and the edit after it is sent. `capsule-cli/src/remote/tests.rs::a_push_skips_an_indexed_create_an_edit_superseded_and_sends_the_edit`.
- :rule[H5]: held records go from the tombstone, with the window the purge signed. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_purged_asset_keeps_its_whole_chain_across_a_reopen`, `capsule-cli/src/remote/tests.rs::a_push_sends_a_purged_assets_held_records_from_its_tombstone`.
- :rule[H6]: a restore follows its held delete in one delivery. `capsule-sdk/src/albums/op_wire/tests.rs::an_indexed_asset_is_sent_the_stretch_after_the_servers_head`, `capsule-cli/src/remote/tests.rs::a_restore_after_a_held_delete_sends_the_delete_then_the_restore`.
- :rule[H7]: only a restore of a delete that asks for no time is withheld, with that delete and all that follows. `capsule-sdk/src/albums/op_wire/tests.rs::only_a_restore_of_a_held_delete_that_asks_for_no_time_is_withheld`, `capsule-sdk/src/albums/op_wire/tests.rs::a_restore_is_judged_against_the_delete_it_undoes`, `capsule-sdk/src/albums/op_wire/tests.rs::a_delete_after_a_withheld_restore_is_withheld_too`, `capsule-cli/src/remote/tests.rs::a_restore_of_a_held_delete_with_no_window_is_withheld`.
- :rule[H8]: a delete and its restore go whatever the server's clock says, and the original stays either way. `capsule-sdk/src/ffi/ops/tests.rs::a_held_delete_and_its_restore_are_sent_whatever_the_servers_clock`, `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_keeps_the_original_until_the_purge`.

A redaction that fails is reported and the delete still goes: `capsule-cli/src/remote/tests.rs::a_failed_redaction_is_reported_and_the_delete_still_sent`.

## Gaps

Redaction in the apps [#1698](https://github.com/Capsulsaurus/Capsule/issues/1698).
