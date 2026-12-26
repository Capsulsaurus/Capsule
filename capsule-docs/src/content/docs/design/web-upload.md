---
title: Web Upload
description: Guest drops through a browser — upload links, the sealed drop, the inbox and adoption into the library
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:36b22244fe7a0b90134f76bf2bc8ce0a1edf4d2f372addd11124a0693c6df0a6
  basis: sha256:9379841c3d358f61f381cc8ecdc8e4bcea11bd8e649104ec660995294522b710
governs:
  - capsule-core/src/drop
  - capsule-server/src/drop
  - capsule-server/src/routes/drop.rs
  - capsule-library/src/lifecycle/drops.rs
  - capsule-sdk/src/drop_links.rs
  - capsule-sdk/src/drop_inbox.rs
  - capsule-sdk/src/drop_guest.rs
  - capsule-cli/src/drop_links.rs
  - capsule-cli/src/drop_inbox.rs
  - capsule-web/src/lib/drop-seal.ts
  - capsule-web/src/lib/drop-upload.ts
  - capsule-web/src/lib/drop-fragment.ts
---

A guest without an account wants to give a user photos through a browser. The guest holds no album key, belongs to no group and cannot sign, so nothing the guest sends may become part of the library by itself. The guest seals files to a key in the link, they wait in the user's inbox, and they become assets only when the user **adopts** them on a trusted client.

## Threat

The server must not read what guests send. A guest must not read the library or write into it. A leaked link must cost no more than some space. The files themselves are hostile input.

**The bound on the first of these:** the guest's browser runs code the server serves, and that code sees the plaintext. Server-blindness holds against a server that serves honest code, exactly as for share links ([](/design/share-links/)).

The command line has the whole feature. `capsule drop link` issues, lists and revokes links, `capsule drop list`, `adopt` and `reject` deal with what arrived, and `capsule drop send` is the guest's side without a browser. The apps have none of it yet.

## Two Confidentiality Properties

A drop is **server-blind**: the server stores ciphertext and a key encapsulated to a public key that reaches the guest in the fragment of the link. Browsers do not transmit the fragment, so the server cannot substitute a key it controls. A drop is **contribute-only**: the guest holds only the public half of the drop key. It cannot read the library, other guests' drops or its own drop after sending it.

```mermaid title="Life of a drop"
flowchart LR
    P[Provision link] --> G[Guest seals in the browser]
    G --> U[Upload under the link]
    U --> I[Inbox]
    I -->|owner discards| X[Gone]
    I -->|claim| A[Adopting]
    A -->|asset written| L[Library]
    A -->|refused| I
```

The link a person opens is `https://server.tld/u/{opaque_id}#{drop_pubkey}`, served by the web client. When the link has a passphrase, the fragment also carries the salt and the Argon2id cost. The web client calls the API under `/d/{opaque_id}`.

In v1 a guest sends originals. Guest-made derivatives or metadata, reading back, and adoption by anyone but the link's owner are out of scope.

## Security Contract

:::rules[The link]{complete}

C1. The opaque id follows the rule for share links (:rule[design/share-links#S1]), and the drop key's public half travels only in the fragment.

C2. An unknown, expired, revoked or spent link and an unknown session are one `404`, never `410`. A cumulative cap reached on a live link is a distinct refusal, because that guest holds a real link and needs a new one. Liveness is decided before the passphrase, so a dead link never asks for one.

C3. Caps on expiry, total bytes, file count, file size and single use are enforced when a drop session is created, and decided and reserved in one store operation, so two guests cannot both take the last slot. A drop that is refused, fails or expires gives back what it reserved, also when the server was down as it expired.

C4. Quota is charged to the link's owner when the session is created ([](/design/quota/)).

C5. Session creation is charged per source and then per link before the link is resolved, and a failing limiter refuses ([](/design/rate-limits/)).

C6. Only the server that issued an upload link serves it, for the reason a share link has (:rule[design/share-links#S9]). Any other server answers the `404` of an unknown link.

C7. A suspended account provisions no link and adopts no drop.

:::

:::rules[The boundary]{complete}

B1. A drop lives only in its owner's inbox and is served only to that account, through a route of its own: the route that serves library blobs answers `404` for it. It is on no sync feed, carries no manifest and never reaches `verify_asset`. Library state is reachable only through adoption.

B2. A descriptor has no signature, album or provenance, and an attempt to name an album is refused. It is untrusted until a trusted client has decapsulated the key and checked every chunk.

B3. A drop's bytes are external-origin input. Until a platform has the sandboxed decoder ([](/design/clients/#sandboxed-decoder)), they are decoded only by the memory-safe default codecs, at adoption, and never by a platform decoder. A drop is reviewed from its descriptor and its name. One the codecs cannot decode, or whose format needs a platform decoder, is adopted without derivatives.

:::

::source{file="capsule-core/src/drop/mod.rs" symbol="DropDescriptor"}

A passphrase on a link gates writing and not confidentiality. The record stores an Argon2id verifier, and whoever holds the verifier can pass the gate. That is acceptable because the server already decides every write.

:::rules[Passphrase]{complete}

W1. The proof is checked in constant time before any cap is reserved, so wrong guesses cannot use up a link.

W2. The guest never sends the derived value. It sends an HMAC-SHA-256 keyed by it over a domain-separated message holding the opaque id, the guest's time and a fresh 16-byte nonce. The server refuses a time more than 5 minutes from its clock and a nonce seen within 10 minutes, and spends the nonce only once the proof verifies.

W3. A missing or wrong proof is a distinct refusal and not the `404`, because the caller already holds the id. A proof presented to a link without a passphrase is ignored.

W4. One vector, consumed by the browser and the server, pins the proof's encoding.

W5. The refusal of a proof carries the server's time. A guest whose clock is wrong proves once more by that time, and is not told that a correct passphrase is wrong.

:::

## Drop and Adoption Lifecycle

### 1. Provision (native client)

The client mints a drop key and seals its private half for the account ([](/design/cryptography/keys/#keys-kept-on-the-server)). It registers the opaque id, the caps, the suite, the optional verifier and the sealed private half. Drops arrive for as long as the link lives, so whichever device reviews them must be able to open them, and not only the one that made the link.

:::rules[Provision]{complete}

P1. The server never receives the drop key's public half from the owner, nor the passphrase's salt.

P2. The server keeps the sealed private half with the link and returns it only to the owner's own signed-in sessions, in the list of the owner's links. No guest, member or other server is ever given it.

P3. A client opens a returned key only as the key of the link it asked about. One the server swapped for another link's does not open.

:::

### 2. Seal and upload (web client)

For each file the browser draws a random 32-byte key, encrypts under the ordinary STREAM construction ([](/design/cryptography/encryption/#stream-construction)), and encapsulates the key to the drop key. The file's name is sealed beside the key, because a name often says what is in the picture. The browser uploads the ciphertext with the unsigned descriptor.

The guest signs nothing, so nothing proves who sent a drop. What can be proved is that its parts belong together. The key that opens it is derived from the link and from every field of the descriptor. A server that changes one, or files the drop under another link, leaves a drop that does not open.

:::rules[Seal]{complete}

U1. The sealed bytes a browser produces equal those the Rust implementation produces for the same inputs.

U2. The ciphertext carries a blob header whose epoch is 0, because the key is not derived from an album key.

U4. The wrap key is `HKDF-SHA512` of the encapsulated secret, salted with the SHA-256 of the canonical CBOR of the opaque id, the suite, the media type, the plaintext and chunk sizes, the nonce prefix and the ciphertext hash. The server keeps and returns every one of these fields, so the owner needs nothing else to open a drop.

U5. The file's name reaches only the owner. The sealed field has one length whatever the name, and a name of more than 255 bytes is cut, its extension kept.

U3. Transfer follows the chunk, finalization and lifetime rules of [](/design/transfer/upload/) under the link. A session is reachable only through its own link.

:::

### 3. Stage (server)

:::rules[Stage]{complete}

G1. The server checks the session against the link and the drop invariants ([](/design/threat-model/validation/)), and that the declared size is what the declared plaintext encrypts to. At the end it hashes the ciphertext again and refuses bytes that are not the declared ones.

G2. A finished drop is filed exactly once. Its descriptor moves to the inbox in one store operation, and a claimed deposit reaches a final state whatever happens to the request or the process.

G3. A complete drop nobody claimed, because the process died, is filed on the next boot or when the guest resends a chunk.

G4. A deposit that fails before it is filed gives the link its reservation back.

G5. The guest reads the outcome through a probe that answers one `404` for everything but the link's own drop.

G6. An inbox row is a reference source for the garbage collector.

:::

### 4. Review and adopt-in-place (native client, provisioning user)

The owner's client decapsulates the key and shows the owner the file's name, its stated type and its size. On approval it signs values a guest chose, among them the hash and the nonce prefix, so it has to establish them first. The argument is canonical form: if encrypting the decrypted plaintext again gives exactly the staged bytes, the guest chose nothing but the plaintext and the key.

:::rules[Adoption]{complete}

A1. Before signing anything, the client decrypts every chunk, encrypts the plaintext again with the descriptor's key and nonce prefix, and requires byte-identical ciphertext, the stated size and the suite's chunk size. Any mismatch refuses the drop, which stays in the inbox.

A2. That check runs in one streaming pass with bounded memory. The pass also stages the plaintext, which is removed if anything fails before the asset is registered. Only a still the client can decode is then held whole, as an import holds one.

A3. The adopter is the author and the signer of the create manifest and of the sidecar. The guest is never a signer.

A4. The key is wrapped under the destination album's key and carried in the manifest with `key_mode` wrapped. Both fields are under the device and the write signature, so a forged one fails `verify_asset`.

A5. The server runs the create checks again and requires the blob to be a drop in the caller's own inbox and the asset id to be the signed file id. An adoption for another account, onto another owner's asset, or onto an asset with another original is refused and keeps the drop.

A6. Adoption is claim, write the asset, settle. A crash leaves the row in the inbox marked as adopting, never lost and never duplicated. A retry returns the same receipt. A client that was cut short after its library made the asset finishes with that asset and makes no second one.

A7. Afterwards the asset is ordinary. Only this create sets the wrapped mode.

A8. A waiting drop opens for its owner alone. Once adopted into an album, it opens for every member of that album.

:::

### 5. Discard

Only the owner discards a drop. The row goes, the blob becomes an orphan, and the space is freed. No provenance is involved.

## Why Adopt-in-Place

Adoption rewraps a 32-byte key and keeps the one copy of the ciphertext, instead of downloading, decrypting and uploading it again. The single divergence is that the file key is carried wrapped and not derived. It affects how the key is recovered and nothing about authorization, provenance or encryption.

## Failure handling

| Failure                            | Bound                                                                |
| ---------------------------------- | -------------------------------------------------------------------- |
| Leaked link                        | Caps, quota, budgets and revocation; it never reaches the library    |
| Guest-chosen encryption parameters | Refused unless the drop is the canonical encryption of its plaintext |
| Weak key chosen by a guest         | Compromises that asset only                                          |
| A server alters a descriptor       | The drop does not open and is refused at review                      |
| Captured passphrase proof          | It is worth one session, and that one is already spent               |
| Lost link URL                      | The link is revoked and another issued; the server cannot restore it |
| Full disk under a guest's chunk    | A distinct refusal, and a retry lands                                |
| A sender loses the network         | Retried as bulk transfer from the offset the server holds            |
| The server or a proxy asks to wait | Waited out, 5 minutes at most; the command line says so past 30 s    |
| No answer says the drop is filed   | The sender is told it is unconfirmed, never that it arrived          |
| Stage lost acknowledged bytes      | The session fails and the link gets its reservation back             |

## Validation

Core and library: `drop/tests.rs::drop_descriptor_carries_no_authorization_fields`, `drop/tests.rs::opaque_id_entropy`, `drop/tests.rs::a_descriptor_changed_in_any_field_does_not_open`, `drop/tests.rs::adoption_rewrap_verifies_and_decrypts`, `drops/tests.rs::a_non_canonical_drop_is_refused_and_stays_in_the_inbox`, `drops/tests.rs::adoption_holds_a_chunk_not_the_drop`, `drops/tests.rs::a_failed_adoption_leaves_no_plaintext`, `drops/tests.rs::a_later_session_adopts_through_a_link_it_restored` and `drops/tests.rs::a_tampered_wrapped_file_key_is_a_verify_reject`. Server: `drops.rs::an_unknown_expired_revoked_or_spent_link_is_one_answer`, `drops.rs::a_provision_that_carries_the_drop_key_is_refused`, `drops.rs::a_links_caps_are_spent_once_per_drop_and_refunded_when_one_is_refused`, `drops.rs::a_wrong_proof_is_refused_and_spends_no_cap`, `drops.rs::a_captured_proof_opens_no_second_session`, `drops.rs::a_links_sealed_key_is_served_to_its_owner_only`, `drops.rs::a_session_cannot_be_appended_to_through_another_account_s_link`, `drops.rs::a_full_drop_whose_process_died_before_its_claim_is_deposited_at_boot`, `drops.rs::an_adoption_that_is_refused_returns_the_drop_to_the_inbox`, `drops.rs::a_retried_adoption_returns_the_same_receipt` and `drops.rs::an_adoption_attributed_to_another_account_is_refused_and_keeps_the_drop`. `capsule-web/src/lib/drop-seal.test.ts` compares the browser's seal with the Rust one byte for byte.

The sender in `capsule-sdk`: `drop_guest/tests.rs::a_chunk_is_given_up_after_the_classs_retries`, `drop_guest/tests.rs::a_chunk_waits_as_long_as_the_server_asks`, `drop_guest/tests.rs::a_chunk_waits_as_long_as_an_undeclared_answer_asks`, `drop_guest/tests.rs::a_wait_over_thirty_seconds_is_announced_with_its_reason`, `drop_guest/tests.rs::opening_waits_a_moment_and_never_long` and `drop_guest/tests.rs::a_drop_nobody_confirms_is_unconfirmed`. The owner's client: `capsule-cli/tests/with_server/drops.rs::an_adoption_cut_short_at_any_step_ends_as_one_asset` cuts an adoption at each request, and `capsule-cli/tests/with_server/drops.rs::no_log_has_the_secret_of_a_link` reads the logs of both sides at the lowest level.

The passphrase proof is pinned by `capsule-core/tests/vectors/drop-proof.json`, computed outside the project's own code. The browser must produce it (`drop-seal.test.ts`) and the server must admit it (`drops.rs::the_pinned_proof_the_browser_makes_is_admitted`). `drop-upload.test.ts` covers a browser whose clock is wrong.

`capsule-e2e/tests/case_13_web_drop_adopt.rs` provisions a protected link, deposits through it and adopts from the inbox's answer alone. Its last step publishes the adopted asset and finds it on the feed. `capsule-cli/tests/with_server/drops.rs::files_sent_through_a_link_are_listed_adopted_and_rejected` does the same with the real binary, and `drops.rs::a_waiting_drops_bytes_are_served_to_its_owner_only` holds the route to the owner.

## Gaps

No app reviews or adopts a drop. An adopted asset does not say that a guest sent it ([#1834](https://github.com/Capsulsaurus/Capsule/issues/1834)).
