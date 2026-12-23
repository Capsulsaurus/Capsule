---
title: Schema Rules
description: How a field, an enum and a timestamp may evolve, what a correct client never does, and how a version is retired
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:0b98888a7afa9584430948cf3bdc977728ca256fb21724070f0af129627463ea
  basis: sha256:d827497f6d20ee9d737c74536f8685f420c82c256b42d3d75bb4b04b1f1b602b
governs:
  - capsule-core/src/validation/**
  - capsule-core/src/cbor/**
  - capsule-server/src/negotiation.rs
  - capsule-server/src/discovery/**
  - capsule-server/src/routes/well_known.rs
---

Fields are owned by the pages that define them. This page owns what all of them have in common: how a structure may
grow without breaking a reader that has not grown with it.

## Risk

Two opposite mistakes lose data here. A reader too liberal accepts a structure it half understands, drops the rest and
writes it back. A reader too strict refuses a record it could have kept, and quarantines a user's photo over a field
nobody needed. Which behaviour is right depends on what is being read, so the first thing to settle is the layer.

## Schema Evolution and Field Grammar

There are three layers, and a fourth would need its own row here:

| Layer         | What it is                                                  | An unknown field                                           |
| ------------- | ----------------------------------------------------------- | ---------------------------------------------------------- |
| Request body  | The JSON a client sends to one operation                    | Refused: the server would otherwise ignore what was asked  |
| Response body | The JSON a server answers with                              | Not an error, so a newer server never breaks an old client |
| Signed record | Canonical CBOR: sidecars, manifests, directories, and so on | Kept, re-emitted and covered by the signature              |

:::rules[Layers]{complete}

E1. A request body with a field its schema does not declare is refused, at any depth.

E2. A request or record that names a `crypto_suite_id` or `sidecar_schema` the receiver does not implement is refused.

E3. A response body with an unknown field is read as if the field were absent.

E4. A signed record's unknown keys are kept verbatim at every depth, inside a known value as at the top
level. Where a reader cannot keep one, as in an add id or a signature, it refuses the record.

E5. A text field a person or another program fills has a maximum, and what would store a longer value refuses it or cuts
it as its owner page says: the app for a record, the server for a request. A reader keeps a signed record that holds a
longer value, within the bound of the whole payload (:rule[design/core/crypto/payloads#P6]). Refusing it there would
lose the record when a later version raises a maximum.

:::

### Closed Enums

An enum value is not like a field. A field one does not know can be carried along; a value one does not know decides
something, and guessing at it decides wrongly.

:::rules[Closed enums]{complete}

C1. Every enum in a signed or validated structure is closed per protocol version. An unknown value is a structural
error, never a future value to ignore, at the server ([](/design/threat-model/validation/), invariant 16) and at a
client's decode.

C2. Adding a value takes a new protocol version ([](/design/versioning/#album-protocol-version-pinning)).

:::

The value sets live with their owners: actions in [](/design/authorization/#the-closed-action-set), metadata enums in
[](/design/metadata/#closed-enum-value-sets), derivatives in
[](/design/cryptography/provenance/#derivative-provenance), stacks in
[](/design/organization/#stack-membership-schema).

### Timestamp Grammar

:::rules[Timestamps]{complete}

T1 (planned #1533, #1483). A `timestamp` or `ts` field is RFC 3339, asserted by its writer and kept for audit only. It
authorizes nothing and orders nothing. Today the server and the client both compare one with a device's enrolment time,
and registers order by one.

T2. The server records its own `received_at` and uses that for anything time-based, except a retention deadline, which the deleting device signs (:rule[design/authorization#D2]).

T3. A drift bound on writes (30 days either way by default) surfaces a broken clock. It is not a security control.

:::

## Forbidden Client Behaviors

Receivers reject the consequence structurally, so none of these is left to good manners. The list is an index of duties
that other pages own, closed for this version.

:::rules[A correct client never]{complete}

F1. Re-signs under a lower `crypto_suite_id` ([](/design/cryptography/primitives/#versioning-identifiers)).

F2. Signs for an epoch whose write-tier key it lacks ([](/design/cryptography/write-authorization/)).

F3. Overwrites or truncates a provenance chain ([](/design/cryptography/provenance/#chained-append-only-structure)).

F4. Removes an OR-set `add_id` it never observed ([](/design/metadata/#add-id-binding)).

F5. Strips an unknown key, or a caption's `superseded` log, when it writes back
([](/design/metadata/#collaborative-metadata)).

F6. Orders a merge or authorizes a write by a self-asserted `ts` or `timestamp`
([](/design/metadata/#collaborative-metadata)).

F7. Promotes an AI tag to a user tag except by a signed operation ([](/design/metadata/#tag-provenance-and-namespacing)).

F8. Sends `revoke_all_sessions` without a proof signed by the User IK
([](/design/authentication/#explicit-revocation)).

F9. Retries a `426` unchanged, a `409` outside the recovery its code names, or a `429` before its `Retry-After`
([](/design/transfer/upload/#idempotency-and-resumption)).

F10 (planned #1746). Hashes, seals, derives a key or encodes a signed record with its own implementation instead of the
shared core (:rule[design/threat-model/risks#L1]). The Swift import hashes with its own.

F11. Sizes an allocation from a length a server or peer states ([](/design/networking/#http-transport)).

F12 (planned #1614). Decodes bytes of remote origin outside the sandbox ([](/design/clients/#sandboxed-decoder)). No v1
client has a sandbox.

:::

## Min-Supported-Client Deprecation Policy

A version is retired in public and in this order:

1. **Announce** at `/.well-known/capsule/deprecation` at least the announcement window ahead (90 days by default), naming
   the date and the lowest protocol version that survives.
2. **Warn.** Until the cutoff, responses carry `X-Capsule-Min-Client-Build`.
3. **Cut off.** The version leaves `[Min, Max]`. Its writes get `426`; its reads still succeed.

::source{file="capsule-server/src/discovery/mod.rs" symbol="DEFAULT_ANNOUNCEMENT_WINDOW"}

:::rules[Retiring a version]{complete}

D1. The policy is never retroactive. An album pinned to a dropped version stays readable forever, and is only no longer
writable.

D2. No data is stranded, only the old binary: every recovery path ([](/design/backup-recovery/#recovery-paths)) still
works.

:::

## Open Questions

None. An album has one home server in v1, and the aggregated album
([](/design/federation/#federated-shared-albums-aggregated-albums)) is the answer for a group that spans servers.
Replicating an album across servers is left to a later protocol.

## Validation

- Request bodies: `capsule-server/tests/conformance.rs::every_request_body_refuses_an_undeclared_field`, `capsule-server/src/upload/envelope/tests.rs::the_envelope_is_strict_about_fields_it_does_not_know`.
- Response bodies: `capsule-e2e/tests/golden_wire.rs::golden_responses_decode_into_the_generated_client_types`.
- Signed records: `capsule-core/tests/codec_properties.rs::sidecar_unknown_fields_survive_a_re_sign` and, for nested keys, `capsule-core/src/sidecar/sidecar_v1/tests.rs::unknown_keys_at_every_depth_survive_an_edit_and_a_re_sign`.
- Closed enums: `capsule-core/src/sidecar/gps_capture/tests.rs::an_unknown_closed_set_value_is_refused`.
- OR-set removes: `capsule-core/src/metadata/crdt/or_set/tests.rs::remove_of_unobserved_add_id_is_rejected`, `a_set_with_a_remove_of_an_add_it_never_held_does_not_decode`.
- Drift: `capsule-server/src/upload/envelope/tests.rs::invariant_8_refuses_a_grossly_drifted_timestamp`.

## Gaps

- Enrolment time compared with a self-asserted time
  ([#1483](https://github.com/Capsulsaurus/Capsule/issues/1483)).
