---
title: Damage Scenarios and Quarantine
description: Every damage scenario grouped by attacker with its defense, status and test, plus the quarantine surfaces and the provenance immutability rules
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:f1e556f2b083c11cbfa8a01600efdeda89ec327ad4bbddb59fa0b5f87c60c92f
  basis: sha256:84a95c23ffa95d66857f2f04dc567cdc24659a6f94aee25df5c43630eaf67c9d
governs:
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-core/src/crypto/verify_derivative.rs
  - capsule-core/src/validation/**
  - capsule-library/src/lifecycle/sync_apply.rs
  - capsule-server/src/index/**
  - capsule-sdk/src/sync.rs
  - capsule-sdk/src/verify.rs
---

A defense is easy to describe and hard to check. This page lists what can go wrong, one vector per row, beside the
defense that stops it, whether that defense exists, and the test that would fail if it stopped working. A row with no
test is a claim nobody has checked.

The adversaries are those of [](/design/threat-model/#adversaries). The numbers are stable ids cited from elsewhere and
follow no order; a new scenario takes the next one and joins its attacker's table. _Built_ means the code exists, not
that it has been attacked. _Planned_ names the issue that builds it. The list is open: it holds the scenarios thought
of so far.

## Damage Scenario → Invariant Map

### An old or faulty client

Real keys and bad code. This is the most likely attacker and means no harm, so every defense here has to work without its cooperation.

| #   | Scenario                                                       | Defense                                                                                                                                    | Status                                                                                           | Test                                                                                                         |
| --- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------ |
| 1   | Strips unknown sidecar fields                                  | The signature covers them, and a newer schema is never written ([](/design/metadata/#schema-versioning-rules))                             | Partly: nested keys ([#1503](https://github.com/Capsulsaurus/Capsule/issues/1503))               | `capsule-core/tests/codec_properties.rs::sidecar_unknown_fields_survive_a_re_sign`                           |
| 2   | Sends bytes that do not match the declared content type        | An allow-list; the decoder treats bytes as hostile whatever the type claims                                                                | Partly: no sandbox in v1, so decoding is in process                                              | `capsule-server/src/upload/envelope/tests.rs::invariant_5_refuses_a_content_type_outside_the_closed_enum`    |
| 3   | Retries a chunk at a conflicting range                         | Wholly committed is a duplicate and writes nothing; a partial overlap is refused ([](/design/transfer/upload/#chunk-rules-and-strictness)) | Built                                                                                            | `capsule-server/src/upload/chunk/tests.rs::an_overlap_is_a_conflict_and_says_whether_it_is_in_flight`        |
| 5   | Re-signs under a weaker suite                                  | The signature covers the suite and the protocol version                                                                                    | Built                                                                                            | `capsule-core/src/crypto/verify_asset/tests.rs::flipping_suite_after_signing_breaks_device_sig`              |
| 6   | Edits a caption concurrently with another device               | The losing value is kept in the `superseded` log. The order itself rests on device clocks (:rule[design/threat-model/risks#R12])           | Partly: order undecided                                                                          | `capsule-core/src/metadata/crdt/lww/tests.rs::later_timestamp_wins_and_loser_is_superseded`                  |
| 7   | Removes an OR-set entry it never observed                      | A remove names a known `add_id` (:rule[design/metadata/merge#O3])                                                                          | Partly: not at a merge                                                                           | `capsule-core/src/metadata/crdt/or_set/tests.rs::remove_of_unobserved_add_id_is_rejected`                    |
| 8   | Overwrites a good thumbnail with a corrupt one                 | Signed derivative manifest chain, checked by clients ([](/design/cryptography/provenance/#derivative-provenance))                          | Partly: not checked by the server ([#1363](https://github.com/Capsulsaurus/Capsule/issues/1363)) | `capsule-core/src/crypto/verify_derivative/tests.rs::rejects_a_replace_that_does_not_chain_to_the_role_head` |
| 10  | Races a duplicate upload                                       | Check and pending insert are one transaction                                                                                               | Built                                                                                            | `capsule-server/tests/upload.rs::a_duplicate_create_returns_the_active_session_and_its_offset`               |
| 11  | Uploads past the declared size                                 | The range end is checked before writing                                                                                                    | Built                                                                                            | `capsule-server/src/upload/chunk/tests.rs::a_range_off_the_grid_or_past_the_size_writes_nothing`             |
| 12  | Uses an unknown crypto suite                                   | `400` before any session                                                                                                                   | Built                                                                                            | `capsule-server/src/negotiation/tests.rs::the_suite_and_the_sidecar_schema_are_checked_when_present`         |
| 14  | Swaps the AI model and mixes old tags with new                 | Every entry carries model id and version; different models are never compared                                                              | Built                                                                                            | `capsule-library/src/db/vector/tests.rs::superseded_but_known_version_is_admitted_as_stale`                  |
| 18  | Writes to an album that was upgraded                           | A write without the live `intent_id` is refused                                                                                            | Built                                                                                            | `capsule-server/tests/upgrade.rs::a_quiescing_album_refuses_a_write_that_does_not_name_the_ceremony`         |
| 19  | Leaves a malformed sidecar after a crash                       | Quarantined, never skipped ([](/design/filesystem/maintenance/#repair))                                                                    | Not built: a rebuild warns, skips it and leaves the file                                         | —                                                                                                            |
| 22  | Retries a delete                                               | Idempotent on the prior record, so nothing is decremented twice                                                                            | Built                                                                                            | `capsule-server/tests/ops.rs::a_replayed_manifest_returns_the_same_response_and_writes_nothing`              |
| 23  | Restores an old backup over current state                      | Chain reconciliation: newer local state wins, a divergence is refused ([](/design/backup-recovery/#backup-verification))                   | Built                                                                                            | `capsule-library/src/lifecycle/backup/tests.rs::a_diverging_pin_refuses_the_restore_and_writes_nothing`      |
| 27  | Half-applies a stack edit                                      | Bundle-atomic staging and rename                                                                                                           | Partly: no stack-wide verbs ([#1482](https://github.com/Capsulsaurus/Capsule/issues/1482))       | —                                                                                                            |
| 29  | Indexes embeddings from an unknown model                       | The vector index refuses the model id                                                                                                      | Built                                                                                            | `capsule-library/src/db/vector/tests.rs::insert_refuses_unknown_model`                                       |
| 30  | Forges a field the server derives                              | The server computes its own and ignores the client's                                                                                       | Built                                                                                            | `capsule-server/tests/receipts.rs::the_receipt_names_the_bytes_the_server_hashed`                            |
| 44  | Claims custody it never had                                    | No receipt, no claim ([](/design/transfer/durability/#proof-of-loss))                                                                      | Built                                                                                            | `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_when_no_logged_receipt_matches`                   |
| 55  | Uploads a blob whose header disagrees with its signed manifest | Compared without a key at finalization, and the bundle refused (invariant 36)                                                              | Planned ([#1357](https://github.com/Capsulsaurus/Capsule/issues/1357))                           | —                                                                                                            |

### A compromised or malicious device

It holds the account's keys. Nothing stops its reads; these defenses make its writes visible, and stop it once it is revoked.

| #   | Scenario                                                                        | Defense                                                                                             | Status                                                                                              | Test                                                                                                 |
| --- | ------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| 4   | Replays an old manifest to revive a deleted asset                               | Both sides check that `prior_provenance_hash` advances                                              | Built                                                                                               | `capsule-server/tests/ops.rs::a_manifest_that_does_not_chain_is_a_stale_revival`                     |
| 9   | Fakes a `timestamp` to distort the audit trail                                  | Audit-only; the server's `received_at` decides                                                      | Partly: one comparison remains ([#1483](https://github.com/Capsulsaurus/Capsule/issues/1483))       | `capsule-server/src/upload/envelope/tests.rs::invariant_8_refuses_a_grossly_drifted_timestamp`       |
| 16  | Holds every current key and rewrites history                                    | The chain is signed by past devices, which stay in the directory                                    | Built                                                                                               | `capsule-core/src/crypto/verify_asset/tests.rs::reject_forged_chain_stale_prior`                     |
| 17  | Claims a random `amk_version`                                                   | The server refuses a regression; a client refuses an epoch above what its album authority attests   | Partly: the authority is not MLS yet ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)) | `capsule-core/src/crypto/verify_asset/tests.rs::reject_wrong_epoch_above_ceiling`                    |
| 20  | Signs a manifest as a device the directory does not list                        | The device must be listed and not revoked (invariant 7)                                             | Built                                                                                               | `capsule-server/tests/ops.rs::a_members_op_is_checked_against_the_members_own_directory`             |
| 21  | Hand-crafts a metadata blob envelope                                            | The wire format is checked at decode                                                                | Partly: no header yet ([#1357](https://github.com/Capsulsaurus/Capsule/issues/1357))                | `capsule-core/src/crypto/verify_asset/tests.rs::metadata_binding_one_byte_blob_mutation_quarantines` |
| 24  | Signs before its enrolment or after its revocation, and backdates               | Judged by the directory version in force when the server receives the write                         | Planned ([#1483](https://github.com/Capsulsaurus/Capsule/issues/1483)); a revoked device is refused | `capsule-server/src/album/tests.rs::a_revoked_device_may_not_sign_new_manifests`                     |
| 31  | Presents a stale directory to undo its revocation                               | The directory is signed by the User IK and its version only rises; a reader keeps a high-water mark | Partly: only peering keeps the mark                                                                 | `capsule-sdk/src/peering/tests.rs::rolled_back_directory_cannot_readmit_a_revoked_device`            |
| 58  | A thief replaces the recovery key under the identity key and waits out the lock | Every device announces it and the current recovery key cancels it                                   | Planned ([#1361](https://github.com/Capsulsaurus/Capsule/issues/1361))                              | —                                                                                                    |

### A stolen session or a phished password

A session without keys.

| #   | Scenario                                                     | Defense                                                                          | Status                                                                                     | Test                                                                                                |
| --- | ------------------------------------------------------------ | -------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------- |
| 15  | Revokes every other session                                  | `revoke_all_sessions` needs a proof signed by the User IK                        | Built                                                                                      | `capsule-server/tests/revoke.rs::a_stolen_session_token_cannot_log_the_owner_out_of_everything`     |
| 50  | Overwrites the recovery escrow                               | Every escrow write is signed, with a generation and a time lock                  | Planned ([#1444](https://github.com/Capsulsaurus/Capsule/issues/1444))                     | —                                                                                                   |
| 51  | Enrolls its own second factor and locks the owner out        | Enrollment over a confirmed factor is refused; a fresh credential as well        | Partly: no fresh credential ([#1373](https://github.com/Capsulsaurus/Capsule/issues/1373)) | `capsule-server/tests/totp.rs::enrolling_over_an_active_factor_is_refused_and_keeps_the_old_secret` |
| 57  | A password phisher pins its own identity key at registration | Registration carries the identity key and its proof of possession (invariant 37) | Planned ([#1441](https://github.com/Capsulsaurus/Capsule/issues/1441))                     | —                                                                                                   |

### A hostile server

It holds every byte and no key, and serves every answer.

| #   | Scenario                                            | Defense                                                                                                  | Status                                                                                                                               | Test                                                                                                                      |
| --- | --------------------------------------------------- | -------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| 32  | Fabricates or rewinds an epoch                      | The ceiling comes from signed commits; a key not yet held is _pending_, not rejected                     | Partly: tested on MLS, not in production ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359))                              | `capsule-core/src/crypto/authority/openmls_authority/tests.rs::joiner_adopts_epoch_ceiling_from_chain_and_rejects_beyond` |
| 38  | Swaps the key a guest seals a drop to               | The public key travels only in the URL fragment; a server that serves the page can still change the code | Built, within assumption A3                                                                                                          | `capsule-core/tests/drop_adopt_kat.rs::browser_sealed_drop_adopts_and_verifies`                                           |
| 43  | Loses bytes and denies accepting them               | Signed custody receipt; the loss is provable                                                             | Built                                                                                                                                | `capsule-server/tests/receipts.rs::the_published_key_history_verifies_a_fetched_receipt`                                  |
| 45  | Replays a receipt elsewhere, or a stale attestation | The server id is signed in, and attestations echo a client nonce                                         | Built                                                                                                                                | `capsule-sdk/src/verify/tests.rs::a_replayed_attestation_is_rejected`                                                     |
| 53  | Its collector sweeps bytes a fresh receipt names    | One lock per address orders the sweep and the commit                                                     | Planned ([#1367](https://github.com/Capsulsaurus/Capsule/issues/1367), [#1366](https://github.com/Capsulsaurus/Capsule/issues/1366)) | —                                                                                                                         |
| 56  | Inflates a size or sends a decompression bomb       | Every body is capped per operation after decoding                                                        | Planned ([#1461](https://github.com/Capsulsaurus/Capsule/issues/1461))                                                               | —                                                                                                                         |

### An album member

| #   | Scenario                                         | Defense                                                                         | Status                                                                                                                               | Test |
| --- | ------------------------------------------------ | ------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ | ---- |
| 48  | Races a forged key delivery for an epoch         | The key is the receiver's own export, and a delivery must equal it              | Planned ([#1360](https://github.com/Capsulsaurus/Capsule/issues/1360), [#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)) | —    |
| 49  | A ranged read meets a chunk that does not verify | Treated as corrupt, and escalated to a whole-blob check before anyone is blamed | Planned ([#1388](https://github.com/Capsulsaurus/Capsule/issues/1388))                                                               | —    |

### A hostile peer server

A federated server signs what it sends, and that is all it proves.

| #   | Scenario                                        | Defense                                                                                                                       | Status | Test                                                                                                                           |
| --- | ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- | ------ | ------------------------------------------------------------------------------------------------------------------------------ |
| 13  | Floods the rejected-hash table                  | Bounded, with eviction. Forgetting a refusal forgets nothing that mattered: the refusal rests on the asset's superseded heads | Built  | `capsule-server/src/federation/rejected_hashes/tests.rs::the_double_holds_no_more_than_its_capacity_however_many_are_recorded` |
| 25  | Floods pull hints                               | Advisory and budgeted; a pull is fully validated                                                                              | Built  | `capsule-server/tests/federation_hints.rs::a_peer_past_its_hint_budget_is_throttled_and_schedules_nothing`                     |
| 26  | Changes its signing key silently                | The operator pins the key; a changed one is refused until pinned                                                              | Built  | `capsule-server/src/federation/peers/tests.rs::pinning_reports_a_first_pin_a_rotation_and_a_retry_apart`                       |
| 28  | Is still served under a revoked capability      | Short-lived tokens, and revocation checked on use                                                                             | Built  | `capsule-server/tests/federation.rs::a_revoked_capability_is_refused_with_its_code_and_appears_on_the_list`                    |
| 34  | Mass-reports a user                             | Signed, rate-limited, and never server-wide                                                                                   | Built  | `capsule-server/tests/federation.rs::a_peers_reports_about_one_account_are_bounded_and_another_account_is_its_own_budget`      |
| 35  | Exhausts storage through pulls                  | Charged to the receiver and capped per source peer                                                                            | Built  | `capsule-server/src/federation/pull/pulled/tests.rs::the_budgeted_in_memory_store_is_charged_to_quota`                         |
| 41  | Doctors a capability's minimum protocol version | The claim is signed; the handshake and the album pin still apply                                                              | Built  | `capsule-server/tests/federation.rs::a_capability_this_server_did_not_issue_is_unauthenticated`                                |

### A guest or the holder of a link

No account and no keys.

| #   | Scenario                                      | Defense                                                                                                 | Status                                                                                                | Test                                                                                                              |
| --- | --------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| 33  | Enumerates share links                        | 128-bit random id, rate limits, one indistinguishable `404`                                             | Built                                                                                                 | `capsule-server/tests/share.rs::every_refusal_on_the_public_path_is_one_answer`                                   |
| 36  | Floods the owner through a leaked upload link | Link caps, quota at creation, rate limits, revocation                                                   | Built                                                                                                 | `capsule-server/tests/drops.rs::drop_session_creation_is_rate_limited_per_link`                                   |
| 37  | Sends a hostile file                          | Inbox only; drops are decoded only by the memory-safe core codecs. A codec exploit remains the residual | Partly: no owner review ([#1475](https://github.com/Capsulsaurus/Capsule/issues/1475)), no sandbox    | `capsule-server/tests/drops.rs::a_guest_drop_lands_in_the_owners_inbox_and_never_in_an_album`                     |
| 39  | Passes a drop off as written by the owner     | A drop has no manifest; adoption mints one signed by the adopter                                        | Built                                                                                                 | `capsule-core/src/drop/tests.rs::drop_descriptor_carries_no_authorization_fields`                                 |
| 40  | Guesses an upload link's passphrase           | Argon2id verifier, rate limits, caps                                                                    | Partly: an honest guest is refused too ([#1371](https://github.com/Capsulsaurus/Capsule/issues/1371)) | `capsule-server/tests/drops.rs::a_wrong_proof_is_refused_and_spends_no_cap`                                       |
| 42  | Guesses a share passphrase offline            | Argon2id per guess, a rate-limited fetch, and a secret in the fragment                                  | Built                                                                                                 | `capsule-server/tests/share.rs::a_passphrase_protected_link_serves_the_wrapped_material_and_never_the_passphrase` |
| 52  | Replays a captured passphrase proof           | The proof covers the link, the time and a fresh nonce                                                   | Planned ([#1473](https://github.com/Capsulsaurus/Capsule/issues/1473))                                | —                                                                                                                 |

### A courier or a network observer

| #   | Scenario                                                                              | Defense                                                                              | Status                                                                                 | Test                                                                             |
| --- | ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| 54  | A hand-off bundle is replayed: to another device, after forfeiture, or after a delete | An uploaded bundle deduplicates, and a create behind a later head is a stale revival | Partly: no registration ([#1481](https://github.com/Capsulsaurus/Capsule/issues/1481)) | `capsule-sdk/src/peering/tests.rs::stale_revival_is_quarantined_not_overwritten` |
| 46  | A flood of wakes drains the battery                                                   | Contentless and coalesced; degrades to polling                                       | Not in v1                                                                              | —                                                                                |
| 47  | The timing of wakes leaks activity                                                    | Contentless, coalesced, jittered                                                     | Not in v1                                                                              | —                                                                                |

## Quarantine Surfaces

A quarantine is the answer to a question code cannot settle: the item is not applied and not thrown away, and a person
decides.

:::rules[Quarantine]{complete}

Q1. A quarantined item is never silently dropped and never silently applied. A person inspects, repairs or discards it.

:::

Every "do not apply it, surface it" path, and no others:

| Trigger                                                                                                                                                         | Held in                                                                          |
| --------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| `verify_asset` reject ([](/design/cryptography/keys/#write-authorization))                                                                                      | Quarantine area, audit log                                                       |
| Federation soft-fail ([](/design/federation/pull/#soft-fail-semantics))                                                                                         | Bounded rejected-hash table                                                      |
| Orphaned original, malformed sidecar                                                                                                                            | Not built: left in place and logged ([](/design/filesystem/maintenance/#repair)) |
| Stale revival ([](/design/cryptography/provenance/#provenance-of-library-modifications)) or restore conflict ([](/design/backup-recovery/#backup-verification)) | Audit log and UI                                                                 |
| Blob sealed bad at source, or a key divergence ([](/design/cryptography/encryption/#reading-a-blob))                                                            | Asset marked unreadable, bytes kept, surfaced against `created_by_device`        |
| Write stranded by an album upgrade ([](/design/versioning/#album-upgrade-ceremony))                                                                             | Local queue until the upgrade ends                                               |
| Drop awaiting adoption ([](/design/web-upload/#drop-and-adoption-lifecycle))                                                                                    | Owner's server inbox                                                             |

## Provenance Immutability Rules

These bound what a key-holder can do to history ([](/design/cryptography/provenance/#provenance-of-library-modifications)).

:::rules[Immutable history]{complete}

P1. No path (API, filesystem or federation) overwrites or deletes a provenance entry.

P2. A hard delete removes ciphertext and metadata. The chain stays as a tombstone.

P3. A backup carries the full chain, and a restore reconciles it ([](/design/backup-recovery/#backup-verification)).

P4. Compromise of the current keys can only append: past signers stay in the device directory forever, marked revoked
and never pruned.

:::

A device that has never seen the account cannot tell that entries were cut off the end of a chain it is being shown for
the first time.

## Validation

The Test column above. For the rules: `capsule-server/src/scrub/tests.rs::a_retained_chain_walks_back_to_its_create`
(:rule[P2]), `capsule-core/src/crypto/keys/directory/tests.rs::a_revoked_entry_still_reserves_its_id` (:rule[P4]). Nothing tests that
every quarantine is visible to a person.

## Gaps

Every row whose status is not _Built_ links its issue, except the sandboxed decoder (2, 37), the reader's directory
high-water mark (31), the register order (6), an unobserved remove at a merge (7), the quarantine of a malformed sidecar (19) and the wakes (46, 47), which
have none.
