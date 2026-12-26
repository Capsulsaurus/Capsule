---
title: Owner Ledger and Rebuild
description: The signed, append-only log that lets a server rebuild its index from blobs alone, and what it cannot prove
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:75629b98b1c4b526742b368ab5a8271b3946432a0c933ed8b9f43697c17e4ddb
  basis: sha256:e7017d951b64b4d13662eb5542f7061393423a57575176f078be95ae9f8f6a5c
governs:
  - capsule-server/src/ledger
  - capsule-server/src/sync/reannounce.rs
  - capsule-server/src/sync/reannounce
  - capsule-sdk/src/sync/reannounce.rs
---

A blob names everything about a photo except two facts: who owns it, and in what order the server accepted it. If those lived only in PostgreSQL, losing the database would turn a library into a heap of anonymous files. The owner ledger writes them beside the blobs, so the index is a projection that can be rebuilt rather than the only copy.

## Risk

The database is lost, corrupt, or restored from an old backup. The disk under the ledger lost its last writes. Someone with disk access edited history. A rebuild must recover what is provable, must never invent what is not, and must tell the two apart.

Limits. A ledger cut exactly at an entry boundary is a valid shorter chain, seen only against an anchor kept in the database, so a loss of both hides it. A holder of the attestation key can rewrite everything consistently. Without that key a rebuild checks links and positions only. And it recovers asset facts alone: accounts, credentials, escrow and sealed identities, share links, drops, moderation and cohorts come only from the PostgreSQL backup. **Back up PostgreSQL and the blob root together** ([](/guides/self-hosting/#backups)).

## The Owner Ledger

```mermaid title="One finalization in the ledger"
sequenceDiagram
    participant F as Finalization
    participant L as Owner ledger
    participant I as Index
    F->>L: custody entry, fsynced
    F->>I: rows and receipt, one transaction
    alt accepted
        F->>L: indexed entry: sequence numbers, receipt
    else refused
        F->>L: refused entry
    else crashed or unanswered
        Note over L: unresolved, so a rebuild replays it
    end
```

The sequence numbers and the receipt are minted inside the index transaction, so no entry before it can hold them. That is why there are two.

::source{file="capsule-server/src/ledger/mod.rs" symbol="LedgerEvent"}

:::rules[Entries]{complete}

L1. Every entry carries its owner, its position from 1 without gaps and its predecessor's hash, so a signature by the attestation key covers every entry before it. An edited, removed, reordered or moved entry, a dropped head and a torn tail are all detected from the chain alone, up to the last signature.

L2. One entry in 64 is signed, and a ledger that goes quiet gets a signed checkpoint entry within 5 seconds, so a crash leaves at most that much history unsigned. A server that stops writes its checkpoints first. An entry of an `owner-ledger/v1` ledger carries its own signature, and one without it is a fault.

L3. An entry is appended and fsynced after the blobs it names are committed and before the index row commits. A crash leaves an entry without a row, never a row without an entry. A failed append fails the write.

L4. An indexed or refused entry resolves a custody entry, and a rebuild replays only unresolved ones. Both are best-effort: a lost one is replayed through the checks that decided it.

L5. Uploads, adoptions, lifecycle writes, retention purges and device-directory versions all append.

L6. The ledger is never rewritten. The only bytes cut are those after the last whole entry when no entry starts anywhere after them; they were never acknowledged. Damage followed by an entry refuses further appends.

L7. An `fsync` error seals the owner's ledger until a restart re-checks the tail (:rule[design/transfer#F3]). The frame is not cut back, because nothing says what reached the disk.

L8. A directory version's signed document and its identity key are attached beside the ledger before the entry that names them, so a rebuild needs nothing else to verify manifests against it.

:::

### What an unsigned entry can do

A crash can leave a ledger whose last entries no signature covers. They are linked, so nothing before them was changed, but anyone who can write the disk could have added them. Dropping them would lose photos the server had accepted, and believing them all would let a forged one delete. So a rebuild takes from them what adds and refuses what removes.

:::rules[Unsigned entries]{complete}

U1. An unsigned entry can restore and never remove. A rebuild does with each kind what the table below says, and lists every such entry in its report.

U2. A purge always carries its own signature. One without it is ignored wherever it stands, also when a later signature covers it.

U3. A host that holds no attestation key cannot check a signature. It believes a purge only at or before the entry the database's anchor confirms, and ignores one past it.

U5. No unsigned entry takes a photo out of the library or brings its purge forward. An entry of a kind that is applied can still do that by what it names: an edit that was signed in the trash, or an old `delete` uploaded again. So can one whose record the store lacks, or no directory vouches for (:rule[R5]), or names an original or metadata that the store lacks. The covered entries alone decide the row where they leave the photo live or due later and all entries together put it in the trash. They also decide it where they give a row and all entries together give none, one that is not restored, or one whose original or metadata the store lacks although the covered row's is there. The records of the rest that the store has and a directory vouches for stay referenced, the report lists their entries as ignored, and the owner moves to a new sync epoch.

U4. When a `delete` was ignored, the owner moves to a new sync epoch. The client that holds the signed delete then announces it again (:rule[E6]).

:::

An unsigned entry can still move a photo to another record its owner signed, and with it to another original or metadata, where the store has what that record names. The ledger of a server that crashed just after an older index came back reads the same, so a rebuild follows it and says that it did.

The table is closed: it names every kind of entry, and :rule[U5] stands over each row. "Covered" means that a signature on the entry itself or on a later one was verified.

| Entry                              | Covered                  | Not covered                                                                                           |
| ---------------------------------- | ------------------------ | ----------------------------------------------------------------------------------------------------- |
| `custody`                          | Applied                  | Applied and reported. The manifest it names must still verify (:rule[R4])                             |
| `indexed`                          | Applied                  | Applied and reported                                                                                  |
| `receipt`                          | Applied                  | Applied and reported if its own signature verifies, else left out and reported (:rule[R11])           |
| `directory`                        | Applied                  | Applied and reported. The document must still verify                                                  |
| `lifecycle`, a metadata edit       | Applied                  | Applied and reported, unless the asset's `delete` was ignored: then ignored and reported              |
| `lifecycle`, a restore from trash  | Applied                  | Applied and reported, unless the asset's `delete` was ignored: then ignored and reported              |
| `refused`                          | Applied                  | Ignored and reported. The write it refused is replayed through the checks that decided it (:rule[R6]) |
| `lifecycle`, a `delete`            | Applied                  | Ignored and reported (:rule[U4])                                                                      |
| `lifecycle`, a `purge` or `purged` | Applied if itself signed | Ignored and reported (:rule[U2], :rule[U3])                                                           |
| `checkpoint`                       | Nothing to apply         | A fault. Replay stops before it                                                                       |

### Anchor

The anchor is each owner's ledger head, position and hash, kept in PostgreSQL.

:::rules[Anchor]{complete}

A1. The anchor is recorded after an append is durable and only rises, so it never names an entry the ledger did not hold. Recording it is best-effort: a lost record weakens the check and never fakes a fault.

A2. Rebuild and the scrub verify each ledger against it, walking every owner that has a ledger or an anchor. A ledger that ends below it lost its tail; one with another entry at its position was rewritten.

A3. Before its first append per owner after a start the server makes the same check and refuses that owner's writes while they disagree, so a loss is never buried under new entries. An anchor that cannot be read leaves the append unchecked.

A4. Only `rebuild --apply` lowers it, and only after reporting a cut and moving the owner to a new epoch. A rewrite keeps its anchor, which is the only evidence of it, until the operator adds `--accept-rewrites`.

:::

### Purges

A purge must survive a rebuild, and a purge the index refused must not.

:::rules[Ledgered purges]{complete}

P1. A purge entry precedes the index write. A second entry, naming the first's position, follows only once the index answers that the purge committed.

P2. A rebuild empties a tombstone only for a confirmed purge, at the purge entry's position. A refused purge is never confirmed, so a restore that won the race keeps its references whatever order the two reached the ledger.

P3. A lost confirmation keeps references to bytes that may be gone, which a rebuild reports as dangling rather than losing.

:::

### Concurrent appenders

:::rules[Two writers]{complete}

C1. The server and an operator's `purge --apply` both append. Each holds an exclusive file lock on the owner's lock file from reading the tail to the fsync, and re-reads the tail when another process has appended.

C2. A scan takes the lock shared, read-only, and never creates the file, so a scrub leaves nothing behind whatever user runs it.

:::

## Rebuild

`capsule-server rebuild` reconstructs the index from the ledger and the blobs, into an empty schema or beside a restored backup. It reads the entries in ledger order, orders the ops of each asset by the positions the index gave them (:rule[R15]), and writes the row that the index's own writes would have left.

:::rules[Rebuild]{complete}

R1. It is a dry run unless given `--apply`, is idempotent, and exits non-zero on a fault.

R2. Each owner's chain is verified first, signatures when the host holds the attestation key and links otherwise, and the report says which. A break stops that owner at its last good entry; other owners continue.

R12. What a break hides is kept. The rows after it are not restored, so their blobs have no reference, and collection stops for the whole server until every ledger verifies (:rule[design/filesystem/server#GC9]). A cut ledger verifies again once `rebuild --apply` has moved its anchor. A signature that fails has no such repair: the ledger comes back from a backup, or is read by the build that signed it. Where neither exists, an operator accepts the break by name (:rule[design/filesystem/server#GC10]).

R3. A row the index already holds is compared and never overwritten.

R4. Each manifest's device signature is verified against the directory version in force at its entry: by ledger order within one ledger, by the server's recorded clock across two. A device added later fails, one revoked later does not, and no manifest timestamp is compared.

R5. A manifest that fails, or falls under a version with no usable copy, is reported and its asset not restored, unless no signature covers its entry (:rule[U5]). If the index lacks that row the owner moves to a new sync epoch, so a client that holds the manifest can re-announce it.

R6. An op with no recorded position is replayed only after every op that has one, and only if it chains onto the head reached. A restore or a checkpoint is not replayed after a confirmed purge. The album-wide epoch check (invariant 18) is not re-run. A checkpoint with no position is followed only when no other op goes on from the head, and never when it leaves out a record that its run links to, unless the store has lost the head's own record. One exception outranks the other ops, and does not need a linked run: a checkpoint that a lost record shows was taken (:rule[R15]). A replayed checkpoint leaves the asset live.

R15. The positions order the ops of an asset: the op with the highest one is the head, and the state, the retention floor and the named blobs are those of the records the head follows. An op that the index numbered was accepted, and so was every op it follows. Three things outrank the number. A row that was announced or uploaded again starts at that `create`, because the index had lost it. An upload shows it by its answers: the `create`, which had a number before, is answered without one, and another blob it names gets one. The answers are read in the order they came, because two devices may push the photo at once, and the row is there from the last of them. Where only the last of these answers is missing and the others came without a number, the row counts as uploaded again too, even after a purge: a photo that came back is not collected, and one that was purged is at worst live until it is deleted again. An op sent after a higher number was answered was numbered by an index restored from an older backup, and wins. An op that the head already follows is a retry and moves nothing, unless its number is one the asset never had, or the head only stands for it by a checkpoint and the ledger had not seen it before. An op whose record the store has lost keeps its place in the order, and one that nothing answered either stands below every op with a higher number than the op that names it. Of several entries of one record, an op follows one with a lower number than its own. An op may name a record that the ledger has no entry of. It then follows the newest op of the head's chain that has a lower number. Where none has, an older index came back, and it follows what another op on the same record follows, or else the last head with a lower number. The original is the one its own record signs. A confirmed purge found the photo in the trash, so a `delete` that nothing answered stands below the lost record that came after it. The ledger cannot say everything. An older index that takes an op of the head's chain again, under a number the asset has had or an earlier try without an answer may have got, reads as a retry, and an op that index lost stays the head, until the next new op decides it. The answer to a retry shows that such an index holds that op, not what it holds after it. The answer to a retry a month late carries the asset's number of that day, and reads as new where the ledger never recorded that number. An older index that takes a `delete` again answers as to a retry too, and the window counts from the later one (:rule[R14]). Only a checkpoint or a purge lets go of a record. So where no purge explains that the store has lost the head's own record, the index has a checkpoint that stands for it: one that nothing answered, or an older index came back that had it. The row is then at the last write known to have followed the last such checkpoint, or at the checkpoint itself, and an op that nothing answered is followed only from there. In the same way, a checkpoint that nothing answered was taken where the store has lost a record that it stands for and neither another checkpoint nor a purge asked for since explains that: it is then the head, before any other op without an answer. A lost record takes with it the name of the metadata blob it brought, and the row names the one before it. Whatever the order, a rebuild releases nothing (:rule[R16]).

R16. A rebuild releases nothing. Every record of an accepted op, every record those follow and every record a checkpoint stands for stays referenced while the store has it, whatever the live row held: the ledger has no holds, and an older index may have come back. A record too many is stored until the next live checkpoint that names it or a purge. A record too few would break a chain. Only a confirmed purge ends references, but not those of a checkpoint accepted after it, nor those of a row that was announced or uploaded again after it or that the positions show came back older, nor those of a row that was deleted and restored again since. The index takes that of an emptied row as well, but after an older index came back the ledger reads the same and the photo is live. The row that a confirmed purge emptied stays in the trash even when the delete is gone from the store, and its retention floor is then the time of the purge. Nothing of the photo is left, so that deadline decides nothing. When the ledger lacks the purge's answer as well as the delete's, the asset is rebuilt live, with what the store still has. So is one whose last known `delete` may have been undone by a restore that nothing answered, where that restore's record or the one after it is lost: a photo that is wrongly in the trash is purged. A photo in the trash may be rebuilt live as well where an older index came back and the store has lost the `delete`: it is kept until it is deleted again. A purged row whose `create` is gone from the store as well may be rebuilt at an older head. It may come back live, with what the store still has, where an index from before the purge was put back, or where the photo had come back since and the ledger does not show that the index which had it is gone. A purge that found the row of an older index reads as one that found the last `delete`, where nothing answered that, and the row then stands at that `delete`. An op that nothing answered is not kept when a purge took the only record that names it.

R17. What the replay drops is remembered as the index would have remembered it (:rule[design/share-links#S8]). `rebuild --apply` records every address the ledger says an asset referenced and its row does not reference now, also for a row the index already had and for a purged asset that gets none. An address that only an op without an answer names is left out unless a later op shows that the index took it, because the index may have refused that op and its writer chose the name. The metadata blob of an edit whose record the store has lost has no name left, and is not recorded.

R10. Every receipt a ledger holds, except one :rule[R11] leaves out, is filed again in the index where it is missing, and the owner's receipt chain goes on from the last one ([](/design/transfer/durability/#custody-receipts)).

R11. A receipt from an entry no signature covers is filed only if its own signature verifies, when the host holds the attestation key. One that fails, names another owner or has a version this server does not know is reported and left out, and the pass goes on with the rest.

R13. A restored row comes back under the hold its owner's moderation record still shows, and the report names it. The record is in the database and not in the ledger, so a rebuild without its backup restores a photo that was taken down as served, and the operator places the hold again. A row the index already serves although the record holds it is reported as a fault and not written.

R14. A photo is never due for purging before the live row had it due, and may be due later. A `delete` that is ledgered more than once counts its window from the latest try, because the ledger does not say which one the index took: the first may have had no answer, and an older index may have taken it again. Where a record between two deletes is lost, the first may have been undone before the second came, and the later end of the two holds. A `delete` whose record is lost, and with it the length of its window, has no deadline until a purge is asked for: the photo stays in the trash. An op that nothing says was applied is undone when the next recorded op chains onto the head before it, and that one is judged with the deadline that ran there. Where two such ops compete and nothing settles it, the later end holds.

R7. Quota attribution is recomputed. References need nothing: they are a query over the restored rows.

R8. Orphans, entries naming missing blobs and purged tombstones are reported. A structurally invalid manifest is quarantined with its reason unless a row references it, and a record from a newer client is left in place.

R9. Every manifest a rebuild or scrub reads goes through one parser, which refuses oversized input, checks that a record and the manifest inside it agree, and is fuzzed.

:::

## Sync Epoch and Client Re-Announce

Rebuilt rows keep the numbers their entries carry, so clients' cursors stay valid. When a rebuild cannot prove the sequence complete it must not pretend. It starts a new **epoch**, and clients, which hold signed manifests of their own, help restore the rest.

:::rules[Epochs]{complete}

E1. A rebuild that cannot prove the sequence numbers the unplaced rows above every number in use and increments the owner's epoch.

E2. A cursor from an older epoch is refused `error.sync.cursor_stale`. The client drops its cursors, resyncs from zero, discards nothing, and follows only to an epoch above the one it persisted ([](/design/sync/#cursor-authenticity-and-anti-rewind)).

E3. After an epoch change a client that holds a library re-announces the signed manifests it holds whose assets the feed omits or lists behind its own head. Manifests only, no bytes.

E4. The server verifies a re-announced manifest with the write authority an upload's envelope passes, except the clock-drift check: the caller signed it, may write to its album, and its device is listed and unrevoked in the directory version in force now. It can restore only what its owner's devices signed. Every other record of the chain is only bytes the store holds, so the account it names is not taken for its signer (:rule[design/authorization#D4]).

E5. The head is walked back through the store to its `create`. A manifest or blob the store lacks is answered as missing and nothing is restored, so the client re-uploads normally. A blob filed only under other owners or albums is answered the same way, and so is a predecessor's address that holds anything but a manifest of this asset, because a manifest can name an address its signer never held.

E6. A held deletion is re-announced like any other head and restores a tombstone. Its window starts at the re-announcement, since the time the lost server received it is gone, which can only keep the photo longer. It is never refused for bytes nobody needs any more. Every delete and restore of the chain counts, also one before the newest metadata: a photo that was edited in the trash comes back in the trash.

E7. A row behind the announced head is advanced record by record. A restore that comes after the window of its delete is judged by the time the owner's ledger first recorded it, read once for a request, so one the server received in time wins over the delete it undoes even when the row had lost it and the window has closed since. With no such entry it counts as received now: the time its device signed is not evidence, because a slow clock would reopen a closed window. A row whose head the chain does not contain, and no checkpoint in it stands for, is left alone, and a stretch holding a `replace` is answered as missing, because a replace is an upload. Derivatives are not restored; the next push re-attaches them. A checkpoint in the chain counts only under the device signature of the account that signed the `create`, and brings back an asset whose row stopped at a delete that the checkpoint replaced together with its restore (:rule[design/filesystem/server#U4]). An asset the index has no row of comes back at the announced head, with every replaced record that the store still has, and its chain is ledgered again from the `create` (:rule[R15]).

E8. A restore appends the ledger entries a finalization would, so a later rebuild keeps the row.

E9. A re-announced row comes back held as :rule[R13] says of a rebuilt one.

:::

## Validation

- Chain: `capsule-server/src/ledger/tests.rs::a_torn_frame_in_an_earlier_segment_is_a_hole_not_a_tail`, `capsule-server/src/ledger/replay/tests.rs::an_anchor_exposes_a_boundary_cut_with_or_without_keys`, `capsule-server/src/ledger/tests.rs::two_adapters_on_one_root_appending_concurrently_keep_one_chain`.
- Signatures: `capsule-server/src/ledger/checkpoint/tests.rs::a_quiet_ledger_is_checkpointed_once_its_entries_are_old_enough`, `capsule-server/src/ledger/replay/tests.rs::an_unvouched_entry_restores_and_never_removes`, `capsule-server/src/ledger/rebuild/tests.rs::an_unsigned_delete_is_reported_and_its_asset_comes_back`. :rule[U5]: `capsule-server/src/ledger/rebuild/tests.rs::an_entry_no_signature_covers_never_undoes_a_restore`, `capsule-server/src/ledger/rebuild/tests.rs::an_entry_no_signature_covers_never_takes_a_photo_away`, `capsule-server/src/ledger/rebuild/order/tests.rs::what_no_signature_covers_takes_nothing_from_the_photo`.
- Anchor: `capsule-server/src/ledger/anchored/tests.rs::a_ledger_behind_or_against_its_anchor_takes_no_appends_until_reanchored`, `capsule-server/src/ledger/rebuild/tests.rs::an_anchor_mismatch_is_not_reanchored`.
- Rebuild: `capsule-server/src/ledger/rebuild/tests.rs::dropping_the_index_and_rebuilding_matches_the_original_and_a_rerun_changes_nothing`, `capsule-server/src/ledger/rebuild/tests.rs::a_tampered_ledger_stops_only_its_own_owner`, `capsule-server/src/ledger/rebuild/tests.rs::a_lost_ledger_tail_bumps_the_epoch_and_numbers_the_row_above_the_head`, `capsule-server/src/ledger/rebuild/tests.rs::a_receipt_that_cannot_be_filed_is_reported_and_the_rest_are_filed`. :rule[R16]: `capsule-server/src/ledger/rebuild/tests.rs::a_record_that_an_accepted_op_follows_stays_whoever_signed_it`. Checkpoints: `capsule-server/src/sync/reannounce/tests.rs::a_rebuild_keeps_the_records_of_a_checkpoint_the_index_never_took`, `an_unrecorded_checkpoint_is_replayed_and_releases_nothing`, `a_rebuild_keeps_what_a_hold_kept`, `a_replay_never_follows_a_checkpoint_that_leaves_a_record_out`. The order of ops: `capsule-server/src/sync/reannounce/tests/order.rs::a_row_announced_again_after_it_was_lost_is_rebuilt_at_the_record_announced`, `an_edit_accepted_after_an_older_backup_came_back_outlives_the_lost_delete`, `concurrent_writes_are_ordered_by_their_numbers`, `a_photo_uploaded_again_after_its_row_was_lost_is_rebuilt_live`, `a_photo_uploaded_again_side_by_side_is_rebuilt_live`, `an_answered_retry_never_makes_a_stale_checkpoint_the_head`. Generated histories of writes, replaces, refusals, crashes, late and concurrent arrivals, purges, lost rows and restored backups: `capsule-server/src/sync/reannounce/tests/model.rs::a_rebuild_equals_the_live_row_whatever_the_history`, `a_rebuild_equals_the_live_row_where_it_once_did_not`.
- Dropped addresses, :rule[R17]: `capsule-server/src/ledger/rebuild/tests.rs::a_rebuild_remembers_the_addresses_an_asset_dropped`.
- Purges: `capsule-server/src/ledger/rebuild/tests.rs::a_confirmation_never_confirms_a_concurrent_pass_s_refused_purge`.
- Re-announce: `capsule-server/src/sync/reannounce/tests.rs::write_authority_is_decided_as_an_upload_decides_it`, `capsule-server/src/sync/reannounce/tests.rs::a_held_delete_restores_its_row_as_a_tombstone`, `capsule-server/src/sync/reannounce/tests.rs::an_update_over_a_delete_restores_a_tombstone`, `capsule-server/src/sync/reannounce/tests.rs::what_the_store_holds_at_a_named_predecessor_is_not_told`, `capsule-server/src/sync/reannounce/tests.rs::a_forged_delete_under_another_writers_head_purges_nobodys_photo_early`, `capsule-server/src/sync/reannounce/tests.rs::a_writer_who_claims_a_lost_photo_does_not_become_its_creator`, `capsule-server/src/sync/reannounce/tests.rs::a_lost_row_comes_back_with_the_replaced_records_still_stored`, `capsule-server/src/sync/reannounce/tests.rs::a_restore_received_in_time_is_taken_after_the_window`.
- Holds and deadlines: :rule[R13], :rule[R14] and :rule[E9]: `capsule-server/src/ledger/rebuild/tests.rs::a_photo_that_was_taken_down_is_rebuilt_held`, `capsule-server/src/ledger/rebuild/tests.rs::a_retried_delete_is_never_due_earlier_than_the_index_has_it`, `capsule-server/src/ledger/rebuild/order/tests.rs::a_delete_answered_twice_counts_from_its_latest_try`, `capsule-server/src/ledger/rebuild/tests.rs::an_op_that_was_never_applied_moves_no_deadline`, `capsule-server/src/sync/reannounce/tests.rs::a_photo_that_was_taken_down_comes_back_held`.
- Clients: `capsule-sdk/src/sync/position/tests.rs::a_higher_epoch_resyncs_from_the_start_to_the_end_of_the_feed`, `capsule-sdk/src/ffi/tests/sync.rs::ffi_reannounce_sends_what_the_feed_does_not_list`, `capsule-cli/src/remote/tests.rs::a_resync_does_not_take_back_a_held_delete`.
- Not tested: a failing flush on append, and the whole path from a lost disk to a resynced client.

## Gaps

None known.
