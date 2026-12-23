---
title: Key Envelopes
description: Every wrapped key, with what seals it, what ties it to its place, and what does not yet
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:ba6549821aa94576573b7fbc2ce3ad3111236b95c27337ccf99ebe3df73e5a84
governs:
  - capsule-core/src/crypto/keys/master.rs
  - capsule-core/src/crypto/pwkdf.rs
  - capsule-core/src/crypto/encryption/keywrap.rs
  - capsule-core/src/drop/**
  - capsule-core/src/sharing/**
  - capsule-library/src/lifecycle/drops.rs
---

An envelope seals a key, or a record of keys, inside another record. Photos are never sealed this way, and everything that opens a photo is. This page lists every envelope and what stops it from being used in the wrong place.

## Threat

A server stores most envelopes and can serve one where another belongs: one album's escrow for another, an old one for a new one, a link's scope under another link. A sealed key that opens anywhere is a key in the wrong hands or a silent rollback. So for each envelope the question is what **binds** it. Four do not answer it fully today:

- the drop wrap (2) is bound to nothing but its KEM ciphertext ([#1511](https://github.com/Capsulsaurus/Capsule/issues/1511));
- password wraps (4, 13) bind neither their purpose nor their owner ([#1512](https://github.com/Capsulsaurus/Capsule/issues/1512));
- the drop and share-scope wraps carry a suite id that is not authenticated ([#1410](https://github.com/Capsulsaurus/Capsule/issues/1410));
- no envelope says that it is the newest: an older escrow of the same album opens ([#1444](https://github.com/Capsulsaurus/Capsule/issues/1444)).

## Inventory

Every nonce is 12 random bytes drawn for that seal, and the list is closed: a new envelope adds a row.

| #   | Envelope                                       | Key                                                                                           | Bound by                                                    |
| --- | ---------------------------------------------- | --------------------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| 1   | File key of an adopted drop                    | AMK ([](/design/cryptography/encryption/#asset-key-derivation))                               | File id and nonce in the salt, and both manifest signatures |
| 2   | A drop's `K`, to the Drop Key                  | The X-Wing shared secret, used directly: its combiner is the only KDF                         | The KEM ciphertext                                          |
| 3   | Share scope                                    | Link secret, `share-scope-wrap/v1`                                                            | The link's opaque id in the salt                            |
| 4   | Share passphrase layer                         | Argon2id of the passphrase                                                                    | It contains row 3                                           |
| 5   | Sealed identity                                | Master key, `identity-escrow`                                                                 | `user_id`                                                   |
| 6   | Album key escrow                               | Master key, `album-escrow`                                                                    | `album_id`                                                  |
| 7   | ML-DSA seed of a hardware device               | Master key, `device-signer-seed`                                                              | `device_id`                                                 |
| 8   | Identity seeds in the account file             | Master key, `account-identity`                                                                | `user_id`                                                   |
| 9   | Software DSK seeds                             | Master key, `device-signing`                                                                  | `device_id`                                                 |
| 10  | Software DEK seed                              | Master key, `device-encryption`                                                               | `device_id`                                                 |
| 11  | Album store                                    | Master key, `album-store`                                                                     | `device_id`                                                 |
| 12  | Drop Key seed                                  | Master key, `drop-key`                                                                        | `link_id`                                                   |
| 13  | Master key, in the escrow and the account file | Argon2id of the recovery secret, or of the library passphrase                                 | The secret, and salt and parameters                         |
| 14  | Backup's AMK ledger                            | The backup's ledger key ([](/design/backup-recovery/#container-format))                       | Its hash in the backup's manifest, and the backup's salt    |
| 15  | Write-tier private half (planned)              | The writer's leaf key ([](/design/cryptography/album-keys/#key-delivery-and-who-may-send-it)) | Album, epoch and MLS label                                  |
| 16  | The enrollment channel (planned)               | Not specified ([#1514](https://github.com/Capsulsaurus/Capsule/issues/1514))                  | Not specified                                               |

```mermaid title="Who can open what"
flowchart LR
    RS["Recovery secret"]:::accent -->|13| MK["Master key"]:::accent
    PW["Library passphrase"]:::accent -->|13| MK
    MK -->|"5, 8"| IK["Identity key"]:::client
    MK -->|"7, 9, 10"| DK["Device keys"]:::client
    MK -->|"6, 11"| AK["Album keys"]:::client
    MK -->|12| DR["Drop Key"]:::client
    AK -->|1| FK["Drop file key"]:::client
    DR -->|2| FK
    LS["Link secret"]:::accent -->|3| SK["Shared keys"]:::client
    BP["Backup passphrase"]:::accent -->|14| AK
```

A link without a passphrase carries row 3 in its share record. One with a passphrase serves it apart, inside row 4 ([](/design/share-links/#the-share-metadata-record)). A library-settings operation is a blob and not an envelope ([](/design/core/crypto/payloads/#payloads)).

## Rules

:::rules[Every envelope]{complete}

R1. One key has one purpose. A key that seals never also authenticates or derives an identifier. The master key and a backup's wrap key are only expanded.

R2. A nonce is random, or the key is used for one plaintext.

R3. An opened key is checked for its exact length and is never logged.

R4. An envelope that does not open is kept. It is overwritten only when its owner explicitly replaces it.

R5. Rows 1, 3 and 5 to 12 name what they belong to in the salt or the associated data, so one moved to another record does not open.

R6 (planned #1511). The drop wrap's KDF takes the link and the descriptor.

R7 (planned #1512). A password wrap binds what it is for and its parameters.

:::

### Master-Key Seals

The formula is [](/design/cryptography/primitives/#key-derivation). A seal needs a purpose and an id, and there is no way to make one without them.

::source{file="capsule-core/src/crypto/keys/master.rs" symbol="SealPurpose"}

:::rules[Master-key seals]{complete}

S1. A seal opens only for the purpose and the id it was made for.

S2. A new sealed secret takes a new purpose, never an existing one.

S3. An album escrow carries its album id in front of the seal. The opener authenticates that id and refuses an escrow whose id, outside or inside, is not the one it was served under.

S4. The album store is bound to the device and not the account, because a library's account id is replaced once, when it is bound to a server account. That change seals the account identity again under the new id.

:::

### Password Wrap

:::rules[Password wraps]{complete}

W1 (planned #1478). Opening checks the parameters against [](/design/cryptography/primitives/#password-based-kdf) before it runs Argon2id. Out of bounds is its own error.

W2 (planned #1473). An upload link's passphrase is proved to the server and never sent. The verifier authenticates and is not an envelope ([](/design/web-upload/#security-contract)).

:::

::source{file="capsule-core/src/crypto/pwkdf.rs" symbol="WrappedSecret"}

### Backup Ledger

:::rules[Backup ledger]{complete}

B1. The passphrase-derived key is only expanded: one subkey seals the ledger and another authenticates the manifest.

B2. Every export draws a fresh salt and every ledger seal a fresh nonce. An entry point that takes a chosen salt or cost exists only in tests and behind the `test-support` feature.

:::

## Validation

- Seals: `capsule-core/src/crypto/keys/master/tests.rs::a_seal_opens_only_for_its_own_purpose_and_context`, `the_associated_data_authenticates_the_purpose_and_context`.
- Account file: `keys/keystore/tests.rs::exchanged_identity_and_device_seals_do_not_unlock`.
- Album store and escrow: `keys/albumstore/tests.rs::album_store_rejects_another_device`, `an_album_key_escrow_refuses_the_wrong_key_the_wrong_kind_and_the_wrong_album`.
- File-key wrap: `encryption/keywrap/tests.rs::wrong_amk_or_file_id_rejects`.
- Share scope: `capsule-core/src/sharing/tests.rs::link_only_round_trip_is_bound_to_opaque_id`. The browser opens the same vectors (`cargo xtask share-kat`).
- Password wrap: `pwkdf/tests.rs::wrong_passphrase_is_rejected`, `tampered_ciphertext_is_rejected`.

Not tested: the Argon2id bounds, which are unbuilt, and an old escrow served as the newest, which nothing detects.

## Gaps

- [#1360](https://github.com/Capsulsaurus/Capsule/issues/1360): the write-tier private half is not sealed per writer.
- [#1365](https://github.com/Capsulsaurus/Capsule/issues/1365): an album link's scope holds one key per epoch, not one per asset.
- [#1410](https://github.com/Capsulsaurus/Capsule/issues/1410), [#1511](https://github.com/Capsulsaurus/Capsule/issues/1511), [#1512](https://github.com/Capsulsaurus/Capsule/issues/1512): missing bindings.
- [#1444](https://github.com/Capsulsaurus/Capsule/issues/1444): escrow writes carry no signature, generation or time lock.
- [#1473](https://github.com/Capsulsaurus/Capsule/issues/1473), [#1478](https://github.com/Capsulsaurus/Capsule/issues/1478), [#1513](https://github.com/Capsulsaurus/Capsule/issues/1513): passphrase handling.
- [#1514](https://github.com/Capsulsaurus/Capsule/issues/1514): the enrollment channel.
