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
- **Every enrolled device holds the account.** A device stores the master key, so a compromised device is a compromised account, and the past is readable ([](/design/cryptography/keys/#master-key-compromise)). Taking the root keys off the devices is proposed (:adr[0050]).
- **An album's MLS group has one member.** A client founds the group of each album it creates and takes the album's keys from it. Adding a person or a second device is built and tested in the core, and no client does it ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)).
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

The target is **128-bit security against a classical attacker and [NIST Category 3](https://csrc.nist.gov/CSRC/media/Projects/Post-Quantum-Cryptography/documents/call-for-proposals-final-dec-2016.pdf#page=16) against a quantum one**. Category 3 means that breaking a scheme costs at least as much as finding an AES-192 key by exhaustive search. Keys and signatures that must hold for decades are hybrid: a classical and a post-quantum algorithm, where breaking one leaves the other. Three things fall short of the target, and are named so that a reviewer does not have to find them.

- **MLS leaf signatures** are Ed25519 alone. A hybrid signature binds each leaf key to its device ([](/design/cryptography/mls/#identity-binding)).
- **TLS certificates** carry classical signatures.
- **SHA-256 collision resistance** is 128-bit classically and by NIST's own scale Category 2. Content addresses, key commitments and chain links rest on it.

## If the Classical Half Falls

Suppose that Ed25519, X25519 and P-256 are all broken tomorrow, by a quantum computer or by a mathematical advance. This is what happens to each link of the chain.

| Link                              | Rests on after that          | Result                                                                                                                                                                                                                                 |
| --------------------------------- | ---------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Sealed photos, metadata, wraps    | AES-256-GCM, HKDF-SHA512     | **Holds.** Nothing asymmetric is involved                                                                                                                                                                                              |
| Escrow under the recovery secret  | Argon2id and 256 random bits | **Holds**                                                                                                                                                                                                                              |
| Content addresses, chain links    | SHA-256                      | **Holds**                                                                                                                                                                                                                              |
| Signatures on photos and devices  | ML-DSA-65 alone              | **Holds**, on a library nobody has audited                                                                                                                                                                                             |
| Keys sent to a device or a drop   | ML-KEM-768 alone             | **Holds**, on a library nobody has audited                                                                                                                                                                                             |
| MLS group secrets                 | ML-KEM-768 alone             | **Holds** for traffic already recorded                                                                                                                                                                                                 |
| MLS membership                    | ML-DSA-65 alone              | **Holds** for who is in a group ([](/design/cryptography/mls/#identity-binding)). A member can still forge a commit of another member ([#1783](https://github.com/Capsulsaurus/Capsule/issues/1783)). No production album uses MLS yet |
| Sessions, federation capabilities | ML-DSA-65 alone              | **Holds**, on a library nobody has audited                                                                                                                                                                                             |
| TLS from the SDK                  | ML-KEM-768 alone             | **Holds** for traffic already recorded, where the operator's proxy takes the hybrid key exchange. **Falls** where it does not, and for a live connection, whose certificates are classical                                             |

One piece of work follows and is not built: hybrid signatures on what MLS signs inside a group ([#1783](https://github.com/Capsulsaurus/Capsule/issues/1783)).

**If the post-quantum half falls instead**, through a flaw in ML-KEM, ML-DSA or their young implementations, the classical half holds every hybrid. That is why both halves stay.

### Attackers Who Find Bugs Faster

Automated analysis, by AI among others, makes flaws in code cheaper to find than flaws in mathematics. A hybrid helps only when its halves fail separately. Here they run in one process and share the same callers, so a memory error or a wrong nonce in Capsule's own composition defeats both. What limits that today is that the composed part is small, safe Rust, and that its hashes, key derivations, blobs and canonical encoding match vectors from a second implementation (:rule[design/threat-model/risks#T1]). What is missing is an audit, and the same comparison for signatures and MLS.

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

Capsule implements no block cipher, hash, curve or lattice arithmetic. It does compose them, and composition is where this project's own mistakes would be. "Audit" below is what the locked release's own README states, read on 2026-12-26 for AES-GCM and STREAM, on 2026-12-23 for the curves and MLS and on 2026-12-01 for the rest. "None stated" means the README names no audit, not that none exists. A primitive links to the document that defines it, a crate to the locked release, and how each is used is [](/design/cryptography/primitives/).

| Primitive                                                                                                                                                                            | Crate (locked)                                                                                                                                                                                                          | Audit, as the crate states it                                                                | Accepted advisory |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- | ----------------- |
| [AES-256-GCM](https://csrc.nist.gov/pubs/sp/800/38/d/final)                                                                                                                          | [`aes-gcm` 0.11.1](https://crates.io/crates/aes-gcm/0.11.1), with `ghash` and `polyval`                                                                                                                                 | NCC Group, 2020, no significant findings (an earlier release)                                | None              |
| [STREAM](https://eprint.iacr.org/2015/189)                                                                                                                                           | [`aead-stream` 0.6.0](https://crates.io/crates/aead-stream/0.6.0)                                                                                                                                                       | None stated                                                                                  | None              |
| [SHA-256, SHA-512](https://csrc.nist.gov/pubs/fips/180-4/upd1/final)                                                                                                                 | [`sha2` 0.11.1](https://crates.io/crates/sha2/0.11.1)                                                                                                                                                                   | None stated                                                                                  | None              |
| [SHA-3, SHAKE](https://csrc.nist.gov/pubs/fips/202/final)                                                                                                                            | [`sha3` 0.12.0](https://crates.io/crates/sha3/0.12.0), [`shake` 0.1.0](https://crates.io/crates/shake/0.1.0)                                                                                                            | None stated                                                                                  | None              |
| [HKDF](https://www.rfc-editor.org/rfc/rfc5869), [HMAC](https://www.rfc-editor.org/rfc/rfc2104)                                                                                       | [`hkdf` 0.13.0](https://crates.io/crates/hkdf/0.13.0), [`hmac` 0.13.0](https://crates.io/crates/hmac/0.13.0)                                                                                                            | None stated                                                                                  | None              |
| [Argon2id](https://www.rfc-editor.org/rfc/rfc9106)                                                                                                                                   | [`argon2` 0.6.0](https://crates.io/crates/argon2/0.6.0)                                                                                                                                                                 | None stated                                                                                  | None              |
| [Ed25519](https://www.rfc-editor.org/rfc/rfc8032), [X25519](https://www.rfc-editor.org/rfc/rfc7748)                                                                                  | [`ed25519-dalek` 3.0.0](https://crates.io/crates/ed25519-dalek/3.0.0), [`x25519-dalek` 3.0.0](https://crates.io/crates/x25519-dalek/3.0.0), [`curve25519-dalek` 5.1.0](https://crates.io/crates/curve25519-dalek/5.1.0) | None stated. `curve25519-dalek` states that what Signal uses is formally verified (4.1.3)    | None              |
| [P-256](https://csrc.nist.gov/pubs/fips/186-5/final) (ECDSA, ECDH)                                                                                                                   | [`p256` 0.14.0](https://crates.io/crates/p256/0.14.0)                                                                                                                                                                   | **Never independently audited**                                                              | None              |
| [ML-DSA-65](https://csrc.nist.gov/pubs/fips/204/final)                                                                                                                               | [`ml-dsa` 0.1.1](https://crates.io/crates/ml-dsa/0.1.1)                                                                                                                                                                 | **Never independently audited**                                                              | None              |
| [ML-KEM-768](https://csrc.nist.gov/pubs/fips/203/final)                                                                                                                              | [`ml-kem` 0.3.2](https://crates.io/crates/ml-kem/0.3.2)                                                                                                                                                                 | **Never independently audited**                                                              | None              |
| [MLS](https://www.rfc-editor.org/rfc/rfc9420), with its [HPKE](https://www.rfc-editor.org/rfc/rfc9180) and [X-Wing](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing-kem/) | [`openmls` 0.10.0](https://crates.io/crates/openmls/0.10.0), [`openmls_libcrux_crypto` 0.5.0](https://crates.io/crates/openmls_libcrux_crypto/0.5.0), [`hpke-rs` 0.8.3](https://crates.io/crates/hpke-rs/0.8.3)         | None stated. `libcrux-ml-kem` states it is formally verified, `libcrux-kem` pre-verification | None              |
| [Shamir recovery shares](https://en.wikipedia.org/wiki/Shamir%27s_secret_sharing)                                                                                                    | [`blahaj` 0.7.0](https://crates.io/crates/blahaj/0.7.0)                                                                                                                                                                 | None stated                                                                                  | None              |
| Randomness, from the operating system                                                                                                                                                | [`getrandom` 0.4.2](https://crates.io/crates/getrandom/0.4.2)                                                                                                                                                           | None stated                                                                                  | None              |

No advisory against these crates is accepted. Those accepted against other crates are listed with their reasons in `deny.toml`, and any other fails the build.

**What Capsule composes itself**, and what a review should read first:

- the X-Wing KEM for device and drop keys, over `ml-kem`, `x25519-dalek` and SHA-3 (MLS uses libcrux's own);
- the MLKEM768-P256 KEM of a device whose secure element holds the classical half, a draft construction like X-Wing, over `ml-kem`, `p256` and SHA-3;
- the hybrid signature, which is two signatures over the same bytes, both required;
- the key schedule, the blob format, the wraps and the enrollment safety code.

## Invariants

:::rules[What every page here relies on]{complete}

G1. Capsule implements no primitive. A primitive comes from a library in the table above, and a new one adds a row with its audit state.

G2 (planned #1746). Every client seals, signs and verifies with the same core code, and the server's key-free checks use that code too. A second implementation of a check would be a second answer to a question that allows one. The Apple app still hashes provenance records itself.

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

- [#1783](https://github.com/Capsulsaurus/Capsule/issues/1783): hybrid signatures on MLS commits, messages and GroupInfo.
- [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): album members over MLS.
