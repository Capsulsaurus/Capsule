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

Not every call goes through the generated client yet, against A4. Upload, ranged reads, album provisioning, storage verification, four signed CBOR operations and the whole web client are hand-written ([#1459](https://github.com/Capsulsaurus/Capsule/issues/1459), [#1460](https://github.com/Capsulsaurus/Capsule/issues/1460)).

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

A1. The server has one transport. GraphQL and gRPC are retired and do not return ([ADR-0001](https://github.com/Capsulsaurus/Capsule/blob/master/adr/0001-the-public-server-surface-is-kynos-rest-only.md)).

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

Each surface's operations are its generated reference page, and its design is the page that owns it.

| Surface                           | Operations                     | Design                                                                                                |
| --------------------------------- | ------------------------------ | ----------------------------------------------------------------------------------------------------- |
| Version and handshake             | [](/reference/api/version/)    | [](/design/versioning/)                                                                               |
| Health probes                     | [](/reference/api/health/)     | [](/guides/self-hosting/#container-image)                                                             |
| Server discovery                  | [](/reference/api/well-known/) | [](/design/authentication/)                                                                           |
| Authentication, sessions, devices | [](/reference/api/auth/)       | [](/design/authentication/), [](/design/oidc/), [](/design/sessions/), [](/design/device-enrollment/) |
| Resumable upload                  | [](/reference/api/upload/)     | [](/design/transfer/upload/)                                                                          |
| Lifecycle writes, roster          | [](/reference/api/albums/)     | [](/design/authorization/#the-lifecycle-write-surface), [](/design/cryptography/mls/)                 |
| Sync feed, blob fetch             | [](/reference/api/sync/)       | [](/design/sync/), [](/design/transfer/download/)                                                     |
| Storage verification              | [](/reference/api/storage/)    | [](/design/transfer/durability/)                                                                      |
| Share links                       | [](/reference/api/shares/)     | [](/design/share-links/)                                                                              |
| Guest drops                       | [](/reference/api/drops/)      | [](/design/web-upload/)                                                                               |
| Quota                             | [](/reference/api/quota/)      | [](/design/quota/)                                                                                    |
| Moderation                        | [](/reference/api/moderation/) | [](/design/moderation/)                                                                               |
| Federation                        | [](/reference/api/federation/) | [](/design/federation/), [](/design/federation-pull/)                                                 |

## Validation

`conformance.rs::every_declared_response_is_exercised`, `conformance.rs::the_handshake_is_declared_on_every_operation_but_the_exempt_fifteen`, `conformance.rs::the_protocol_window_rides_every_response_on_the_wire`, `conformance.rs::the_bearer_scheme_is_one_component_and_every_secured_operation_names_it`, `conformance.rs::no_album_schema_carries_a_plaintext_title` and `conformance.rs::the_document_declares_openapi_32`. `mise run openapi-check-kynos` fails when the document and the server disagree.

No test fails on a request built outside the generated client.

## Gaps

[#1459](https://github.com/Capsulsaurus/Capsule/issues/1459), [#1460](https://github.com/Capsulsaurus/Capsule/issues/1460) and [#1273](https://github.com/Capsulsaurus/Capsule/issues/1273).
