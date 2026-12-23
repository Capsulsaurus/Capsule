---
title: Federation
description: How one Capsule server lets another read an album — trust, capabilities and signed requests
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:5bbf484acda6ca2dced9d4ae05a64248f38a3a0dc350904b1677b2ff0e843d34
  basis: sha256:8530bf48e9f4738afe427105ac4333ea5a4363d8be277111b51d78eb8031d229
governs:
  - capsule-server/src/federation/mod.rs
  - capsule-server/src/federation/capability.rs
  - capsule-server/src/federation/scheme.rs
  - capsule-server/src/federation/store.rs
  - capsule-server/src/federation/peers.rs
  - capsule-server/src/federation/subscriptions.rs
  - capsule-server/src/discovery/revocation.rs
  - capsule-core/src/crypto/attestation_keys.rs
  - capsule-server/src/attestation/rotation.rs
  - capsule-library/src/library/key_pins.rs
  - capsule-cli/src/server_keys.rs
  - capsule-server/src/routes/federation.rs
  - capsule-sdk/src/federation.rs
---

Two people whose accounts live on different servers want to share an album. Federation lets the receiving person's server read that album from its home server. It is server to server only. Syncing one's own devices over a local network is [](/design/peering/).

The federation protocol is meant to be adoptable by other photo and asset collection software, so a server that is not Capsule can share an album with one that is. Within this section each rule block is one of two kinds. A **protocol** block is wire behaviour any implementer must follow. A **Capsule policy** block is a choice Capsule makes on top, such as a budget, a schedule or how a key is trusted, and another implementation may choose differently. This page holds trust, capabilities and signatures, [](/design/federation/pull/) the receiving server's pull, and [](/design/federation/albums/) aggregated albums.

## Status

Federation is off by default and not part of v1's supported surface. The serving side, the pull worker and subscriptions are built. A deployment that does not enable it answers every federation operation as not configured, honours no capability and publishes no federation address. Refusing to start without an address when it is enabled is part of the same switch. No client can yet create the shared album, so the paths here run only in tests.

## Threat

A remote server is hostile until proven otherwise. It may be outdated, buggy, compromised or malicious, and servers may collude. Capsule trusts what it can verify with cryptography and treats every other claim of a peer as unverified input. A capability is a **transport control**: it decides who may fetch bytes. Confidentiality is membership of the album's group, which no server controls.

Limits that stay or apply today:

- **One key does everything.** The token key signs sessions, capabilities, request signatures and reports. Domain separation keeps the kinds apart, but rotating the key signs every user out, invalidates every capability this server issued and makes every peer refuse it until its operator pins the new key. The operator has no second key to rotate (:rule[design/sessions#T4]).
- A client trusts the first attestation key it sees of its own server (:rule[K3]). Whoever answers for the server at that moment is believed.
- A receiving server cannot check who wrote an entry, because a capability does not reach the writer's device directory. The receiving client checks it.
- A scope hides bytes and not identifiers. A peer with derivatives only still learns that an original exists, its address and its size, because the manifest it must verify names them.
- A request signature does not cover the query string. Changing it needs a position inside the TLS session, and what a query can ask for is bounded by the capability and by a MAC on the cursor.

## Design

Federation adds no data protocol. A peer reads the two things a client reads, an album's sync feed and a blob by its address, and presents a capability where a client presents a session. What is new is the capability, a signature that binds it to one peer, and limits per peer.

```mermaid title="Sharing with a person on another server"
sequenceDiagram
    participant O as Owner's client
    participant H as Home server
    participant M as Member's client
    participant P as Member's server
    O->>H: publish roster with the member
    O->>H: mint capability for (album, peer, member)
    H-->>O: token
    O->>M: invite with the token and the group welcome
    M->>P: subscribe(token)
    P->>P: verify under the key the operator pinned, check it names P
    loop every interval
        P->>H: sync page, signed request
        H->>H: capability, signature, nonce, roster, budgets
        H-->>P: entries and blobs
        P->>P: validate everything, then write
    end
    M->>P: read what was pulled
    M->>M: verify_asset with the group's keys
```

## Pull-Only Federation

:::rules[Protocol — Pull only]{complete}

P1. Peers pull and never push into another server's database. A server fetches on its own schedule, runs everything through its own validation and writes only what passes ([](/design/federation/pull/)).

P2. The one thing a peer may push is a hint that an album has news. It carries no data and never reaches validation.

P3. The receiver recomputes every blob's hash on arrival, so a peer cannot lie about what an address contains. State is reconciled from hashes and signatures. A peer's order and a manifest's time are never trusted.

:::

## Album Ownership (v1: Single Home Server)

:::rules[Protocol — Home server]{complete}

H1. Each album has exactly one home server, the authoritative origin for every blob in it. Other servers hold caches.

H2. Only the home server serves an asset's current manifest. Albums with writers on several servers are out of scope, and aggregated albums stand in for them ([](/design/federation/albums/)).

:::

## Federation Capabilities

A capability is a signed, expiring and revocable token for one album and one peer. The word never means a share link or an upload link.

:::rules[Protocol — Capability token]{complete}

C1. The token is a JWT under the issuing server's operational key, with the fixed header `{"alg":"hybrid-ed25519-mldsa65","typ":"JWT"}` and a signature that is the Ed25519 half followed by the ML-DSA-65 half. A verifier refuses any other header. `iss` is the issuer, `sub` the peer, `aud` the album, `jti` a UUIDv7 and the key of revocation, and `min_protocol_version` the album's pinned date. Times are RFC 3339 strings in whole seconds. Every peer parses this form.

C2. A verifier matches `aud` against the album being read and never against itself.

C3. The lifetime is at most 24 hours. A wider window is refused even under a valid signature, because it would break the bound on the revocation list.

C4. The scope is `read` or `read-derivative-only`. The second is refused every blob whose role is original. A backup is outside every scope.

C5. A capability and a session token cannot be read as each other, and a capability is refused on every operation but the federated reads and its own refresh.

:::

::source{file="capsule-server/src/federation/capability.rs" symbol="CapabilityGrant"}

### Token Lifecycle and Chain of Trust

:::rules[Protocol — Minting and subscribing]{complete}

L1. Only the album's owner mints, for a peer named by host and a member on the roster. The token's grant has an absolute end that the issuer fixes at mint.

L2. The member's server records a subscription only after the token verifies under the issuer's pinned key and names that server as `sub`.

:::

:::rules[Capsule policy — Grant limits]{complete}

G1. An owner mints within a budget, and a grant ends at most 90 days after its first token.

G2. An account holds at most 1,000 subscriptions, live or lapsed. Renewing one it holds is never refused.

:::

:::rules[Protocol — Refresh and revocation]{complete}

L3. A refresh presents the previous token, is idempotent on peer and `jti`, and revokes the predecessor. It never outlives the grant: the issuer fixes an absolute deadline on its own record at mint. By default that is the first token's expiry, so a grant is single-shot unless the owner asked otherwise.

L4. A grant is bound to the epoch its member was admitted at. A removal always advances the epoch (:rule[design/authorization#R3]), so a member removed and admitted again cannot use an old token.

L5. Revoking a token revokes every successor refreshed from it, as :adr[0007] decides. Revoked ids are published in the same step and drop out when they expire, so the list covers at most 24 hours.

L6. A holder of the list caches it for at most 15 minutes. Past that without a fresh one it refuses any token it cannot confirm.

:::

:::rules[Capsule policy — What cuts a grant]{complete}

L7. Removing a member from the roster cuts that member's grants, and blocking a peer cuts all of its grants. An epoch change that keeps the member and a takedown cut none.

:::

### Request Signatures

A bearer token that leaks is usable by whoever finds it. Each presentation therefore carries a signature by the peer the token names, made for this request and good once. The signed bytes are canonical CBOR of one map, and both implementations pin the same vector.

::source{file="capsule-server/src/federation/scheme.rs" symbol="RequestClaim"}

The header carries three comma-separated members in any order, each once: `t`, the signing time in Unix seconds, `n`, the nonce in 22 to 128 base64url characters, and `s`, the unpadded base64url hybrid signature.

A hybrid signature is about 4.5 KB in a header, and one request carries two: the token's and its own. Each line stays under 8 KB, the limit of a common reverse proxy, and the two together stay under 12 KB ([](/guides/self-hosting/#reverse-proxy)).

:::rules[Protocol — Request signatures]{complete}

S1. A capability is admitted only with a signature by the peer in its `sub`, verified under the key this server's operator pinned for that peer. The signature covers a context label, the method, the path as routed, the hash of the presented token, the time and the nonce.

S2. A signature more than 5 minutes from the verifier's clock, either way, is refused, and so is a nonce this peer used in the last 10 minutes, which is as long as a signature can stay fresh.

S3. A nonce is remembered only after the signature verifies, so a third party cannot spend a peer's nonces. It is not spent for a blocked peer or one over its budget, and that request stays refused even if the block lifts meanwhile.

S4. The replay memory fails closed and never admits.

S5. The two ways a request can be refused are kept apart. A failed signature is an uncoded `401`. Revoked, wrong album, insufficient scope, over budget and blocked have codes.

:::

## Per-Peer Compartmentalization

Each peer is its own blast radius. Budgets are counted by peer and not by token, because a budget per token is one a peer widens by asking for more tokens. The numbers are in [](/design/rate-limits/).

:::rules[Capsule policy — Serving a peer]{complete}

B1. A peer's requests are charged per presentation, and its bytes per delivery by the blob's whole size in one charge before the body is sent. A delivery that does not fit is refused whole. A revalidation is not charged.

B2. A peer is on probation for 7 days from when this server first recorded it, and a peer with no record is on probation. Budgets are smaller, validation is stricter and hints are ignored. A key rotation does not restart it.

:::

What a pulled album may store is bounded on the receiving side (:rule[design/federation/pull#B1]).

## Server Identity and Key Rotation

A server has two published keys. The **operational key** signs traffic between servers, capabilities and session tokens. The **attestation key** signs custody receipts. Both are hybrid. The second is long-lived, and its history is append-only so that old receipts still verify.

The history is public, so a client must not believe a key because the record lists it. The operator rotates with `capsule-server rotate-attestation-key`, which signs the new key in under the old one and prints the history to publish ([](/guides/self-hosting/#rotating-the-attestation-key)). The history holds public keys only, and the old seed can then be destroyed.

:::rules[Capsule policy — Key trust]{complete}

K1. A peer's operational key is pinned by the operator from a value read out of band, and never on first contact. A rotated key takes effect only when the operator pins it, and until then the peer is refused.

K2. Blocking a peer refuses it at every boundary and revokes and publishes every live grant it holds. Unblocking keeps the key and restores no grant.

K3. A client pins the first attestation key it sees, and the ones that follow from it by :rule[K4], or the history a backup restores. A history that drops a pinned key is refused.

:::

:::rules[Protocol — Key succession]{complete}

K4. Each attestation key after the first carries a hybrid signature by its predecessor over the server's origin, the new key's id and public key and its start time. A client extends its pin one verified link at a time. A key without a valid succession is not pinned, receipts under it are reported unverified, and the user may pin it explicitly. A server that has lost its key cannot rotate in silence.

:::

## Federated Shared Albums (Aggregated Albums)

Several people's albums shown as one. The model, the rules and the limits are on [](/design/federation/albums/).

### The Album-Group Assertion

The schema and its signature are on :rule[design/federation/albums#A1].

## Failure handling

| Failure                   | Answer                                                            |
| ------------------------- | ----------------------------------------------------------------- |
| Federation not enabled    | Not configured, before any work                                   |
| Peer without a pinned key | `401` on a read, refused on a report or hint                      |
| Revocation list too old   | Refused at the holder                                             |
| Store cannot answer       | Refused as an outage with `503` and `Retry-After`, never admitted |
| Replay memory full        | Refused                                                           |

## Validation

Token: `capability/tests.rs::every_mutation_of_a_claim_is_refused_with_its_reason`, `capability/tests.rs::a_session_token_is_unreadable_to_the_capability_codec_and_vice_versa` and `capability/tests.rs::a_received_capability_is_refused_under_any_other_key_issuer_or_recipient`. Hybrid form and header sizes: `capsule-server/src/auth/operational/tests.rs::a_token_with_one_half_of_its_signature_is_refused` and `a_signed_request_fits_the_header_limits_of_a_reverse_proxy`. Signature: `scheme/tests.rs::the_signing_bytes_are_stable`, `scheme/tests.rs::every_component_is_covered_by_the_signature` and, in the SDK, `federation/tests.rs::the_signing_bytes_match_the_servers_vector`. Server: `federation.rs::a_signed_request_is_accepted_once_and_a_replay_costs_the_peer_nothing`, `federation.rs::a_peer_with_no_pinned_key_cannot_present_a_capability`, `federation.rs::a_full_request_nonce_partition_refuses_closed_never_open`, `federation.rs::a_capability_is_refused_on_every_surface_that_is_not_a_federated_read`, `federation.rs::a_capability_whose_member_left_the_roster_is_refused_and_a_re_admission_needs_a_fresh_one`, `federation.rs::blocking_a_peer_cuts_and_publishes_every_grant_it_holds`, `federation.rs::a_renewable_grant_stops_at_its_deadline_and_its_last_token_does_not_overhang_it` and `federation.rs::a_deployment_that_does_not_federate_answers_404_before_any_work`. Revocation: `discovery/tests.rs::a_list_past_the_staleness_bound_stops_honoring_anything`. `capsule-e2e/tests/case_04_federation_cross_server_pull.rs` runs two servers.

Key succession: `capsule-core/src/crypto/attestation_keys/tests.rs::a_succession_binds_the_server_the_key_and_the_start_time`, `capsule-library/src/library/key_pins/tests.rs::a_key_no_pinned_key_signed_in_is_reported_and_not_pinned`, `capsule-library/src/library/key_pins/tests.rs::first_contact_pins_only_what_follows_from_the_first_key` and `capsule-server/src/boot/tests.rs::a_rotated_server_publishes_the_history_it_was_given`. Nothing tests a rotation of the operational key across peers.

## Gaps

The standalone protocol specification [#1691](https://github.com/Capsulsaurus/Capsule/issues/1691).
