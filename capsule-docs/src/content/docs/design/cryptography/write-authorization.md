---
title: Write Authorization
description: How a client decides that a write was allowed, without trusting the server that delivered it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:f684949b110c51279efa3ae831e863ca9063ada5b66e7b9f74ea6e1b748b1f2b
  basis: sha256:031c6693546cc2c5a9fe14c9ff752041969b49930c4c4d27e22642643237d535
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-core/src/crypto/verify_asset/**
  - capsule-core/src/crypto/verify_derivative.rs
  - capsule-core/src/crypto/verify_derivative/**
  - capsule-core/src/crypto/authority/mod.rs
  - capsule-core/src/crypto/authority/reference.rs
  - capsule-core/src/crypto/authority/reference/**
  - capsule-core/src/crypto/membership.rs
  - capsule-core/src/crypto/membership/**
---

A server tells a client that an album has a new photo. The client must decide whether someone who was allowed to add photos added it. The server cannot be asked, because it is the party that might be lying. So the answer has to be in the bytes.

## Threat

The server may surface a photo that a reader signed, one that a removed writer signed, an old version as the newest, or one album's photo in another. It may replay, reorder and withhold. A member's client may be modified. Five limits of what is built:

- **A removed writer can still create under a closed epoch.** It keeps that epoch's write key, and nothing yet fixes what the epoch admitted ([](#closing-an-epoch)).
- **A client compares a directory time with a time the signer wrote.** Backdating passes, and a device whose clock is wrong is refused ([](/design/cryptography/devices/#what-a-directory-says-about-a-manifest)).
- **"The album attests" means the owner's signed ledger.** In production no MLS group stands behind it ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)).
- **`capsule sync` lists what the server sent without verifying signatures** (:rule[W1]).
- **Revocation is not judged on the client.** The server refuses a revoked device's manifest at receipt. A client checks only that the directory lists the device, so that older manifests keep verifying.

## Design

Every manifest carries two signatures. The **device signature** says which device made it. The **write signature** says that the maker was allowed to write at that epoch, because only writers hold that epoch's write-tier private key. Neither says both: a reader has a device, and a stolen write key has no listed device. A third fact, the chain link, says where it belongs in the asset's history.

```mermaid title="verify_asset, in order. The first failing step decides"
flowchart TB
    A["Authority's own chain verifies"] --> B["Album is this authority's"]
    B --> C["Schema is this build's, and the suite is implemented"]
    C --> D["Structure: presence by action"]
    D --> E["Ciphertext hash equals the signed one"]
    E --> F["Device is listed and device_sig verifies"]
    F --> G["Epoch is within the attested ceiling"]
    G --> H["write_sig verifies under that epoch's attested key"]
    H --> I["Create is new, or the link is the known head"]
    I --> J{"AMK held?"}
    J -->|yes| K["accept"]:::accent
    J -->|no| L["pending"]:::client
    C -->|later schema| L
    H -->|fails| M["terminal reject"]:::server
```

Any step before the last can reject. The ciphertext is passed as a hash, so a file of any size is checked without being held. Whoever passes the hash must hash the bytes it then uses and refuse them on a mismatch.

:::rules[The chokepoint]{complete}

W1 (planned #1628). `verify_asset` is the only path by which a client acknowledges an asset: on import, sync, federation, peering and restore. The library does this. The CLI's synced listing shows feed entries after the chain-link and anti-rewind checks alone. `verify_derivative` is the same for a derivative, and shares its epoch and write-signature check.

W2. Both signatures must verify, and both halves of each. A server assertion never substitutes for either.

W3. The write signature is checked against the write-tier public key that the album's authority attests for the manifest's epoch. A reader's signature and a removed writer's later one both fail here.

W4. The epoch ceiling comes from the album's authority and never from a server counter. A manifest above it is refused. The server's own check that epochs do not go backwards guards only against clients that skip ([](/design/threat-model/validation/#server-side-validation-invariants)).

W5. A create is refused if the asset is already known, and any other action must name the known chain head.

W6. Both signatures cover the suite, the protocol version and the previous record's hash, so none can be changed or downgraded afterwards.

W7. A manifest's `timestamp` never orders and never authorizes. Time-based policy uses the server's time of receipt, except a retention deadline, which the deleting device signs and :rule[design/authorization#D4] bounds. The server's drift bound on it is a sanity check ([](/design/threat-model/schema-rules/#timestamp-grammar)).

W8. How a key is delivered has no effect on authorization. A wrapped asset is authorized by its adopter's signatures, and `key_mode` and `wrapped_file_key` are signed.

W9. Accepting an asset does not make it safe to delete the original. That needs the durability check as well ([](/design/transfer/durability/)).

:::

## Three Outcomes

A verifier with two answers would either drop photos whose key is late or accept ones that are forged. There are three.

| Outcome             | When                                                                                                                    | What the client does                       |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------------ |
| **Accept**          | Every step passes and the AMK is held                                                                                   | Acknowledge                                |
| **Terminal reject** | Any step fails: wrong album, suite, structure, hash, device, epoch, write key or chain; or an older or malformed schema | Quarantine and show, never drop in silence |
| **Pending**         | Everything authorizes and the AMK has not arrived, or the schema is a later one                                         | Keep it verbatim and try again             |

::source{file="capsule-core/src/crypto/verify_asset.rs" symbol="RejectReason"}

:::rules[Outcomes]{complete}

O1. A rejected manifest is quarantined with its reason and shown. It is never deleted and never applied.

O2. A manifest of a later schema is held verbatim until the client is updated, and nothing in it is relied on.

O3 (planned #1586). A pending asset whose key does not arrive within a timeout is shown to the user. Pending assets are held today with no timeout.

:::

## Write Authority Interface

`verify_asset` asks the album five questions and knows nothing else about membership.

::source{file="capsule-core/src/crypto/authority/mod.rs" symbol="AlbumAuthority"}

Two implementations answer them. `ReferenceAuthority` is an epoch ledger signed by the owner's admin key, with no MLS in it, and every production album uses it. `OpenMlsAuthority` answers from a live group and is built for hosts and not for the browser. "Attested" on these pages means attested by the album's authority, whichever it is.

They do not offer the same thing. The ledger's "chain verifies" checks the admin key's signature on every epoch, and that the ceiling is the highest one attested. The group's checks that the group runs the pinned suite, is active and has a consistent ceiling. It relies on OpenMLS having validated each commit, and nothing yet checks that the committer was entitled to it ([](/design/cryptography/album-keys/#who-may-commit)).

:::rules[Authority]{complete}

A1. An authority that cannot verify its own attestations makes every manifest a terminal reject. A ledger whose entries were altered is not loaded, and is kept as it is (:rule[design/filesystem/client#L10]). Its album stays readable, and takes no write and no rotation.

A2. The ceiling never falls.

A3. Membership on the server comes from a roster signed by an unrevoked device of the owner, with a version that rises. It decides what the server serves and takes, and no client relies on it to accept a manifest.

A4 (planned #1444). A ledger that was rewound to an earlier valid state, or signed again under another admin key, is not loaded either. Today both load, because the admin key travels inside the ledger.

:::

## Closing an Epoch

A photo stays valid when its author leaves later, so an old epoch's write key must go on verifying. That leaves a hole for creates, which have no chain head to be judged by. A removed writer can sign a new photo under the epoch they once belonged to, and it verifies.

The answer, accepted in :adr[0036], is that closing an epoch fixes what it admitted. The commit that opens the next epoch carries a digest over every create accepted in the one before.

:::rules[Closed epochs]{complete planned="#1505"}

C1. The opening commit, or under a ledger the epoch attestation, carries a digest and a count over the sorted pairs of asset id and create-manifest hash admitted under the epoch it closes.

C2. A create at the current epoch is judged by :rule[W3]. One at a closed epoch is accepted only if that epoch admitted it or a later admission names it.

C3. A create that arrives late is held, never refused and never deleted. A current writer who can open it, and has checked it, signs an admission under the current epoch. The blob is not sealed again.

C4. A client releases a local original only once its create is admitted.

:::

## Failure Handling

| Failure                                         | Outcome                                                                       |
| ----------------------------------------------- | ----------------------------------------------------------------------------- |
| A reader signs, or a removed writer signs later | Terminal reject: the write signature fails                                    |
| A fabricated future epoch                       | Terminal reject: above the ceiling                                            |
| An old version served as new                    | Terminal reject: not the chain head                                           |
| A derivative of another asset                   | Terminal reject: `source_asset_id` is another                                 |
| The AMK is late                                 | Pending                                                                       |
| The album was recovered with no authority       | A typed refusal: its assets are readable and cannot be verified as authorized |

## Validation

The negative cases are the point of this page, and each rejection has a test.

- `capsule-core/src/crypto/verify_asset/tests.rs`: `reject_reader_signed_no_write_capability`, `reject_removed_writer_wrong_epoch_key`, `reject_wrong_epoch_above_ceiling`, `reject_forged_chain_stale_prior`, `reject_replayed_create_when_asset_exists`, `reject_unknown_suite_downgrade`, `reject_unknown_device`, `reject_bad_device_sig`, `reject_wrong_album`, `reject_untrusted_authority`, `pending_when_amk_within_range_but_not_local`, `only_the_current_manifest_schema_is_judged`, `wrapped_mode_tampering_a_signed_field_terminally_rejects`.
- `capsule-core/src/crypto/verify_derivative/tests.rs`: one test per step, `rejects_a_derivative_transplanted_from_another_asset` among them.
- Both authorities agree over one history: `authority/openmls_authority/tests.rs::parity_with_reference_authority_over_equivalent_history`.
- The ledger: `authority/reference/tests.rs::tampered_ledger_is_rejected_on_reload`.

`verify_asset/tests.rs::reject_device_added_after_manifest` pins behaviour the contract forbids (:rule[design/cryptography/devices#J2]) and changes with it. Closed epochs are not tested, because they are unbuilt.

## Gaps

- [#1505](https://github.com/Capsulsaurus/Capsule/issues/1505): closed epochs.
- [#1359](https://github.com/Capsulsaurus/Capsule/issues/1359), [#1476](https://github.com/Capsulsaurus/Capsule/issues/1476): the MLS authority and its committer checks.
- [#1483](https://github.com/Capsulsaurus/Capsule/issues/1483): the directory in force at receipt.
- [#1369](https://github.com/Capsulsaurus/Capsule/issues/1369): the deep durability verdict before release.
