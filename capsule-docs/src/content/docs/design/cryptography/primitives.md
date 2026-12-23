---
title: Cryptographic Primitives
description: Every primitive Capsule uses, with its standard, its parameters, its limits and the suite identifier that names the set
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8dd6e35e17872e4e7eb40ee8c65d4a94314cc570dc8232f5ca9705af10a9f074
  basis: sha256:8811c79a39ec68276f8cb106a1aa5ad01418548bb7d14a4232ba92d53a145de0
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/primitives.rs
  - capsule-core/src/crypto/primitives/**
  - capsule-core/src/crypto/kdf.rs
  - capsule-core/src/crypto/kdf/**
  - capsule-core/src/crypto/pwkdf.rs
  - capsule-core/src/crypto/pwkdf/**
  - capsule-core/src/crypto/keys/hybrid_sig.rs
  - capsule-core/src/crypto/keys/kem.rs
  - capsule-core/src/crypto/keys/kem_p256.rs
---

A photo sealed today may be opened in twenty years, by software that has since replaced half of these algorithms. The set of primitives must therefore be small, named on every stored object, and replaceable without touching what is already stored. This page is the only one that chooses a primitive. The level they aim for and the audit state of each library are [](/design/cryptography/).

## Threat

Three failures are in view. An algorithm is broken later: hybrids and a suite identifier answer it. An attacker makes a reader use a weaker set than the writer meant: the identifier is authenticated. A correct algorithm is used wrongly, through a repeated nonce or one key for two purposes: the key schedule answers it, and the bounds below say how far.

## Primitives Inventory

| Primitive                                  | Choice                                                              | Standard                                            | Used for                                      |
| ------------------------------------------ | ------------------------------------------------------------------- | --------------------------------------------------- | --------------------------------------------- |
| [](#cryptographic-hash)                    | SHA-256                                                             | FIPS 180-4                                          | Content addresses, chain links                |
| [](#key-derivation)                        | HKDF-SHA512                                                         | RFC 5869                                            | Every derived key                             |
| [](#password-based-kdf)                    | Argon2id                                                            | RFC 9106                                            | Secrets a person types                        |
| [](#bulk-aead)                             | AES-256-GCM, with STREAM for files                                  | SP 800-38D                                          | All user data, and key wraps                  |
| [](#mls-control-aead)                      | ChaCha20-Poly1305                                                   | RFC 8439                                            | MLS messages                                  |
| [](#signature-scheme)                      | Ed25519 or ECDSA P-256, **and** ML-DSA-65                           | RFC 8032, FIPS 186-5, FIPS 204                      | Identity, devices, manifests, write authority |
| [](#kem)                                   | X25519 or P-256, **and** ML-KEM-768                                 | RFC 7748, FIPS 203, `draft-connolly-cfrg-xwing-kem` | Device and Drop keys; MLS                     |
| [](#mls-ciphersuite)                       | `MLS_256_XWING_CHACHA20POLY1305_SHA256_Ed25519`, codepoint `0x004D` | RFC 9420                                            | Group key agreement                           |
| [](#randomness)                            | The operating system's generator                                    |                                                     | Keys, salts, nonces                           |
| [](/design/networking/#transport-security) | TLS 1.3                                                             | RFC 8446                                            | Transport                                     |

## Versioning Identifiers

`crypto_suite_id` names one complete set of primitives. Suite `0x0001` is the inventory above. Other version numbers, with their owners, are in [](/design/foundations/version-registry/).

::source{file="capsule-core/src/crypto/primitives.rs" symbol="SuiteId"}

:::rules[Suites]{complete}

S1. A reader refuses a suite id it does not implement, before any other use of the object.

S2. Retiring a primitive adds a new suite id and never edits an existing one. Old suites stay verifiable and decryptable.

S3. Every manifest signature covers `crypto_suite_id` and `protocol_version`. Changing either breaks the signature.

S4 (planned #1357). A blob's suite id is authenticated as associated data, so it cannot be swapped where no manifest is at hand. Today a sealed sidecar carries its suite id unauthenticated, and a STREAM blob carries none.

:::

Suite ids are Capsule's own and unrelated to MLS ciphersuite codepoints.

## Per-Primitive Choices

### Cryptographic Hash

SHA-256 is used throughout, because every target has hardware for it and a content address must mean the same thing to every reader. MLS uses SHA-256 internally, which is independent of this use.

:::rules[Hash]{complete}

H1. A content address is SHA-256. It is the value the signed manifest commits to and an upload is checked against.

:::

### Key Derivation

HKDF-SHA512 keeps a 256-bit margin against Grover's search. The danger in a key schedule is not the function but two derivations meeting: the same key for two purposes, or for two objects. A label separates purposes and a salt separates objects.

:::rules[Derivation]{complete}

D1. Every derivation names its purpose in an `info` label that ends in a version. A label is used for one purpose.

D2. A derivation that keys an AEAD has a salt unique to what it seals: the object's id, and for a key derived from an AMK also the fresh nonce of that seal. Master-key and share-record keys salt only the id and seal under a random nonce (:rule[design/core/crypto/envelopes#R2]).

D3. The master key never keys an AEAD directly. Each kind of secret it seals has its own subkey. The kind and the id of the owner, device, album or link are also the associated data, so a seal opens only as its own kind and for its own id.

D4 (planned #1535). Every label in use is in one registry that a test checks for duplicates. Labels outside the list below are declared beside their use, and the present test compares five.

:::

The seal of :rule[D3] is:

```text
aad      = label || id(16)
seal_key = HKDF-SHA512(ikm = master_key, salt = id, info = label, L = 32)
sealed   = nonce(12) || AES-256-GCM(seal_key, nonce, aad, plaintext)
```

Every label and what it derives:

::source{file="capsule-core/src/crypto/primitives.rs" symbol="info"}

Two labels derive something that is not a key: `default-album-id/v1` an identifier, and `capsule-recovery-verify/v1` a tag that is compared locally. Both use an empty salt, since there is one per master key. `capsule/software-signer/ed25519/v1` derives a software device's signing key per alias. Specified and not yet in code: `blob-aead/v1` and `blob-commit/v1` ([](/design/cryptography/encryption/#key-commitment)) and `recovery-anchor/v1` ([](/design/cryptography/keys/#identity-rotation)). The label prefix `owner-group/`, the MLS exporter prefix `capsule ogk` and the seal purpose `ogk` are reserved ([](/design/cryptography/keys/#owner-group-keys-ogks)).

### Password-based KDF

Argon2id is used only where a person types the secret: the recovery secret, a library passphrase, and share-link and drop passphrases. The device that unwraps does not choose the cost. A server serves the wrapped secret, and a link's issuer wrote it, so a hostile cost is an attack on memory and time and must be refused before it is paid.

The floor is not the defence against guessing. That is fixed by the cost the honest writer used: lowering the declared cost of an existing wrap only yields a wrong key. It keeps writers consistent.

| Parameter       | Floor   | Ceiling |
| --------------- | ------- | ------- |
| Memory `m`      | 128 MiB | 1 GiB   |
| Iterations `t`  | 3       | 8       |
| Parallelism `p` | 1       | 4       |

::source{file="capsule-core/src/crypto/primitives.rs" symbol="DeviceTier"}

The low tier uses 128 MiB and 3 passes, the normal tier 256 MiB and 3, the desktop tier 512 MiB and 4, all with one lane.

:::rules[Password wraps]{complete}

P1. A wrap draws a 32-byte random salt and carries its parameters, so any device can open it.

P2. A writer takes its cost from the device tier at wrap time.

P3 (planned #1478). Wrap refuses parameters outside the bounds above.

P4 (planned #1478). Unwrap checks the declared parameters against the bounds before running Argon2id. Out of bounds is its own error, never "wrong passphrase".

P5 (planned #1513). A passphrase verifier also uses a 32-byte salt. Upload links draw 16 bytes today.

P6. A writer never emits parameters that an older reader in the supported window would refuse. Raising a ceiling is a change to the table above.

:::

### Bulk AEAD

AES-256-GCM is accelerated on every target. It has two well-known weaknesses. A repeated nonce under one key breaks it, so the key schedule gives every seal its own key ([](/design/cryptography/encryption/#asset-key-derivation)). It does not commit to its key, so one ciphertext can be made to open under two keys, which is what the blob commitment is for.

**Limits.** A STREAM file key seals one file, at most 2^32 chunks. What bounds the number of seals is the fresh value folded into each key. Two encryptions of one file id under one album key collide completely, key and nonce, if they draw the same 7-byte prefix. After _n_ such draws the chance is about n²/2^57: 2^-37 for 1,000 rewrites of one asset in one epoch. A metadata blob or a master-key seal draws 12 bytes, so its chance is about n²/2^97.

:::rules[Bulk AEAD]{complete}

A1. AES-256-GCM seals user data only with a key derived for that one seal, or with a random key that seals one plaintext.

A2 (planned #1510). The number of seals one key and scope may make is stated, and a writer that reaches it moves to a new epoch or a new id.

A3 (planned #1509). Only tests can choose a nonce. The entry points that take one are public today.

A4 (planned #1357). Every blob carries an HKDF commitment to its key, and AES runs under a subkey of the content key ([](/design/cryptography/encryption/#key-commitment)).

:::

### MLS Control AEAD

ChaCha20-Poly1305 comes with the [](#mls-ciphersuite). It protects MLS messages only and never user data.

### Signature Scheme

What decides the scheme is how long a signature must hold, not who makes it.

:::rules[Signatures]{complete}

G1. A long-lived signature is hybrid, and both halves must verify over the same bytes. These are the user identity key, device keys, write-tier and admin-tier keys, sidecars and album documents, backup manifests, custody receipts and storage attestations.

G2. A signature that lives for minutes or days is Ed25519 alone: access tokens, and server-to-server requests and capabilities ([](/design/federation/#federation-capabilities)).

G3. A key accepts only a signature whose classical half is the algorithm the key declares.

G4. A hybrid public key is `classical || ml_dsa_65`. The last 1,952 bytes are ML-DSA-65, and the rest is Ed25519 if it has 32 bytes and P-256 in compressed SEC1 form if it has 33. No other length decodes. A third classical algorithm needs a new `crypto_suite_id` with an explicit tag, never a third length.

G5 (planned #1589). A P-256 half verifies only in its low-S form, and every signer converts the element's output to it before it leaves Capsule's code. Without this rule anyone could turn one valid signature into a second, and a record whose hash covers its signatures would get two identities.

G6 (planned #1507). Every signed object states its kind and version in what is signed, so no signature can be read as another object's. Today a few objects carry a context prefix, and most are distinguished only by their fields.

:::

Details a reviewer will ask for. ML-DSA-65 is the deterministic variant with an empty context. Ed25519 verification is the standard one, not the strict one that also refuses small-order keys. A P-256 half is DER-encoded ECDSA over SHA-256. **Today both low-S and high-S forms are accepted**, so a P-256 signature is not unique until :rule[G5] is built: anyone can turn one into a second that also verifies. The one place that hashes signature bytes is discussed in [](/design/cryptography/provenance/#what-an-attacker-with-all-current-keys-still-cannot-do).

The MLS leaf key is Ed25519 because the ciphersuite fixes it ([](/design/cryptography/mls/#identity-binding)).

### KEM

The device encryption key and the Drop Key are X-Wing: X25519 and ML-KEM-768 joined by SHA3-256. A device whose secure element holds the classical half uses P-256 in place of X25519. Elements offer P-256 and not X25519, and that variant is Capsule's own:

```text
shared = SHA3-256(ss_mlkem || ss_p256 || ct_p256 || pk_p256 || "Capsule-P256-hybrid-KEM-v1")
```

:::rules[KEM]{complete}

E1. The two compositions have different public key and ciphertext lengths, and the length selects one. A key of any other length is refused.

:::

### MLS Ciphersuite

The suite is X-Wing from `draft-mahy-mls-xwing`, which OpenMLS ships through libcrux. Capsule turns on the cargo feature named `draft-ietf-mls-pq-ciphersuites` on OpenMLS's component crates, because that is the feature that contains this suite. It does not use that draft's other suites. Moving to a ratified suite is [](/design/cryptography/mls/#ciphersuite-binding).

:::rules[MLS suite]{complete}

M1. Every group runs `0x004D`, and every leaf advertises that suite and no other. A test pins the codepoint, so an upgrade of OpenMLS cannot change it silently.

:::

### Randomness

:::rules[Randomness]{complete}

R1. Keys, salts and nonces that Capsule draws come from the operating system's generator. A draw that fails stops the process. The one exception is MLS, whose provider draws from libcrux's HMAC-DRBG, seeded from that generator.

:::

## Validation

- Hash: `capsule-core/src/crypto/hash/tests.rs::kat_abc`, `kat_empty` and `kat_million_a`.
- HKDF wiring: `kdf/tests.rs::golden_vector_pins_the_wiring`.
- STREAM, against an independent AES-GCM: `encryption/stream/tests.rs::known_answer_vectors`.
- X-Wing, against the draft's first vector: `keys/kem/tests.rs::xwing_known_answer_vector`. The P-256 variant has no independent vector.
- Hybrid signatures: `keys/hybrid_sig/tests.rs::corrupting_only_the_ed25519_half_is_rejected` and `corrupting_only_the_mldsa_half_is_rejected`.
- Suites: `primitives/tests.rs::suite_id_round_trip_dispatches_to_exactly_one_row` and `unknown_suite_ids_fail_closed`.
- Seals: `keys/master/tests.rs::a_seal_opens_only_for_its_own_purpose_and_context`.
- MLS suite: `authority/openmls_authority/tests.rs::ciphersuite_is_pinned_xwing_0x004d`.

Not tested: the Argon2id bounds (unbuilt), and the compiled-in ML-DSA against published vectors.

## Gaps

- [#1478](https://github.com/Capsulsaurus/Capsule/issues/1478): the Argon2id bounds are not enforced.
- [#1513](https://github.com/Capsulsaurus/Capsule/issues/1513): verifier salts.
- [#1507](https://github.com/Capsulsaurus/Capsule/issues/1507): signature contexts.
- [#1509](https://github.com/Capsulsaurus/Capsule/issues/1509), [#1510](https://github.com/Capsulsaurus/Capsule/issues/1510): explicit nonces and seal bounds.
- [#1357](https://github.com/Capsulsaurus/Capsule/issues/1357): authenticated suite id and key commitment.
