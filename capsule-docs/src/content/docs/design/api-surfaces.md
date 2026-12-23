---
title: API Surfaces
description: Why Capsule's server surface is one REST/OpenAPI contract, and which page owns each part of it
audit: none
governs:
  - capsule-server/openapi.json
  - capsule-server/src/openapi
  - capsule-server/src/problem.rs
  - capsule-server/src/negotiation.rs
  - capsule-sdk/build.rs
---

A server with several transports has several parsers, several sets of errors and several places to forget a check. Capsule has one public transport, plain HTTP with a checked-in OpenAPI document, and every client is generated from it. This page fixes the shape of that surface. The wire itself, its headers, statuses and errors, is published as [](/reference/api/conventions/).

## Risk

A contract written twice drifts. A client that reads a document the server does not honour fails in the field. A server that could evaluate queries over content would need keys.

Not every call goes through the generated client yet, against :rule[A4]. Upload, ranged reads, album provisioning, storage verification, four signed CBOR operations and the whole web client are hand-written ([#1459](https://github.com/Capsulsaurus/Capsule/issues/1459), [#1460](https://github.com/Capsulsaurus/Capsule/issues/1460)).

## Design

```mermaid title="One contract"
flowchart LR
    R[Server routes] -->|emit| D[openapi.json, checked in]
    D -->|generate| C[SDK client]
    D -->|generate| P[API reference]
    C --> CLI
    C --> Apps[Native apps]
    C -.->|planned| W[Web client]
```

## Key Design Decisions

:::rules[The contract]{complete}

A1. The server has one transport. GraphQL and gRPC are retired and do not return (:adr[0001]).

A2. The checked-in document is the contract and the generator's input. It is emitted at a pinned version, 3.2, so it does not change when the framework would choose another, and emitting fails on what that version cannot express instead of dropping an operation.

A3. One bearer scheme is declared. Session tokens and federation capabilities are separate token types, each verified by its own module and unreadable to the other.

A4 (planned #1459). Every body, typed parameter and byte-serving endpoint is generated from the contract. Only orchestration is written by hand, such as the upload state machine over generated calls.

A5. A status is coarse and the error code is the contract. A client switches on the code. Rejections the framework produces carry one too.

A6. Every operation declares the protocol handshake except a listed few, and every response carries the accepted window.

:::

:::rules[The server stays key-free]{complete}

K1. The sync feed carries opaque envelopes, encrypted metadata and references. Content is fetched separately, by range.

K2. Timeline, album contents and search have no server surface, because a server without keys cannot evaluate them. The web client's signed-in view is built from the same key-free feed.

K3. A signed manifest travels as opaque canonical CBOR and is never modelled as fields, which would detach its signatures.

K4. No album schema carries a plaintext title.

:::

## Surfaces

Generated from `capsule-docs/scripts/reference-groups.mjs`. The docs build fails on an operation that no surface claims.

<!-- map:start -->

| Operations                     | What it covers                                                                                          | Design                                                                                                |
| ------------------------------ | ------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| [](/reference/api/version/)    | The protocol handshake every client performs before it does anything else.                              | [](/design/versioning/)                                                                               |
| [](/reference/api/health/)     | The liveness and readiness probes an orchestrator asks, outside the versioned API.                      | [](/guides/self-hosting/#container-image)                                                             |
| [](/reference/api/well-known/) | What a server publishes about itself: attestation keys, capabilities, deprecations, and revoked tokens. | [](/design/authentication/)                                                                           |
| [](/reference/api/auth/)       | Registration, sign-in, the second factor, session and device management, and key escrow.                | [](/design/authentication/), [](/design/oidc/), [](/design/sessions/), [](/design/device-enrollment/) |
| [](/reference/api/upload/)     | The resumable, encrypted upload protocol: open a session, drive it, and read its receipt.               | [](/design/transfer/upload/)                                                                          |
| [](/reference/api/albums/)     | Album creation, the lifecycle write surface, and the membership upgrade handshake.                      | [](/design/authorization/#the-lifecycle-write-surface), [](/design/cryptography/mls/)                 |
| [](/reference/api/sync/)       | The change feed a client drains after a cursor, and the range-capable blob endpoint it fetches from.    | [](/design/sync/), [](/design/transfer/download/)                                                     |
| [](/reference/api/storage/)    | Proving the server still holds what it said it held, and the receipts that attest to it.                | [](/design/transfer/durability/)                                                                      |
| [](/reference/api/shares/)     | Issuing and revoking a share link, and the unauthenticated surface that serves one.                     | [](/design/share-links/)                                                                              |
| [](/reference/api/drops/)      | Guest upload links, the unauthenticated drop surface, and the owner-side inbox and adoption.            | [](/design/web-upload/)                                                                               |
| [](/reference/api/quota/)      | What the account has used, and what it is allowed.                                                      | [](/design/quota/)                                                                                    |
| [](/reference/api/moderation/) | The account's own moderation record — every action taken against it, in order.                          | [](/design/moderation/)                                                                               |
| [](/reference/api/federation/) | Server-to-server: refreshing a capability a peer holds, and receiving a moderation report from one.     | [](/design/federation/), [](/design/federation/pull/)                                                 |

<!-- map:end -->

## Validation

`conformance.rs::every_declared_response_is_exercised`, `conformance.rs::the_handshake_is_declared_on_every_operation_but_the_exempt_fifteen`, `conformance.rs::the_protocol_window_rides_every_response_on_the_wire`, `conformance.rs::the_bearer_scheme_is_one_component_and_every_secured_operation_names_it`, `conformance.rs::no_album_schema_carries_a_plaintext_title` and `conformance.rs::the_document_declares_openapi_32`. `mise run openapi-check-kynos` fails when the document and the server disagree.

No test fails on a request built outside the generated client.

## Gaps

[#1459](https://github.com/Capsulsaurus/Capsule/issues/1459), [#1460](https://github.com/Capsulsaurus/Capsule/issues/1460) and [#1273](https://github.com/Capsulsaurus/Capsule/issues/1273).
