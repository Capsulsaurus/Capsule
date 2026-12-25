---
title: Transfer Protocol
description: The bidirectional, content-addressed protocol that moves encrypted blob bytes between Capsule clients and their home server
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:eb0144ca539b7dac643be56dea26f9627dea517bc886e1960f213b791df475e0
  basis: sha256:3113967803bf00e3ad21ff95ab8c648a5b9deb18d29942a24f03de77a66b8310
governs:
  - capsule-server/src/upload
  - capsule-server/src/serve
  - capsule-sdk/src/upload.rs
  - capsule-sdk/src/upload
  - capsule-sdk/src/fetch.rs
  - capsule-sdk/src/fetch
---

A photo leaves a phone as ciphertext, crosses a connection that may die at any byte, and must then exist on a server's disk before the phone deletes it. The transfer protocol is the contract for that journey, in both directions. It is Capsule's own and claims no compatibility with a generic upload protocol.

| Page                                | Covers                                                                       |
| ----------------------------------- | ---------------------------------------------------------------------------- |
| [](/design/transfer/upload/)        | Upload sessions, chunk admission, finalization, error codes                  |
| [](/design/transfer/upload-client/) | The client half: recovery, source guards, chunk sizing, staged tiers, queues |
| [](/design/transfer/download/)      | Ranged fetch, who may fetch, what to show when a representation is missing   |
| [](/design/transfer/durability/)    | When a client may release its own copy, storage verdicts, receipts           |
| [](/design/transfer/scheduler/)     | Transfer order across both directions (unbuilt)                              |

The metadata feed that tells a client what exists is [](/design/sync/). Wire shapes are the OpenAPI contract ([](/reference/api/)); these pages fix the semantics a schema cannot express.

## Threat

The server never holds a key, so it cannot look at a photo and see that it is damaged. Every integrity claim must rest on hashes and signatures, checked by whichever side can check them. Three failures matter most: the server acknowledges bytes that never reached the disk, an index row names bytes that are gone, and a client deletes the only good copy because it trusted either.

Two limits hold whatever the code does. No software can detect storage that acknowledges a flush and then loses it (:rule[A1]). And a malicious server can always delete what it holds: the protocol makes that provable ([](/design/transfer/durability/#proof-of-loss)), not impossible.

## Flow

```mermaid title="Upload, sync and release flow"
flowchart TB
    bundle["Uploader encrypts<br/>and signs bundle"]:::client
    finalize["Finalize: claim, re-hash, envelope,<br/>commit, ledger, index + receipt"]:::server
    store[("Blob store +<br/>asset index")]:::store
    feed["Sync feed advances"]:::server
    other["Other devices"]:::client
    release["Release local original"]:::accent
    bundle -->|"POST /v1/upload,<br/>PATCH chunks"| finalize
    finalize --> store
    store --> feed
    feed -->|"GET /v1/sync<br/>(metadata)"| other
    store -->|"GET /v1/blob/{hash}<br/>(ranged, per tier)"| other
    bundle -->|"POST /v1/storage/verify<br/>+ receipt"| release
```

The order is the safety argument. Bytes become durable before they are acknowledged, reach their address before a row names them, and are named by a row before a receipt exists. A crash between any two steps therefore leaves something extra, never something missing: an unnamed file is collectable, while a row naming nothing is data loss.

## Invariants

Code and tests cite these by number.

:::rules[Transfer invariants]{complete}

I0. The server never holds a key. Every byte it moves is opaque ciphertext except the signed manifests, which are server-visible by design.

I1. Blobs are immutable and content-addressed. A blob is named by the hash of its stored bytes ([](/design/cryptography/primitives/)); bytes at an address never change, and identical bytes are one object.

I2. The wire is strict. A request that violates the contract is rejected with a machine-readable `error.*` code, never silently corrected or partially honoured.

I3. A chunk is acknowledged only after it is durably committed: the server fsyncs the staged range and records it before answering `204`, and no write touches a committed byte.

I4. Finalize re-hashes before commit. The server recomputes the content hash over the staged bytes and re-runs the envelope checks before the blob takes its address. A mismatch is corruption, never retried by the server.

I5. An index row never points at a missing blob: the blob is committed by atomic rename and directory fsync before any row references it. The collector cannot remove it in between (:rule[design/filesystem/server#GC5]).

I6. Custody and receipt are one fact. A receipt is written in the transaction that indexes the committed blob; neither exists without the other.

I7. A client releases a local original only on server custody, when every condition of [](/design/transfer/durability/#verify-before-destroy) holds.

I8. Resume is driven by server truth, not client state. The committed set comes from `HEAD`, a session in flight from re-creating it, held blobs from the sync feed or a storage verdict. Client queues are rebuildable caches.

I9. Every transfer step is idempotent. Re-creating a session, re-sending a chunk, re-finalizing, re-fetching a range and re-verifying all converge on the same state.

I10. Every session terminates. A session is driven to `Completed` or `FailedProcessing`, or discarded, and no staged file or reserved row outlives it by more than minutes.

I11. The server never produces manifest bytes. Manifests travel as blobs and are served verbatim.

I12. Semantics never depend on the transport. Every operation means the same over HTTP/1.1, HTTP/2 and HTTP/3, and correctness survives the loss of any connection at any moment ([](/design/networking/#http-transport)).

I13. No request waits on unbounded server work. A request answers with the state as it stands; finalization and other long work run detached and are observed through `HEAD`.

:::

## Failure Model

A fault may refuse a write or cost a re-transfer. It never silently loses or corrupts data ([](/design/versioning/#system-invariants)). Where a fault has already destroyed a copy, the design detects it, says so, and repairs from any copy that survives. All of this rests on four assumptions about the storage underneath.

### Assumptions

:::rules[Storage assumptions]{complete}

A1. A completed `fsync` is durable: once it returns success, that file or directory survives power loss and a kernel crash. Storage that acknowledges a flush from a volatile cache breaks every durability claim here.

A2. The server's blob root and PostgreSQL's data directory sit on storage that honours flushes: no volatile write cache without power-loss protection, and no mount option that disables barriers. The full contract is [](/design/filesystem/server/#blob-root-filesystem-contract); the operator's proof is a power-cut drill ([](/guides/self-hosting/#blob-directory)).

A3. The server is the durable copy, and it is still checked. A client re-checks custody before it releases anything ([](/design/transfer/durability/#verify-before-destroy)), and the scrub re-reads stored blobs afterwards ([](/design/filesystem/maintenance/#server-side-integrity-scrub)).

A4. Client storage is losable at any time. Nothing a client holds is assumed to survive except what it has not yet handed to the server, which it keeps until custody.

:::

### Faults and Responses

A failed flush is the dangerous fault. After `fsync` reports an error the kernel may mark the lost pages clean, so a second `fsync` can succeed over data that is gone. The response is therefore never to retry the flush but to abandon the file.

:::rules[Failed flush]{complete}

F1. An `fsync` error on a staged range fails the whole session with `error.upload.storage_failed` and deletes the stage. The flush is never retried; the client re-creates the session onto a fresh file.

F2. An error while committing a blob or syncing its directory fails finalization and writes no index row. A later commit of the same address replaces whatever the rename left with freshly verified bytes.

F3. An `fsync` error on an owner-ledger append seals that owner's ledger: the process appends nothing more to it and refuses the owner's writes until a restart reads the tail back from the device and checks it against its anchor.

F4. Any of :rule[F1] to :rule[F3] marks the blob root degraded: new sessions answer `503 error.upload.unavailable`, sessions in flight fail at their next write, reads continue, and only a restart clears the mark.

F5. A client deletes a download or bundle file whose flush failed, retries the transfer from the start once, and shows a second failure as a local storage fault. A disk that is full is not a failed flush: what was flushed is kept for the next attempt.

:::

:::rules[Torn writes]{complete}

F6. Staged bytes outside the committed set are garbage, whatever the file holds, and are sent again ([](/design/transfer/upload/#chunk-rules-and-strictness)).

F7. A blob cannot be torn: it reaches its address only by renaming a file already fsynced whole.

F8. A short or zeroed frame after the last whole ledger entry is cut; damage followed by a whole entry refuses appends ([](/design/filesystem/ledger/)).

F9. A resumed download re-reads the prefix it holds and lands by rename only after the address verifies over every byte, so a torn prefix is discarded and never read as the blob ([](/design/transfer/download/#resumption-and-verification)). Library files are written by temporary file and rename throughout ([](/design/filesystem/maintenance/#atomic-writes-and-crash-recovery)).

:::

:::rules[Full disk]{complete}

F10. The blob root keeps a free-space reserve. Below it, session creation and chunk writes answer `507 error.upload.storage_full` with `Retry-After`, while finalization, ledger appends, deletes and collection still run ([](/design/quota/#enforcement-points)).

F11. A full blob root answers `507 error.upload.storage_full` wherever it is met, never an outage code, and commits nothing.

F12 (planned #1387). A client short of space keeps its partial download, pauses that class of work and sweeps only reclaimable cache. It never evicts a device-owned original, a canonical library file or a pinned representation to make room.

F13. A client staging write that cannot complete leaves the previous file in place and the asset queued. No original is released to make room for an upload's own staging.

:::

Rotted or lost bytes are found by a deep verify, the scrub, a failed read, or the client's own scheduled validation ([](/design/filesystem/maintenance/#repair)). A lost database is rebuilt from the owner ledger and the blobs, and clients re-announce what the rebuild could not prove ([](/design/filesystem/ledger/#rebuild)).

:::rules[Loss is never hidden]{complete}

F14. A committed row that names a missing blob is reported and never deleted to hide it.

F15. A client original that fails validation is re-fetched from the server if the server holds it, and shown to the user if not ([](/design/filesystem/maintenance/#repair)).

:::

### Repairing a Lost or Corrupt Blob

A content address is its own acceptance test. Any device that can produce bytes hashing to the address can restore it, and the server can check the repair without a key.

:::rules[Blob repair]{complete}

R1. A failed deep re-hash, a scrub mismatch, a read of a committed blob that errors or comes up short, or a committed address the store does not hold detects damage. A failed read first queues a re-hash of that blob.

R2. A blob that fails its re-hash or cannot be read is moved to `quarantine/` with a reason and recorded as lost. Its rows stay. From then on it is neither stored, retrievable nor durable, a fetch answers as for an address whose bytes are gone, the asset's feed entry is re-emitted with that role unheld, and the loss is logged at `ERROR`. The metadata blob and the manifest stay named in the entry, because the manifest binds them; a fetch of either says they are gone.

R3. A client that sees a held role become unheld, or a non-durable verdict for an asset it has a receipt for, re-uploads on its next push if it can produce the exact bytes: a kept ciphertext, or a deterministic re-seal of the original under the manifest's file key and nonce prefix, checked against the address before a byte is sent. Re-sealing identical plaintext puts no second plaintext under a nonce.

R4. A lost derivative is repaired the same way by a device that kept its exact bytes. When none did, it stays lost until a fresh derivative chain replaces it ([](/design/thumbnails/)).

R5. Finalizing a repair re-hashes the bytes, commits them, clears the loss record, issues a fresh receipt and re-emits the feed entry. The re-upload is an ordinary session, because a lost address is not a duplicate. The quarantined copy stays until its retention ends ([](/design/filesystem/server/#quarantine-retention)).

R6. When no device can produce the bytes, the loss stays recorded and visible and the client's receipt is its proof ([](/design/transfer/durability/#proof-of-loss)). The server never fabricates, substitutes or drops the row.

:::

### Client–Server Divergence

Client state is a cache of server truth plus the work the client has not yet handed over. Each disagreement below is found by a read the client already makes.

:::rules[Resolving a disagreement]{complete}

D1. A divergence resolves toward the server for what the server holds and toward the client for what only the client holds. Nothing is resolved by a client discarding something only it holds, or by the server inventing state.

D2. Wall-clock disagreement is never a divergence. Every deadline the server states travels as a duration and is judged on the server's clock.

:::

| Client believes                        | Server holds                            | Found by                                | Resolution                                                                                                        |
| -------------------------------------- | --------------------------------------- | --------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| A chunk is committed                   | No record of it (lost in a crash)       | `HEAD` reports less                     | Re-send; each loss charges the recovery budget                                                                    |
| A session is live                      | Nothing, or a failed session            | `404 session_not_found`, or `HEAD`      | Re-create it and restart the blob                                                                                 |
| Nothing (it crashed after create)      | A live session                          | `GET /v1/upload/sessions`               | Resume it, or cancel it if the asset was deleted                                                                  |
| Finalization is pending                | A terminal outcome                      | `HEAD`                                  | Take the outcome                                                                                                  |
| The asset is stored (it has a receipt) | The blob is missing                     | A non-durable verdict or a failed fetch | Repair above; otherwise the receipt is proof of loss                                                              |
| Its sync cursor is valid               | A rebuilt index in a new epoch          | `error.sync.cursor_stale`               | Resync from zero, discard nothing, re-announce ([](/design/filesystem/ledger/#sync-epoch-and-client-re-announce)) |
| A blob is cached on disk               | —                                       | The file is missing or fails its hash   | Evict the entry and fetch again                                                                                   |
| Its upload queue                       | —                                       | The queue was lost                      | Rebuild from the local index, the feed and the session list                                                       |
| A trashed asset is restorable          | Its window closed on the server's clock | `410` on fetch                          | Degrade to the held representation                                                                                |
| Its quota admits an upload             | The account is over its limit           | `error.quota.exceeded`                  | Pause and show it                                                                                                 |
| A courier is uploading its hand-off    | It never started                        | Today only the origin's own deadline    | Re-queue the upload ([](/design/peering/#delegation))                                                             |

## Validation

- :rule[I1]: a blob lies at the hash of its bytes, and the same bytes sent twice are one object. `capsule-server/src/blob/fs/tests.rs::a_committed_blob_lives_at_its_sharded_address_and_never_at_a_flat_one`, `capsule-server/tests/upload.rs::identical_bytes_become_one_object`.
- :rule[I2]: each broken rule of a create and of a chunk has its own status and code, and an unknown field is refused. `capsule-server/tests/upload.rs::every_creation_invariant_is_refused_with_its_status_and_code`, `capsule-server/tests/upload.rs::every_chunk_rule_is_refused_with_its_status_and_code`, `capsule-server/tests/upload.rs::an_unknown_field_is_a_client_bug_rather_than_something_to_ignore`.
- :rule[I3]: a range whose flush failed is not acknowledged, and a committed one is never written again. `capsule-server/tests/upload.rs::a_failed_flush_fails_the_session_and_the_degraded_root_opens_no_new_one`, `capsule-server/tests/upload.rs::a_committed_range_sent_again_writes_nothing_whatever_its_bytes`.
- :rule[I4]: bytes with another hash and an envelope that no longer holds each fail the session. `capsule-server/tests/upload.rs::bytes_that_do_not_hash_to_the_declaration_fail_the_session`, `capsule-server/tests/upload.rs::finalization_re_checks_the_envelope_against_the_present`.
- :rule[I5]: a stop at any step of the write order leaves no row without its blob, and a write takes a marked address back from the collector. `capsule-server/tests/upload.rs::finalization_crash_between_rename_and_commit_leaves_no_dangling_reference`, `capsule-server/tests/upload.rs::a_crash_after_the_ledger_append_leaves_an_entry_and_never_a_row`, `capsule-server/src/gc/tests.rs::a_write_claims_a_marked_address_from_the_collector`. The real binaries killed at seeded points: `capsule-e2e/tests/kill_anywhere.rs::every_seeded_kill_converges_to_durable_once_and_indexed_once`.
- :rule[I6]: a fault before the commit leaves neither row nor receipt, and one after it leaves both. `capsule-server/tests/receipts.rs::a_fault_before_the_custody_commit_leaves_neither_row_nor_receipt`, `capsule-server/tests/receipts.rs::a_fault_after_the_custody_commit_leaves_both_and_the_retry_adds_neither`.
- :rule[I7]: the gate releases only when every condition holds. `capsule-library/src/library/storage_verify/tests.rs::destructive_paths_gate_on_custody`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_without_an_intact_reread`. The rest is on [](/design/transfer/durability/#validation).
- :rule[I8]: a resume sends what the server says it lacks, and a queue is rebuilt from its own server's answer. `capsule-sdk/src/upload/tests.rs::resume_does_not_resend_bytes_the_server_already_has`, `capsule-sdk/src/staged/tests.rs::resume_re_derives_only_missing_tiers_from_server_truth`, `capsule-sdk/src/upload/queue/tests.rs::rebuild_replaces_a_lane_from_its_own_server_truth_only`.
- :rule[I9]: a create, a chunk, a finished upload and a download done again change nothing. `capsule-server/tests/upload.rs::a_duplicate_create_returns_the_active_session_and_its_offset`, `capsule-server/tests/upload.rs::a_replayed_chunk_is_a_no_op_that_answers_the_same_offset`, `capsule-server/tests/receipts.rs::a_finalized_session_refuses_a_retry_and_its_receipt_is_unchanged`, `capsule-sdk/src/fetch/tests.rs::a_complete_partial_lands_without_a_request`.
- :rule[I10]: an expired session's stage and charge go without a restart, and a session nobody finished is finished. `capsule-server/tests/upload.rs::an_expired_sessions_stage_and_charge_go_without_a_reboot`, `capsule-server/tests/upload.rs::head_finalizes_a_full_session_nobody_claimed_and_reports_it_completed`, `capsule-server/tests/upload.rs::a_finalization_an_outage_stranded_is_finished_without_a_reboot`.
- :rule[I11]: a manifest is stored and served byte for byte. `capsule-server/tests/upload.rs::a_provenance_blob_is_stored_exactly_as_it_arrived`, `capsule-server/tests/ops.rs::the_feed_serves_the_lifecycle_manifest_byte_for_byte`.
- :rule[I12]: a request reads the same over QUIC, and a transfer whose connection dies ends over TCP. `capsule-sdk/src/net/h3/route/tests.rs::a_raced_request_rides_quic_whole_and_reads_as_a_reqwest_response`, `capsule-sdk/src/net/h3/route/tests.rs::a_stalled_quic_path_re_sends_the_request_over_tcp`, `capsule-sdk/src/net/h3/transport/tests.rs::a_quic_path_that_stops_making_progress_finishes_the_transfer_over_tcp`. The server's own suites run over HTTP/1.1 alone.
- :rule[I13]: the last chunk and `HEAD` are answered while the re-hash is held. `capsule-server/tests/upload.rs::neither_the_completing_chunk_nor_head_waits_for_the_re_hash`.
- :rule[A3]: a client asks for a re-read before it releases, and a deep scrub finds bytes that rotted later. `capsule-sdk/src/verify/tests.rs::the_deep_check_is_asked_for_after_the_receipts_and_only_with_them`, `capsule-server/src/scrub/tests.rs::bit_rot_is_found_only_by_a_deep_pass`, `capsule-server/src/scrub/tests.rs::a_daily_deep_pass_reads_every_blob_within_30_days`.
- :rule[F1]: a failed flush ends the session and its stage, and the client starts a fresh one. `capsule-server/tests/upload.rs::a_failed_flush_fails_the_session_and_the_degraded_root_opens_no_new_one`, `capsule-sdk/src/upload/tests.rs::a_session_lost_to_a_storage_failure_is_recreated_and_sent_again`.
- :rule[F2]: a blob whose flush failed is neither ledgered nor indexed, and the next commit replaces it. `capsule-server/tests/upload.rs::a_recovered_claim_whose_blob_cannot_be_flushed_is_neither_ledgered_nor_indexed`, `capsule-server/src/blob/fs/tests.rs::a_commit_whose_directory_flush_failed_is_replaced_by_the_next`.
- :rule[F3]: a failed flush seals that owner's ledger alone, until a restart. `capsule-server/src/ledger/tests.rs::a_failed_flush_seals_the_owners_ledger_until_a_restart`.
- :rule[F4]: a degraded root refuses every write, goes on reading, and is clear after a restart. `capsule-server/src/blob/fs/tests.rs::a_failed_flush_degrades_the_root_until_it_is_reopened`, `capsule-server/src/ledger/tests.rs::a_failed_flush_seals_the_owners_ledger_until_a_restart`, `capsule-server/tests/upload.rs::a_failed_flush_fails_the_session_and_the_degraded_root_opens_no_new_one`.
- :rule[F5]: a refused flush starts the download over once, a second one is a local fault, and a full disk keeps what was flushed. `capsule-sdk/src/fetch/tests.rs::a_failed_flush_starts_the_download_over`, `capsule-sdk/src/fetch/tests.rs::a_second_failed_flush_is_a_local_storage_fault`, `capsule-sdk/src/fetch/tests.rs::a_full_disk_keeps_the_flushed_part_of_the_partial`.
- :rule[F6]: bytes on the stage that nothing recorded are written over by the range sent again. `capsule-server/tests/upload.rs::a_range_written_but_never_recorded_is_simply_sent_again`.
- :rule[F7]: staged bytes are not a blob until their commit, and a commit replaces whatever a crash left at the address. `capsule-server/src/blob/conformance.rs::staged_bytes_are_not_a_blob_until_they_are_committed`, `capsule-server/src/blob/fs/tests.rs::a_commit_whose_directory_flush_failed_is_replaced_by_the_next`, `capsule-server/src/blob/fs/tests.rs::a_temporary_file_left_by_a_crash_is_debris_inside_its_shard`.
- :rule[F8]: a short or zeroed tail is cut, and damage before a whole entry refuses appends. `capsule-server/src/ledger/conformance.rs::a_torn_tail_is_reported_and_cut_by_the_next_append`, `capsule-server/src/ledger/conformance.rs::a_zero_filled_tail_is_cut_by_the_next_append`, `capsule-server/src/ledger/conformance.rs::a_damaged_ledger_refuses_appends`.
- :rule[F9]: a partial whose bytes are wrong is discarded and never takes the final name, and a library file is replaced whole. `capsule-sdk/src/fetch/tests.rs::a_corrupt_partial_is_discarded_and_never_renamed`, `capsule-sdk/src/fetch/tests.rs::a_file_download_lands_by_rename_after_verifying`, `capsule-library/src/utils/paths/tests.rs::a_durable_write_replaces_the_file_whole_and_leaves_no_temporary`.
- :rule[F10]: below the reserve a create and a chunk have the `507` and a wait, and commits, records and removals still run. `capsule-server/tests/upload.rs::below_the_reserve_a_session_and_a_range_wait_and_then_land`, `capsule-server/src/blob/fs/tests.rs::below_the_reserve_only_new_upload_bytes_are_refused`.
- :rule[F11]: a full disk is `storage_full` at the create, mid chunk, at the commit and at a guest's deposit, and leaves nothing committed. `capsule-server/tests/upload.rs::a_full_disk_at_creation_is_a_507_that_leaves_no_session`, `capsule-server/tests/upload.rs::a_full_disk_mid_chunk_is_a_507_and_the_retry_at_the_same_offset_lands`, `capsule-server/tests/upload.rs::a_full_disk_at_the_finalize_commit_fails_with_storage_full`, `capsule-server/tests/drops.rs::a_full_disk_at_the_deposit_commit_is_reported_and_gives_the_link_back`, `capsule-server/src/blob/fs/tests.rs::a_full_filesystem_is_storage_full_wherever_it_is_met`.
- :rule[F13]: a file that cannot be staged leaves the one that was there. `capsule-library/src/utils/paths/tests.rs::a_durable_write_that_cannot_stage_leaves_the_old_file`. A staged upload keeps its original meanwhile: `capsule-sdk/src/verify/tests.rs::a_real_move_import_releases_its_source_through_the_resolved_verifier`.
- :rule[F14]: the scrub and the collector report a missing blob and leave its row. `capsule-server/src/scrub/tests.rs::a_missing_blob_is_a_dangling_reference_and_the_row_survives`, `capsule-server/src/gc/tests.rs::a_dangling_reference_is_reported_and_never_deleted`.
- :rule[F15]: a damaged original is set aside, fetched back when the server holds it, and named when it does not. `capsule-library/src/lifecycle/integrity/tests.rs::a_rotten_original_is_quarantined_and_put_back`, `capsule-cli/src/restore/tests.rs::a_library_check_fetches_damaged_originals_back`.
- :rule[R1]: a deep verify, a scrub, a failed read and an absent file each find the damage. `capsule-server/tests/storage.rs::a_deep_scan_catches_corruption_a_structural_check_calls_stored`, `capsule-server/src/scrub/tests.rs::bit_rot_is_found_only_by_a_deep_pass`, `capsule-server/src/loss/tests.rs::a_reported_read_failure_is_rechecked_behind_the_reader`, `capsule-server/src/scrub/tests.rs::a_missing_blob_is_recorded_as_lost`, `capsule-server/src/blob/fs/tests.rs::a_blob_the_device_cannot_read_is_quarantined`.
- :rule[R2]: the bytes go to quarantine with a reason, the loss is recorded, the entry is published again without the role, and a fetch says gone. `capsule-server/src/loss/tests.rs::damage_is_quarantined_recorded_and_published_and_a_repair_undoes_it`, `capsule-server/src/blob/fs/tests.rs::a_quarantined_blob_keeps_a_sibling_reason_record`, `capsule-server/tests/blob.rs::a_quarantined_blob_is_gone_without_a_liveness_flag`.
- :rule[R3]: the next push seals the same bytes again and is let in, and an original that changed since is refused before a byte of it goes. `capsule-e2e/tests/case_18_repair_corrupt_blob.rs::e2e_case_18_a_push_repairs_a_blob_that_rotted_on_the_server`, `capsule-sdk/src/push/tests.rs::an_originals_changed_chunk_refuses_its_read_as_a_source_change`, `capsule-library/src/lifecycle/upload/tests.rs::an_original_edited_in_place_is_refused`.
- :rule[R4]: a derivative the feed does not list is sent again from its kept bytes. `capsule-sdk/src/staged/tests.rs::resume_re_derives_only_missing_tiers_from_server_truth`. No test damages a derivative on a server and repairs it from a device.
- :rule[R5]: a repair is an ordinary upload that clears the loss, has a receipt of its own and lists the entry again. `capsule-server/tests/upload.rs::a_corrupt_blob_is_uploaded_again_like_any_other`, `capsule-server/src/loss/tests.rs::damage_is_quarantined_recorded_and_published_and_a_repair_undoes_it`.
- :rule[R6]: a loss is reported by every pass until the bytes are back, and its row stays. `capsule-server/src/scrub/tests.rs::a_damaged_blob_is_quarantined_and_stays_reported_until_it_is_back`, `capsule-server/src/scrub/tests.rs::a_missing_blob_is_a_dangling_reference_and_the_row_survives`.
- :rule[D1]: after a rebuild the client keeps what only it holds and announces it, and takes the server's word for the rest. `capsule-server/tests/sdk_client.rs::after_an_epoch_change_the_sdk_reannounces_what_the_feed_lost_and_the_index_converges`, `capsule-cli/src/remote/tests.rs::a_resync_does_not_take_back_a_held_delete`, `capsule-sdk/src/upload/tests.rs::a_range_the_server_lost_is_sent_again_before_completion`.
- :rule[D2]: a session's expiry, a hand-off's and a trash window reach the client as lengths, and a device clock moves none. `capsule-sdk/src/upload/tests.rs::create_and_head_surface_advice_and_relative_expiry`, `capsule-sdk/src/peering/delegation/tests.rs::a_hand_off_the_server_still_waits_for_takes_the_servers_deadline`, `capsule-server/tests/ops.rs::a_window_runs_from_the_receipt_whatever_the_devices_clock_says`.
- Not tested: :rule[I0], because it says what the server is never given. A test can show what one request holds, not that no key is ever in one.
- Not tested: :rule[A1], :rule[A2], :rule[A4], because they are what the design assumes of a disk. Only a power cut or a damaged disk tries the first two, and nothing here cuts power. The failed flushes above are injected, not a device's.

## Gaps

None beyond the planned rules.
