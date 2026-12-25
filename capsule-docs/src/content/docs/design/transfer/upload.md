---
title: Upload
description: Resumable, content-addressed upload sessions, chunk admission, finalization, and the error codes a client branches on
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c5444cf2e1b97d9c98238715ac154369bde0d53869f4b0b398fb146f67f05cfb
  basis: sha256:1dd25f42b6a42fffb44024d354b6c9527d34e9ba6ef0e3119912b15fbfbdf378
governs:
  - capsule-server/src/upload
  - capsule-server/src/routes/upload.rs
  - capsule-server/src/routes/sessions.rs
  - capsule-server/src/store/upload.rs
  - capsule-server/src/blob
---

An upload is a large secret crossing an unreliable link to a server that cannot read it. It must survive losing the connection at any byte, resume without trusting either side's memory, and end in exactly one of two ways: the bytes the client declared are stored and receipted, or nothing is. This page is the wire protocol and the server's half. How a client plans and recovers is [](/design/transfer/upload-client/).

## Threat

The server assumes any client may be broken, outdated or malicious. No request, sequence of requests or connection behaviour may corrupt stored data, wedge another session, exhaust a shared resource, or reveal that a session it does not own exists. Being keyless, the server verifies only ciphertext: that the stored bytes hash to what the manifest signs. Whether they decrypt is the client's check, made before the upload and again on download.

## What Gets Uploaded

One asset is a **bundle** of independent blobs ([](/design/filesystem/server/#uniform-opaque-blobs)): the original, its derivatives, its metadata, and the signed manifests that name them. The manifests are the only members the server can read.

::source{file="capsule-server/src/store/upload.rs" symbol="BlobRole"}

:::rules[Bundle]{complete}

B1. Everything is encrypted and signed before transmission. The server never decodes, extracts or thumbnails.

B2. Each blob has its own session and declares its role from the closed enum above.

B3. The members of a `create` may land in any order. The asset becomes visible to other devices when its provenance and metadata blobs are finalized; whether the original has landed travels separately ([](/design/transfer/download/#awaiting-original)).

B4. The envelope sent with a create is a key-free projection for validation. The signed bytes are the provenance blob, and the server never serves the projection, or anything re-encoded from it, where a manifest is expected.

B5. A `derivative` envelope declares its role and format, a still format outside the closed set is refused, and every other role is refused both fields.

:::

### Replace

A `replace` changes an asset that is already visible, so it must not be seen half-applied.

:::rules[Replace]{complete}

R1. A replace is applied as one act when its manifest lands. Its other members commit bytes and change nothing observable.

R2. The manifest therefore lands last, the protocol's only ordering rule. A create for one whose named members the server does not hold is refused `409 error.upload.replace_incomplete` with `Retry-After`, and retried. A member lost after that fails the session with the same code in `HEAD`.

R3. Stale-chain and epoch checks (invariants 17 and 18 of [](/design/threat-model/validation/#server-side-validation-invariants)) run inside the critical section that re-points the roles.

R4. The blobs of an abandoned replace are collected and their quota credited back.

R5. A replace names only blobs the asset already holds, or blobs the same account finalized for that asset; the custody receipt of that finalization is the evidence. Whoever has seen a manifest knows the addresses in it, so an address proves nothing. Any other blob is refused as an absent one is (:rule[R2]), so the refusal does not say whether the store holds it.

:::

### Stale-Epoch Create

:::rules[Stale epoch]{complete}

E1. A `create` sealed under an epoch older than its album's current one is refused at finalization with `error.upload.envelope_rejected` and writes nothing. The refusal is final for that envelope, and the client's way forward is to re-seal it ([](/design/transfer/upload-client/#re-sealing-a-refused-create)).

:::

## Endpoints

Create, `HEAD`, `PATCH`, cancel, list and receipt are in [](/reference/api/upload/). Each requires a bearer token and the protocol handshake.

:::rules[Requests]{complete}

N1. Create reserves the pending asset and the declared size against quota. An active duplicate returns the existing session.

N2. `HEAD` is the resumption primitive: committed prefix and set, status, expiry, advice, and the code of a failure.

N3. `DELETE` removes the staged file, the session and the reservation, and is refused once finalizing or terminal. It is serialised with admission, so a range in flight when its session is deleted is never recorded.

N4. The session list covers the uploader's own live sessions. An unknown status filter is refused, never ignored.

:::

## Chunk Rules and Strictness

A session's bytes sit on a 4 KiB grid, and a chunk is any run of whole grid blocks the client chooses. Ranges may arrive in any order and size, because what matters is only the **committed set**: the ranges the server has made durable.

```mermaid title="Admitting one range"
flowchart TB
    patch["PATCH: offset, length, checksum"]:::client --> checked{"On the grid, in size,<br/>checksum matches?"}
    checked -->|no| refuse["Typed refusal,<br/>nothing written"]:::store
    checked -->|yes| set{"Against committed<br/>and in-flight ranges"}
    set -->|inside committed| dup["204, nothing written"]:::server
    set -->|overlaps| conflict["409 range_conflict"]:::store
    set -->|disjoint| claim["Claim, write, fsync,<br/>record, 204"]:::accent
```

::source{file="capsule-server/src/upload/chunk.rs" symbol="MAX_CHUNK_BYTES"}

::source{file="capsule-server/src/upload/chunk.rs" symbol="MAX_FRAGMENTS"}

:::rules[Chunks]{complete}

C1. Strictness covers JSON bodies, where unknown fields are refused, and the values of the headers the server reads. An unknown header is ignored. Inside signed CBOR unknown keys are preserved ([](/design/principles/#postels-law-asymmetric)).

C2. Declared size, hash, offsets and quota all count the whole blob from its first stored byte.

C3. A chunk is `application/octet-stream`, non-empty, at most 16 MiB, and starts and ends on the 4 KiB grid, except that the last may end at the declared size.

C4. A range past the declared size is refused, writes nothing, and fails the session: its declaration is broken. This is decided before any overlap, so such a range is never answered as a conflict.

C5. Every chunk carries its SHA-256, which the server verifies before it writes.

C6. The committed set is the only truth about a session's bytes. Staged bytes outside it are garbage.

C7. Admission is decided atomically per session, before any byte is written. A range disjoint from everything is claimed, written, fsynced, recorded and answered `204`. One wholly inside the committed set is answered `204` and writes nothing. An exact repeat of a range in flight waits a bounded time for the first attempt. Any other overlap is `409 error.upload.range_conflict`.

C8. No write touches a committed byte, and no two requests write one byte concurrently. A claim is released only when every write issued under it has returned, so an abandoned write cannot land after a retry commits.

C9. A range inside the committed set is a duplicate without comparing bytes, so different bytes sent over committed ones are never written and the client is not told. The client's own source guards, and the finalize re-hash, catch a source that changed.

C10. A session has at most 16 ranges in flight, a cap fixed at creation and advertised. One more is `409 error.upload.too_many_in_flight`.

C11. The committed set holds at most 64 fragments, counting the merge of the new range and one for each other range in flight. Past that is `409 error.upload.too_fragmented`. With nothing else in flight a gap-filling write is always admissible.

C12. A session finalizes when the committed set is exactly the declared size.

:::

### Hostile Clients

:::rules[Hostile clients]{complete}

H1. A session never wedges. A failed or partial write releases its claim and commits nothing, so a retry of the same range succeeds, except after a failed flush (:rule[design/transfer#F1]).

H2. Creation and chunk writes are rate-limited per account, then per source address, and live sessions per account are capped ([](/design/rate-limits/)). A request the account budget refuses spends nothing of the address's. The source address is the one trusted proxies resolve.

H3. A chunk body is cut when it stalls or falls below a minimum sustained rate, never for its total duration, and commits nothing. A body is never buffered past the chunk maximum, and a connection that sends headers too slowly or idles is closed.

H4. A session the caller may not read is the same `404` as one that never existed. An upload id is never authority by itself. A session belongs to its uploader's account, not to an access token, so a refresh does not end an upload.

H5. Every reachable failure is a typed rejection, logged with the upload id and code.

H6. A panic in a handler is caught at the router and answered `500 error.request.failed`, without state and without a word of the panic. The connection stays up. The contract does not declare it: a panic is a defect, not an answer.

:::

### Protocol Versioning

:::rules[Versioning]{complete}

P1. The handshake refuses a version outside the window with `426` before anything is reserved ([](/design/threat-model/validation/#protocol-and-capability-negotiation)). There is no capability negotiation.

P2. The date changes only for an incompatible change to range or admission semantics, a protocol bound, finalization or the state machine. Server advice is tunable, not protocol.

P3. A session keeps the size, hash, in-flight cap and version it was created with until it ends.

:::

## Session State Machine

```mermaid title="Upload session states"
stateDiagram-v2
    [*] --> Pending: create
    Pending --> Uploading: first accepted chunk
    Uploading --> WaitingForProcessing: committed set complete, finalize claim
    Pending --> [*]: lifetime cap or discard
    Uploading --> [*]: lifetime cap or discard
    WaitingForProcessing --> Completed: finalization succeeded
    WaitingForProcessing --> FailedProcessing: hash, size or envelope failure
```

:::rules[States]{complete}

S1. `WaitingForProcessing` is neither evictable nor cancellable and always reaches a terminal state. A claimed session does not expire: when its finalizer is gone, a pass that runs once a minute finishes it. Its outcome stays readable for at least an hour.

S2. `FailedProcessing` removes the staged bytes and the reservation and keeps the status record.

:::

### Session Lifetime and Discard

:::rules[Lifetime]{complete}

L1. An unfinished session survives at least 1 hour after its last accepted chunk, or until the 24-hour cap if that comes first, and none outlives 24 hours. Both are advertised as seconds remaining, never as instants.

L2. Between the two, the server discards sessions while its blob store is below its free-space reserve, least recently progressed first, and stops as soon as the store takes new bytes again. It looks once a minute. A session with nothing staged is passed over, since discarding it frees nothing.

L3. Discarded, expired and never-existent sessions are one `404 error.upload.session_not_found`. The client re-creates the session and restarts that blob.

L4. On boot, before recovery and before the listener accepts a request, a stage with no session is deleted and an unfinished session with no stage is discarded as a cancellation is. Claimed and terminal sessions are left alone.

L5. A store that cannot answer during that scrub keeps everything it could not read, for the next boot.

:::

## Staging

Each session owns one staged file, written positionally; there is no assembly step.

:::rules[Staging]{complete}

T1. Bytes are written at their offset and fsynced, and only then recorded and acknowledged. The record is the commit point, and a lost record is a range sent again.

T2. Recording may commit without flushing the database's log: a crash then forgets the last records, and `HEAD` says so. Creating, claiming, failing and discarding a session commit synchronously.

T3. Every acknowledged chunk costs one flush, whatever its size. Moving it to finalization would weaken :rule[design/transfer#I3], and gains nothing at the chunk sizes a fast link uses.

T4. Hashing of upload bytes runs on a blocking pool, on no more threads at once than the host has cores, and never on the async workers. A window of 16 KiB or less is hashed in place, because handing it over costs as much.

:::

:rule[T3] was measured on one virtual disk under btrfs, with `measure_the_flush_of_each_chunk` in `capsule-server/src/blob/fs/tests.rs`:

| Chunk  | Flushed each | Flushed once |
| ------ | ------------ | ------------ |
| 64 KiB | 227/s        | 14,556/s     |
| 1 MiB  | 187/s        | 707/s        |
| 4 MiB  | 86/s         | 126/s        |
| 16 MiB | 30/s         | 27/s         |

With a flush each, that disk takes 14 MB/s in 64 KiB chunks and over 180 MB/s from 1 MiB up. A client sends small chunks only on a link slower than that. A disk whose flush takes far longer could change the answer, so measure it there.

## Finalization and Integrity

The completing request takes a claim and answers. Everything after runs detached, in an order that is itself the contract: each step may be repeated after a crash, and none depends on a later one.

```mermaid title="Finalization order"
flowchart LR
    claim["1 Claim"]:::server --> hash["2 Re-hash<br/>the stage"]:::server
    hash --> env["3 Envelope and<br/>signature"]:::server
    env --> commit["4 Rename onto address,<br/>sync directory"]:::store
    commit --> ledger["5 Append and sync<br/>owner ledger"]:::store
    ledger --> index["6 One transaction:<br/>rows and receipt"]:::accent
    index --> done["7 Completed"]:::server
```

:::rules[Finalization]{complete}

F1. One caller wins the claim by compare-and-set. A loser's chunk was still accepted and it answers `204`.

F2. The staged bytes are re-hashed against the declaration. A mismatch fails the session.

F3. Envelope checks re-run before the commit against the current clock and authority, so a device revoked or an album closed since creation does not slip through.

F4. A provenance blob is admitted only as the canonical encoding of a manifest that agrees with the envelope and whose device signature verifies under the key the uploader's published directory holds for an unrevoked device. A derivative manifest is held to the same: it names the envelope's asset, and the device that generated it signed it.

F5. The header of an original, a metadata blob or a derivative is compared with the manifest that names it, when the later of the two finalizes ([](/design/cryptography/encryption/#header-and-manifest-agreement)).

F5.1. A manifest that names a second file under a key epoch and nonce prefix its asset has used is refused with `error.upload.nonce_reused` (:rule[design/cryptography/encryption#Q4]).

F6. The stage is renamed onto its content address and the directory synced before anything names it.

F7. When a file already sits at the address the verified stage replaces it, so a copy nobody re-read never displaces bytes just verified, and the address is held against the collector until the index transaction commits. The hold is :rule[design/filesystem/server#GC5].

F8. The owner ledger entry is durable before the index is touched ([](/design/filesystem/ledger/)).

F9. Index rows and receipt commit in one transaction. It decides device, album and write membership again under the locks their own writers take, so a write and a change to its authority have one order.

F10. In that transaction a manifest and each blob it names are compared, whichever lands second; a disagreement is `error.upload.envelope_rejected`. An adoption is held to the same check.

F11. A refusal there writes no row and no receipt and resolves the ledger entry as refused, and the collector takes the blob. Only a write that would change a row is refused: one already held, or an op already applied, is answered as such.

F12. A `replace` member other than its manifest writes no row, only its receipt.

F13. `Completed` is a one-time acknowledgement. Standing durability is [](/design/transfer/durability/).

:::

:::rules[Reaching a terminal state]{complete}

G1. A request never waits for finalization: the completing chunk answers `waiting_for_processing` and the client reads the outcome and its code from `HEAD`. A guest drop's deposit behaves the same way ([](/design/web-upload/)).

G2. A client that disconnects stops nothing.

G3. A full session nobody claimed is claimed by the first request that meets it: a repeated range, a duplicate create, or `HEAD`.

G4. Before the listener accepts a request, boot lists every claimed session, and drives each through the same steps beside serving, re-hashing the committed blob where the stage is gone. It finalizes every full unclaimed one once it is serving. A claim with neither stage nor blob fails.

G5. There is no claim lease, because exactly one process serves a blob root and holds its lock ([](/design/filesystem/server/#blob-root-ownership)).

:::

## Idempotency and Resumption

:::rules[Idempotency]{complete}

I1. A duplicate create is keyed by owner, hash and album. An active session is returned; a finalized hash is `409 error.upload.duplicate_blob` naming the existing asset.

I2. Resume is driven by `HEAD`. The committed set it returns is never longer than the fragment bound.

I3. After a lost chunk answer, re-sending the same range, or part of it, commits it or is a duplicate. A lost finalization answer is read from `HEAD` or the session list.

:::

Planning, waiting and giving up are the client's ([](/design/transfer/upload-client/)).

## Deduplication and Merge

Refusing a duplicate is not enough. If the second asset never recorded the blob, the collector would count one holder where two depend on the bytes, and purging the first would delete the second's photo.

:::rules[Merge]{complete}

D1. A create whose hash another asset of the same owner and album holds is adopted before it is refused: the blob is recorded against the requesting asset with the same ledger entries and receipt a finalization writes, and only then is the `409` returned. Adoption stores no bytes and charges no quota. The original of a `create` is adopted from another album of the owner too, when the caller may write to it (:rule[design/organization#E3]).

D2. Every asset that depends on a blob is a row naming it, which the collector counts ([](/design/filesystem/server/#deletion-and-garbage-collection)).

D3. A merge is additive: it never deletes a blob or rewrites a manifest.

D4. Adoption does not apply to a retry of the same asset, a `replace` member, a signed manifest, or bytes the store does not hold, for which the create opens an ordinary session.

D5. An address recorded as lost counts as bytes the store does not hold.

D6. An adoption that would re-point a singular role is `400 error.upload.envelope_mismatch`.

:::

## Quota and Permissions

:::rules[Who may upload]{complete}

Q1. An upload is charged to its uploader, which may differ from the owner. The declared size is reserved at creation, after the duplicate check, and released however the session ends without its bytes ([](/design/quota/)).

Q2. An upload names its album and needs write access to it. Uploading for another owner requires a verified relationship.

Q3. Only the uploader may write a chunk. The uploader or the owner may read or cancel.

Q4. The uploading device need not be the signing device ([](/design/peering/#delegation)): the signature is verified against the signer, never the uploader.

Q5. A create naming a hand-off that has not started, is forfeited or withdrawn, is of another asset or is unknown is refused `409 error.upload.handoff_closed` (:rule[design/peering-delegation#H4]).

:::

## Adaptive Chunk Sizing

Client behaviour: [](/design/transfer/upload-client/#adaptive-chunk-sizing). The server enforces bounds by rejection and never adapts.

## Upload Tiering (Staged Uploads)

Client behaviour: [](/design/transfer/upload-client/#upload-tiering-staged-uploads). The server has no mode branch.

## Queueing Across Servers

Client behaviour: [](/design/transfer/upload-client/#queueing-across-servers).

## Failure handling

Clients branch on `error.*` codes ([](/design/i18n/#server-error-codes)), never on a status alone. The codes of each endpoint are in [](/reference/api/upload/).

:::rules[Server faults]{complete}

X1. A full disk is `507 error.upload.storage_full` and a store outage `503 error.upload.unavailable`, both with `Retry-After`. `500 error.upload.storage_inconsistent` is kept for a state the server cannot explain and is logged at `ERROR`. A finalization that met either records the same code.

X2. Below the free-space reserve, creation and chunks are refused while finalization still runs, so one client's traffic cannot fail another's finalization ([](/design/quota/#enforcement-points)).

X3. A failed flush is `500 error.upload.storage_failed`, and the session moves to `FailedProcessing` (:rule[design/transfer#F1]).

X4. A request refused because it arrived in early data is `425 error.request.too_early` ([](/design/networking/#http-transport)).

:::

## Validation

- Admission: `capsule-server/src/upload/chunk/tests.rs::the_fragment_bound_counts_the_merge_and_every_other_range_in_flight`, `capsule-server/tests/upload.rs::a_committed_range_sent_again_writes_nothing_whatever_its_bytes`, `capsule-server/tests/upload.rs::an_abandoned_write_keeps_its_claim_until_it_returns`.
- Envelope: `capsule-server/tests/upload.rs::every_creation_invariant_is_refused_with_its_status_and_code`, `capsule-server/src/upload/signer/tests.rs::a_re_encoding_that_decodes_to_the_same_manifest_is_refused`.
- Authority at finalization: `capsule-server/tests/upload.rs::a_device_revoked_between_battery_and_index_is_refused` and the album and writer tests beside it.
- Crash recovery: `capsule-server/tests/upload.rs::a_claim_whose_process_died_after_ledgering_custody_completes_at_boot`, `capsule-server/tests/upload.rs::a_recovered_claim_with_neither_stage_nor_blob_fails_rather_than_completing`.
- Adoption: `capsule-server/tests/upload.rs::a_second_asset_refused_as_a_duplicate_adopts_the_blob`, `capsule-server/tests/upload.rs::a_duplicate_whose_bytes_are_gone_opens_a_session_instead_of_adopting`.
- Slow bodies: `capsule-server/tests/upload.rs::a_chunk_body_that_trickles_below_the_minimum_rate_is_refused`.
- Failed flush: `capsule-server/tests/upload.rs::a_failed_flush_fails_the_session_and_the_degraded_root_opens_no_new_one`.
- One process: `capsule-server/tests/binary.rs::a_blob_root_has_one_serving_process`.
- Hashing: `capsule-server/tests/upload.rs::a_chunk_and_a_finalization_wait_for_a_hashing_thread_and_nothing_else_does`, `capsule-server/tests/drops.rs::a_guest_chunk_and_its_deposit_wait_for_a_hashing_thread`.
- Not tested: a handler panic.

## Gaps

New sessions are advertised one range at a time, so the parallel admission above is exercised only by tests.
