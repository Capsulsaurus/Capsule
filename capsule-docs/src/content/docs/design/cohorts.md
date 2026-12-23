---
title: Device cohorts
description: The advisory hash that groups the sessions of one physical device
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:6405f0fedb69b12305e77e8d31b7ab67b139cae2cb6a0b20bc730f26b9a8be36
  basis: sha256:da5e9082ac40a6fd5e7b11c6d1ffd9e9988749ce8aaff6597a5aea0c2b248c13
governs:
  - capsule-core/src/cohort.rs
  - capsule-sdk/src/cohort
  - capsule-server/src/store/cohorts_postgres.rs
  - capsule-server/src/routes/devices.rs
---

Reinstalling the app enrolls a new device, because device keys are bound to hardware and do not survive. One phone then appears several times in the list of sessions, and a user deciding which to revoke cannot tell them apart. The **cohort hash** groups sessions that came from one physical device. It is a label for a person to read and carries no authority.

## Threat

The value is asserted by the client and cannot be verified, so anyone can forge it. It is also a stable identifier of a device. The design keeps it out of every decision and out of every place where it could follow a person.

## Design

Each platform has one primary identifier. The promise is that the hash survives a reinstall of the app everywhere and a reset only on macOS. A phone that was reset is a new cohort.

| Platform | Primary identifier                                               | Survives app reinstall | Survives OS reinstall | Survives factory reset |
| -------- | ---------------------------------------------------------------- | ---------------------- | --------------------- | ---------------------- |
| iOS      | Keychain random 128-bit seed, this device only, not synchronized | yes, not guaranteed    | no                    | no                     |
| Android  | SSAID, scoped to the signing key                                 | yes                    | no                    | no                     |
| macOS    | `IOPlatformUUID`                                                 | yes                    | yes                   | yes                    |
| Windows  | `MachineGuid`                                                    | yes                    | no                    | no                     |
| Linux    | `/etc/machine-id`, only ever hashed                              | yes                    | no                    | no                     |

Only the Linux and macOS identifiers are read today.

```mermaid title="Where the hash goes"
flowchart LR
    I[Primary identifier] --> H[cohort hash]
    U[Account id] --> H
    H -->|sign-in request body| L[Session record]
    L --> M[Durable cohort map]
    L --> V[Session listing]
    H -.->|never| X[Signed artifacts, peers, discovery]
```

## Rules

:::rules[The hash]{complete}

H1. The hash is SHA-256 over the canonical CBOR array of a versioned label, the account id, a closed platform tag and the primary identifier. Canonical encoding avoids the ambiguity of concatenation, and the one implementation is in the core library.

H2. The account id is part of the input, so one device under two accounts yields unlinkable hashes.

H3 (planned #1612). The iOS, Android and Windows readers exist and follow the table.

:::

::source{file="capsule-core/src/cohort.rs" symbol="cohort_hash"}

:::rules[Privacy and use]{complete}

P1. The hash travels only in the body of a request that opens a session ([](/design/threat-model/validation/#universal-headers)). It never appears in a signed artifact, to a federated peer or in a discovery document.

P2. No authorization or capability decision reads it, and it never stands in for a device id or key. Absent and malformed values behave exactly like valid ones.

P3. Recording a cohort never fails a sign-in. It is written after the session, and a failure is logged and dropped.

P4. A durable map of account, hash, first seen and last seen outlives session expiry.

P5. The hash appears only in the session listing. There is no filter by cohort and no way to revoke a cohort. Revocation names a session.

P6. The listing states what it knows, such as "a device you have used before", and offers no "not my device" toggle. A dispute goes through a support report that bundles the hash with the sessions it groups.

:::

## Validation

`cohort/tests.rs::user_id_fold_makes_accounts_unlinkable`, `cohort/tests.rs::platform_and_label_are_domain_separating` and `cohort/tests.rs::compute_cohort_hash_matches_core_and_is_deterministic` cover the hash. `devices.rs::a_reinstall_groups_with_the_device_it_replaced`, `devices.rs::the_cohort_map_outlives_the_sessions_that_carried_it` and `devices.rs::an_absent_or_malformed_cohort_behaves_exactly_like_a_valid_one` cover the server.

There is no fixed known-answer vector, and no test that fails when a signed schema gains a cohort field.

## Gaps

H3.
