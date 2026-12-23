---
title: Cryptographic Primitives
description: Every primitive Capsule uses, with its standard, its parameters, its limits and the suite identifier that names the set
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8dd6e35e17872e4e7eb40ee8c65d4a94314cc570dc8232f5ca9705af10a9f074
  basis: sha256:32486ddd3f918385aa7e7ab689f012e805e6a7e94d3db2a319bb5351ef88fb44
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/primitives.rs
  - capsule-core/src/crypto/primitives/**
  - capsule-core/src/crypto/label.rs
  - capsule-core/src/crypto/label/**
  - capsule-core/src/crypto/kdf.rs
  - capsule-core/src/crypto/kdf/**
  - capsule-core/src/crypto/pwkdf.rs
  - capsule-core/src/crypto/pwkdf/**
  - capsule-core/src/crypto/keys/hybrid_sig.rs
  - capsule-core/src/crypto/keys/kem.rs
  - capsule-core/src/crypto/keys/kem_p256.rs
  - capsule-core/src/crypto/rng.rs
---

A photo sealed today may be opened in twenty years, by software that has since replaced half of these algorithms. The set of primitives must therefore be small, named on every stored object, and replaceable without touching what is already stored. This page is the only one that chooses a primitive. The level they aim for and the audit state of each library are [](/design/cryptography/).

## Threat

Three failures are in view. An algorithm is broken later: hybrids and a suite identifier answer it. An attacker makes a reader use a weaker set than the writer meant: the identifier is authenticated. A correct algorithm is used wrongly, through a repeated nonce or one key for two purposes: the key schedule answers it, and the bounds below say how far.

## Primitives Inventory

| Primitive                                  | Choice and its standard                                                                                                                                                                                                                                          | Used for                                      |
| ------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------- |
| [](#cryptographic-hash)                    | [SHA-256](https://csrc.nist.gov/pubs/fips/180-4/upd1/final) (FIPS 180-4)                                                                                                                                                                                         | Content addresses, chain links                |
| [](#key-derivation)                        | [HKDF-SHA512](https://www.rfc-editor.org/rfc/rfc5869) (RFC 5869)                                                                                                                                                                                                 | Every derived key                             |
| [](#password-based-kdf)                    | [Argon2id](https://www.rfc-editor.org/rfc/rfc9106) (RFC 9106)                                                                                                                                                                                                    | Secrets a person types                        |
| [](#bulk-aead)                             | [AES-256-GCM](https://csrc.nist.gov/pubs/sp/800/38/d/final) (SP 800-38D). Files add [STREAM](https://eprint.iacr.org/2015/189) (Hoang, Reyhanitabar, Rogaway and Vizár, 2015)                                                                                    | All user data, and key wraps                  |
| [](#mls-control-aead)                      | [ChaCha20-Poly1305](https://www.rfc-editor.org/rfc/rfc8439) (RFC 8439)                                                                                                                                                                                           | MLS messages                                  |
| [](#signature-scheme)                      | [Ed25519](https://www.rfc-editor.org/rfc/rfc8032) (RFC 8032) or [ECDSA P-256](https://csrc.nist.gov/pubs/fips/186-5/final) (FIPS 186-5), **and** [ML-DSA-65](https://csrc.nist.gov/pubs/fips/204/final) (FIPS 204)                                               | Identity, devices, manifests, write authority |
| [](#kem)                                   | [X-Wing](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing-kem/) (draft): [X25519](https://www.rfc-editor.org/rfc/rfc7748) (RFC 7748) **and** [ML-KEM-768](https://csrc.nist.gov/pubs/fips/203/final) (FIPS 203). In hardware, P-256 in place of X25519 | Device and Drop keys; MLS                     |
| [](#mls-ciphersuite)                       | [MLS](https://www.rfc-editor.org/rfc/rfc9420) (RFC 9420) with a pre-standard suite, codepoint `0x004D`                                                                                                                                                           | Group key agreement                           |
| [](#randomness)                            | The operating system's generator                                                                                                                                                                                                                                 | Keys, salts, nonces                           |
| [](/design/networking/#transport-security) | [TLS 1.3](https://www.rfc-editor.org/rfc/rfc8446) (RFC 8446)                                                                                                                                                                                                     | Transport                                     |

## Versioning Identifiers

`crypto_suite_id` names one complete set of primitives. Suite `0x0001` is the inventory above. Other version numbers, with their owners, are in [](/design/foundations/version-registry/).

::source{file="capsule-core/src/crypto/primitives.rs" symbol="SuiteId"}

:::rules[Suites]{complete}

S1. A reader refuses a suite id it does not implement, before any other use of the object.

S2. Retiring a primitive adds a new suite id and never edits an existing one. Old suites stay verifiable and decryptable.

S3. Every manifest signature covers `crypto_suite_id` and `protocol_version`. Changing either breaks the signature.

S4. A blob's suite id is authenticated as associated data, so it cannot be swapped where no manifest is at hand.

:::

Suite ids are Capsule's own and unrelated to MLS ciphersuite codepoints.

## Per-Primitive Choices

### Cryptographic Hash

SHA-256 is used throughout, because every target has hardware for it and a content address must mean the same thing to every reader. MLS uses SHA-256 internally, which is independent of this use.

**In code:** :source[hash_bytes]{file="capsule-core/src/crypto/hash.rs"} and :source[hash_reader]{file="capsule-core/src/crypto/hash.rs"}. **Main callers:** :source[verify_asset]{file="capsule-core/src/crypto/verify_asset.rs"}, sealing in :source[encrypt_asset_with_prefix]{file="capsule-core/src/crypto/encryption/stream.rs"}, the server's :source[recompute_hash]{file="capsule-server/src/upload/finalize.rs"} and its later :source[recheck]{file="capsule-server/src/blob/fs.rs"}.

:::rules[Hash]{complete}

H1. A content address is SHA-256. It is the value the signed manifest commits to and an upload is checked against.

:::

### Key Derivation

Every input and output key is 32 bytes, so a quantum search costs about 2^128 whichever hash is used. HKDF-SHA512 therefore adds no security over HKDF-SHA256. It costs nothing that matters here, and one hash for every derivation leaves one thing to check. The danger in a key schedule is not the function but two derivations meeting: the same key for two purposes, or for two objects. A label separates purposes and a salt separates objects.

**In code:** :source[hkdf_sha512]{file="capsule-core/src/crypto/kdf.rs"} and :source[derive_key32]{file="capsule-core/src/crypto/kdf.rs"}. **Main callers:** album keys in :source[derive_scoped]{file="capsule-core/src/crypto/keys/album.rs"}, the :source[MasterKey]{file="capsule-core/src/crypto/keys/master.rs"} seals, share links in :source[link_wrap_key]{file="capsule-core/src/sharing/mod.rs"}.

:::rules[Derivation]{complete}

D1. Every derivation names its purpose in an `info` label that ends in a version. A label is used for one purpose.

D2. A derivation that keys an AEAD has a salt unique to what it seals: the object's id, and for a key derived from an AMK also the fresh nonce of that seal. Master-key and share-record keys salt only the id and seal under a random nonce (:rule[design/core/crypto/envelopes#R2]).

D3. The master key never keys an AEAD directly. Each kind of secret it seals has its own subkey. The kind and the id of the owner, device, album or link are also the associated data, so a seal opens only as its own kind and for its own id.

D4. Every label in use is in one closed registry, and a function that derives takes its label from there and accepts no other string. No label equals another or begins another, because some functions append to a label. The registry holds the KEM, exporter and tagged-hash labels as well, and the labels under which a server and the native software signers derive for themselves.

:::

The seal of :rule[D3] is:

```text
aad      = label || id(16)
seal_key = HKDF-SHA512(ikm = master_key, salt = id, info = label, L = 32)
sealed   = nonce(12) || AES-256-GCM(seal_key, nonce, aad, plaintext)
```

A password wrap uses its label as associated data: `label || m(4) || t(4) || p(4) || salt(32)`, integers big-endian.

Every label and what it derives:

::source{file="capsule-core/src/crypto/label.rs" symbol="Label"}

Two of the HKDF labels derive something that is not a key: `default-album-id/v1` an identifier, and `capsule-recovery-verify/v1` a tag that is compared locally. Both use an empty salt, since there is one per master key. A server's own derivations use HKDF-SHA256. Specified and not yet in code: `recovery-anchor/v1` ([](/design/cryptography/keys/#identity-rotation)). The label prefix `owner-group/`, the MLS exporter prefix `capsule ogk` and the seal purpose `ogk` are reserved ([](/design/cryptography/keys/#owner-group-keys-ogks)).

### Password-based KDF

Argon2id is used only where a person types the secret: the recovery secret, a library passphrase, and share-link and drop passphrases. The device that unwraps does not choose the cost. A server serves the wrapped secret, and a link's issuer wrote it, so a hostile cost is an attack on memory and time and must be refused before it is paid.

The floor is not the defence against guessing. That is fixed by the cost the honest writer used: lowering the declared cost of an existing wrap only yields a wrong key. It keeps writers consistent.

| Parameter       | Floor   | Ceiling |
| --------------- | ------- | ------- |
| Memory `m`      | 128 MiB | 1 GiB   |
| Iterations `t`  | 3       | 8       |
| Parallelism `p` | 1       | 4       |

::source{file="capsule-core/src/crypto/primitives.rs" symbol="DeviceTier"}

The bounds are :source[Argon2Params]{file="capsule-core/src/crypto/primitives.rs"}'s `FLOOR` and `CEILING`. What a writer uses is its device's tier, and every tier is inside them:

::source{file="capsule-core/src/crypto/primitives.rs" symbol="params"}

**In code:** :source[wrap]{file="capsule-core/src/crypto/pwkdf.rs"}, :source[unwrap]{file="capsule-core/src/crypto/pwkdf.rs"} and :source[WrappedSecret]{file="capsule-core/src/crypto/pwkdf.rs"}. **Main callers:** the recovery escrow in :source[escrow_master_key]{file="capsule-core/src/backup/mod.rs"}, the device's :source[AccountFile]{file="capsule-core/src/crypto/keys/keystore.rs"}, share links in :source[encapsulate_scope]{file="capsule-core/src/sharing/mod.rs"}.

:::rules[Password wraps]{complete}

P1. A wrap draws a 32-byte random salt and carries its parameters, so any device can open it.

P2. A writer takes its cost from the device tier at wrap time.

P3. Wrap refuses parameters outside the bounds above. Only a build for tests also takes a token cost, far below the floor, and no shipping build has that exception.

P4. Unwrap checks the declared parameters against the bounds before running Argon2id. Out of bounds is its own error, never "wrong passphrase".

P5 (planned #1513). A passphrase verifier also uses a 32-byte salt. Upload links draw 16 bytes today.

P6. A writer never emits parameters that an older reader in the supported window would refuse. Raising a ceiling is a change to the table above.

:::

### Bulk AEAD

AES-256-GCM is accelerated on every target. A file is sealed in chunks with the STREAM construction, in the `StreamBE32` layout of the RustCrypto [`aead` crate](https://github.com/RustCrypto/traits/blob/aead-v0.5.2/aead/src/stream.rs#L361-L450): each chunk's nonce is a random 7-byte prefix, a 4-byte big-endian counter and a 1-byte flag on the last chunk. Chunks therefore cannot be reordered, and a cut file does not open. The frame is [](/design/cryptography/encryption/#stream-construction).

GCM has two well-known weaknesses, and each has its answer here:

| Weakness                                                                              | What an attacker gains                                         | Answer                                                                                                                                      | State             |
| ------------------------------------------------------------------------------------- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- | ----------------- |
| **A repeated nonce breaks the key.** Two seals under one key and nonce                | The difference of the two plaintexts, and the power to forge   | A new key for every seal, so a nonce would have to repeat together with its key ([](/design/cryptography/encryption/#asset-key-derivation)) | Built (:rule[A1]) |
| **It does not commit to its key.** One ciphertext can be built to open under two keys | Two recipients see different photos behind one content address | A commitment to the key in the blob's header ([](/design/cryptography/encryption/#key-commitment))                                          | Built (:rule[A4]) |

**In code:** :source[encrypt_asset]{file="capsule-core/src/crypto/encryption/stream.rs"} and :source[decrypt_chunk]{file="capsule-core/src/crypto/encryption/stream.rs"} for files, :source[seal_blob]{file="capsule-core/src/crypto/encryption/blob.rs"} for metadata, :source[seal_file_key]{file="capsule-core/src/crypto/encryption/keywrap.rs"} for wraps. **Main callers:** the re-keying :source[encrypt_asset_rekey_stream]{file="capsule-core/src/crypto/encryption/rekey.rs"}, which import uses, and :source[open_remote_original_from]{file="capsule-library/src/lifecycle/sync_apply.rs"} when a photo is fetched.

**Limits.** A STREAM file key seals one file, at most 2^32 chunks. What bounds the number of seals is the fresh value folded into each key. Two encryptions of one file id under one album key collide completely, key and nonce, if they draw the same 7-byte prefix. After _n_ such draws the chance is about n²/2^57. A metadata blob or a master-key seal draws 12 bytes, so its chance is about n²/2^97. A writer that sees the whole history avoids a repeat outright, so the chance is what remains between devices that do not see each other's draws. That is why the count is bounded:

::source{file="capsule-core/src/crypto/encryption/rekey.rs" symbol="MAX_FILE_SEALS"}

::source{file="capsule-core/src/crypto/encryption/rekey.rs" symbol="MAX_METADATA_SEALS"}

At the bound the chance is about 2^-33 for a file id and 2^-57 for metadata.

**Why not another AEAD.** Each alternative was compared on the two weaknesses above, since they are the only reasons to leave GCM.

| Candidate                                                                       | A repeated nonce                                | Commits to its key      | Rust implementation           | Verdict                                                                            |
| ------------------------------------------------------------------------------- | ----------------------------------------------- | ----------------------- | ----------------------------- | ---------------------------------------------------------------------------------- |
| AES-256-GCM with a key per seal (chosen)                                        | Does not arise while keys are fresh             | No, so a header adds it | Audited in an earlier release | Kept                                                                               |
| [AES-256-GCM-SIV](https://www.rfc-editor.org/rfc/rfc8452)                       | Shows only that two plaintexts are equal        | No                      | Unaudited                     | Two passes over every chunk, against a repeat that a key per seal already prevents |
| [XAES-256-GCM](https://c2sp.org/XAES-256-GCM)                                   | Unlikely: 192-bit nonce, a key derived per seal | No                      | Unaudited                     | Gives what the key schedule already gives                                          |
| [XChaCha20-Poly1305](https://datatracker.ietf.org/doc/draft-irtf-cfrg-xchacha/) | Unlikely: 192-bit nonce                         | No                      | Audited                       | An expired draft, for no gain                                                      |
| [AEGIS-256](https://www.rfc-editor.org/rfc/rfc10032)                            | Unlikely: 256-bit nonce                         | Not relied on here      | Not assessed                  | Young, and a second construction to audit                                          |

None removes the need for the commitment, so GCM stays. The suite identifier lets a later one be adopted without touching stored blobs.

:::rules[Bulk AEAD]{complete}

A1. AES-256-GCM seals user data only with a key derived for that one seal, or with a random key that seals one plaintext.

A2. One id is sealed under one album key only as often as the bounds above allow. An original, its derivatives and all their rewrites count together; metadata counts apart. A writer counts from the id's signed history and stores no counter. At the bound it refuses the write and says what to do: move to a new epoch, or to a new id. Album and stack documents have 12-byte nonces and no history, and are not counted.

A3. Only tests can choose a nonce. The entry points that take one are built only with the `test-support` feature, which no shipping crate may ask for. Deriving a ciphertext again takes the recorded nonce and releases only what the record of that sealing confirms (:rule[design/cryptography/encryption#W7]).

A4. Every blob carries an HKDF commitment to its key, and AES runs under a subkey of the content key ([](/design/cryptography/encryption/#key-commitment)).

:::

### MLS Control AEAD

ChaCha20-Poly1305 comes with the [](#mls-ciphersuite). It protects MLS messages only and never user data.

### Signature Scheme

A hybrid signature is two signatures over the same bytes, one classical and one post-quantum, and it is valid only if both are. Every signature Capsule makes is hybrid, however short its life (:adr[0051]). What MLS signs inside a group is the exception, because the ciphersuite fixes it.

| Signature                                               | Must hold for   | Scheme today                                                                |
| ------------------------------------------------------- | --------------- | --------------------------------------------------------------------------- |
| Identity, devices, manifests, albums, backups, receipts | Decades         | Ed25519 or P-256, **and** ML-DSA-65                                         |
| Access tokens, federation requests and capabilities     | Minutes to days | Ed25519 **and** ML-DSA-65                                                   |
| MLS leaves and KeyPackages                              | One membership  | Ed25519 as the suite says, and the device's hybrid signature over the whole |
| MLS commits, messages and GroupInfo                     | One epoch       | Ed25519 ([#1783](https://github.com/Capsulsaurus/Capsule/issues/1783))      |

**In code:** :source[HybridSigningKey]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"}, :source[HybridVerifyingKey]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"} and, with a secure element, :source[P256HybridSigningKey]{file="capsule-core/src/crypto/keys/p256.rs"}. **Main callers:** the :source[DeviceDirectory]{file="capsule-core/src/crypto/keys/directory.rs"}, manifests through :source[verify_asset]{file="capsule-core/src/crypto/verify_asset.rs"}, and album epochs in :source[Authority]{file="capsule-core/src/crypto/authority/mod.rs"}.

:::rules[Signatures]{complete}

G1. A long-lived signature is hybrid, and both halves must verify over the same bytes. These are the user identity key, device keys, write-tier and admin-tier keys, sidecars and album documents, backup manifests, custody receipts and storage attestations.

G2. A signature that lives for minutes or days is hybrid too: session tokens, and the capabilities, requests, hints and reports between servers. A verifier takes one algorithm, and never the one a token names.

G3. A public key declares its classical algorithm, and accepts only signatures made with that algorithm.

G4. A hybrid public key is `classical || ml_dsa_65`, and its length says which classical algorithm it has:

| Classical part | Bytes                                                                                  | ML-DSA-65 part                                                      |
| -------------- | -------------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| Ed25519        | :size[ED_PK_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"}                    | :size[ML_PK_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"} |
| P-256          | :size[P256_PK_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"}, compressed SEC1 | :size[ML_PK_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"} |

No other length decodes. A third classical algorithm needs a new `crypto_suite_id` with an explicit tag, never a third length.

G5. A P-256 half verifies only in its low-S form, and every signer converts the secure element's output to that form before it leaves Capsule's code.

G6. Every hybrid signature covers a context that names the kind of object, in both halves, so no signature can be read as another object's (:rule[design/core/crypto/signature-coverage#N7]).

:::

:::background[What a low-S signature is, and why it matters]

An ECDSA signature is a pair of numbers `(r, s)`. For every valid pair, `(r, n - s)` is valid too, where `n` is a constant of the curve. Anyone can compute the second from the first without the key. "Low-S" means accepting only the smaller of the two, so that a message and a key have one accepted form for each signature made. Bitcoin adopted the rule for the same reason ([BIP 62](https://github.com/bitcoin/bips/blob/master/bip-0062.mediawiki#low-s-values-in-signatures)).

It matters here because a record's hash can cover its signatures. With both forms accepted, one record could be given two hashes, and so two identities. Forging is not at stake: the message and the signer stay the same. Secure elements return either form, and the library Capsule uses accepts both, so Capsule converts what it signs and checks what it reads.

:::

Details a reviewer will ask for:

- A server has one configured secret for its short-lived signatures, an Ed25519 seed. Its ML-DSA-65 seed is derived from that seed under a label of its own. An attacker who breaks the Ed25519 public key learns the signing scalar, which is a hash of the seed, and not the seed. So the other half stands.
- ML-DSA-65 is the deterministic variant with an empty context parameter. The context of :rule[G6] is in the message, because Ed25519 and ECDSA have no such parameter and both halves must cover the same bytes.
- Ed25519 verification is the standard one, not the strict one that also refuses small-order keys.
- A P-256 half is DER-encoded ECDSA over SHA-256. Only the low-S form is accepted (:rule[G5]). The one place that hashes signature bytes is discussed in [](/design/cryptography/provenance/#what-an-attacker-with-all-current-keys-still-cannot-do).
- The maintainers of the `p256` crate [advise against P-256 for new applications](https://github.com/RustCrypto/elliptic-curves/tree/master/p256) as a precaution, over reports they have not assessed. Capsule uses it only where a secure element offers nothing else, and never alone.

The MLS leaf key is Ed25519 because the ciphersuite fixes it ([](/design/cryptography/mls/#identity-binding)).

### KEM

A KEM, or key encapsulation mechanism, lets a sender make a fresh 32-byte secret that only the holder of a private key can recover. Capsule uses one wherever a key is sent to someone who is not there: to another device of the account, or by a guest to the owner of an upload link.

The device encryption key and the Drop Key are X-Wing, which runs X25519 and ML-KEM-768 side by side and hashes both results into one secret. Secure elements offer P-256 and not X25519, so a device that keeps the classical half in hardware uses `MLKEM768-P256` instead, from section 4.1 of [draft-irtf-cfrg-concrete-hybrid-kems-04](https://www.ietf.org/archive/id/draft-irtf-cfrg-concrete-hybrid-kems-04.html#section-4.1). The same document defines X-Wing under the name `MLKEM768-X25519`, and the two are built alike:

```text
shared = SHA3-256(ss_mlkem || ss_p256 || ct_p256 || pk_p256 || label)
```

| Name       | What it is                                                                                                                                 |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| `ss_mlkem` | The shared secret that ML-KEM-768 produced, 32 bytes                                                                                       |
| `ss_p256`  | The shared secret of the P-256 Diffie-Hellman exchange, :size[P256_SS_LEN]{file="capsule-core/src/crypto/keys/kem_p256.rs"}                |
| `ct_p256`  | The P-256 half of the ciphertext: the sender's one-time public key, :size[P256_POINT_LEN]{file="capsule-core/src/crypto/keys/kem_p256.rs"} |
| `pk_p256`  | The P-256 half of the recipient's public key, :size[P256_POINT_LEN]{file="capsule-core/src/crypto/keys/kem_p256.rs"}                       |
| `label`    | `MLKEM768-P256`, so that this secret never equals one X-Wing makes                                                                         |

Hashing both secrets means an attacker needs both to compute the result. The P-256 ciphertext and key are hashed too, because the exchange alone does not tie its secret to them. ML-KEM's are left out, as in X-Wing, because ML-KEM already does.

**Why SHA3-256** and not the SHA-256 used elsewhere: X-Wing specifies it, and its security proof is about that choice. SHA3 also has no length extension, so a plain hash of secret-first input is safe without HMAC. The draft keeps that choice for P-256.

**What differs from the draft, and what is not settled.** The draft derives both private halves from one seed. Capsule derives only the ML-KEM half that way: the secure element generates the P-256 scalar, does the exchange itself and never gives the scalar out. A sender sees no difference, but Capsule does not claim full conformance, since a private key cannot be moved between the two. It is also still a draft. The label carries no version, so a later revision that changes the construction would need another way to tell its keys apart (:rule[E2]).

**In code:** :source[DekKeypair]{file="capsule-core/src/crypto/keys/kem.rs"} and :source[encapsulate_to_public]{file="capsule-core/src/crypto/keys/kem.rs"} for X-Wing, :source[P256HybridDek]{file="capsule-core/src/crypto/keys/kem_p256.rs"} and :source[combiner]{file="capsule-core/src/crypto/keys/kem_p256.rs"} for `MLKEM768-P256`. **Main callers:** the directory's :source[DekPublic]{file="capsule-core/src/crypto/keys/directory.rs"}, which picks one, and :source[open_drop_key]{file="capsule-core/src/drop/mod.rs"} for guest drops.

:::rules[KEM]{complete}

E1. The two compositions have different public key and ciphertext lengths, and the length selects one. A key of any other length is refused.

| Composition   | Public key                                                                  | Ciphertext                                                                      |
| ------------- | --------------------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| X-Wing        | :size[DEK_PUBLIC_LEN]{file="capsule-core/src/crypto/keys/kem.rs"}           | :size[DEK_CIPHERTEXT_LEN]{file="capsule-core/src/crypto/keys/kem.rs"}           |
| MLKEM768-P256 | :size[DEK_P256_PUBLIC_LEN]{file="capsule-core/src/crypto/keys/kem_p256.rs"} | :size[DEK_P256_CIPHERTEXT_LEN]{file="capsule-core/src/crypto/keys/kem_p256.rs"} |

E2. The P-256 composition is revision 04 of the draft, byte for byte in public keys, ciphertexts and shared secrets. A revision that changes any of them is a new composition and not an update of this one.

E3. The P-256 scalar never leaves the secure element. The element is asked for the exchange, and the rest is software.

:::

### MLS Ciphersuite

The suite is `MLS_256_XWING_CHACHA20POLY1305_SHA256_Ed25519`, codepoint `0x004D`: X-Wing for key agreement, ChaCha20-Poly1305 for messages, Ed25519 for leaves. OpenMLS ships it through libcrux.

**No current draft contains it.** It came from [draft-mahy-mls-xwing](https://datatracker.ietf.org/doc/draft-mahy-mls-xwing/), which [draft-ietf-mls-pq-ciphersuites](https://datatracker.ietf.org/doc/draft-ietf-mls-pq-ciphersuites/) replaced with other suites. The OpenMLS [changelog](https://github.com/openmls/openmls/blob/main/traits/CHANGELOG.md) says so too. The cargo feature Capsule turns on has the second draft's name because that feature also carries this suite. The nearest suites of that draft are `0x0011` (X-Wing with AES-256-GCM and Ed25519) and `0x0021` (ML-KEM-768 with ML-DSA-65). Moving to a ratified suite is [](/design/cryptography/mls/#ciphersuite-binding).

**In code:** :source[PINNED_CIPHERSUITE_ID]{file="capsule-core/src/crypto/authority/openmls_authority/mod.rs"}. **Main callers:** :source[OpenMlsAuthority]{file="capsule-core/src/crypto/authority/openmls_authority/mod.rs"}, which no client uses yet.

:::rules[MLS suite]{complete}

M1. Every group runs `0x004D`, and every leaf advertises that suite and no other. A test pins the codepoint, so an upgrade of OpenMLS cannot change it silently.

M2. The suite's key pairs are derived as [draft-ietf-hpke-pq](https://datatracker.ietf.org/doc/draft-ietf-hpke-pq/) says. OpenMLS 0.9 and earlier derived others under the same codepoint, and the option that brings those back stays off: a group whose members derive differently refuses the next commit that carries new keys.

:::

### Randomness

**In code:** :source[fill]{file="capsule-core/src/crypto/rng.rs"} and :source[random_array]{file="capsule-core/src/crypto/rng.rs"}. **Main callers:** everything that makes a key, a salt or a nonce.

:::rules[Randomness]{complete}

R1. Keys, salts and nonces that Capsule draws come from the operating system's generator. A draw that fails stops the process. The one exception is MLS, whose provider draws from libcrux's HMAC-DRBG, seeded from that generator.

:::

## Validation

- Seal bounds: `encryption/rekey/tests.rs::an_id_is_sealed_only_so_often_under_one_key`. Chosen nonces: `xtask/src/architecture/tests.rs` for the manifests, and `capsule-web/src/lib/drop-seal.test.ts` for the browser module.
- Hash: `capsule-core/src/crypto/hash/tests.rs::kat_abc`, `kat_empty` and `kat_million_a`.
- HKDF wiring: `kdf/tests.rs::golden_vector_pins_the_wiring`.
- Labels: `label/tests.rs::no_label_equals_or_begins_another`, `no_label_uses_a_reserved_prefix` and `the_text_of_every_label_is_pinned`. `xtask/tests/domain_strings.rs::every_domain_string_is_a_registered_one` finds one written anywhere else, in Rust, Swift or Kotlin.
- STREAM, against an independent AES-GCM: `encryption/stream/tests.rs::known_answer_vectors`.
- X-Wing, against the draft's first vector: `keys/kem/tests.rs::xwing_known_answer_vector`. MLKEM768-P256, against all ten of its draft's: `keys/kem_p256/tests.rs::draft_vectors`.
- Hybrid signatures: `keys/hybrid_sig/tests.rs::corrupting_only_the_ed25519_half_is_rejected` and `corrupting_only_the_mldsa_half_is_rejected`; the low-S form: `keys/p256/tests.rs::p256_encodings_and_signatures_are_pinned` and `every_signature_leaves_the_signer_in_the_low_s_form`. Short-lived ones: `capsule-server/src/auth/operational/tests.rs::a_token_with_one_half_of_its_signature_is_refused` and `a_token_that_names_another_algorithm_is_refused_unread`.
- Suites: `primitives/tests.rs::suite_id_round_trip_dispatches_to_exactly_one_row` and `unknown_suite_ids_fail_closed`.
- Seals: `keys/master/tests.rs::a_seal_opens_only_for_its_own_purpose_and_context`.
- MLS suite: `authority/openmls_authority/tests.rs::ciphersuite_is_pinned_xwing_0x004d` and `hpke_keys_are_derived_as_the_hpke_pq_draft_says`.

Not tested: the compiled-in ML-DSA against published vectors.

## Gaps

- [#1783](https://github.com/Capsulsaurus/Capsule/issues/1783): MLS commits, messages and GroupInfo are signed with Ed25519 alone.
- [#1513](https://github.com/Capsulsaurus/Capsule/issues/1513): verifier salts.
