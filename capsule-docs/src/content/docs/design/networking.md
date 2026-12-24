---
title: Network Resilience
description: One generated HTTP stack, what a request may depend on, content coding and transport security
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:dc54567be93bb030b01ca2517063f29bef0c308623bc94ed49d2f1878f08c227
  basis: sha256:26b6713eafc4cb29048d7abb67c27171ce68a5233f99551c2b988a4bb013eac0
governs:
  - capsule-sdk/build.rs
  - capsule-sdk/src/client.rs
  - capsule-sdk/src/net/h3.rs
  - capsule-sdk/src/net/h3
  - capsule-sdk/src/net/negotiation.rs
  - capsule-sdk/src/net/trust.rs
  - capsule-server/src/federation/pull/remote.rs
  - capsule-web/src/lib/api.ts
---

Every Capsule client talks to a server over networks it does not control, and every protocol in these pages assumes certain things of a request: that it can be lost, repeated and delayed, and that nobody between the two ends changes what it means. This page states what a request may depend on and how it is protected on the way. Which requests may leave at all is on [](/design/networking-admission/). How a client behaves when the network is bad is on [](/design/networking-adverse/).

## Threat

The path may be hostile. It can drop, delay, throttle, reset, replay and observe. A proxy may compress or rewrite. The server may return bodies that are far larger than they claim. Content is encrypted before it leaves the client ([](/design/cryptography/encryption/)), so what transport security protects is tokens, metadata about activity, and the plaintext control traffic.

One limit applies today. TLS to the server ends at the operator's proxy. Its version and key exchange are the operator's configuration, which Capsule documents and cannot enforce.

## Design

There is one wire contract, the committed OpenAPI document, and one client generated from it. Anything Capsule adds to a request is a layer between that client and the socket. A property then holds for every call, because no call goes around the layer.

```mermaid title="The path of a request"
flowchart LR
    O[Generated operation] --> N[Protocol negotiation] --> R[Token refresh] --> B[Transport backend]
    B -->|TLS over TCP| P[Operator's proxy]
    B -.->|QUIC, optional build| P
    P --> S[Server]
```

## One HTTP Stack

:::rules[Generated requests]{complete}

G1. Every request Capsule sends to a Capsule server is an operation of the committed document, built and executed by the generated client. No other code builds a URL, sets a header or decodes a body for a declared operation. A hand-written call exists only while the generator lacks a capability and an upstream request for it is open.

G2. The web client uses the generated client too, compiled into `capsule-wasm` from the same document and narrowed to the operations it calls. The browser's `fetch` carries it, so TLS, compression and the redirect rule there are the browser's.

G3. Only the adapter that builds the transport names the backend's types. What Capsule adds is a layer at the generator's transport seam, so a change of backend keeps it.

G4. Every request carries the protocol handshake of the build that sends it ([](/design/versioning/)). A write to a server whose advertised window excludes this build is refused before it leaves, and reads and session upkeep are not.

G5. A `401` that says the access token was refused is refreshed once and the call replayed once. Any other `401` is a refused credential and is returned untouched.

:::

A call to an identity provider is not a Capsule operation and follows the same TLS policy. The peering channel is the one Capsule surface that is not HTTP ([](/design/peering/)).

## HTTP Transport

Every operation is a plain request and response. HTTP/1.1, HTTP/2 and HTTP/3 carry the same meaning, and a faster transport is something a client may take and no protocol depends on. The SDK's ordinary clients speak HTTP/1.1.

:::rules[What an operation may depend on]{complete}

H1. No operation depends on interim responses, `Expect: 100-continue`, trailers, server push, stream identity, extended `CONNECT`, WebTransport or datagrams. Integrity travels in headers computed before sending.

H2. Correctness survives the loss of any connection at any moment. Every write is idempotent, and a resume reads what the server holds. QUIC connection migration is never relied on.

H3. The client sends nothing in TLS early data.

H4. The server answers `425` to a non-safe method that a proxy forwards with `Early-Data: 1`, before it reads the body, as RFC 8470 describes. The client sends it again after the handshake.

H5. Parallel bulk transfers use several connections where the platform allows it, and correctness does not depend on that.

H6. A queue of chunks never holds the connection that a login or a visible thumbnail waits for. Over HTTP/1.1 each request in flight has a connection of its own, so one pool per origin gives this. A transport that multiplexes needs an interactive and a bulk one.

H7. Every response body is capped after content decoding, per operation, before a byte is parsed. A body past the cap is malformed and is not retried as it is: a feed page is asked for again with fewer entries. A streamed blob is held to the length its signed record lists instead.

:::

### HTTP/3

Only a build with an optional feature compiled in can use HTTP/3, and it is off by default. It ends at the operator's proxy.

:::rules[Opportunistic QUIC]{complete}

Q1. A client learns of HTTP/3 from `Alt-Svc` or an HTTPS DNS record and believes it only for an `https` origin, at an endpoint that presents a certificate valid for that origin. An advertisement expires within a day.

Q2. QUIC races TCP between connection attempts and never between requests. A QUIC dial that fails while TCP connects, a race both lose, and a path that stops making progress each record UDP as unusable on that network for a time.

Q3. Only a request that is safe to send twice rides QUIC: an idempotent method, or an upload chunk, which is addressed by offset and checked by checksum. A failed one is sent again once over TCP. Nothing is resumed across transports in the middle of a request.

Q4. A client with a proxy configured for `https` never uses QUIC, because that would bypass it.

Q5. Flow-control windows cover the target bandwidth times the round trip, within a fixed memory budget.

:::

::source{file="capsule-sdk/src/net/h3.rs" symbol="UDP_UNUSABLE_TTL"}

## Compression

Compression saves bytes on lists and feeds. It also leaks: when a response holds a secret next to text an attacker chose, its compressed length reveals the secret, which is the BREACH attack. The server therefore decides per operation, and silence means no. The trade is recorded in :adr[0019].

:::rules[Content coding]{complete}

C1. The server compresses only operations on an explicit list, each a list or feed in JSON or CBOR, above a size threshold: the sync feed, a pulled album's assets, an asset's receipts, the upload sessions, and the sessions and devices. An operation that is not on it is sent unencoded.

C2. An octet-stream response is never compressed. Sealed bytes do not compress, and range offsets name unencoded bytes.

C3. An operation whose response carries a token, a code, a capability, a TOTP secret or wrapped key material is never on the list. That excludes sign-in, TOTP, provider sign-in, enrollment, escrow, capability minting and refresh, and share and drop provisioning.

C4. SDK clients send `Accept-Encoding` naming zstd and gzip, and `identity` with a range. The server prefers zstd. A browser negotiates its own. No client compresses a request body. Every covered response carries `Vary: Accept-Encoding`.

C5. A proxy in front of Capsule adds, removes and changes no content coding ([](/guides/self-hosting/)). The cap of :rule[H7] applies to the decoded length, so a response is never a decompression bomb.

:::

## Transport Security

:::rules[TLS]{complete}

T1. Capsule's own TLS, in the SDK, on the peering channel and on server egress, is rustls and never OpenSSL or the platform's library.

T2. The peering channel and QUIC accept only TLS 1.3. Elsewhere clients prefer TLS 1.3, and 1.2 is the floor for ingress that cannot do better. Nothing lower is accepted.

T3. The server's federation pull follows only `https` addresses.

T4. Every connection the SDK opens, over TCP, over QUIC and to a peer, offers the hybrid X25519 and ML-KEM-768 key exchange first. Which one is used is the other end's choice.

T5. A server is trusted on the bundled Mozilla roots, never on the operating system's store. A user may add a CA file for one server, and an administrator one for one named peer. Each adds to the public roots for that server alone, on every transport.

T6. A client follows a redirect only within the origin it asked. Any other is returned as the undeclared status it is, so no credential and no protocol window crosses origins.

:::

Operators should enable hybrid X25519 and ML-KEM key exchange at their proxy. Capsule's HTTP server does not terminate TLS itself.

## Admission and Priority

Connection classes, the path snapshot and per-request admission are on [](/design/networking-admission/). Server advice, retry, stall bounds and packet marking are on [](/design/networking-adverse/).

## Failure handling

A response the generated client cannot decode is a typed error, and an unknown status is never success. A proxy that refuses a body with its own `413` is reported as the refusal it is. The server refuses an over-declared body without reading it, and an undeclared one when the running count passes the limit.

## Validation

`client/tests.rs::every_request_carries_the_protocol_handshake`, `client/tests.rs::a_401_is_refreshed_once_and_the_call_replayed` and `client/tests.rs::a_credential_401_is_neither_refreshed_nor_replayed` cover the layers. `negotiation/tests.rs::the_latch_refuses_writes_and_never_reads` covers :rule[G4]. HTTP/3: `h3/tests.rs::early_data_is_never_taken`, `h3/tests.rs::udp_unusable_is_per_network`, `route/tests.rs::a_request_not_safe_to_send_twice_never_rides_quic`, `transport/tests.rs::the_tls_config_offers_alpn_h3_without_early_data` and `transport/tests.rs::a_certificate_the_roots_do_not_hold_fails_the_dial`. TLS: `trust/tests.rs::a_client_and_a_server_agree_on_the_hybrid_group` and `net/tests.rs::building_an_sdk_client_installs_the_post_quantum_provider` cover :rule[T4], `trust/tests.rs::a_private_ca_vouches_for_its_own_server_alone`, `transport/tests.rs::a_private_ca_is_trusted_over_quic_for_its_own_server` and `remote/tests.rs::a_private_ca_vouches_for_its_own_peer_alone` cover :rule[T5], and `trust/tests.rs::a_redirect_is_followed_only_within_its_origin` covers :rule[T6]. Body limits on the server: `limits.rs::an_over_declared_content_length_is_refused_without_reading_the_body`.

`client/wire/tests.rs::only_the_transport_names_the_http_library` holds the SDK to :rule[G1] and :rule[G3]. `api.test.ts` holds the web client to :rule[G2]: no shipped source calls `fetch`, and every request carries the handshake. `compression.rs::only_the_listed_operations_are_compressed` and `compression.rs::the_feed_is_encoded_and_a_blob_and_an_unlisted_list_are_not` cover :rule[C1] to :rule[C4], and `ceiling/tests.rs::a_small_body_that_decodes_past_the_cap_is_cut` and `ceiling/tests.rs::a_feed_page_past_the_cap_is_asked_for_shorter` cover :rule[H7]. `conformance.rs::every_declared_response_is_exercised` sends every write that answers `425` as early data. Nothing checks a deployment's proxy against :rule[C5].

## Gaps

The planned rules above, and [#1471](https://github.com/Capsulsaurus/Capsule/issues/1471).
