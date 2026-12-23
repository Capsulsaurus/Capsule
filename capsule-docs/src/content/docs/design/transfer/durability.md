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

V1 (planned #1358). The writer opened what it sealed: after sealing and before signing it decrypted every chunk and matched the source, for the exact bytes whose address the receipt names ([](/design/cryptography/encryption/#encryption-workflow)). Bytes sealed under a wrong key, associated data or nonce pass every later check. An original without this record is retained.

V2. A custody receipt covering every declared blob is held and verifies ([](#custody-receipts)).

V3. `/v1/storage/verify` answers `durable`, lists exactly the declared blobs in order, and each per-blob fact agrees. A verdict that leaves one out or adds one retains the original.

V4. The verdict of :rule[V3] also carries `deep = intact` for every declared blob, from a check asked for after the receipts were fetched. A missing, throttled or `corrupt` deep result retains the original. An asset whose receipts are incomplete is not deep-checked, so it spends none of the budget.

V5. `verify_asset` accepts the asset ([](/design/cryptography/write-authorization/)).

V6. Every other outcome retains the bytes: a transport failure, a non-durable verdict, an unverified receipt. The client retries with backoff, so a server that withholds receipts never becomes the sole holder of an only copy.

V7. A `corrupt` deep result also has the original uploaded again: the server has quarantined it and dropped it from the feed, and the next push sends what the feed does not list ([](/design/transfer/#repairing-a-lost-or-corrupt-blob)).

V8. A verdict is point-in-time. It releases nothing once 60 seconds have passed since it arrived, or once the clock has gone back; the bytes stay and the client asks again. The collector cannot delete a blob that just answered `durable` sooner than its grace window. Together these make the gate sound without a lease. A client asks for at most 100 assets at a time and acts on each answer before it asks for the next.

:::

:::rules[Where the gate applies]{complete}

W1. Deleting a Move-mode import source. The local commit never deletes it: source and library copy must both read back as the signed original, then the gate must pass. With no server to ask, every source is kept.

W2 (planned #1625). Each release of a streaming import's window ([](/design/import/pipeline/#import-upload-streaming-mode)). The gated release exists; nothing calls the streaming import.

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

R7 (planned #1376). A pin is extended only by a key that an already pinned key signs. Today any added key is accepted, so whoever can alter the published record can forge receipts that satisfy the gate.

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

- The gate: `capsule-library/src/library/storage_verify/tests.rs::destructive_paths_gate_on_custody`, `capsule-sdk/src/verify/tests.rs::a_real_move_import_releases_its_source_through_the_resolved_verifier`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_without_an_intact_reread`, `capsule-sdk/src/verify/tests.rs::resolved_custody_expires_with_the_reverify_window`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_on_an_unpinned_receipt_key`.
- The verdict: `capsule-server/tests/storage.rs::an_unassociated_hash_is_not_stored_even_when_the_bytes_are_there`, `capsule-server/tests/storage.rs::another_owners_asset_is_not_verifiable`, `capsule-server/tests/storage.rs::a_blob_awaiting_collection_is_stored_but_not_retrievable`, `capsule-server/tests/storage.rs::an_asset_whose_manifest_never_landed_is_stored_but_not_retrievable`, `capsule-server/tests/storage.rs::a_deep_scan_catches_corruption_a_structural_check_calls_stored`.
- Receipts: `capsule-server/tests/receipts.rs::successive_receipts_chain`, `capsule-server/src/attestation/fill/tests.rs::every_receipt_ends_in_the_ledger_alone`, `capsule-library/src/library/receipts/tests.rs::two_versions_at_one_position_are_both_kept`, `capsule-server/tests/receipts.rs::the_receipt_names_the_bytes_the_server_hashed`, `capsule-library/src/library/key_pins/tests.rs::a_dropped_key_refuses_even_when_another_is_added`.
- Attestations: `capsule-sdk/src/verify/tests.rs::a_replayed_attestation_is_rejected`, `capsule-library/src/library/attestations/tests.rs::appending_is_idempotent_on_the_nonce_and_keeps_arrival_order`.
- A displaced original: `capsule-library/src/lifecycle/sync_apply/tests.rs::a_remote_replacement_holds_the_original_it_displaces`, `capsule-library/src/lifecycle/superseded/tests.rs::a_displaced_original_is_held_until_the_gate_passes`, `capsule-library/src/lifecycle/superseded/tests.rs::an_unfinished_replacement_is_undone_on_open`.
- Not tested: the whole gate against a server that loses bytes between the verdict and the release.

## Gaps

Open after seal [#1358](https://github.com/Capsulsaurus/Capsule/issues/1358), key succession [#1376](https://github.com/Capsulsaurus/Capsule/issues/1376), byte-priced verify [#1442](https://github.com/Capsulsaurus/Capsule/issues/1442), space recovery [#1297](https://github.com/Capsulsaurus/Capsule/issues/1297).
