---
title: The blob format, part by part
description: Why every encrypted blob starts with a 56-byte header, what each field is for, and how a reader decides why a blob will not open.
date: 2026-11-29
authors: justin
tags:
  - engineering
  - encryption
audit: none
# Unpublished: Starlight excludes `draft: true` pages from production builds.
draft: true
---

A blob whose hash is right can still refuse to open. The reader may hold an old key, or the device that
sealed it may have sealed the wrong bytes. The first needs a key and the second needs the uploader. We
decided that a blob has to carry enough to tell the two apart.

<!-- excerpt -->

## What is built

<!-- pre-release-only -->

Capsule is unreleased, so no stored format is frozen. That is why this change was still possible.

The chunked encryption is in the code: key derivation, chunk sizes, nonces, independent chunk decryption
and bounded-memory reads and writes. The 56-byte header, the key commitment and the six-way
classification are designed and not built. Blobs in the code today are the earlier formats, without the
header. The contract page states what is built ([](/design/cryptography/encryption/)).

## The content address comes first

A blob is named by the SHA-256 of its stored bytes, header included
([](/design/cryptography/encryption/#content-address)). A reader that receives the wrong bytes knows it
before it uses a key, and so does a server that has none.

This also limits what the header is for. It does not detect corruption, because the address already does.
:adr[0017]
is explicit that self-description is not needed for that. The header exists for the blob that hashes
correctly and still will not open, and for the holder that has the blob without its manifest: a courier
device, a backup verifier or a share viewer.

## The header, field by field

The layout is fixed at 56 bytes for both originals and metadata
([](/design/cryptography/encryption/#blob-header)).

| Field          | Bytes | Why it exists                                                                        |
| -------------- | ----- | ------------------------------------------------------------------------------------ |
| Magic          | 4     | Says this is a Capsule blob before anything else is interpreted                      |
| Format version | 1     | Fixes the header, the chunk size and what is authenticated, as one unit              |
| Kind           | 1     | Chunked (originals, derivatives) or single-shot (metadata)                           |
| Suite id       | 2     | Names the primitives, so they can change without changing the layout                 |
| Key epoch      | 4     | Names which album key to look for; zero when the key does not come from an album key |
| Nonce          | 12    | Makes each encryption's key and nonces its own                                       |
| Commitment     | 32    | Says whether the key in hand is the right key, before decrypting                     |

The order is also the reading order. A reader checks the magic, the version, then the kind and the suite,
and an unknown value is reported as _unsupported_. It never guesses. An unsupported blob is kept
untouched and the user is asked to upgrade, because a version mismatch may refuse but may not destroy
([](/design/versioning/#system-invariants)).

Format version and suite id are separate on purpose. Changing a primitive is a new suite. Changing the
header or the chunk size is a new format version. One number for both would make every change of
algorithm look like a change of layout.

## Why commit to the key

A failed authentication tag says that the key and the bytes do not agree. It does not say which of them
is wrong. The fetch path therefore has one error today for a stale album key, a bad key delivery and an
uploader that sealed bad bytes, and each of those needs a different response.

The design derives two values from the content key, both salted with the first 24 header bytes: one keys
the cipher and one is the commitment ([](/design/cryptography/encryption/#key-commitment)). A reader
compares the commitment first and does not decrypt on a mismatch. After a match, a failed tag has only
one explanation left. The signed manifest carries a copy of the commitment, so the two can be compared
without a key.

Putting the commitment in the manifest alone would leave a holder without the manifest blind. A header on
metadata only would keep two formats and two read paths.

## Why the header is authenticated everywhere

The whole header is the associated data of every chunk and of the single-shot seal
([](/design/cryptography/encryption/#header-as-aad)). Changing any header byte makes every chunk fail, so
the fields a reader acts on are bound to the bytes they describe. The server, which has no key, can still
compare the header with the signed manifest and refuse a bundle in which they disagree
([](/design/cryptography/encryption/#header-and-manifest-agreement)).

## Why the body is in chunks

An original is encrypted in chunks of 65,520 plaintext bytes, which become 64 KiB with the tag
([](/design/cryptography/encryption/#stream-construction)). Each chunk's nonce is a prefix, a counter and
a last-chunk flag. The counter exposes reordering and removal, and the flag exposes truncation and
extension.

Fixed chunks buy three things:

- **Bounded memory.** A 4 GiB original is sealed and opened a chunk at a time.
  :adr[0012]
  records that the old whole-file buffers were an implementation choice, not a limit of the format.
- **Addressable ranges.** With the header in place, chunk _i_ starts at `56 + i × 65,536`.
- **Re-derivation.** A chunk's ciphertext depends only on its key, its nonce, its position and its own
  plaintext. An upload can resume anywhere by sealing that window again from the file on disk, without
  keeping a second copy of the ciphertext. For that to stay safe the source must not change during the
  upload, so recorded chunk tags are checked before a re-derived byte is sent
  ([](/design/cryptography/encryption/#encryption-workflow)).

The header keeps the third property, because it is a deterministic function of the key and its fields.

Metadata does not need any of this. It is small and always read whole, so it is sealed in one call, with
the same header in front.

## One state, one action

The header pays for itself in the reading rules. A blob that will not open is put in the first state
whose test fails ([](/design/cryptography/encryption/#reading-a-blob)):

1. **Corrupt.** The address differs. Discard it and fetch another copy.
2. **Unsupported.** The version, kind or suite is unknown. Keep it and ask for an upgrade.
3. **Sealed bad at source, structurally.** The header is malformed or disagrees with the manifest.
4. **Key not held.** Fetch the key, or show a placeholder if this member was never entitled to it.
5. **Wrong key.** Get the key again; do not decrypt.
6. **Sealed bad at source.** The key is right and the bytes are not. Fetching again cannot help, so the
   uploader is asked to seal the asset again.

This is the designed contract, and it may change before it is built.

## The cost

A blob grows by 56 bytes, and sealing or opening it costs one more HMAC-SHA512 block. Every content
address changes, which is acceptable only before anything is deployed.

Everything else is **to run**. Once the header is implemented we would measure:

- seal and open throughput with and without it, per blob size, thumbnails in particular, since they
  are the smallest and most numerous blobs;
- the extra request a ranged reader makes when it has no manifest to rebuild the header from;
- the share of stored bytes that is header, on a real library.

No number will be quoted before then (:rule[development/performance#M1]).
