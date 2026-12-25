---
title: Asset and Metadata Encryption
description: How Capsule seals files and metadata, the blob header and key commitment, and how a reader classifies a blob that will not open
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8f209e4f82435fe4f816f9deccee853492c346c1e800a8693cca2126ebd70f58
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/encryption/**
---

A **blob** is an encrypted byte string that the server stores under the hash of its bytes. It must open years later on a device that has only a key and the bytes, it must fail in a way that tells the user what to do, and the same key must never seal two things.

## Threat

The server holds every blob and may alter, swap, truncate or replace them. A member may craft a blob that opens to one photo for one reader and to another for the next. A client may crash, retry or restore a backup halfway through a write, which is how nonces repeat. Limits of what is built:

- **The server can miss a header that disagrees.** Two blobs of one bundle that finalize at the same instant do not see each other. Every reader makes the comparison for itself, so what is lost is the early refusal.
- **Nonce reuse is prevented by drawing, and is detected only by the writer** that has the history. Two devices of one account do not see each other's draws. The bound on seals keeps the chance of a repeat between them negligible ([](/design/cryptography/primitives/#bulk-aead)).
- **A length reveals a length.** Ciphertext is as long as the plaintext plus a constant per chunk.

## Two Constructions

| Payload                                                                        | Construction                                             |
| ------------------------------------------------------------------------------ | -------------------------------------------------------- |
| A file: an original, a derivative, a guest drop                                | [](#stream-construction), so any size fits in memory     |
| A small record, always fetched whole: metadata, album documents, share records | Single-shot AES-256-GCM ([](#metadata-blob-wire-format)) |

```mermaid title="Sealing a file and opening it again"
sequenceDiagram
    participant W as Writer
    participant S as Server
    participant R as Reader
    W->>W: draw nonce_prefix, derive file key from AMK, id and prefix
    W->>W: build header and commitment
    W->>W: seal chunk by chunk, hash header, chunks and file
    W->>W: open every chunk again and compare
    W->>W: sign the manifest over address, commitment and chunk root
    W->>S: blob and manifest
    S->>S: address, header against manifest, without a key
    R->>S: manifest, then blob
    R->>R: verify manifest, then address
    R->>R: derive key, check commitment, then open
```

:::rules[Scope]{complete}

G1. Every file and metadata blob is encrypted on the client before it crosses a network.

G2. The encryption module is the only caller of AES-256-GCM for user data. Key wraps, master-key seals and the backup ledger call it for keys ([](/design/core/crypto/envelopes/)).

G3. Page alignment (:rule[design/principles#P11]) governs buffers and files written whole, not offsets inside a blob, so the header puts every chunk 56 bytes off a page.

:::

## Shared Header and Reading Rules

### Blob Header

A bare ciphertext says nothing about itself. A reader with a wrong or old key sees a tag failure, which is also what corruption looks like. The header makes a blob name its format, its key epoch and, through the commitment, its key.

```text
offset len field          value
0      4   magic          0x89 'C' 'P' 'B'
4      1   format_version 0x01
5      1   kind           0x01 = STREAM, 0x02 = single-shot
6      2   suite_id       crypto_suite_id, u16 BE
8      4   key_epoch      amk_version the key is derived from, u32 BE; 0 = not AMK-derived
12     12  nonce          STREAM: nonce_prefix(7) || 0x00 x 5; single-shot: GCM nonce
24     32  commitment
```

:::rules[Header]{complete}

H1. Every blob starts with this 56-byte header. It is a deterministic function of the key, kind, suite, epoch and nonce.

H2. A reader checks the content address first where one is known, then `magic`, `format_version`, `kind` and `suite_id`, before any other use. An unknown version, kind or suite is _unsupported_ and never guessed at.

H3. Version 1 fixes the header, the 65,520-byte plaintext chunk and the associated data. Changing one of them is a new `format_version`. Changing a primitive is a new `suite_id`.

H4. A STREAM header with a non-zero nonce byte 7 to 11 is malformed.

H5. `key_epoch` is the manifest's `amk_version` for a metadata blob, and for a file with a derived key the epoch that key comes from (:rule[design/cryptography/provenance#M9]). It is `0` for every blob whose key does not come from an AMK. An original that was sealed in one album and wrapped for another keeps the epoch of the first, which the signed `sealed_epoch` names. The server already sees `amk_version`, so this discloses nothing new.

H6. No reader accepts a headerless blob.

:::

### Key Commitment

AES-GCM does not commit to its key. Given two keys, someone can build one ciphertext that opens under both, to different photos. In a shared album that lets a member show two people different things under one address, and it makes a wrong key indistinguishable from damage. The commitment binds a blob to one key. `K` is the content key and `H24` the first 24 header bytes:

```text
aead_key   = HKDF-SHA512(ikm = K, salt = H24, info = "blob-aead/v1",   L = 32)
commitment = HKDF-SHA512(ikm = K, salt = H24, info = "blob-commit/v1", L = 32)
```

It is one-way in `K`, so the server may see it. Two keys with one commitment are a collision on 256 bits of HKDF output, about 2^128 work.

:::rules[Commitment]{complete}

C1. `K` never keys AES. Only `aead_key` does.

C2. A reader compares the derived commitment with the header's in constant time before it opens any chunk, and does not decrypt on a mismatch.

C3. The signed manifest mirrors the commitment of every blob it names.

:::

### Header as AAD

:::rules[Associated data]{complete}

A1. The whole header is the associated data of every AEAD call: each STREAM chunk, and the single-shot seal.

:::

### Content Address

:::rules[Content address]{complete}

D1. A blob's address is SHA-256 over all of its bytes. The manifest's `ciphertext_hash` and `metadata_blob_hash`, and custody receipts over them, are addresses.

D2. "All of its bytes" includes the header. Blob length is 56 plus the ciphertext length, and sizes, quota and upload offsets count it.

:::

### Chunk Root

A chunk's tag proves that some holder of the key sealed the chunk, and every member of an album holds the key. The whole blob's address proves which file it is, but only when the last byte has arrived. The chunk root closes the gap: the writer signs one hash over the hashes of all chunks, so a reader can trust each chunk as it comes.

```text
leaf_i     = SHA-256(0x00 || chunk_i as stored, its tag included)
node       = SHA-256(0x01 || left || right)
chunk_root = the Merkle Tree Hash over leaf_0, leaf_1, ... of RFC 9162, section 2.1.1
```

The header is in no leaf, because the manifest signs every field of it already. The number of chunks is not in the tree either: it follows from the signed `plaintext_size` and `chunk_size`, and a reader checks it. A 100 MB original has about 1,500 leaves, 48 KiB in all, so a reader fetches the whole list. The tree leaves a proof for one chunk possible later without a new format. Nobody has to keep the list: whoever holds the file computes it, and the server does so when asked.

:::rules[Chunk root]{complete}

L1. The manifest of an original and of a derivative signs the `chunk_root` of the file it names, computed as above.

L2. The list of leaves is never trusted by itself. A reader accepts it only when its length is what the signed size and chunk size imply and it makes the signed root.

L3. The server serves the leaves of a file at `/v1/blob/{hash}/chunk-hashes`, under the same access rules as the file. It derives them from the stored bytes and stores nothing. A blob that is not STREAM has none.

L4. A reader given the leaves compares a chunk with its leaf before it decrypts it.

:::

### Reading a Blob

A blob that will not open is in exactly one state, decided by the first test that fails, and each state has one action. The difference matters to the user. A corrupt copy is fetched again, a missing key is waited for, and a file sealed badly by its author can only be repaired by that author.

| #   | State                    | First failing test                                                                                       | What the client does                                                                                                                                                                                                          |
| --- | ------------------------ | -------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | **Corrupt**              | SHA-256 is not the expected address. With no expected address, a wrong `magic`                           | Never decrypt. Discard, fetch from another copy ([](/design/backup-recovery/#recovery-paths), path 6), report the holder. With a valid receipt, see :rule[R4]                                                                 |
| 2   | **Unsupported**          | `magic` is right, and the version, kind or suite is unknown                                              | Never delete. Keep blob and records, ask for an update ([](/design/versioning/#system-invariants) 2 and 5)                                                                                                                    |
| 3   | **Bad structure**        | The address matches, and the size bound, `magic`, reserved bytes or agreement with the manifest is wrong | As 6                                                                                                                                                                                                                          |
| 4   | **Key not held**         | No AMK for the epoch, or no share key                                                                    | Within the attested range: _pending_, obtain the key and retry. Outside the album's history entitlement: a placeholder and not an error. Above the attested ceiling: terminal reject                                          |
| 5   | **Wrong key**            | The derived commitment differs                                                                           | Do not decrypt. Get the AMK again from the authority or the escrow and retry once. A mismatch that survives is a key divergence: show it and run [](/design/mls-resilience/#group-re-keying-ceremony)                         |
| 6   | **Sealed bad at source** | The commitment matches and a tag fails                                                                   | Fetching again cannot help. Mark the asset unreadable, show it against its device, and report to the uploader, who re-seals with a `replace` if it has the plaintext. A derivative is regenerated with a `derivative-replace` |

:::rules[Reading]{complete}

R1. A blob that will not open is in exactly one of the six states, by the first failing test in order, and takes that state's action.

R2. A ranged read that meets a tag failure checks the whole blob's address, or asks the server's storage verify, before it reports state 6. Until then the window is corrupt.

R3. A writer of plaintext discards what it emitted from a blob that is later classified 1, 5 or 6.

R4. A state 1 blob whose expected address a valid custody receipt names ([](/design/transfer/durability/#custody-receipts)) is kept, reported as an address disagreement ([](/design/threat-model/risks/)), and still never decrypted.

R5. The states and :rule[R4] are typed outcomes in the SDK, over FFI and in `--json`.

:::

### Header and Manifest Agreement

:::rules[Agreement]{complete}

N1. A manifest holder compares each blob's header with its manifest without a key: the suite, the epoch as :rule[H5] says, the STREAM nonce prefix, and the mirrored commitment. The server does so at finalize for the original, the metadata blob and each derivative, whichever of blob and manifest lands second.

N2. On disagreement the server refuses to finalize the later of the two, and a client classifies state 3.

:::

### Key Envelopes

A sealed key is not a blob. It is a field of a signed or server-held record, has no header, and its record names the key that opens it. [](/design/core/crypto/envelopes/) lists them all.

:::rules[Envelopes]{complete}

E1. An envelope carries no unauthenticated selector. A suite id or KDF parameter carried with it is associated data, and Argon2id parameters may instead be bounded ([](/design/cryptography/primitives/#password-based-kdf)).

:::

## STREAM: Originals, Derivatives and Drops

### STREAM Construction

STREAM (Hoang, Reyhanitabar, Rogaway and Vizár, 2015) turns an AEAD into a segmented one that also detects truncation, reordering and dropped segments. Capsule uses RustCrypto's implementation of it over AES-256-GCM. A 65,520-byte plaintext chunk becomes 64 KiB with its tag.

::source{file="capsule-core/src/crypto/encryption/stream.rs" symbol="PLAINTEXT_CHUNK"}

:::rules[STREAM]{complete}

S1. A file is sealed in plaintext chunks of 65,520 bytes, each with its own 16-byte tag. An empty file is one empty last chunk.

S2. The chunk nonce is `prefix(7) || counter(4, big-endian) || last(1)`, with the counter from zero and `last` set on the final chunk only. A plaintext with more chunks than the counter can number is refused.

S3. Any chunk opens alone, given its index and whether it is last. Plaintext byte `B` is in chunk `i = B / 65520`, at blob offset `56 + i × 65536`.

:::

The upload protocol counts blob bytes and knows nothing of chunks.

### Asset Key Derivation

```text
file_key = HKDF-SHA512(ikm = AMK_v{amk_version}, salt = file_id || nonce_prefix, info = "asset-file/v1", L = 32)

wrap_key         = HKDF-SHA512(ikm = AMK_v{n}, salt = file_id || wrap_nonce, info = "asset-keywrap/v1", L = 32)
wrapped_file_key = wrap_nonce(12) || AES-256-GCM(wrap_key, wrap_nonce, K) || tag(16)
```

Why does the prefix appear twice, in the salt and in the nonce? In the salt it makes the **key** fresh for every encryption, so a rewrite of a file with the same id and epoch does not continue under the old key. In the nonce it is what STREAM requires. It does not make a repeat less likely. An equal prefix still means an equal key and nonce, and the bound is in [](/design/cryptography/primitives/#bulk-aead). It means that each key encrypts exactly one message, so the per-key limits of GCM apply to one file and not to a file's whole history.

:::rules[File keys]{complete}

K1. A derived file key is never stored. It comes from the AMK, the file id and the prefix of that one encryption.

K2. A wrapped file key is for bytes that are already sealed: an adopted drop, whose key the guest chose, and the original of a photo that is put in another album or moved there ([](/design/organization/#several-albums)). The signed manifest carries it with `key_mode = wrapped`. Only a `create` introduces it. A later action that keeps the bytes repeats it unchanged, so the head alone opens the asset and nothing is uploaded again. A `replace` uses a derived key.

K3. Nobody rewrites the sealed blob. The manifest names the epoch whose AMK unwraps its key, as it does the epoch a derived key comes from (:rule[design/cryptography/provenance#M9]).

K4. A wrapped key that does not open is a wrong key and not a blob sealed badly.

K5. `nonce_prefix` is 7 bytes drawn fresh for every encryption.

:::

Derivatives share the original's label and id. The prefix in the salt already gives each encryption a key of its own, so a label for each role would separate nothing more, and a derivative names no other id to derive from.

### Encryption Workflow

The plaintext of an original stays on disk, and its ciphertext is derived again for each range that is uploaded. That saves storing a photo twice and creates a danger: if the file changes between two reads, two ciphertexts under one key and nonce leave the device. Two checks stop it, one cheap and one certain.

1. Draw a prefix, derive the file key, and build the header.
2. Seal chunk by chunk, hashing header and ciphertext, and record every chunk's tag.
3. Open what was sealed and compare it with the source.
4. Sign the manifest with the device and write keys.
5. Upload ([](/design/transfer/upload/)), deriving each range from the plaintext on disk.

:::rules[Sealing and re-deriving]{complete}

W1. A writer opens what it sealed before it signs. Each chunk is decrypted under the nonce and associated data a reader will use and compared with its source, before it is written anywhere. A caller that hashed the source also compares that digest with the digest of the opened bytes. A single-shot blob is opened the same way. A failure aborts the write and keeps the source. The signed manifest is therefore the record of this check for the exact bytes it names, and an original is released only with one ([](/design/transfer/durability/#verify-before-destroy)).

W7. A ciphertext derived again is accepted only at the content address its manifest records. Deriving takes the recorded nonce prefix and address, so it can repeat a sealing and never make a new one. A range of one leaves the encryptor only when every chunk it touches has the tag recorded by the pass that checked the whole. A download that resumes from plaintext seals it again only to hash it, and hands out no byte of the result.

W2. A source's size, modification time and file identifier are recorded when the bundle is built and checked before every later read. This is best effort.

W3. A chunk derived again whose tag differs from the recorded one is never sent. This is the authoritative check.

W4. The tags are kept, for their key and prefix, until every blob of the bundle is complete or the bundle is abandoned. A new session reuses the same prefix, and the key is derived again and never stored.

W5. A range is sent only from whole chunks that were checked, even where it starts or ends inside one.

W6. A mismatch aborts the blob with a typed source-changed error before any byte of that read is sent. The server's address check at finalize is the backstop: nothing is stored under a wrong address.

:::

## Single-Shot: Metadata

### Metadata Encryption

| Data                                                                                            | What the server has                                             |
| ----------------------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| The metadata blob: the whole sidecar, with the dominant colour and [](/design/thumbnails/#lqip) | Ciphertext under a key of the AMK                               |
| Album and stack documents, group assertions                                                     | Ciphertext under a key of the AMK                               |
| AI embeddings                                                                                   | Ciphertext. They are plaintext on the device, derived and local |
| Owner id, blob hash, blob size, and the signed manifest                                         | Plaintext                                                       |

The plaintext of a metadata blob is the signed sidecar in canonical CBOR ([](/design/metadata/#canonical-cbor-encoding)), byte for byte, so that the local copy and the stored one can be compared.

### Metadata Blob Wire Format

```text
K = HKDF-SHA512(ikm = AMK_v{n}, salt = id || nonce, info = label, L = 32)

blob = header(56, kind = 0x02) || AES-256-GCM(aead_key, nonce, plaintext, aad = header) || tag(16)
```

:::rules[Single-shot blobs]{complete}

M1. The nonce is 12 bytes drawn fresh for each seal. For a key derived from an AMK it is also part of the key's salt; a share record's key salts only its link id.

M2. The blob has the form above, and its suite equals the manifest's.

M3. `metadata_blob_hash` is under both manifest signatures on every `create`, `replace` and `metadata-update`, and on no other action.

M4. Each kind of record has its own label, so one kind never opens as another: `metadata-blob/v1` with the asset's id, `album-doc/v1` with the album's, `stack-doc/v1` with the stack's and `group-assertion/v1` with the album's. Share records and settings operations have their own keys ([](/design/core/crypto/payloads/#payloads)).

M5. On decoding, the hash must equal `metadata_blob_hash` and the plaintext must equal the locally stored signed sidecar, byte for byte. Otherwise it is quarantined ([](/design/metadata/#local-and-server-metadata-equivalence)).

:::

## Re-keying on Rewrite

`replace`, `derivative-replace` and `metadata-update` keep an id and may land in the same epoch. A rewrite therefore folds a fresh draw into the key, and identical plaintext yields a different key and ciphertext.

:::rules[Rewrites]{complete}

Q1. A `(key, nonce)` pair is never used for two plaintexts. A rewrite draws again and never continues under the old pair.

Q2. A writer refuses to seal under a key and nonce of any version its id has had, not only of the one it replaces. It draws again, and after eight refused draws it reports a broken random source.

Q3. The history is the signed one: the key commitments in the asset's provenance chain and derivative manifests, each a function of key and nonce. A device that never saw the edits a checkpoint replaced ([](/design/cryptography/provenance/#checkpoints)) lacks the commitments of their metadata blobs and relies on the draw for those; an original's are never replaced. Nothing is uploaded before its manifest is stored, so whatever left the device is in it, and a write that crashed before that has emitted nothing. Album and stack documents keep no history and rely on the draw.

Q4. The server refuses at finalize an asset manifest that repeats an earlier `(asset_id, amk_version, nonce_prefix)` with another ciphertext hash, logs it at `ERROR` and answers `error.upload.nonce_reused`. What the writer does then is :rule[design/transfer/upload-client#R9]. An identical hash passes. What was used is read from the asset's own chain of signed manifests, so there is no second record to keep or to rebuild. This detects reuse across devices and cannot contain it: the bytes have arrived. A derivative is not checked, because its manifest is not in that chain.

:::

## Failure Modes

| Failure                                            | Recovery                                                                             |
| -------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Corruption, truncation, reordering, a swapped blob | State 1                                                                              |
| An unknown format                                  | State 2                                                                              |
| A missing key, a wrong or forged one               | State 4 or 5                                                                         |
| Sealed badly by the uploader                       | State 6                                                                              |
| A nonce was reused                                 | Re-seal with a `replace` under a fresh prefix. Exposure is confined to that file key |
| Sealed bytes do not open (:rule[W1])               | The write aborts and the source is kept                                              |

## Validation

- Fixed vectors for whole blobs and chunk roots, made by an independent implementation (`capsule-core/tests/vectors/generate.py`): `known_answer_vectors` in `encryption/stream/tests.rs` and `encryption/blob/tests.rs`, and `encryption/chunks/tests.rs::roots_match_the_independent_vectors`.
- Header: `encryption/header/tests.rs`, with `no_header_is_opened_under_two_keys` for the commitment. The six states: `encryption/reading/tests.rs`.
- Agreement: `capsule-server/src/upload/header/tests.rs::the_blobs_a_manifest_describes_pass_and_any_other_header_is_refused`, and over HTTP in both orders `capsule-server/tests/upload.rs::a_blob_whose_header_is_not_its_manifests_is_refused_in_either_order`. An address that disagrees with a receipt (:rule[R4]): `capsule-cli/src/restore/tests.rs::bytes_that_disagree_with_a_receipt_are_kept_and_reported`. Chunk hashes: `capsule-sdk/src/fetch/tests.rs::chunk_hashes_are_believed_only_under_the_signed_root`, over HTTP `capsule-server/tests/blob.rs::a_files_chunk_hashes_make_its_signed_root_whole_or_in_part`, and the client against that server in `capsule-e2e/tests/case_03_sync_pickup.rs`.
- STREAM refuses damage: the same file's `tamper_in_each_chunk_is_detected`, `truncation_is_detected`, `chunk_reorder_and_drop_are_detected`, `last_flag_toggle_is_detected` and `segment_swap_between_files_is_detected`.
- Ranges: `ranged_read_matches_sequential` and `ciphertext_reader_windows_match_sequential`.
- Metadata: `encryption/blob/tests.rs::tamper_and_wrong_key_rejected` and `unknown_suite_id_fails_closed_before_decrypt`; `keys/album/tests.rs::every_document_kind_derives_its_own_key`; `verify_asset/tests.rs::metadata_binding_one_byte_sidecar_mutation_quarantines`. Fuzzing: `capsule-core/fuzz/fuzz_targets/metadata_blob.rs`.
- Rewrites: `encryption/rekey/tests.rs::asset_replace_rerolls_key_and_nonce`, `a_spent_prefix_is_drawn_again_and_never_used` and `an_id_is_sealed_only_so_often_under_one_key`.
- Open after seal, with a fault put into each chunk: `encryption/stream/tests.rs::a_chunk_that_does_not_open_stops_the_write`. Deriving again: `a_rederivation_that_is_not_the_recorded_file_is_refused` and `a_window_whose_tags_are_not_the_recorded_ones_is_refused`.
- Wrapped keys: `encryption/keywrap/tests.rs::wrong_amk_or_file_id_rejects`.
- Changed sources: `capsule-sdk/src/upload/tests.rs::a_source_that_changes_before_a_window_is_read_stops_and_cancels_the_session`.

Not tested: a manifest and its blob that finalize at the same instant.

## Gaps

- [#1388](https://github.com/Capsulsaurus/Capsule/issues/1388): production fetches do not use ranged decryption.
