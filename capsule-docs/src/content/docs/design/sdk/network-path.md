---
title: Network path
description: What capsule-sdk guarantees to every client that calls it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:dcce2a8cdf637d55c6136ccbc9ec960b19da82ba48c75fbcdd04d8cbfdf09208
  basis: sha256:b5ede58ca739668c72f7d949b376beeefda173524ff94183ab728ff0b46796b7
governs:
  - capsule-sdk/src/lib.rs
  - capsule-sdk/src/client.rs
  - capsule-sdk/src/auth.rs
  - capsule-sdk/src/events.rs
  - capsule-sdk/src/ffi.rs
  - capsule-sdk/src/ffi
  - capsule-sdk/src/net.rs
---

Every client, the command line and the native apps alike, reaches a server through `capsule-sdk`. It is the one place where a property of the network path can be promised once and hold for all of them. This page states those promises. The protocols it speaks are on their own pages.

## Risk

Without one path, each client would hold tokens, refresh them, negotiate versions, retry and report progress in its own way. The bugs would differ per platform, and a token would cross into code that logs it.

Not every request goes through one seam yet. Upload, ranged reads, album provisioning, storage verification and the four signed CBOR operations are hand-written beside the generated client ([#1459](https://github.com/Capsulsaurus/Capsule/issues/1459)). They use the same HTTP client, handshake and session.

## Design

A generated client covers plain requests. Around it the SDK adds a session, version negotiation, retry, path planning and an event stream. What is hand-written is orchestration: the upload state machine, the sync cursor, ranged fetches.

```mermaid title="Layers"
flowchart TB
    A[CLI and native apps] --> F[Workflows: sign-in, push, fetch, sync]
    F --> G[Generated client]
    F --> H[Hand-written upload and ranged reads]
    G --> S[Session, handshake, refresh]
    H --> S
    S --> T[HTTP client, rustls]
```

## Rules

:::rules[Session and negotiation]{complete}

S1. The SDK owns the tokens. No token crosses the interface to a native app.

S2. A token is refreshed before it expires, and once more when the server says it was refused. Concurrent refreshes become one. A call is replayed at most once, and only if its body can be sent again whole.

S3. Every request to a Capsule server carries this build's protocol handshake. A request to a place-name mirror carries none, and no session (:rule[design/places#N8]). A server that advertises a window or a client floor that excludes this build is remembered per origin, and later writes to it are refused before they leave. Reads are never refused locally, and neither is session upkeep.

S4. A write whose own answer first reveals that this build is too old has already landed and is reported as the server answered it. Reporting a landed write as failed would invite a duplicate.

S5 (planned #1459). Every call to a declared operation leaves through the generated client.

:::

:::rules[Transfers]{complete}

T1. Retry, stall and marking follow [](/design/networking-adverse/), and the plan for a path follows [](/design/networking-admission/). Both take injected clocks and randomness, so their rules are deterministic tests.

T2. A connection dialled on one path carries no new upload of a session on another. A new path generation builds a new client.

T3 (planned #1461). Response bodies are bounded after decoding.

:::

:::rules[Events]{complete}

E1. Transfer progress is a typed event stream. A transfer never waits on its observer: one that falls behind is told how many events it missed and the transfer goes on. Progress is advisory, and the result is what the call returns.

E2. One transfer's events arrive in the order its state machine took the steps, name the blob, and serialize and parse back to the same value.

E3. An event holds offsets, sizes, content addresses and session ids, and neither plaintext nor key material.

:::

## Validation

`client/tests.rs::preflight_refresh_fires_through_client`, `client/tests.rs::a_persistent_401_is_surfaced_after_exactly_one_replay`, `client/tests.rs::every_request_carries_the_protocol_handshake`, `negotiation/tests.rs::the_latch_is_per_origin`, `negotiation/tests.rs::session_upkeep_is_never_refused_locally`, `path/tests.rs::a_new_generation_builds_a_new_client` and `events/tests.rs::a_dropped_connection_publishes_a_transport_reset_before_the_resend`.

## Gaps

[#1459](https://github.com/Capsulsaurus/Capsule/issues/1459), [#1461](https://github.com/Capsulsaurus/Capsule/issues/1461) and [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387), the transfer scheduler.
