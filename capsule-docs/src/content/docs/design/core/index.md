---
title: Core
description: "The stateless Rust every client shares: cryptography, metadata and media"
audit:
  commit: 2345aa14a0b5798633254bd26ec0f8b5a15a20b7
  date: 2026-12-23
  digest: sha256:f89ce21d729318ee81807e938613795fca255a5bd2a453b19a38c09a53611dba
governs:
  - capsule-core/src/lib.rs
  - capsule-core/Cargo.toml
  - capsule-core/src/ambient.rs
  - capsule-core/src/ambient/**
  - capsule-core/src/constants.rs
---

`capsule-core` is the code that every client shares and that decides what is valid: cryptography, metadata and media. It opens no file, socket or database. Two things keep it from being a pure function: it draws randomness from the operating system, and an MLS group it holds changes as it processes commits. Persisting that state is the caller's work.

Every client links it. The server links it without the MLS and media features, and uses its key-free checks, so that client and server cannot disagree about what a valid object is. The browser build links it without MLS, because the MLS provider does not target it.

<!-- map:start -->

## Cryptography

| Page                                          | Owns                                                         |
| --------------------------------------------- | ------------------------------------------------------------ |
| [](/design/cryptography/)                     | Overview                                                     |
| [](/design/cryptography/primitives/)          | Cryptographic primitives; Constructions; Version identifiers |
| [](/design/cryptography/keys/)                | Key hierarchy; Account roots and recovery                    |
| [](/design/cryptography/devices/)             | Device keys; Device directory; Safety codes                  |
| [](/design/cryptography/album-keys/)          | Album keys; Key delivery; Rotation                           |
| [](/design/cryptography/write-authorization/) | Write authorization                                          |
| [](/design/cryptography/encryption/)          | Asset and metadata encryption                                |
| [](/design/cryptography/mls/)                 | MLS membership; Ciphersuite binding                          |
| [](/design/cryptography/comments/)            | Comments                                                     |
| [](/design/cryptography/provenance/)          | Provenance chains; Signed manifests                          |
| [](/design/core/crypto/envelopes/)            | Key envelopes                                                |
| [](/design/core/crypto/payloads/)             | Payload inventory; Plaintext release                         |
| [](/design/core/crypto/signature-coverage/)   | Signature coverage                                           |
| [](/design/mls-resilience/)                   | MLS resilience                                               |

## Metadata

| Page                           | Owns                                            |
| ------------------------------ | ----------------------------------------------- |
| [](/design/metadata/)          | CRDTs; Identifiers; Geolocation; Sidecar schema |
| [](/design/metadata/merge/)    | Merge rules; Register order                     |
| [](/design/metadata/privacy/)  | Export stripping; Coarse location               |
| [](/design/metadata/settings/) | Library settings document                       |

## Media

| Page                                          | Owns                                                  |
| --------------------------------------------- | ----------------------------------------------------- |
| [](/design/thumbnails/)                       | LQIP; Thumbnail and preview formats                   |
| [](/design/core/media/derivative-versions/)   | Derivative generator versions; Re-optimisation policy |
| [](/design/core/media/jxl-archival-research/) | Overview                                              |

## Intelligence & Alerts

| Page                       | Owns                                                                              |
| -------------------------- | --------------------------------------------------------------------------------- |
| [](/design/ai/)            | Engine integration; Pinned model releases; Model identities; Embedding provenance |
| [](/design/notifications/) | Alerts; Delivery; Wake tier                                                       |

<!-- map:end -->
