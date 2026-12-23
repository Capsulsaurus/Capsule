---
title: Validation Invariants
description: The refuse-by-default checks a server and a client run, the protocol handshake, and what is idempotent and atomic
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:83771a4b8a007dc53b1530a46459bfb181ad4cc10246e8f73e43ac5f5118877b
  basis: sha256:3f385f42f82a7cf6c2ab283ed75e4a04681ec9608ac72e3e19ebbcfc22dd8e44
governs:
  - capsule-core/src/validation/**
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-server/src/negotiation.rs
  - capsule-server/src/upload/**
  - capsule-server/src/index/**
  - capsule-server/src/album/**
  - capsule-server/src/federation/**
  - capsule-server/src/routes/**
  - capsule-sdk/src/verify.rs
  - capsule-sdk/src/net/negotiation.rs
  - capsule-library/src/lifecycle/sync_apply.rs
---

A write that should not have been accepted is worse than one that was lost, because it looks like data. So every
receiver, server and client alike, refuses by default: a write is persisted only after every check that applies to it
has passed. This page is the list of those checks.

## Risk

The checks answer every client class of [](/design/threat-model/#client-class-taxonomy). The two sides see different
halves. The server holds no key, so its checks are structural: sizes, hashes, versions, positions in a chain, and
signatures it can verify with public keys. The client holds the keys, so it alone can say whether a record was
authorized and whether bytes open.

Four limits are worth knowing before reading further. The server and the client both compare a device's enrolment time
with a time the signer asserts and can choose ([#1483](https://github.com/Capsulsaurus/Capsule/issues/1483)
for the server; the client half is :rule[C2]). The server recomputes a content address with the client's own hasher, so a fault they share passes. No v1
client decodes in a sandbox. And no response body is capped after decoding.

```mermaid title="Where each group of checks runs on a write"
flowchart LR
  h["Handshake<br/>1, 2"] --> s["Session creation<br/>3 to 8"] --> c["Each chunk<br/>9 to 12"] --> f["Finalization<br/>13 to 15, 36"] --> x["Index critical section<br/>16 to 18, 25"] --> r["Receipt<br/>33"]
  r --> v["Every reader:<br/>verify_asset, C1 to C15"]
```

## Server-Side Validation Invariants

This is the canonical list. Its numbers are stable and cited elsewhere: a new invariant takes the next free number and sits in the section of the surface it guards. Request and response shapes per endpoint are in the generated reference ([](/reference/api/upload/), [](/reference/api/albums/), [](/reference/api/drops/), [](/reference/api/federation/)). Every rejection carries an `error.*` code ([](/design/i18n/#server-error-codes); mapping in [](/reference/api/conventions/#errors)) and is logged.

### Index by number

_Failed_ means the session ends as `FailedProcessing`. One test is named per check; most have more.

| #   | Check                                       | Refusal            | Status                                                                                         | A test that holds it                                                                                                |
| --- | ------------------------------------------- | ------------------ | ---------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| 1   | protocol inside the window                  | 426                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_1_refuses_a_protocol_version_it_does_not_speak`             |
| 2   | known crypto suite                          | 400                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_2_refuses_a_suite_it_does_not_implement`                    |
| 3   | hash length                                 | 400                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_3_refuses_a_hash_that_is_not_the_suites_digest`             |
| 4   | size bounds                                 | 400, 413           | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_4_refuses_zero_and_the_over_large`                          |
| 5   | content type                                | 400                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_5_refuses_a_content_type_outside_the_closed_enum`           |
| 6   | album, capability and pin                   | 403                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_6_compares_the_request_against_the_albums_pin_not_its_own`  |
| 7   | device in the directory in force            | 403                | Partly [#1483](https://github.com/Capsulsaurus/Capsule/issues/1483)                            | `capsule-server/tests/upload.rs::a_manifest_naming_a_revoked_device_is_refused`                                     |
| 8   | gross clock drift                           | 400                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_8_refuses_a_grossly_drifted_timestamp`                      |
| 9   | chunk range admission                       | 409                | Built                                                                                          | `capsule-server/src/upload/chunk/tests.rs::an_overlap_is_a_conflict_and_says_whether_it_is_in_flight`               |
| 10  | chunk shape                                 | 400, 413, 415      | Built                                                                                          | `capsule-server/src/upload/chunk/tests.rs::every_range_sits_on_the_grid_and_only_the_last_may_be_short`             |
| 11  | range inside the declared size              | 400                | Built                                                                                          | `capsule-server/tests/upload.rs::a_chunk_past_the_declared_size_fails_the_session`                                  |
| 12  | chunk checksum                              | 400                | Built                                                                                          | `capsule-server/src/upload/chunk/tests.rs::a_checksum_header_is_a_bare_lowercase_sha256`                            |
| 13  | committed set is whole                      | —                  | Built                                                                                          | `capsule-server/tests/upload.rs::a_replay_on_a_session_still_short_of_its_size_finalizes_nothing`                   |
| 14  | recomputed hash                             | failed             | Built; shares the client's hasher [#1484](https://github.com/Capsulsaurus/Capsule/issues/1484) | `capsule-server/tests/drops.rs::a_drop_whose_bytes_are_not_its_declared_hash_is_refused_and_gives_the_link_back`    |
| 15  | 1 to 8 again                                | failed             | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::finalization_re_runs_the_battery_against_the_moment_it_runs_at`       |
| 16  | closed action                               | 400                | Built                                                                                          | `capsule-server/tests/ops.rs::an_unknown_action_is_refused`                                                         |
| 17  | prior record is the head                    | 409                | Built                                                                                          | `capsule-server/tests/ops.rs::a_manifest_that_does_not_chain_is_a_stale_revival`                                    |
| 18  | album epoch never regresses                 | 400                | Built                                                                                          | `capsule-server/tests/upload.rs::a_create_below_the_albums_epoch_is_refused_at_finalization`                        |
| 19  | capability                                  | 401, 403           | Built                                                                                          | `capsule-server/tests/federation.rs::a_capability_this_server_did_not_issue_is_unauthenticated`                     |
| 20  | pulled entries                              | refused            | Built                                                                                          | `capsule-server/src/federation/pull/validate/tests.rs::an_unknown_suite_is_refused`                                 |
| 21  | per-peer budgets                            | 429                | Partly: CPU is not metered                                                                     | `capsule-server/tests/federation.rs::a_peers_budget_is_enforced_and_resets_with_the_window`                         |
| 22  | cursor MAC                                  | 400                | Built                                                                                          | `capsule-server/tests/sync.rs::a_forged_cursor_is_refused_with_its_code`                                            |
| 23  | directory publish                           | 403, 409           | Built                                                                                          | `capsule-server/tests/directory.rs::a_second_identity_key_cannot_take_over_an_anchored_account`                     |
| 24  | federated report                            | 403                | Built                                                                                          | `capsule-server/tests/federation.rs::a_stranger_cannot_spend_a_real_peers_intake_budget`                            |
| 25  | metadata blob hash                          | 400                | Built                                                                                          | `capsule-server/src/upload/envelope/tests.rs::invariant_25_binds_a_metadata_upload_to_the_hash_its_manifest_signed` |
| 26  | live link                                   | 404, 409, 413      | Built                                                                                          | `capsule-server/tests/drops.rs::an_unknown_expired_revoked_or_spent_link_is_one_answer`                             |
| 27  | drop content type                           | 400                | Built                                                                                          | —                                                                                                                   |
| 28  | drop size                                   | 400, 413           | Built                                                                                          | `capsule-server/tests/drops.rs::an_oversized_file_is_told_so_rather_than_told_the_link_is_full`                     |
| 29  | owner quota                                 | 403                | Built                                                                                          | `capsule-server/tests/quota.rs::a_drop_to_a_suspended_owners_link_is_refused_until_the_owner_is_unsuspended`        |
| 30  | drop descriptor                             | 400                | Built                                                                                          | `capsule-server/tests/drops.rs::a_drop_that_names_an_album_is_refused_rather_than_ignored`                          |
| 31  | drop rate limits                            | 429                | Built                                                                                          | `capsule-server/tests/drops.rs::drop_session_creation_is_rate_limited_per_source_independently_of_the_link`         |
| 32  | adoption                                    | 400, 403, 409      | Partly: the header check [#1357](https://github.com/Capsulsaurus/Capsule/issues/1357)          | `capsule-server/tests/drops.rs::an_adoption_that_is_refused_returns_the_drop_to_the_inbox`                          |
| 33  | receipt with the finalization               | 409                | Built                                                                                          | `capsule-server/src/index/postgres/tests.rs::a_receipt_that_fails_rolls_the_index_rows_back`                        |
| 34  | attestation echoes the nonce                | —                  | Built                                                                                          | `capsule-server/tests/storage.rs::a_signed_verdict_verifies_under_the_attestation_key_and_binds_the_nonce`          |
| 35  | album roster                                | 400, 403, 404, 409 | Built                                                                                          | `capsule-server/tests/roster.rs::a_roster_not_attested_by_a_live_owner_device_is_refused`                           |
| 36  | blobs are the manifest's, and headers agree | failed             | Partly: hashes only [#1357](https://github.com/Capsulsaurus/Capsule/issues/1357)               | `capsule-server/tests/upload.rs::an_adoption_contradicting_a_held_original_is_an_envelope_mismatch`                 |
| 37  | identity key at registration                | 400                | Planned [#1441](https://github.com/Capsulsaurus/Capsule/issues/1441)                           | —                                                                                                                   |

### On `POST /v1/upload` (session creation)

- **1.** `X-Capsule-Protocol` ∈ server `[Min, Max]` → else `426`, no session.
- **2.** `crypto_suite_id` ∈ [](/design/cryptography/primitives/#primitives-inventory) → else `400`.
- **3.** `hash` length = the suite's digest size → else `400`.
- **4.** `size` ∈ (0, `max_file_size`] → else `400`/`413`.
- **5.** `content_type` ∈ the closed enum for this protocol version → else `400`.
- **6.** `album_id` exists, caller has write capability, album's pinned `protocol_version` = request's → else `403`.
- **7.** `created_by_device` is listed and not revoked in the uploader's device directory **version in force when the server receives the request** → else `403`. No `timestamp` is compared: a self-asserted time cannot prove when a device was enrolled, and a backdated one must buy nothing. An account with no published directory has no device and is refused. Re-run at finalization (15), so a device revoked in between is refused; a rebuild re-checks against the version in force at the manifest's ledger position ([](/design/filesystem/server/#rebuild)).
- **8.** `timestamp` within the gross-drift bound ([](/design/threat-model/schema-rules/#timestamp-grammar)), which is not an authorization control → else `400`.

### On each `PATCH /v1/upload/{id}` chunk

- **9.** The range is admitted against the committed set and the in-flight ranges before any byte is written (admission rules in [](/design/transfer/upload/#chunk-rules-and-strictness)): disjoint → written and committed; wholly committed → duplicate, nothing written; any other overlap → `409 range_conflict`; over the session's in-flight cap → `409 too_many_in_flight`; past the fragment bound → `409 too_fragmented`.
- **10.** Well-shaped chunk: `application/octet-stream` (`415`), non-empty, offset 4 KiB-aligned and length 4 KiB-aligned unless it ends at `size` (`400`), ≤ protocol max (`413`).
- **11.** Range end ≤ declared `size` → else `400 size_exceeded`, nothing written.
- **12.** `chunk_hash` comes from the **required** `X-Capsule-Checksum` and matches the body → else `400`, nothing persisted.

### At finalization

- **13.** Committed set = `[0, size)`, the claim's precondition.
- **14.** Recomputed ciphertext hash = declared `hash` → else `FailedProcessing`. The server computes it with the same `capsule_core` hasher the client uses, so this check does not catch a hasher bug both share ([](/design/threat-model/risks/)).
- **15.** 1–8 re-run before the commit ([](/design/transfer/upload/#finalization-and-integrity)) and again inside the index transaction → else `FailedProcessing`.
- **36.** The original and metadata blobs an asset holds are the ones its signed manifest names, compared inside the index transaction whichever lands second ([](/design/transfer/upload/#finalization-and-integrity)); and each blob's header agrees with the signed manifest that names it, checked without a key: known `magic` and `format_version`, reserved bytes zero, `suite_id` = `crypto_suite_id`, `key_epoch` = `0` on an asset blob whose `key_mode` is `wrapped` and `amk_version` on every other blob, a wrapped asset's metadata blob included, the STREAM nonce prefix = `nonce_prefix`, and `commitment` = the manifest's mirrored commitment ([](/design/cryptography/encryption/#header-and-manifest-agreement)) → else `FailedProcessing` with `error.upload.envelope_rejected`, nothing indexed. The address already matched, so a disagreement is the signer's own inconsistency.

### In the index critical section (every manifest write, upload or lifecycle)

Enforced inside the critical section that mints the sequence number, for lifecycle writes ([](/design/authorization/#the-lifecycle-write-surface)) **and** upload `replace`. Checked at the gate instead, concurrent replaces could both pass.

- **16.** `action` ∈ closed enum → else `400`.
- **17.** `prior_provenance_hash` = last accepted manifest hash for the `asset_id` → else `409` (stale revival).
- **18.** `amk_version` never regresses per album → else `400`. The server compares it with the value it holds. It has no MLS commit chain, so that the epoch was ever minted is the client's check (:rule[C1]). A `create` refused here was never published; its client re-seals it at the album's current epoch and retries once ([](/design/transfer/upload/#stale-epoch-create)). A device that does not yet hold that epoch's key cannot, and keeps the asset local until the key arrives.

### On federation pull (server-to-server)

- **19.** Capability verifies, unexpired, `jti` unrevoked (≤ 15 min cache), and recorded here for the member's grant epoch → else `401`/`403`.
- **20.** 1–18, 25 and 36 re-applied to every pulled entry (36 needs no key, and the pull worker caches pulled blobs), each as strict as the compacted feed lets a receiver check it. There are no inbound federated writes yet. Where the feed cannot show what the write-time rule reads, the pull applies it as follows:
  - **7** is left to the receiving client, which holds the device directory a capability does not reach.
  - **17** refuses a manifest behind the held head and a second `create`. The feed serves only an asset's current manifest, so a pull cannot require `prior_provenance_hash` to equal the held head.
  - **18** holds **per asset**: an asset's `amk_version` never regresses along its own chain. The feed re-mints an asset's position without a new record and replays from zero after a restart, so an honest feed serves an older epoch's record after a newer one. The receiving client checks the epoch against the MLS commit chain.
  - **25**: a record that binds a metadata blob is served with exactly that blob. A record that binds none never replaces a metadata blob this server holds. Only a signed binding record proves a newer blob.
- **21.** Per-peer budgets (events, bytes, CPU per hour), keyed on peer origin, not token → else `429`. CPU is the pull worker's and not yet metered.

### On the sync feed, directory publish, and federated reports

- **22.** `sync_cursor` carries a server-only MAC; a forged cursor → `400`. Clients separately enforce `sync_seq` monotonicity ([](/design/sync/#discovering-what-changed)).
- **23.** `DeviceDirectory` publish: `directory_version` strictly increases (else `409`) and its User IK signature verifies under the account's stored **identity anchor** ([](/design/authentication/#the-identity-anchor)), which the key named in `X-Capsule-Identity-Key` must equal; where an account has no anchor yet, its first publish pins that key → else `403` ([](/design/cryptography/devices/#device-directory)).
- **24.** Federated report: signature verifies under the peer's pinned key **before** its budget is charged; unpinned peer → `403` ([](/design/moderation/#federated-reporting)).

### On `PUT /v1/albums/{album_id}/roster` (album roster publish)

- **35.** Canonical, bounded CBOR naming this album, no duplicates, owner excluded (`400`); caller owns the album (`404`); `attester_sig` under a non-revoked caller device (`403`); `roster_version` strictly greater than held or an identical replay, `amk_epoch` non-regressing (`409`); at most 16 above held, so membership cannot be frozen (`400`). Omitted members are marked revoked, never deleted. Owner: [](/design/authorization/).

### On any write whose bundle carries a metadata blob

- **25.** The metadata blob's content hash = the manifest's `metadata_blob_hash` → else `400`, nothing written ([](/design/metadata/#local-and-server-metadata-equivalence)).

### On `POST /d/{opaque_id}` (upload-link drop session) and adoption

A drop ([](/design/web-upload/#security-contract)) has no manifest, so these replace 1–8; chunks and finalization reuse 9–14.

- **26.** Link is live (exists, unexpired, unrevoked) → else indistinguishable `404` (never `410`); cumulative caps exhausted → `409`/`413`.
- **27.** `content_type` ∈ the link's pinned closed enum → else `400`.
- **28.** `size` ∈ (0, link `max_file_size`] → else `400`/`413`.
- **29.** Owner quota admits the declared size at session creation ([](/design/quota/#enforcement-points)) → else `403`.
- **30.** `DropDescriptor` well-formed, `kem_ct` length matches the suite, the suite's chunk size, and a size that is what the plaintext size encrypts to; **no** album, `amk_version`, manifest, or provenance field → else `400`.
- **31.** Rate-limited per `{opaque_id}` and per IP → else `429`.
- **32.** Adoption: the `create` manifest passes 1–8, 16–18, 25 and 36 (the drop's blob header against the adopter's manifest, so `key_epoch` is `0`); references a blob in **the caller's own** inbox; `key_mode` closed. Inbox→album promotion and inbox-row delete are one transaction → else `400`/`403`/`409`, nothing written.

### On `POST /v1/auth/register` (password account creation)

- **37.** The request carries the User IK public key and an IK signature over a domain-separated message naming the address and this server's origin, and the signature verifies → else `400`, nothing created. The IK is pinned as the account's identity anchor in the same transaction that creates the account, so no later credential can pin another ([](/design/authentication/#the-identity-anchor)). Every later directory publish verifies under it (23).

### On custody receipts and signed attestations

- **33.** A `CustodyReceipt` ([](/design/transfer/durability/#custody-receipts)) is signed and persisted only inside the finalization transaction (both or neither); `receipt_seq` strictly monotonic and `prior_receipt_hash` chained within the owner's chain, never overwritten. Before `Completed` → `409`.
- **34.** A `StorageAttestation` ([](/design/transfer/durability/#signed-storage-attestation)) echoes the client `nonce` and signs the same state read that produced its verdict.

## Client-Side Validation Invariants

A client runs these before it applies any received data. Skipping one makes a client _faulty_.

:::rules[Client checks]{complete}

C1 (planned #1628). `verify_asset` ([](/design/cryptography/write-authorization/)) runs on every asset manifest, and a failure
quarantines the asset. This includes that the epoch is one the album's authority attests.

C2 (planned #1533). No client check compares a self-asserted time with a device's enrolment or revocation. Today
`verify_asset` and `verify_derivative` both compare one with `added_at`. That proves nothing, since the signer picks the
time, and it refuses an honest record from a device whose clock runs behind.

C3 (planned #1634). A structure whose `sidecar_schema` is above the client's maximum, or whose `protocol_version` is above the one it
implements, is kept verbatim and never applied or written. The same holds for a newer asset-manifest schema, which is
shown as needing an update. An older or malformed one is refused. Today the schema halves hold, and the protocol date is read only from the unsigned feed entry, which refuses the whole page.

C4. An unknown closed-enum value is refused, and the bytes are kept without the value being applied.

C5. The client keeps the latest provenance hash of each asset, and refuses and shows a manifest behind it.

C6. A persisted sidecar equals the decrypted blob byte for byte, and the blob's hash equals `metadata_blob_hash`. If
not, the asset is quarantined ([](/design/metadata/#local-and-server-metadata-equivalence)).

C7. Every upload's custody receipt is verified and kept ([](/design/transfer/durability/#custody-receipts)). If it does
not verify, the write is unconfirmed.

C8 (planned #1358). Discarding the only copy of irreplaceable bytes requires every condition of
[](/design/transfer/durability/#verify-before-destroy). A delete the user asks for is not gated. Today only
the open after sealing is not required.

C9 (planned #1580). The client keeps a high-water mark of each user's `directory_version`, and refuses and shows a
regression. Peering keeps one; the other paths that read a directory do not.

C10 (planned #1606). An OR-set remove of an unobserved `add_id` is refused. The operation refuses it; a merge of another
replica's set does not.

C11. `revoke_all_sessions` is acted on only with a proof signed by the User IK over a challenge this server issued.

C12 (planned #1614). Bytes of remote origin are decoded only in the sandboxed decoder ([](/design/clients/#sandboxed-decoder)).
Until a platform has one, guest drops are decoded only by the core's codecs, in process like all other remote bytes. Most of those are
memory-safe Rust ([](/design/clients/#sandboxed-decoder)).

C13 (planned #1357). A blob that will not open is classified into exactly one state of
[](/design/cryptography/encryption/#reading-a-blob). It is never decrypted on a commitment mismatch, and a failed ranged
read is never reported as sealed bad at source before a whole-blob address check.

C14. Every response body is capped after content decoding, per operation, before it is parsed. No
allocation is sized from a length the server or a peer states.

C15 (planned #1360). An `AlbumKeyDistribution` is accepted only if it equals the receiver's own export for that epoch,
and never overwrites a held key ([](/design/cryptography/album-keys/#key-delivery-and-who-may-send-it)).

:::

### Bulk and Automatic Changes

An operation that changes many assets at once, or runs without a decision per asset, can do in a second what no one
would do by hand: a scan, a watched folder, a duplicate review, a migration.

:::rules[Bulk and automatic changes]{complete}

B1. Absence is never a delete. A file missing from a scanned folder, a source that disappears or a scan that matches
nothing changes nothing in the library. It is reported.

B2 (planned #1482). A bulk trash, release or replace shows a dry-run list first, and a run past its cap pauses for
confirmation. No automatic process deletes or purges what a user has not trashed.

B3 (planned #1287, #1289). Merging people, duplicates or stacks writes ordinary signed operations that never delete
their inputs, so a merge can be undone and a replayed one does nothing.

B4 (planned #1287). A model, schema or feature migration carries user corrections forward or keeps them verbatim. It
never asks the user to discard names, labels or edits to proceed.

B5 (planned #1482). Hiding, trashing or restoring a stack member applies to the whole stack in one atomic batch.

B6. The server never moves a file a user can see. Its layout is opaque and content-addressed, and folder layouts exist
only in exports ([](/design/export/)).

:::

## Protocol and Capability Negotiation

Every versioned surface is guarded once, before any state is written, by a gate that fails closed. There is no
negotiation and no degraded mode.

### Universal Headers

The negotiation headers are specified in [](/reference/api/conventions/#protocol-negotiation). A client or peer sends
`X-Capsule-Protocol` (its protocol date), `X-Capsule-Crypto-Suite` on writes and `X-Capsule-Sidecar-Schema`; the SDK
sends all three on every request. The server answers with its window in `X-Capsule-Protocol-Min` and `-Max`, and with
`X-Capsule-Min-Client-Build`, an advisory cutoff. `cohort_hash` is deliberately a body field
([](/design/authentication/#device-cohorts)).

:::rules[Headers]{complete}

H1. The accepted window is on every response, refusals included, and is compared with the date the request declares.

H2. A new `X-Capsule-*` header is declared on the operations that read or send it, so the OpenAPI document is the
census. Besides the six above it declares `Offset`, `Committed`, `Content-Length`, `Upload-Status`, `Upload-Error`,
`Checksum` (required on a chunk), `Session-Expires-In`, `Session-Idle-Expires-In`, `Advice`, `Identity-Key` (required
on a directory publish) and `Request-Signature` (federation). The SDK also reads `X-Capsule-Error-Code`, which no server sends; it should go.

:::

### Fail-Closed Rules

:::rules[The gate]{complete}

F1. A protocol date outside `[Min, Max]` is `426` on a write. A read of any version succeeds.

F2. A write with an unknown crypto suite, or a sidecar schema above the server's maximum, is `400`.

F3. A federation capability is a further `401` or `403` layer and never stands in for the protocol header.

:::

## Idempotency Invariants

A client that loses an answer retries, so a retry has to be safe wherever it can happen.

:::rules[Retries]{complete}

I1. On a listed surface a duplicate is a no-op, and the same key with different content is corruption.

I2. A surface not listed is not idempotent.

:::

| Surface                                                                                                                            | Key                                                | Duplicate                                                                                                                                                                                                                                                                    |
| ---------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Upload chunk                                                                                                                       | `(upload_id, byte range)`                          | Wholly committed → the session's state, nothing written, bytes not compared and never written (a changed source is stopped by the client's chunk-tag guard in [](/design/cryptography/encryption/#encryption-workflow)); partial overlap → `409 error.upload.range_conflict` |
| Session creation                                                                                                                   | `(owner_id, hash, album_id)`                       | Active session returned; finalized → `409 error.upload.duplicate_blob` + existing asset                                                                                                                                                                                      |
| Lifecycle manifest                                                                                                                 | `(asset_id, prior_provenance_hash, manifest_hash)` | Chain advances once                                                                                                                                                                                                                                                          |
| Metadata update                                                                                                                    | op id + `(asset_id, prior_provenance_hash)`        | Structurally identical                                                                                                                                                                                                                                                       |
| Federation capability proof                                                                                                        | `(peer_id, jti)`                                   | Same response                                                                                                                                                                                                                                                                |
| Federation pull                                                                                                                    | `(peer_id, sync_cursor)`                           | Same page                                                                                                                                                                                                                                                                    |
| MLS commit                                                                                                                         | Group commit chain (OpenMLS)                       | Rejected                                                                                                                                                                                                                                                                     |
| Album upgrade ([](/design/versioning/#album-upgrade-ceremony)) / MLS re-key ([](/design/mls-resilience/#group-re-keying-ceremony)) | `intent_id`                                        | Never forks or re-keys twice                                                                                                                                                                                                                                                 |
| Device enrollment ([](/design/device-enrollment/#cross-device-add))                                                                | Single-use enrollment code                         | Re-redemption rejected                                                                                                                                                                                                                                                       |
| Share/upload-link create                                                                                                           | Client op id                                       | Returns the minted link                                                                                                                                                                                                                                                      |
| Share/upload-link revoke                                                                                                           | `link_id`                                          | No-op                                                                                                                                                                                                                                                                        |
| Drop adoption                                                                                                                      | `drop_id` (invariant 32)                           | Returns the promoted asset                                                                                                                                                                                                                                                   |
| Album roster publish                                                                                                               | `(album_id, roster_version)` (invariant 35)        | Identical bytes → `200 replayed`; different → `409 error.album.roster_stale`                                                                                                                                                                                                 |

## Atomicity Invariants

:::rules[All or nothing]{complete}

A1. Each blob of a bundle finalizes on its own, and its index rows and custody receipt commit in one transaction. A
failure ends the session and the partials are collected. A bundle becomes visible only once its provenance and metadata
blobs have finalized, and a `replace` applies as one act when its manifest lands.

A2 (planned #1482). A stack edit stages every file and renames them together. Any failure discards the bundle.

A3 (planned #1293, #1482). A batch metadata change (a time correction, a duplicate merge, a rule action, a stack-wide
hide or trash) is staged and committed together under the same rule.

A4 (planned #1359). An epoch bump and its write-tier rotation are one MLS commit. The MLS authority does this; no
production album runs on it.

A5 (planned #1359). An album upgrade is one MLS commit, the tombstone.

A6. A lifecycle manifest and its provenance are the same act, because the entry is the manifest and its chain link.

:::

## Validation

The index names one test for each server check. For the rest:

- :rule[C1]: `capsule-core/src/crypto/verify_asset/tests.rs::reject_wrong_epoch_above_ceiling` and its neighbours. :rule[C3]: `capsule-sdk/src/sync/tests.rs::forward_version_entry_is_rejected_without_partial_apply`, `capsule-library/src/lifecycle/sync_apply/tests.rs::a_record_of_an_unknown_version_is_quarantined_not_applied`.
- :rule[C4]: `capsule-core/src/sidecar/gps_capture/tests.rs::an_unknown_closed_set_value_is_refused`. :rule[C5]: `capsule-library/src/lifecycle/sync_apply/tests.rs::replayed_create_is_quarantined`.
- :rule[C6]: `capsule-core/src/crypto/verify_asset/tests.rs::metadata_binding_one_byte_sidecar_mutation_quarantines`. :rule[C7]: `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_on_an_unpinned_receipt_key`.
- :rule[C10]: `capsule-core/src/metadata/crdt/or_set/tests.rs::remove_of_unobserved_add_id_is_rejected`. :rule[C11]: `capsule-server/tests/revoke.rs::a_proof_for_one_challenge_does_not_redeem_another`.
- :rule[F1]: `capsule-server/src/negotiation/tests.rs::a_protocol_outside_the_window_is_426_on_a_write_and_admitted_on_a_read`. :rule[H1]: `capsule-e2e/tests/protocol_contract.rs::e2e_case_9_reads_at_an_old_protocol_succeed_and_carry_the_window`.
- :rule[I1]: `capsule-server/tests/ops.rs::a_replayed_manifest_returns_the_same_response_and_writes_nothing`. :rule[A1]: `capsule-server/src/index/postgres/tests.rs::a_receipt_that_fails_rolls_the_index_rows_back`.
- :rule[A4]: `capsule-core/src/crypto/authority/openmls_authority/tests.rs::write_tier_distribution_must_match_the_chain_attestation`.

:rule[B1] has no test of its own, and no test compares the idempotency table with the surfaces.

## Gaps

- **7** reads `added_at` instead of the directory version in force at receipt ([#1483](https://github.com/Capsulsaurus/Capsule/issues/1483)).
- **14** has no independent counterpart ([#1484](https://github.com/Capsulsaurus/Capsule/issues/1484)).
- **36** compares hashes only, and only for the original and metadata blobs, because blobs carry no header ([#1357](https://github.com/Capsulsaurus/Capsule/issues/1357)).
- **37** is not enforced: a password account's anchor is pinned by its first directory publish ([#1441](https://github.com/Capsulsaurus/Capsule/issues/1441)).
- Derivative manifests reach the index without their signer being checked ([#1363](https://github.com/Capsulsaurus/Capsule/issues/1363)).
