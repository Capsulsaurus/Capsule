---
title: Cryptography
description: What Capsule's cryptography protects, the security level it aims for, what it is built from, and what nobody has audited
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:ab4be49f6c6fd288177ea7b7fed5094a7bcd5e5b6e386215bc28b163178268a5
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/mod.rs
  - capsule-core/src/crypto/hash.rs
  - capsule-core/src/crypto/rng.rs
  - capsule-core/src/cbor/**
  - deny.toml
---

A photo library is worth protecting for decades, and it is stored on a server its owner may not run. Capsule therefore encrypts and signs on the user's device and treats the server as a store that may lie. These pages say what that buys, how it is built, and where it stops.

## Security Limits

Read these before the design.

- **Capsule has had no independent security audit.** Several libraries below it have not either ([](#what-it-is-built-from)).
- **The local library is not encrypted.** Originals are ordinary files on the user's disk. These pages protect data that leaves the device.
- **Every enrolled device holds the account.** A device stores the master key, so a compromised device is a compromised account, and the past is readable ([](/design/cryptography/keys/#master-key-compromise)).
- **Album membership is not MLS yet.** Every production album runs on an offline, owner-signed ledger. The MLS code is built and tested in the core, but no client creates or joins a group ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)).
- **The sealed blob format is not final.** Blobs carry no header and no key commitment yet ([#1357](https://github.com/Capsulsaurus/Capsule/issues/1357)), so today's stored bytes will not be readable by the first release.
- **The server sees metadata.** It holds owner ids, blob sizes, timing, and signed manifests in plaintext, though no key and no photo.

## Goals

The adversary is a server operator, a network attacker, a removed member or a thief with a device. [](/design/threat-model/) names each one and what it is not defended against. Against them the cryptography aims for five properties.

| Property                    | Against                                           | By                                                                               | Where                                         |
| --------------------------- | ------------------------------------------------- | -------------------------------------------------------------------------------- | --------------------------------------------- |
| Confidentiality of content  | Server, network, storage thief                    | A fresh key per encryption, derived from album keys the server never holds       | [](/design/cryptography/encryption/)          |
| Integrity and authorship    | Server, removed member, a malicious client        | Two hybrid signatures on every write, over the content address                   | [](/design/cryptography/provenance/)          |
| Authorization without trust | A server that surfaces a reader's or forged write | A per-epoch write key whose public half the album attests, checked by the client | [](/design/cryptography/write-authorization/) |
| Detectable history          | A server that drops, replays or reorders          | A hash chain per asset, whose links are signed                                   | [](/design/cryptography/provenance/)          |
| Recovery from one secret    | Loss of every device                              | One master key, escrowed under a secret the user holds                           | [](/design/cryptography/keys/)                |

Availability is not among them. A server can delete or withhold what it stores. Capsule makes that visible through receipts and offers a second copy ([](/design/transfer/durability/)).

### Target Level

The target is **128-bit security against a classical attacker and NIST Category 3 against a quantum one**. Keys and signatures that must hold for decades are hybrid: a classical and a post-quantum algorithm, where breaking one leaves the other. Four things fall short of the target, and are named so that a reviewer does not have to find them.

- **MLS leaf signatures** are Ed25519 alone. A hybrid signature binds each leaf key to its device ([](/design/cryptography/mls/#identity-binding)).
- **Operational signatures** that live for minutes or days (access tokens, federation requests and capabilities) are Ed25519 alone, and so are TLS certificates' classical signatures.
- **Client TLS** offers no post-quantum key exchange: the SDK uses rustls over `ring`, which has none. Recorded traffic is protected only by what is sealed inside it.
- **SHA-256 collision resistance** is 128-bit classically and by NIST's own scale Category 2. Content addresses, key commitments and chain links rest on it.

## The Whole Path

```mermaid title="From a photo to a stored blob and back"
sequenceDiagram
    participant U as User
    participant A as Device A
    participant S as Server
    participant B as Device or member B
    U->>A: photo
    A->>A: album key (AMK) derives a fresh file key
    A->>A: seal chunks, hash the ciphertext
    A->>A: sign the manifest with the device key and the write key
    A->>S: ciphertext, sealed sidecar, signed manifest
    S->>S: check hashes, the device signature and the chain, without a key
    A->>S: album keys, sealed under the master key (escrow)
    B->>S: fetch manifest and ciphertext
    B->>B: verify signatures, epoch and chain
    B->>B: check the address, then open
    U->>B: recovery secret, if every device is lost
    S->>B: escrow
    B->>B: master key, then identity, then album keys
```

Sealing is [](/design/cryptography/encryption/), and what may be done with an opened plaintext is [](/design/core/crypto/payloads/). The signatures are [](/design/cryptography/provenance/) and, object by object, [](/design/core/crypto/signature-coverage/). The keys are [](/design/cryptography/keys/), [](/design/cryptography/devices/) and [](/design/cryptography/album-keys/). What lets B believe A was allowed to write is [](/design/cryptography/write-authorization/), over membership managed by [](/design/cryptography/mls/).

## What It Is Built From

Capsule implements no block cipher, hash, curve or lattice arithmetic. It does compose them, and composition is where this project's own mistakes would be. "Audit" below is what the locked release's own README states, read on 2026-12-01. "None stated" means the README names no audit, not that none exists.

| Primitive                               | Crate (locked)                                                        | Audit, as the crate states it                                                                | Accepted advisory                                                                                        |
| --------------------------------------- | --------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| AES-256-GCM, with `ghash` and `polyval` | `aes-gcm` 0.10.3                                                      | NCC Group, 2020, no significant findings (an earlier release)                                | None                                                                                                     |
| STREAM                                  | `aead` 0.5.2                                                          | None stated                                                                                  | None                                                                                                     |
| SHA-256, SHA-512, SHA-3, SHAKE          | `sha2` 0.11.1, `sha3` 0.11 and 0.12, `shake` 0.1                      | None stated                                                                                  | None                                                                                                     |
| HKDF, HMAC                              | `hkdf` 0.13.0, `hmac` 0.13.0                                          | None stated                                                                                  | None                                                                                                     |
| Argon2id                                | `argon2` 0.6.0                                                        | None stated                                                                                  | None                                                                                                     |
| Ed25519, X25519                         | `ed25519-dalek` 2.2.0, `x25519-dalek` 2.0.1, `curve25519-dalek` 4.2.0 | None stated                                                                                  | RUSTSEC-2026-0620: wrong results in an AVX-512 backend no build enables ([#1417])                        |
| P-256 (ECDSA, ECDH)                     | `p256` 0.13.2                                                         | **Never independently audited**                                                              | RUSTSEC-2026-0387: timing variability in `crypto-bigint` 0.5.5, which this key code runs on ([#881])     |
| ML-DSA-65                               | `ml-dsa` 0.1.1                                                        | **Never independently audited**                                                              | None                                                                                                     |
| ML-KEM-768                              | `ml-kem` 0.3.2                                                        | **Never independently audited**                                                              | None                                                                                                     |
| MLS, with its HPKE and X-Wing           | `openmls` 0.9.2, `openmls_libcrux_crypto` 0.4.0, `hpke-rs` 0.7.0      | None stated. `libcrux-ml-kem` states it is formally verified, `libcrux-kem` pre-verification | RUSTSEC-2026-0329, -0330, -0331: panics in libcrux, in its generator and on short keys or seeds ([#646]) |
| Shamir recovery shares                  | `blahaj` 0.7.0                                                        | None stated                                                                                  | None                                                                                                     |
| Randomness                              | `getrandom` 0.4.2                                                     | None stated                                                                                  | None                                                                                                     |

[#1417]: https://github.com/Capsulsaurus/Capsule/issues/1417
[#881]: https://github.com/Capsulsaurus/Capsule/issues/881
[#646]: https://github.com/Capsulsaurus/Capsule/issues/646

The accepted advisories are listed with their reasons in `deny.toml`; any other fails the build. The P-256 one is the most serious: it concerns the one-time key that software draws when something is encapsulated to a hardware-bound device, and not the arithmetic inside a secure element.

**What Capsule composes itself**, and what a review should read first:

- the X-Wing KEM for device and drop keys, over `ml-kem`, `x25519-dalek` and SHA-3 (MLS uses libcrux's own);
- a P-256 variant of that KEM, which is **not** a published construction;
- the hybrid signature, which is two signatures over the same bytes, both required;
- the key schedule, the blob format, the wraps and the enrollment safety code.

## Invariants

:::rules[What every page here relies on]{complete}

G1. Capsule implements no primitive. A primitive comes from a library in the table above, and a new one adds a row with its audit state.

G2 (planned #1605). Every client seals, signs and verifies with the same core code, and the server's key-free checks use that code too. A second implementation of a check would be a second answer to a question that allows one. The Apple app still hashes provenance records itself.

G3. A type that holds a long-lived secret zeroes it on drop: the master key, album keys and the album keystore, the private halves of identity, device, write-tier and Drop keys, the seeds they are restored from, a backup's keys and a minted recovery secret.

G4. The server stores and never authorizes. Every authorization is checked by a client against the album's own signed state.

G5. A signed or stored structure is one canonical encoding. The canonical encoder is the only one that produces signed bytes.

:::

**Memory hygiene is limited.** Zeroing clears the value a type holds. It does not cover copies made by the compiler, the allocator or a third-party crate, per-file content keys, decrypted content, or a group's serialized state. No memory is locked.

## Validation

- `capsule-core/src/crypto/keys/master/tests.rs::key_holding_types_zero_on_drop` checks the types of :rule[G3].
- `capsule-core/tests/codec_properties.rs::canonical_encoding_is_a_fixed_point` and `canonical_encoding_ignores_map_entry_order` check :rule[G5].
- Known-answer vectors per primitive: [](/design/cryptography/primitives/#validation). No test compares two independent implementations of the whole path.

## Gaps

- [#1357](https://github.com/Capsulsaurus/Capsule/issues/1357): blob header and key commitment.
- [#1359](https://github.com/Capsulsaurus/Capsule/issues/1359): production albums on MLS.
- [#1484](https://github.com/Capsulsaurus/Capsule/issues/1484): the shared hasher has no independent check.
- [#881](https://github.com/Capsulsaurus/Capsule/issues/881), [#1417](https://github.com/Capsulsaurus/Capsule/issues/1417), [#646](https://github.com/Capsulsaurus/Capsule/issues/646): the accepted advisories.
