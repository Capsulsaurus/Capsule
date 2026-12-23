---
title: API Practices
description: Contract and layering rules for the server's REST API
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:7c86564ffeb3c8325be1e2cd36ea1fcda03f419809e8509a2245b0e544fe8b6c
governs:
  - capsule-server/src/openapi/**
  - capsule-server/src/routes/**
  - capsule-server/src/problem.rs
  - capsule-sdk/build.rs
---

A client and a server that describe the API separately drift apart, and the drift is found by a person losing something.
Here the server's types are the description: Kynos emits OpenAPI from them, and Spargen generates the client from that
document. This page is how to write a route so that this keeps working.

## Design

```mermaid title="A request crosses four layers before it reaches a backend"
flowchart TB
  endpoint[Kynos endpoint and<br/>OpenAPI declaration]:::server
  dto[Request and response<br/>types]:::server
  service[Framework-neutral<br/>service]:::accent
  port[Typed port]:::server
  backend[(PostgreSQL or<br/>blob store)]:::store
  endpoint --> dto --> service --> port --> backend
```

Framework types stop at the endpoint, so a service is called in tests with plain values. Database models never become
wire types, so a column can change without breaking a client.

What every operation shares, such as headers, protocol negotiation and the status table, is written once in
[`contract.md`](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-server/src/openapi/contract.md), which the
document carries as its description. Per-route detail is in the [](/reference/api/).

## Rules

:::rules[Routes]{complete}

A1. REST over OpenAPI is the only public transport of the server.

A2. A request to a declared operation goes through the generated client, unless `capsule-sdk/build.rs` omits it by name
with the reason ([](/design/networking/#one-http-stack)).

A3. A new operation states its admission class and whether its response may be compressed. Saying nothing means no
compression, and a test fails until the class is stated.

A4. Every error carries a stable `error.*` code. The English detail is for diagnosis, and clients localize the code.

A5. A route is written after its types, errors and refusals, with tests for each refusal it can give.

:::

:::rules[State and logs]{complete}

S1. Storage is behind Capsule's own narrow ports. Sign-in state and upload state are separate ports.

S2. Logs use `tracing` with structured fields. INFO records a domain event such as a finalization or a sign-in decision,
and DEBUG and TRACE follow the critical paths.

S3. A log never carries plaintext, key material, tokens, credentials or blob contents.

:::

## Validation

`capsule-server/tests/conformance.rs` checks the emitted document and its responses against the router.
`mise run openapi-check-kynos` fails when the committed document differs from the code.

## Gaps

Hand-written calls that should be generated: [#1459](https://github.com/Capsulsaurus/Capsule/issues/1459),
[#1460](https://github.com/Capsulsaurus/Capsule/issues/1460).
