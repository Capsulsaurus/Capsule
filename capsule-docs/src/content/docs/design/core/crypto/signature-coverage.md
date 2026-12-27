---
title: Signature Coverage
description: Every signed object, who signs it, what the signature covers, who checks it, and which checks are missing
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:1ec12a7a6d83efbe666ce6ab04d0268674836ffd2cec6959ba7e56794f13ceca
governs:
  - capsule-core/src/crypto/signed_kind.rs
  - capsule-core/src/crypto/signed_kind/**
  - capsule-core/src/crypto/revoke.rs
  - capsule-core/src/crypto/revoke/**
  - capsule-core/src/crypto/registration.rs
  - capsule-core/src/crypto/account_id.rs
  - capsule-core/src/crypto/account_id/**
  - capsule-core/src/crypto/registration/**
  - capsule-core/src/crypto/receipts.rs
  - capsule-core/src/crypto/storage_attestation.rs
  - capsule-core/src/crypto/upgrade.rs
  - capsule-server/src/upload/signer.rs
  - capsule-server/src/attestation/**
  - xtask/src/signature_coverage.rs
  - xtask/src/signature_coverage/**
---

A signature protects only what someone checks, over exactly the bytes they act on. Systems rarely fail because a signature can be forged. They fail because a field was outside it, because the right bytes were checked against the wrong signer, or because nobody checked. This page is the list on which those mistakes show.

## Threat

An attacker who cannot forge looks for a valid signature to reuse: on another object, in another album, under another account, or later. A verifier that decodes and encodes again may check bytes other than the ones it received. The checks that are missing today, in order of consequence:

- **A signature shows no freshness.** An older album document verifies as well as the newest. A device refuses one it verified before (:rule[design/metadata/merge#R9]), but one that has seen nothing newer cannot tell.

## Rules

:::rules[What a signature means]{complete}

N1. A hybrid signature is valid only if both halves verify.

N2. A verifier checks the canonical encoding of everything it received, unknown keys included, and not of the fields it knows.

N3. The records listed in [](/design/versioning/#validation) keep the keys a newer writer added, in nested records too, and verify only with them.

N4. An unset optional has one encoding. Where that is an absent key, a present null is another message.

N5. A value that a structure takes from its surroundings is signed and refused if it is stored. An assertion's album id is one, and an epoch-ledger entry's another.

N6. The server never signs a client's object, and no one signs for another party.

N7. A hybrid signature covers the kind of object as well as its bytes. The message both halves sign is the context of that kind, a zero byte, and the signed bytes. No context holds a zero byte and no two are equal, so no signature can be read as another object's, whatever the bytes are.

N7.1. A context ends in a version, which moves when the choice or the order of the signed bytes does. A version field of the object is inside those bytes and moves on its own.

N7.2. Signing and verifying take the kind as an argument with no default, so code that leaves it out does not compile.

:::

:rule[N7] changed the bytes of every hybrid signature in place. No protocol date moved, no reader for the older form was kept, and nothing migrates, which only [](/design/foundations/version-registry/#before-the-freeze) allows. So a build with the contexts refuses everything that an earlier build signed: manifests, sidecars, device directories, album documents and epoch ledgers, custody receipts and storage attestations, owner ledgers, and backups. Refused is not lost. A device keeps the records it refuses (:rule[design/filesystem/client#L10]), a server collects nothing while an owner ledger does not verify (:rule[design/filesystem/server#GC9]), and the build that wrote the data still reads it.

:::rules[How signatures connect]{complete}

C1. A blob is signed through its address. The manifest signs the addresses of the original and the metadata blob, and a derivative manifest its own. A valid blob is one whose address a valid manifest names.

C2. An address fixes the header under it, so a manifest holder checks both without a key ([](/design/cryptography/encryption/#header-and-manifest-agreement)).

C3. The signer is the device that sealed. Under delegation the uploader is another device of the account ([](/design/peering/#delegation)). Every verifier resolves the device the manifest names, and the server requires it to be in the uploader's own directory.

C4. No timestamp authorizes. The server judges a device by the directory in force at receipt, and a client compares no time that the signer wrote ([](/design/cryptography/devices/#what-a-directory-says-about-a-manifest)).

C5. The signed `version` is judged before another field is relied on. A newer asset manifest is held verbatim, an older or malformed one is refused, and a derivative manifest of any other version is refused.

C6. Write-tier signatures are verified by clients only. The server does not authorize.

C7. A guest drop has no signature until it is adopted. The adopter's manifest is the first, and is made only after the check of [](/design/web-upload/#4-review-and-adopt-in-place-native-client-provisioning-user).

C8. At finalize a derivative manifest's signer is checked as an asset manifest's is, and its `source_asset_id` is the session's asset.

C9. A create is judged by the epoch that admitted it, and a joiner checks its key history against the group context ([](/design/cryptography/write-authorization/#closing-an-epoch)).

C10. A share link's record and scope are signed inside the sealed record by a key made for that link, which its address names. The signature names no device, so it is not evidence of who shared (:rule[design/share-links#K6]).

:::

The kinds are one closed registry in the core, and each has its context there:

::source{file="capsule-core/src/crypto/signed_kind.rs" symbol="SignedKind"}

A session token and a federation capability are JWTs. Their signature covers the encoded header and claims, under the context of their kind, and the header is one fixed string ([](/design/federation/#federation-capabilities)).

## Client-Signed Objects

"Core" is the canonical CBOR of the structure without its signatures. "Built" means that the signature is made and that the checks named are in code. The table is closed. `mise run doc-tables` writes it from the registry in `xtask`, which fails when a kind has no row or when no production code signs it.

<!-- table:client-signed:start -->

| Object                               | Context                                                                 | Signer                                                                                     | Signed bytes                                                                                                           | Client checks                                                                             | Server checks                                                               | Status                                                               |
| ------------------------------------ | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- | --------------------------------------------------------------------------- | -------------------------------------------------------------------- |
| Asset manifest                       | `capsule/asset-manifest/v1`                                             | Sealing device **and** epoch write key                                                     | Core                                                                                                                   | Both                                                                                      | Device, at finalize, canonical bytes                                        | Built                                                                |
| Provenance record                    |                                                                         | Its manifest                                                                               | The link, mirrored in the manifest                                                                                     | Mirror and chain                                                                          | Mirror and advance                                                          | Built                                                                |
| Derivative manifest                  | `capsule/derivative-manifest/v1`                                        | Generating device **and** epoch write key                                                  | Core                                                                                                                   | Both                                                                                      | Device signature, directory, revocation, and envelope agreement (:rule[C8]) | Built                                                                |
| Sidecar                              | `capsule/sidecar/v1`                                                    | The writing device, which it names                                                         | Map without `signature`                                                                                                | The named device in the account's directory, the manifest's creator and hash              | Sealed                                                                      | Built                                                                |
| Album and stack documents            | `capsule/album-doc/v1`<br/>`capsule/stack-doc/v1`                       | The writing device, which it names                                                         | Map without `signature`                                                                                                | The named device in the account's directory                                               | Sealed                                                                      | Built                                                                |
| Album-group assertion                | `capsule/group-assertion/v1`                                            | The writing device, which it names                                                         | Map without `signature`, with the carrying album's id                                                                  | The named device in the directory held of the album's owner, at the open and at the merge | Sealed                                                                      | Built in the library                                                 |
| Device directory                     | `capsule/device-directory/v1`                                           | User IK                                                                                    | Core                                                                                                                   | IK, or a rotation the pinned recovery key signed. Version floor kept across restarts      | IK anchor, version advance of at most 65,536                                | Built                                                                |
| Revoke-all proof                     | `capsule/revoke-all/v1`                                                 | User IK                                                                                    | The challenge                                                                                                          |                                                                                           | IK anchor                                                                   | Built                                                                |
| Album roster                         | `capsule/album-roster/v1`                                               | An owner's device                                                                          | `AlbumRoster`                                                                                                          | None                                                                                      | Device, unrevoked, version step                                             | Built on the server                                                  |
| Upgrade intent                       | `capsule/upgrade-intent/v1`                                             | Proposing device                                                                           | `UpgradeIntent`, `album_id` included                                                                                   | Device, unrevoked, this album, the proposer's own leaf                                    | Device, unrevoked, this album                                               | Built in core                                                        |
| MLS leaf                             | `capsule/mls-leaf-node/v1`                                              | Device, beside the message that brings the leaf                                            | The whole leaf node                                                                                                    | Every member at the commit and every joiner at the Welcome, under a verified directory    |                                                                             | Built in core                                                        |
| MLS KeyPackage                       | `capsule/mls-key-package/v1`                                            | Device                                                                                     | The whole KeyPackage                                                                                                   | The device that adds it, before it uses a key in it                                       |                                                                             | Built in core                                                        |
| MLS commits, messages, GroupInfo     |                                                                         | Leaf key, Ed25519                                                                          | As MLS defines                                                                                                         | OpenMLS                                                                                   |                                                                             | Built in core                                                        |
| Epoch attestation                    | `capsule/epoch-attestation/v1`                                          | Album admin key                                                                            | Album, epoch and write-tier public key                                                                                 | Whole ledger, on load and on each verification                                            |                                                                             | Built                                                                |
| Backup manifest                      | `capsule/backup-manifest/v1`                                            | Exporting device                                                                           | Core, also under an HMAC ([](/design/backup-recovery/#container-format))                                               | On restore, under the account's directory                                                 |                                                                             | Built                                                                |
| Share record                         | `capsule/share-record/v1`                                               | A key made for the one link                                                                | The record as sealed, with the scope or its hash in it                                                                 | Against the key's hash, which the URL carries                                             | Sealed                                                                      | Built                                                                |
| Peering hello                        | `capsule/peering-hello/v1`                                              | Device                                                                                     | Role and TLS exporter                                                                                                  | Both peers                                                                                |                                                                             | Built                                                                |
| Delegation hand-off                  |                                                                         | None of its own                                                                            | The sealed bundle's manifests                                                                                          | Every member against the signed manifest                                                  | As the manifest                                                             | Built                                                                |
| Hand-off registration and withdrawal | `capsule/hand-off-registration/v1`<br/>`capsule/hand-off-withdrawal/v1` | The origin device, which it names                                                          | The statement                                                                                                          |                                                                                           | The named device in the account's directory, unrevoked                      | Built                                                                |
| Hand-off start                       | `capsule/hand-off-start/v1`                                             | The courier device, which it names                                                         | The statement                                                                                                          |                                                                                           | The named device in the account's directory, unrevoked, as registered       | Built                                                                |
| Registration proof                   | `capsule/registration/v1`                                               | User IK                                                                                    | The address and the server's published id                                                                              |                                                                                           | Proof of possession, before the account is created                          | Built                                                                |
| Identity rotation                    | `capsule/identity-rotation/v1`                                          | Recovery key in force                                                                      | The account, both identity keys and the directory version that first carries the change                                |                                                                                           | Server, and every reader that pinned the recovery key                       | Built                                                                |
| Recovery-key change                  | `capsule/recovery-key-change/v1`                                        | Recovery key in force                                                                      | The account, both recovery keys and the directory version that first carries the change                                |                                                                                           | Every reader that pinned the recovery key                                   | Built                                                                |
| Escrow write                         | `capsule/escrow-write/v1`                                               | Root slot: the new recovery key, and the one in force or the User IK. Album slot: a device | The account, the slot, the blob's hash and the generation; for the root slot the recovery key and which key authorizes |                                                                                           | Server, and the device that recovers                                        | Built                                                                |
| Account id change                    | `capsule/account-id/v1`                                                 | User IK                                                                                    | The account's present id, the id asked for and the server's published id                                               |                                                                                           | Server, for an account that holds nothing, once                             | Built                                                                |
| Account revocation certificate       | `capsule/account-revocation/v1`                                         | User IK                                                                                    | The account and the time                                                                                               | The key pinned for the account                                                            | IK anchor, once                                                             | Built                                                                |
| Moderation appeal                    |                                                                         | User IK                                                                                    |                                                                                                                        |                                                                                           |                                                                             | Planned [#1612](https://github.com/Capsulsaurus/Capsule/issues/1612) |
| Sponsorship record                   | `capsule/sponsorship-record/v1`                                         | Sponsor IK                                                                                 | :rule[design/protocol/identity/sponsored-accounts#F8]                                                                  | The chain it has                                                                          |                                                                             | Records only                                                         |
| Release request                      | `capsule/release-request/v1`                                            | New IK and device key                                                                      | :rule[design/protocol/identity/sponsored-accounts#F4]                                                                  | The hash the release names                                                                |                                                                             | Records only                                                         |
| Admission of a late record           | `capsule/late-create-admission/v1`                                      | Admitting device **and** current epoch's write key                                         | Album, asset id, statement hash, epoch, account and device                                                             | Both, the epoch current and the device unrevoked                                          | Not sent                                                                    | Built on clients                                                     |
| Album activity                       |                                                                         | Leaf key                                                                                   | The MLS message                                                                                                        | The group                                                                                 |                                                                             | Planned [#1295](https://github.com/Capsulsaurus/Capsule/issues/1295) |
| Library-settings operation           |                                                                         | Device                                                                                     | [](/design/metadata/#the-library-settings-document)                                                                    |                                                                                           | Sealed                                                                      | Planned [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454) |

<!-- table:client-signed:end -->

A merge that changes an assertion drops its signature, and whoever emits the merged one signs it again.

## Server-Signed Objects

A server's signature proves what the server said. No client acts on one as authority over content.

<!-- table:server-signed:start -->

| Object                                 | Context                                                                                             | Signer                                | Signed bytes                                                                     | Verifier                             | Status                                                               |
| -------------------------------------- | --------------------------------------------------------------------------------------------------- | ------------------------------------- | -------------------------------------------------------------------------------- | ------------------------------------ | -------------------------------------------------------------------- |
| Custody receipt                        | `capsule/custody-receipt/v1`                                                                        | Attestation key, hybrid               | Core                                                                             | Client, pinned key                   | Built; `custody-receipt/v2` since version 1's server-wide chain      |
| Storage attestation                    | `capsule/storage-attestation/v1`                                                                    | Attestation key, hybrid               | Core, with the client's nonce                                                    | Client, pinned key                   | Built                                                                |
| Owner-ledger entry                     | `capsule/ledger-entry/v1`                                                                           | Attestation key, hybrid               | Core, and through the chain every entry before it                                | Server                               | Built                                                                |
| Attestation-key succession             | `capsule/attestation-key-succession/v1`                                                             | The attestation key before it, hybrid | Schema version, server origin, the new key and its id, and its start time        | Client                               | Built                                                                |
| Federation requests, hints and reports | `capsule/federation-request/v1`<br/>`capsule/federation-hint/v1`<br/>`capsule/federation-report/v1` | Operational key, hybrid               | Context and claims                                                               | Peer server, pinned key              | Built, off by default                                                |
| Federation capability                  | `capsule/federation-capability/v1`                                                                  | Operational key, hybrid               | Header and claims                                                                | Issuing server; the peer, pinned key | Built, off by default                                                |
| Session token                          | `capsule/session-token/v1`                                                                          | Operational key, hybrid               | Header and claims                                                                | Server                               | Built                                                                |
| Moderation entry                       | `capsule/moderation-entry/v1`                                                                       | Server attestation key, hybrid        | The entry: account, number, the entry before it, action, assets, reason and time | Client, against the entries it kept  | Built                                                                |
| Relay wake (`capsule/relay-wake/v1`)   |                                                                                                     | Server                                | Relay origin, handle and time                                                    | Push relay                           | Planned [#1618](https://github.com/Capsulsaurus/Capsule/issues/1618) |

<!-- table:server-signed:end -->

Release artifacts are not in these tables. The release workflow attests their provenance and SBOM keylessly through
Sigstore, so the project holds no long-lived signing key ([](/development/supply-chain/)).

## Validation

- Manifests and derivatives: one negative test per step ([](/design/cryptography/write-authorization/#validation)).
- Unknown keys under the signature: `capsule-core/tests/provenance_forward_compat.rs::unknown_keys_round_trip_canonically_under_the_signature`, `capsule-core/src/crypto/membership/tests.rs::a_roster_keeps_unknown_keys_under_the_signature`, `keys/directory/tests.rs::a_directory_from_a_newer_writer_keeps_its_unknown_keys_under_the_signature`, `capsule-core/src/federation/tests.rs::an_assertion_keeps_unknown_keys_under_the_signature`.
- Upgrade intents: `authority/openmls_authority/tests.rs::an_upgrade_intent_is_bound_to_its_album`, `a_revoked_device_may_not_propose_an_upgrade`, `an_upgrade_intent_is_accepted_only_from_its_proposers_leaf`.
- Assertions: `capsule-library/src/lifecycle/groups/tests.rs::a_group_operation_must_be_signed_by_the_albums_writer`, `an_assertion_merged_into_is_signed_again_when_emitted`.
- The server's signer check: `capsule-server/src/upload/signer/tests.rs`, all of it. For a derivative (:rule[C8]): `capsule-server/tests/upload.rs::a_derivative_manifest_is_admitted_only_under_its_signers_key`. Delegation end to end: `capsule-e2e/tests/case_15_upload_delegation.rs`.
- Kinds: `signed_kind/tests.rs::a_signature_verifies_as_its_own_kind_and_no_other` tries every pair, `two_kinds_never_share_a_message` and `no_context_equals_or_begins_another` hold the registry, and `keys/hybrid_sig/tests.rs::each_half_covers_the_kind_by_itself` and `keys/p256/tests.rs::a_hardware_half_covers_the_kind` hold each half. The missing argument is a `compile_fail` example on the registry.
- The tables: `xtask/src/signature_coverage/tests.rs`, and `doc_tables/tests.rs::the_committed_pages_are_current` fails on a stale one. Rows with no context are kept by hand.

## Gaps

- [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): album members over MLS.
