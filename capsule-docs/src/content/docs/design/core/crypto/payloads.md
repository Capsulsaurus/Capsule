---
title: Payloads and Plaintext Release
description: What each sealed payload is keyed by, and when the plaintext of one may leave the code that opened it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:4657e319592f442cc4222599a3fcd9fe36080b0cfa5c20d86e007c22e5075237
  basis: sha256:d2eb70cea637e096aadc6192b91705b4fc88932e66aacac8d2f2b1a23345823b
governs:
  - capsule-core/src/crypto/encryption/**
  - capsule-library/src/lifecycle/reseal.rs
  - capsule-library/src/lifecycle/derivatives.rs
  - capsule-library/src/lifecycle/groups.rs
  - capsule-library/src/lifecycle/sync_apply.rs
---

Opening a file is easy to get wrong in a way that no cipher prevents. A 4 GB video is decrypted chunk by chunk, and each chunk authenticates. The last one does not. By then a decoder has parsed four gigabytes that nobody vouched for, and half of it has been saved to the gallery. [](/design/cryptography/encryption/) owns how payloads are sealed. This page owns what each is keyed by, and where its plaintext may go and when.

## Threat

The server serves a truncated, swapped or old blob. A member seals a hostile file. An image decoder has a bug that such a file reaches. A process is killed between writing plaintext and checking it. The limits:

- **The decryptor cannot hold plaintext back by itself.** It writes each opened chunk to the writer it was given. Remote opens go through one function that verifies the manifest first and refuses on any failure, and its writer holds unverified bytes until then. The code that supplies the writer has to keep them private.
- **Tags do not prove a whole file.** A chunk's tag proves that a key holder sealed that chunk at that place. It says nothing about the others, about who signed, or that it is the version the manifest names. Every album member holds the key, so a member and the server together can substitute a whole file whose every tag verifies. The signed root over the chunks closes this for a reader that checks it ([](/design/cryptography/encryption/#chunk-root)). The readers that release plaintext do not yet ask for it ([#1388](https://github.com/Capsulsaurus/Capsule/issues/1388)).

## Payloads

The list is closed. Formulas and labels are [](/design/cryptography/encryption/#asset-key-derivation) and [](/design/cryptography/encryption/#metadata-blob-wire-format).

| Payload                              | Construction | Input key                                                                   | Scope id        | Signed by                                                              |
| ------------------------------------ | ------------ | --------------------------------------------------------------------------- | --------------- | ---------------------------------------------------------------------- |
| Original                             | STREAM       | AMK                                                                         | Asset id        | Its manifest, through the address                                      |
| Derivative                           | STREAM       | AMK, under the original's label                                             | Source asset id | Its manifest, through the address                                      |
| Guest drop                           | STREAM       | The guest's random key                                                      | None            | Nothing, until adopted                                                 |
| Adopted drop                         | STREAM       | The same key, wrapped ([](/design/core/crypto/envelopes/#inventory), row 1) | None            | The adopter's manifest                                                 |
| Sidecar                              | Single-shot  | AMK                                                                         | Asset id        | DSK inside, manifest outside                                           |
| Album document                       | Single-shot  | AMK                                                                         | Album id        | DSK                                                                    |
| Stack document                       | Single-shot  | AMK                                                                         | Stack id        | DSK                                                                    |
| Group assertion                      | Single-shot  | AMK                                                                         | Album id        | DSK, for that album                                                    |
| Share record                         | Single-shot  | Link secret, `share-metadata/v1`                                            | Opaque id       | Nothing ([#1364](https://github.com/Capsulsaurus/Capsule/issues/1364)) |
| Library-settings operation (planned) | Single-shot  | A master-key subkey ([](/design/metadata/#the-library-settings-document))   | Document id     | Device                                                                 |

:::rules[Keys and draws]{complete}

P1. A document is sealed and opened by kind and id. No call seals one without naming its kind.

P2 (planned #1454). The settings key is a subkey of the master key and never an AMK, so an album member cannot open the document.

P3. Every file and metadata writer draws against every sealing its id has had (:rule[design/cryptography/encryption#Q3]), and gives up after eight draws.

P4. A share record is sealed once. Changing it takes a new link.

P5. A retry sends the stored bytes again and never seals again, because a new seal is a new address.

P6. A payload that is held whole has a size bound that is checked before allocation, or it uses STREAM. The bound is 8 MiB for a share record, which carries a few hundred bytes for each covered asset, and 16 MiB for every other single-shot payload and for a list of chunk hashes. A writer seals nothing over it, because no reader would open it.

:::

## Random Access

A range is useful for repairing an interrupted download, and tempting for showing a photo early. The second is the mistake of the opening paragraph.

:::rules[Ranges]{complete}

A1 (planned #1388). The chunk index, its length and the last flag come from signed facts, never from the length of a response. For an original they are `plaintext_size` and `chunk_size`.

A2 (planned #1388). A chunk is opened only at the index it was asked for. A reader never retries another index or the other last flag.

A3. A range serves the repair of a download and reads into the spool. It reaches a consumer only as :rule[L1] allows.

:::

## Releasing Plaintext

```mermaid title="Where a file's plaintext may be"
flowchart LR
    M["Manifest accepted"] --> D["Decryptor"]
    D -->|"each chunk whose tag verifies"| SP["Private spool:<br/>no decoder, indexer or other process reads it"]:::server
    SP -->|"last tag and whole-blob address verify"| OK["Renamed into place"]:::accent
    SP -->|"any failure"| X["Discarded"]:::server
    OK --> V["Screen, catalog, export, derivative"]:::client
```

:::rules[Release]{complete}

L1. A chunk's plaintext leaves the decryptor's own spool only after the chunk verifies against the root of chunk hashes that the manifest signs. Without a signed root, nothing leaves before the last chunk's tag and the whole blob's address have verified.

L2. The spool is a private temporary file or buffer. No decoder, indexer, thumbnailer or other process reads it, and it is renamed into place only after :rule[L1].

L3. The spool is discarded when any check fails, or when the open ends for any reason but a break in the download. A download that was interrupted may keep its private spool, to go on from the chunks that verified (:rule[design/transfer/download#V12]).

L4. A release requires an accepted manifest. A pending or rejected one releases nothing.

L5. The code that gives the decryptor a writer keeps :rule[L2] and :rule[L3] for it, because the decryptor writes each chunk as it opens.

L6. A sink that keeps or passes on a file takes it only after every chunk has verified and their number matches the signed length, so a truncated file is refused.

:::

Every place a plaintext can go, and the earliest point at which it may:

| Sink                                          | Earliest                                                                                            |
| --------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| The decryptor's own spool                     | A chunk's tag                                                                                       |
| The screen, in the sandboxed decoder          | :rule[L1]                                                                                           |
| A final file name, catalog row or media store | :rule[L6]                                                                                           |
| Export, share, edit, another app, clipboard   | :rule[L6]                                                                                           |
| Derivative, LQIP or embedding generation      | :rule[L6]                                                                                           |
| Preview or adoption of a drop                 | :rule[L6], then [](/design/web-upload/#4-review-and-adopt-in-place-native-client-provisioning-user) |
| Release of a local original                   | Only [](/design/transfer/durability/#verify-before-destroy)                                         |

Only the screen may take a chunk before the whole file has verified, and what it shows stays provisional until then (:rule[design/transfer/download#V13]).

### Small records

A single-shot AEAD yields all of the plaintext or none. Opening is still only the first of several checks.

| Step | Check                                                                                 | Sidecar                                                     | Documents and assertions              | Share record                       |
| ---- | ------------------------------------------------------------------------------------- | ----------------------------------------------------------- | ------------------------------------- | ---------------------------------- |
| 1    | The blob is in no failing state ([](/design/cryptography/encryption/#reading-a-blob)) | Against the signed hash                                     | Against the address it was fetched by | Against the address the link names |
| 2    | Header and manifest agree (planned)                                                   | Yes                                                         | No manifest                           | No manifest                        |
| 3    | Canonical CBOR, known schema, the id it declares is the one asked for                 | Yes                                                         | Yes                                   | Version and per-asset rules        |
| 4    | The inner signature verifies                                                          | Yes                                                         | Yes                                   | Planned                            |
| 5    | It agrees with the local copy                                                         | [](/design/metadata/#local-and-server-metadata-equivalence) | Merge                                 | Not applicable                     |

:::rules[Small records]{complete}

T1. The steps run in order, and a value is shown, indexed or merged only after every one that applies.

T2. A failure at step 3, 4 or 5 is quarantine and never deletion. A newer schema is kept verbatim and not sealed again ([](/design/versioning/#system-invariants)).

T3. A group assertion declares no id: its album is the one it was read from, and its signature covers that album's id. One that is unsigned, or does not verify under the key of the album's writer, is refused at the open and at the merge.

T4. A share record that does not open is shown as unavailable, like a missing link.

:::

Authorship comes from the inner signature and the manifest. Order comes from the provenance chain for sidecars and from the merge rules for documents. The AEAD gives neither.

## Open Decisions

1. Whether derivatives get a label of their own ([#1362](https://github.com/Capsulsaurus/Capsule/issues/1362)).

## Validation

- `capsule-library/src/lifecycle/sync_apply/tests.rs::an_entry_that_does_not_apply_is_refused_without_decrypting`, `a_stream_that_is_not_the_named_ciphertext_is_refused`, `a_head_naming_other_bytes_is_refused_before_reading`, `a_streamed_original_opens_one_chunk_at_a_time`.
- `capsule-core/src/crypto/encryption/stream/tests.rs::stream_decryptor_stays_failed`.
- Draws: `capsule-core/src/crypto/encryption/rekey/tests.rs::a_spent_prefix_is_drawn_again_and_never_used`, `capsule-library/src/lifecycle/derivatives/sealer_tests.rs::each_sealed_derivative_is_spent_for_the_next`.
- Documents: `capsule-library/src/lifecycle/groups/tests.rs::a_group_assertion_opens_only_as_a_group_assertion`, `a_merge_refuses_an_assertion_its_writer_did_not_sign`.
- Share records: `capsule-core/src/sharing/tests.rs::share_metadata_opens_only_under_its_own_url`, `a_record_that_breaks_a_rule_is_malformed`. The browser holds a shared file to its address: `capsule-web/src/lib/share-open.test.ts`.
- Bounds: `capsule-core/src/crypto/encryption/blob/tests.rs::a_payload_over_the_bound_is_neither_sealed_nor_opened`, `capsule-core/src/sharing/tests.rs::a_share_record_over_its_bound_is_neither_published_nor_opened`, `capsule-library/src/bounded/tests.rs::a_huge_file_is_refused_before_it_is_read`, `capsule-core/src/backup/artifact/tests.rs::an_entry_over_the_whole_payload_bound_is_refused_by_its_size`.
- Drops, against the browser: `capsule-core/tests/drop_adopt_kat.rs::browser_sealed_drop_adopts_and_verifies`.

- Bytes that fail the address: `capsule-library/src/lifecycle/sync_apply/tests.rs::a_whole_file_sealed_by_another_member_is_refused_though_every_tag_verifies`, `capsule-sdk/src/fetch/tests.rs::a_mismatch_is_fetched_once_more_and_a_second_one_stands`.
- Neither a spool nor a final name is left: `capsule-sdk/src/ffi/tests.rs::ffi_a_tampered_ciphertext_file_quarantines_and_places_nothing`, `ffi_an_open_that_cannot_lock_the_workspace_leaves_no_staging_file`, `capsule-cli/src/restore/tests.rs::a_corrupt_blob_is_refused_and_its_staging_file_discarded`.

## Gaps

- [#1388](https://github.com/Capsulsaurus/Capsule/issues/1388): ranged decryption, and the check against the chunk root, in production fetches.
- [#1364](https://github.com/Capsulsaurus/Capsule/issues/1364): unsigned share records.
