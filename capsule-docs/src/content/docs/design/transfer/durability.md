---
title: Durability
description: The gate a client passes before releasing a local original, and the verdict, receipt and proof of loss behind it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:b86c3b7da1e726296f1854885a15d000f2b6927eeb53c4145058ba0fce5999cd
  basis: sha256:f3ce14c64e3c42dee33503af2c9309e32ec98c1a897c3be5af372ab164260141
governs:
  - capsule-library/src/library/storage_verify.rs
  - capsule-library/src/library/key_pins.rs
  - capsule-library/src/library/receipts.rs
  - capsule-library/src/library/attestations.rs
  - capsule-sdk/src/verify.rs
  - capsule-core/src/crypto/receipts.rs
  - capsule-core/src/crypto/storage_attestation.rs
  - capsule-server/src/verify
  - capsule-server/src/attestation
  - capsule-server/src/routes/storage.rs
---

A phone with a full disk must be able to delete an original once it is safely stored elsewhere. That delete cannot be undone, and the server it trusts cannot see what it is storing. Finalization's `Completed` is one acknowledgement at one moment, and a valid signature says nothing about whether bytes are still on a disk. This page is the rule a client follows before it destroys anything.

## Threat

The bytes can be wrong before they leave: sealed under a bad key, so that every hash and signature passes over a photo nobody can open. They can be lost afterwards: the server crashed, rotted, or was restored from an old backup. And the server may lie, to save space or to drop one photo quietly.

The gate below answers the first two. Against a lying server it can only make the lie provable, and even that has a limit: a server can show different chains to different auditors, and nothing yet compares them. `durable` also speaks for **this home server's** storage only, never its replicas, peers or backups ([](/design/backup-recovery/)).

## Verify Before Destroy

Four independent checks stand between a local copy and its deletion. Each covers what the others cannot: the first is the only one over plaintext, the second is evidence that survives a dispute, the third says the bytes are readable now, and the fourth that the record naming them is valid.

```mermaid title="Releasing an original"
flowchart TB
    seal["Seal, then decrypt and compare<br/>before signing"]:::client
    up["Upload; server re-hashes,<br/>commits and signs a receipt"]:::server
    receipt{"Receipt verifies<br/>under the pinned key?"}:::client
    verdict{"durable, and every declared<br/>blob re-read as intact?"}:::server
    asset{"verify_asset accepts?"}:::client
    release["Release the local copy"]:::accent
    keep["Keep the bytes"]:::store
    seal --> up --> receipt
    receipt -->|yes| verdict
    verdict -->|yes| asset
    asset -->|yes| release
    receipt -->|no| keep
    verdict -->|no| keep
    asset -->|no| keep
```

:::rules[The gate]{complete}

V1. The writer opened what it sealed: before signing it decrypted every chunk and matched the source (:rule[design/cryptography/encryption#W1]). The signed manifest is the record, for the exact bytes whose address the receipt names. Bytes sealed under a wrong key, associated data or nonce pass every later check. An original without this record is retained.

V2. A custody receipt covering every declared blob is held and verifies ([](#custody-receipts)).

V3. `/v1/storage/verify` answers `durable`, lists exactly the declared blobs in order, and each per-blob fact agrees. A verdict that leaves one out or adds one retains the original.

V4. The verdict of :rule[V3] also carries `deep = intact` for every declared blob, from a check asked for after the receipts were fetched. A missing, throttled or `corrupt` deep result retains the original. An asset whose receipts are incomplete is not deep-checked, so it spends none of the budget.

V5. `verify_asset` accepts the asset ([](/design/cryptography/write-authorization/)).

V6. Every other outcome retains the bytes: a transport failure, a non-durable verdict, an unverified receipt. So a server that withholds receipts never becomes the sole holder of an only copy.

V7. A `corrupt` deep result also has the original uploaded again: the server has quarantined it and dropped it from the feed, and the next push sends what the feed does not list ([](/design/transfer/#repairing-a-lost-or-corrupt-blob)).

V8. A verdict is point-in-time. It releases nothing once 60 seconds have passed since it arrived, or once the clock has gone back; the bytes stay and the client asks again. The collector cannot delete a blob that just answered `durable` sooner than its grace window. Together these make the gate sound without a lease. A client asks for at most 100 assets at a time and acts on each answer before it asks for the next.

V9. A custody check the server could not answer is asked again with backoff, as bulk transfer is ([](/design/networking-adverse/#retry-policy-classes)): a request that was cut, any `5xx` but `501`, `408`, `425` or `429`. A `501` is final, because the server says that it does not know the question. When the session must refresh its token first, an answer to the refresh counts in the same way. The client waits what the server asked for, five minutes at most, but does not read a wait that a `5xx` to the refresh names. The checks of one run share 16 retries, and every second answer earns one back, so a server that is down does not hold a long run up once for each asset. A verdict that says no is an answer and is not asked again. When the retries are spent the bytes stay (:rule[V6]), and the next run asks again.

:::

:::rules[Where the gate applies]{complete}

W1. Deleting a Move-mode import source. The local commit never deletes it: source and library copy must both read back as the signed original, then the gate must pass. A source whose asset is in the trash is kept, because both copies go with the trash. With no server to ask, every source is kept. An import that relocates does not pass the gate, because it deletes nothing (:rule[design/import/pipeline#M1]). The original it renamed is a local original like any other, and the gate applies to it from then on.

W2. Each release of a streaming import's window, and of what an earlier window had to keep ([](/design/import/pipeline/#import-upload-streaming-mode)). The command line streams; no app does.

W3 (planned #1297). Releasing a device-owned original to reclaim space ([](/design/filesystem/client/#space-recovery)). The gated release exists; no command or app calls it.

W4. Releasing an original handed to a delegate ([](/design/peering/#delegation)). The origin fetches the receipt from the server itself, never from the delegate.

W5. Discarding irreplaceable working state tied to a write: the original a `replace` displaced. It is held beside the library, and put back if the replacement never finished. One the server gave this device is not held.

W6. The gate does not apply to a deliberate delete, which the retention window governs, to rebuildable derivative cache, or to re-fetchable server-origin blobs. The SQLite catalog is not rebuildable cache and is never evicted as one ([](/design/versioning/#client-catalog-migration)).

:::

## Verdict

`durable` is the conjunction, over every hash the client declared, of three facts the server can decide without a key: **indexed** (a live row of the caller's names the address), **stored** (a file is at the address), and **retrievable** (both, and nothing withholds it). Stored is a `stat`, which a file with rotted blocks still passes. That is why the gate also asks for a `deep` check, which re-reads and re-hashes.

:::rules[Storage verification]{complete}

E1. The verdict covers exactly the hashes the client declared, in order, with one result per blob. An empty declaration is refused, not vacuously durable.

E1.1. The declared set names every blob the asset needs to be served: the original, the metadata blob and the signed manifest its chain ends with. An asset whose first manifest never arrived is not retrievable, whatever the client declares, because the server does not serve it.

E2. It fails closed: an unknown asset is not durable, and a collaborator that cannot answer is an error, never an optimistic verdict.

E3. It is owner-scoped: another account's asset is indistinguishable from one that does not exist.

E4. It is not an existence oracle: `indexed` is decided first, and a hash the asset does not reference reports not stored even if the store holds those bytes.

E5. A blob the collector has marked, or one under a moderation hold, is stored but not retrievable, and so not durable.

E6. `deep` is absent when no scan ran, which a client distinguishes from `intact`. A throttled blob reports `rate_limited` and still gets its structural verdict.

E7. A deep check spends the account's budget by bytes re-read ([](/design/authorization/#rate-limits)).

E8. A deep re-read drops the file's cached pages first, so it checks the disk rather than memory.

E9. A `corrupt` result quarantines the blob and records the loss before the server answers, so the same response already reports it not stored.

:::

## Custody Receipts

A verdict says the bytes are serveable now; a receipt proves the server once accepted them. It names the server-recomputed hash, the size, the role, the uploader and the server's clock, and is signed by the attestation key, a long-lived hybrid Ed25519 and ML-DSA-65 key that signs no tokens ([](/design/federation/#server-identity-and-key-rotation)).

::source{file="capsule-core/src/crypto/receipts.rs" symbol="CustodyReceiptCore"}

:::rules[Receipts]{complete}

R1. A receipt is issued in the transaction that indexes the blob. There is no receipt without custody and no indexed blob without a receipt.

R2. Receipts are hash-chained and append-only: each names its predecessor's hash, and no API path overwrites or deletes one.

R3. Each owner's receipts form their own chain, numbered from 1 and allocated under that owner's lock, in version `custody-receipt/v2`, which names the owner. A server-wide position discloses how much other accounts upload. Version 1 receipts, whose one chain spanned the server, still verify and stay evidence.

R4. `envelope_hash`, the SHA-256 of the signed manifest bytes, is present only on the manifest blob's own receipt. The manifest already commits to the other blobs.

R5. The client verifies the signature under a key it pinned for that server, that hash, size, role and `envelope_hash` match what it sent, and a gross drift bound on the server's clock. A receipt under an unpinned key is unverified, never accepted.

R6. The attestation key history is append-only, so old receipts verify forever. A client pins it on first contact and refuses a history that drops a pinned key.

R7. A pin is extended only by a key that an already pinned key signs (:rule[design/federation#K4]), or by one the user pins by its id. Otherwise whoever can alter the published record could forge receipts that satisfy the gate.

R8. The owner ledger holds the only durable copy of a receipt's bytes. PostgreSQL files the receipt with the index rows, and drops the bytes once the ledger entry is durable; boot and the scrub append what the ledger lacks first ([](/design/filesystem/ledger/)). PostgreSQL keeps each receipt's hash and place, so a receipt that is not there is an error and never reads as one that was not issued.

R9. Receipts are fetched for a session, or durably for an asset by its owner alone; anyone else gets the unknown-asset `404`.

R10. The client keeps its receipts beside the provenance chain and in the backup artifact, as evidence rather than cache. The server's ledger keeps them after a purge.

:::

## Signed Storage Attestation

A verdict can be requested signed, so the answer "I no longer hold this" becomes something the server cannot take back.

::source{file="capsule-core/src/crypto/storage_attestation.rs" symbol="StorageAttestationCore"}

:::rules[Signed verdicts]{complete}

S1. The client draws a fresh 32-byte nonce per request. The signature covers it, so an attestation proves the server looked after being asked.

S2. The same key signs receipts. An attestation is signed as its own kind of object, so its signature never verifies as a receipt's, whatever the two hold (:rule[design/core/crypto/signature-coverage#N7]).

S3. Signing spends 64 MiB of the deep-verify budget. A throttled signed request is refused whole with `429`, never downgraded to an unsigned answer.

S4. The client accepts it only if the signature verifies under a pinned key, the nonce is its own, and the verdicts answer exactly the assets and hashes asked about, in order. It acts on the verdicts inside the signed core.

S5. Only a verified attestation is kept, byte for byte, in the log of every asset it names and in the backup artifact. The log is append-only and idempotent on the nonce, and a later loss never displaces an earlier holding.

:::

## Proof of Loss

:::rules[Proving a loss]{complete}

L1. A client proves loss with a receipt for a hash, a later non-holding of it (a signed attestation, or a failed content-addressed fetch), and the absence of an authorized purge.

L2. The server's only rebuttal is a device-signed `delete` whose retention window has elapsed ([](/design/organization/#retention-window)).

L3. A custody claim with no valid receipt is unbacked. A receipt binds to one server through its identity and its pinned key.

:::

## Validation

- :rule[V1]: a chunk that does not open to its source stops the write before anything is signed. `capsule-core/src/crypto/encryption/stream/tests.rs::a_chunk_that_does_not_open_stops_the_write`.
- :rule[V2]: with no receipt, a receipt for other bytes or one under an unpinned key, the original stays. `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_when_no_logged_receipt_matches`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_on_an_unpinned_receipt_key`.
- :rule[V3]: a verdict that leaves out a blob, adds one or disagrees with its own detail releases nothing. `capsule-library/src/library/storage_verify/tests.rs::a_verdict_holds_only_what_it_answers_for_blob_by_blob`, `capsule-library/src/library/storage_verify/tests.rs::a_verdict_that_leaves_out_a_declared_blob_never_releases`, `capsule-sdk/src/verify/tests.rs::a_verdict_that_leaves_out_the_manifest_retains`.
- :rule[V4]: only `intact` releases, asked for after the receipts and only with them. `capsule-library/src/library/storage_verify/tests.rs::only_an_intact_reread_releases`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_without_an_intact_reread`, `capsule-sdk/src/verify/tests.rs::the_deep_check_is_asked_for_after_the_receipts_and_only_with_them`.
- :rule[V5]: an asset `verify_asset` refuses is kept, whatever the server says. `capsule-library/src/library/storage_verify/tests.rs::destructive_paths_gate_on_custody`.
- :rule[V6]: a failed request, a verdict that is not durable and an unreadable receipt log each keep the bytes. `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_when_the_verdict_fetch_fails`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_on_a_non_durable_verdict`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_when_the_receipt_log_is_unavailable`.
- :rule[V7]: a blob that rotted on the server is sent again by the next push. `capsule-e2e/tests/case_18_repair_corrupt_blob.rs::e2e_case_18_a_push_repairs_a_blob_that_rotted_on_the_server`, `capsule-server/tests/upload.rs::a_corrupt_blob_is_uploaded_again_like_any_other`.
- :rule[V8]: a verdict releases nothing at 60 seconds or after the clock went back, a batch is 100 assets at most, and the collector waits out its window. `capsule-sdk/src/verify/tests.rs::resolved_custody_expires_with_the_reverify_window`, `capsule-sdk/src/verify/tests.rs::custody_batches_are_bounded_by_assets_and_by_bytes`, `capsule-server/src/gc/tests.rs::an_orphan_is_marked_then_swept_after_the_window`.
- :rule[V9]: a check that was cut, or answered with a status that may pass, is asked again and releases in the same run; a refusal is asked once; a server that stays down keeps the bytes after 16 retries for the whole run. `capsule-sdk/src/verify/tests.rs::a_custody_check_the_server_could_not_answer_is_asked_again`, `capsule-sdk/src/verify/tests.rs::a_custody_check_refused_for_good_is_asked_once`, `capsule-sdk/src/verify/tests.rs::a_token_refresh_the_server_could_not_answer_is_asked_again`, `capsule-sdk/src/verify/tests.rs::a_server_that_stays_down_is_given_up_on_and_keeps_the_bytes`, `capsule-sdk/src/push/tests.rs::custody_a_busy_server_puts_off_is_confirmed_in_the_same_run`.
- :rule[W1]: a source goes only when it and the library copy read back and the server holds the asset. `capsule-sdk/src/verify/tests.rs::a_real_move_import_releases_its_source_through_the_resolved_verifier`, `capsule-library/src/lifecycle/import/tests.rs::a_source_whose_asset_is_in_the_trash_is_kept_on_custody`, `capsule-cli/tests/with_server/move_release.rs::a_move_keeps_a_source_whose_photo_is_in_the_trash`, `capsule-library/src/lifecycle/import/tests.rs::a_source_edited_since_import_is_kept_on_custody`, `capsule-library/src/lifecycle/import/tests.rs::a_library_copy_that_does_not_read_back_keeps_the_source`, `capsule-cli/src/remote/tests.rs::a_move_release_deletes_only_the_sources_the_server_holds`, `capsule-cli/tests/import_round_trip.rs::import_move_without_a_server_keeps_the_source_and_says_so`.
- :rule[W2]: a window releases through the gate, and the next run releases what this one kept. `capsule-library/src/import/streaming/tests.rs::streaming_release_gates_on_durable_verdict`, `capsule-library/src/import/streaming/tests.rs::what_a_run_kept_is_released_by_the_next_and_nothing_else_is`.
- :rule[W4]: the origin releases on its own check of its own hashes, and neither a delegate's nor the server's word that a hand-off completed is enough. `capsule-sdk/src/peering/delegation/tests.rs::the_origin_releases_only_on_its_own_custody_check_of_its_own_hashes`, `capsule-sdk/src/peering/delegation/tests.rs::the_servers_word_that_a_hand_off_completed_releases_nothing`.
- :rule[W5]: a displaced original is held until the gate passes, and an unfinished replacement is undone. `capsule-library/src/lifecycle/sync_apply/tests.rs::a_remote_replacement_holds_the_original_it_displaces`, `capsule-library/src/lifecycle/superseded/tests.rs::a_displaced_original_is_held_until_the_gate_passes`, `capsule-library/src/lifecycle/superseded/tests.rs::an_unfinished_replacement_is_undone_on_open`, `capsule-library/src/lifecycle/superseded/tests.rs::a_fetched_original_is_not_held_and_a_purge_removes_the_rest`.
- :rule[W6]: a purge and a cache sweep ask no server, and the sweep takes only what is reclaimable. `capsule-library/src/lifecycle/organize/trash/tests.rs::a_delete_keeps_the_original_until_the_purge`, `capsule-library/src/library/cache/tests.rs::sweep_deletes_cache_files_and_rows_but_not_canonical_media`.
- :rule[E1]: an empty declaration is refused, and every declared hash is answered in order. `capsule-server/tests/storage.rs::an_empty_declaration_is_refused_rather_than_vacuously_durable`, `capsule-server/tests/storage.rs::an_unassociated_hash_is_not_stored_even_when_the_bytes_are_there`, `capsule-server/tests/storage.rs::a_missing_blob_is_not_durable_and_is_named`.
- :rule[E1.1]: an asset with no manifest is not retrievable, whatever is declared. `capsule-server/tests/storage.rs::an_asset_whose_manifest_never_landed_is_stored_but_not_retrievable`.
- :rule[E2]: an unknown asset is not durable, and an unreachable index is an error. `capsule-server/tests/storage.rs::another_owners_asset_is_not_verifiable`, `capsule-server/tests/storage.rs::an_unreachable_index_is_a_failure_not_a_verdict`.
- :rule[E3]: another account's asset is answered as one that does not exist. `capsule-server/tests/storage.rs::another_owners_asset_is_not_verifiable`.
- :rule[E4]: a hash the asset does not hold is not stored, and never re-hashed. `capsule-server/tests/storage.rs::an_unassociated_hash_is_not_stored_even_when_the_bytes_are_there`, `capsule-server/tests/storage.rs::a_blob_the_asset_does_not_hold_is_never_re_hashed`.
- :rule[E5]: a marked blob and a held asset are stored and not retrievable. `capsule-server/tests/storage.rs::a_blob_awaiting_collection_is_stored_but_not_retrievable`, `capsule-server/tests/storage.rs::a_held_asset_is_stored_but_not_retrievable`.
- :rule[E6], :rule[E7]: `deep` is absent when nobody looked, and past the budget of bytes a blob says `rate_limited` beside its structural verdict. `capsule-server/tests/storage.rs::a_deep_scan_catches_corruption_a_structural_check_calls_stored`, `capsule-server/tests/storage.rs::the_deep_budget_throttles_the_deep_half_and_keeps_the_structural_one`.
- :rule[E8]: a file whose pages were dropped is no longer in memory. `capsule-server/src/page_cache/tests.rs::an_evicted_file_is_no_longer_in_memory`. That a deep check finds a fault only the disk has is not tested: it needs a damaged disk.
- :rule[E9]: the answer that finds the damage already says the blob is not stored. `capsule-server/tests/storage.rs::a_deep_scan_catches_corruption_a_structural_check_calls_stored`.
- :rule[R1]: a receipt that cannot be written takes the index rows with it, and a fault before or after the commit leaves neither or both. `capsule-server/src/index/postgres/tests.rs::a_receipt_that_fails_rolls_the_index_rows_back`, `capsule-server/tests/receipts.rs::a_fault_before_the_custody_commit_leaves_neither_row_nor_receipt`, `capsule-server/tests/receipts.rs::a_fault_after_the_custody_commit_leaves_both_and_the_retry_adds_neither`.
- :rule[R2]: each receipt names the one before it, and a retry changes none. `capsule-server/tests/receipts.rs::successive_receipts_chain`, `capsule-server/src/attestation/conformance.rs::concurrent_issues_do_not_fork_the_chain`, `capsule-server/tests/receipts.rs::a_finalized_session_refuses_a_retry_and_its_receipt_is_unchanged`.
- :rule[R3]: each owner's chain counts from 1, and version 1 receipts stay beside it. `capsule-server/src/attestation/conformance.rs::each_owner_has_a_chain_of_its_own`, `capsule-server/src/postgres/tests.rs::the_receipt_chain_migration_keeps_every_old_receipt`, `capsule-library/src/library/receipts/tests.rs::two_versions_at_one_position_are_both_kept`.
- :rule[R4]: only the manifest's own receipt names its hash. `capsule-server/tests/receipts.rs::only_the_manifests_own_receipt_names_the_chain_position`.
- :rule[R5]: a wrong key, field or clock is refused. `capsule-library/src/library/receipts/tests.rs::wrong_key_or_tamper_or_field_mismatch_rejects`, `capsule-library/src/library/receipts/tests.rs::gross_clock_drift_rejects`, `capsule-server/tests/receipts.rs::the_receipt_names_the_bytes_the_server_hashed`.
- :rule[R6]: a rotation keeps every key, and a history that drops a pinned one is refused. `capsule-server/src/attestation/rotation/tests.rs::a_rotated_history_reads_back_under_the_new_key_only`, `capsule-library/src/library/key_pins/tests.rs::a_receipt_persisted_before_a_rotation_still_verifies`, `capsule-library/src/library/key_pins/tests.rs::a_dropped_key_refuses_even_when_another_is_added`.
- :rule[R7]: a new key is pinned when a pinned one signed it in, or when the user pins it. `capsule-library/src/library/key_pins/tests.rs::a_key_its_pinned_predecessor_signed_in_is_pinned`, `capsule-library/src/library/key_pins/tests.rs::a_key_no_pinned_key_signed_in_is_reported_and_not_pinned`, `capsule-library/src/library/key_pins/tests.rs::a_key_the_user_trusts_is_pinned_and_carries_on`.
- :rule[R8]: the bytes leave the database only once the ledger has them, and a receipt the ledger lost is an error. `capsule-server/src/attestation/fill/tests.rs::every_receipt_ends_in_the_ledger_alone`, `capsule-server/src/attestation/conformance.rs::a_ledgered_receipt_leaves_the_log`.
- :rule[R9]: receipts are read by session or by asset, and a stranger has the answer for an unknown one. `capsule-server/tests/receipts.rs::the_chain_is_every_blob_of_the_bundle_in_sequence_order`, `capsule-server/tests/receipts.rs::an_unknown_session_has_no_receipt_and_no_disclosure`, `capsule-server/tests/receipts.rs::another_accounts_chain_is_404_and_not_403`.
- :rule[R10]: receipts come back byte for byte from a backup the command line wrote, and stay in the ledger after a purge. `capsule-cli/tests/with_server/backup.rs::a_backup_is_written_checked_and_restored`, `capsule-library/src/lifecycle/backup/tests.rs::evidence_logs_ride_the_backup_and_restore_byte_for_byte`, `capsule-server/src/gc/tests.rs::a_purge_leaves_the_assets_receipts_in_the_ledger`.
- :rule[S1]: each request draws its own nonce, and an answer to an older one is refused. `capsule-sdk/src/verify/tests.rs::the_coordinator_draws_a_fresh_nonce_per_attestation`, `capsule-sdk/src/verify/tests.rs::a_replayed_attestation_is_rejected`.
- :rule[S2]: a receipt's signature does not verify as an attestation's under the same key. `capsule-core/src/crypto/storage_attestation/tests.rs::a_custody_receipt_signature_does_not_verify_as_an_attestation`.
- :rule[S3]: a signature spends the deep budget, and a signed request past it is a `429`. `capsule-server/tests/storage.rs::signing_spends_the_deep_budget_and_a_throttled_signed_request_is_a_429`, `capsule-sdk/src/verify/tests.rs::a_throttled_signed_request_surfaces_the_429_and_its_code`.
- :rule[S4]: another key, a changed verdict, another nonce or an answer about other assets is refused. `capsule-sdk/src/verify/tests.rs::a_tampered_or_foreign_attestation_is_rejected`, `capsule-sdk/src/verify/tests.rs::a_replayed_attestation_is_rejected`, `capsule-sdk/src/verify/tests.rs::an_attestation_for_other_assets_is_rejected`.
- :rule[S5]: a verified attestation is kept once, byte for byte, in the log of every asset it names, and a later loss is added beside it. `capsule-library/src/library/attestations/tests.rs::appending_is_idempotent_on_the_nonce_and_keeps_arrival_order`, `capsule-library/src/library/attestations/tests.rs::one_attestation_lands_in_the_log_of_every_asset_it_names`, `capsule-e2e/tests/case_16_verify_signed.rs::e2e_case_16_signed_verify_keeps_a_verified_attestation_beside_the_receipts`, `capsule-library/src/lifecycle/backup/tests.rs::evidence_logs_ride_the_backup_and_restore_byte_for_byte`.
- :rule[L3]: a claim whose receipt is under a key not pinned for that server is unbacked. `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_on_an_unpinned_receipt_key`, `capsule-library/src/library/key_pins/tests.rs::each_origin_has_its_own_pin`.
- Not tested: :rule[L1], :rule[L2], because they say how two people settle a dispute, and no code weighs a proof. The receipts and attestations they rest on are tested above.

Not tested either: the whole gate against a server that loses bytes between the verdict and the release.

## Gaps

Byte-priced verify [#1442](https://github.com/Capsulsaurus/Capsule/issues/1442), space recovery [#1297](https://github.com/Capsulsaurus/Capsule/issues/1297).
