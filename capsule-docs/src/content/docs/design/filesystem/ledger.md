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

U4. When a `delete` was ignored, the owner moves to a new sync epoch. The client that holds the signed delete then announces it again (:rule[E6]).

:::

The table is closed: it names every kind of entry. "Covered" means that a signature on the entry itself or on a later one was verified.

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

`capsule-server rebuild` reconstructs the index from the ledger and the blobs, into an empty schema or beside a restored backup. Replay runs in ledger order and writes each row the way the index's own writes would have.

:::rules[Rebuild]{complete}

R1. It is a dry run unless given `--apply`, is idempotent, and exits non-zero on a fault.

R2. Each owner's chain is verified first, signatures when the host holds the attestation key and links otherwise, and the report says which. A break stops that owner at its last good entry; other owners continue.

R12. What a break hides is kept. The rows after it are not restored, so their blobs have no reference, and collection stops for the whole server until every ledger verifies (:rule[design/filesystem/server#GC9]). A cut ledger verifies again once `rebuild --apply` has moved its anchor. A signature that fails has no such repair: the ledger comes back from a backup, or is read by the build that signed it. Where neither exists, an operator accepts the break by name (:rule[design/filesystem/server#GC10]).

R3. A row the index already holds is compared and never overwritten.

R4. Each manifest's device signature is verified against the directory version in force at its entry: by ledger order within one ledger, by the server's recorded clock across two. A device added later fails, one revoked later does not, and no manifest timestamp is compared.

R5. A manifest that fails, or falls under a version with no usable copy, is reported and its asset not restored. If the index lacks that row the owner moves to a new sync epoch, so a client that holds the manifest can re-announce it.

R6. An op with no recorded position is replayed only if it chains onto a head the row can have had, or is a checkpoint that stands for it, and a restore only if no confirmed purge precedes it. A checkpoint that leaves out a record its run links to is never followed on its own word. The album-wide epoch check (invariant 18) is not re-run. A replayed checkpoint leaves the asset live. It releases nothing: its entry does not prove that the index took it, and holds are neither in the ledger nor rebuilt, so one may have kept the records. Every record of its run that the store still has stays referenced until a purge, and those it has not are left out of the row.

R13. The rebuilt row is the one the live index held after the ops it took, and references at least every record of its head's chain that the store has. An entry precedes the index's answer, so an op with no recorded position may have been refused. A later op with one decides it: the index took that op, so the row was at the record the op follows, and whatever was tried beside that is in neither the chain, the state nor the references. After the last such op the first that chains is followed.

R10. Every receipt a ledger holds, except one :rule[R11] leaves out, is filed again in the index where it is missing, and the owner's receipt chain goes on from the last one ([](/design/transfer/durability/#custody-receipts)).

R11. A receipt from an entry no signature covers is filed only if its own signature verifies, when the host holds the attestation key. One that fails, names another owner or has a version this server does not know is reported and left out, and the pass goes on with the rest.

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

E4. The server verifies a re-announced manifest with the write authority an upload's envelope passes, except the clock-drift check: the caller signed it, may write to its album, and its device is listed and unrevoked in the directory version in force now. It can restore only what its owner's devices signed.

E5. The head is walked back through the store to its `create`. A manifest or blob the store lacks is answered as missing and nothing is restored, so the client re-uploads normally. A blob filed only under other owners or albums is answered the same way, and so is a predecessor's address that holds anything but a manifest of this asset, because a manifest can name an address its signer never held.

E6. A held deletion is re-announced like any other head and restores a tombstone under the retention floor it signed. It is never refused for bytes nobody needs any more.

E7. A row behind the announced head is advanced record by record. A restore is judged by the time the owner's ledger first recorded it, so one the server received in time wins over the delete it undoes even when the row had lost it and the window has closed since. With no such entry it counts as received now: the time its device signed is not evidence, because a slow clock would reopen a closed window. A row whose head the chain does not contain, and no checkpoint in it stands for, is left alone, and a stretch holding a `replace` is answered as missing, because a replace is an upload. Derivatives are not restored; the next push re-attaches them. A checkpoint in the chain counts only under the device signature of the account that signed the `create`, and brings back an asset whose row stopped at a delete that the checkpoint replaced together with its restore (:rule[design/filesystem/server#U4]). An asset the index has no row of comes back with every replaced record that the store still has.

E8. A restore appends the ledger entries a finalization would, so a later rebuild keeps the row.

:::

## Validation

- Chain: `capsule-server/src/ledger/tests.rs::a_torn_frame_in_an_earlier_segment_is_a_hole_not_a_tail`, `capsule-server/src/ledger/replay/tests.rs::an_anchor_exposes_a_boundary_cut_with_or_without_keys`, `capsule-server/src/ledger/tests.rs::two_adapters_on_one_root_appending_concurrently_keep_one_chain`.
- Signatures: `capsule-server/src/ledger/checkpoint/tests.rs::a_quiet_ledger_is_checkpointed_once_its_entries_are_old_enough`, `capsule-server/src/ledger/replay/tests.rs::an_unvouched_entry_restores_and_never_removes`, `capsule-server/src/ledger/rebuild/tests.rs::an_unsigned_delete_is_reported_and_its_asset_comes_back`.
- Anchor: `capsule-server/src/ledger/anchored/tests.rs::a_ledger_behind_or_against_its_anchor_takes_no_appends_until_reanchored`, `capsule-server/src/ledger/rebuild/tests.rs::an_anchor_mismatch_is_not_reanchored`.
- Rebuild: `capsule-server/src/ledger/rebuild/tests.rs::dropping_the_index_and_rebuilding_matches_the_original_and_a_rerun_changes_nothing`, `capsule-server/src/ledger/rebuild/tests.rs::a_tampered_ledger_stops_only_its_own_owner`, `capsule-server/src/ledger/rebuild/tests.rs::a_lost_ledger_tail_bumps_the_epoch_and_numbers_the_row_above_the_head`, `capsule-server/src/ledger/rebuild/tests.rs::a_receipt_that_cannot_be_filed_is_reported_and_the_rest_are_filed`. Checkpoints: `capsule-server/src/sync/reannounce/tests.rs::a_rebuild_keeps_the_records_of_a_checkpoint_the_index_never_took`, `an_unrecorded_checkpoint_is_replayed_and_releases_nothing`, `a_rebuild_keeps_what_a_hold_kept`, `a_replay_never_follows_a_checkpoint_that_leaves_a_record_out`. Any order of writes, refusals, crashes and late arrivals: `capsule-server/src/sync/reannounce/tests/model.rs::a_rebuild_equals_the_live_row_whatever_the_history`.
- Purges: `capsule-server/src/ledger/rebuild/tests.rs::a_confirmation_never_confirms_a_concurrent_pass_s_refused_purge`.
- Re-announce: `capsule-server/src/sync/reannounce/tests.rs::write_authority_is_decided_as_an_upload_decides_it`, `capsule-server/src/sync/reannounce/tests.rs::a_held_delete_restores_its_row_as_a_tombstone`, `capsule-server/src/sync/reannounce/tests.rs::what_the_store_holds_at_a_named_predecessor_is_not_told`, `capsule-server/src/sync/reannounce/tests.rs::a_lost_row_comes_back_with_the_replaced_records_still_stored`, `capsule-server/src/sync/reannounce/tests.rs::a_restore_received_in_time_is_taken_after_the_window`.
- Clients: `capsule-sdk/src/sync/position/tests.rs::a_higher_epoch_resyncs_from_the_start_to_the_end_of_the_feed`, `capsule-sdk/src/ffi/tests/sync.rs::ffi_reannounce_sends_what_the_feed_does_not_list`, `capsule-cli/src/remote/tests.rs::a_resync_does_not_take_back_a_held_delete`.
- Not tested: a failing flush on append, and the whole path from a lost disk to a resynced client.

## Gaps

None known.
