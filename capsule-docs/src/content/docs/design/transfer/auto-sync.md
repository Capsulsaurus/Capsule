---
title: Auto Sync
description: When a device syncs by itself, on which connections, and what a background transfer must never depend on
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:a6aab6c1d99cf6325c415bd72fa5cd23250c11603dcd33de4e990a6e0138bfa6
  basis: sha256:a57f3856b486b97c841331807853ea922f17012449b98cbb480adda139fe7659
governs:
  - capsule-sdk/src/net/path.rs
  - capsule-sdk/src/net.rs
---

A photo that has not left the phone is one dropped phone away from lost, but a backup that spends the user's data plan gets turned off. Auto sync is the policy between the two: what may run by itself, on which connection, and what a user is told when it has not run for too long. What sync moves is [](/design/sync/).

## Risk

Two opposite failures: bytes spent that the user did not agree to, and a library that quietly stops being backed up. A third belongs to the platform. When an operating system runs a transfer while the app is suspended, the app's keys, tokens and logic are not there, so a request it queued may outlive everything it depended on.

Background transfer is not in v1 ([](/design/clients/#platform-limitations)). Transfers run while the app is in the foreground.

## Design

### Synchronization Criteria

:::rules[What may run by itself]{complete}

A1. Feed pages, metadata and the index tier run on any usable connection, metered and constrained included.

A2. Bulk uploads, original downloads and streaming import run by themselves only on an unmetered connection.

A3. The per-class admission policy owns these defaults and the user's overrides, including consent to spend metered data ([](/design/networking/#admission-and-priority)).

A4 (planned #1298). Auto sync is offered only where the platform reports what it needs, such as metered detection. When a check fires the client reconciles everything pending while the criteria hold, and re-evaluates if they change mid-transfer.

:::

### Background Execution

```mermaid title="A transfer the operating system runs"
sequenceDiagram
    participant R as Rust core
    participant N as Native code
    participant O as OS daemon
    participant S as Server
    R->>R: seal chunks to files, build complete requests
    R->>N: URL, method, headers, body file
    N->>O: queue
    Note over R: suspended
    O->>S: send
    O-->>N: done (not trusted)
    N->>R: woken
    R->>S: HEAD: what is committed?
```

:::rules[Background transfer]{complete planned="#1298"}

B1. A background request is complete in its URL, headers and a body already in a file, so a daemon can run it while the core is suspended.

B2. No queued request depends on an access token. The credential that replaces it is specified with background transfer ([](/design/apps/platform/background-transfer/#upload-capability)).

B3. Rust builds the request and the operating system ships it. Native code hands over the specification, and never builds a request, holds a key or sees plaintext.

B4. The core reconciles from server truth when it wakes and never trusts the daemon's report.

B5. Every window is preemptible: a kill loses at most the chunks in flight, and nothing must finish.

B6. Each platform uses its own scheduler with explicit network and power constraints, and work the user started shows its progress and can be cancelled. Desktop throttles itself under the maintenance gating rules ([](/design/filesystem/maintenance/#content-validation-expensive-scheduled)).

:::

### Notifications

:::rules[Telling the user]{open="delivery and snoozing are the notifications page's"}

N1 (planned #1797). After two weeks without a completed sync while changes remain, the client offers a one-tap sync that ignores the connection criteria with consent, and signs in again if the session lapsed.

N2. This is the `sync_stale` alert class, whose timer is armed ahead, as soon as a sync completes ([](/design/notifications/#the-pre-arm-rule)).

N3 (planned #913). Each platform hands the armed timer to its own scheduler, so the alert appears on a device that never runs the app again.

:::

## Validation

- :rule[A1]: the index tier runs on every link that is up, and feed and metadata requests are allowed on a metered link and under a data saver. `capsule-sdk/src/net/tests.rs::connection_class_tier_matrix`, `capsule-sdk/src/net/path/tests.rs::the_plan_matches_every_golden_row`, `capsule-sdk/src/net/admission/tests.rs::the_default_policy_is_the_published_table`.
- :rule[A2]: a push is staged off an unmetered link, one that runs when the link changes stops, and an original waits for the user. `capsule-sdk/src/cache_budget/tests.rs::upload_policy_stages_exactly_when_bulk_defers`, `capsule-sdk/src/staged/tests.rs::a_new_generation_cancels_forbidden_work_within_one_tick`, `capsule-sdk/src/net/admission/tests.rs::a_request_the_path_does_not_allow_never_leaves`.
- Partly tested: the streaming import of :rule[A2]. No test runs one on a metered link.
- :rule[A3]: `capsule-sdk/src/net/admission/tests.rs::the_default_policy_is_the_published_table`, `capsule-sdk/src/net/admission/tests.rs::a_yes_covers_one_batch_on_one_path`, `capsule-sdk/src/net/admission/tests.rs::an_always_is_a_rule_the_user_can_undo`, `capsule-sdk/src/net/admission/tests.rs::the_plan_of_a_push_honours_the_rule_and_a_forced_sync`.
- :rule[N2]: the class fires at two weeks, and its timer is armed as soon as a sync completes. `capsule-core/src/notify/evaluate/tests.rs::sync_stale_fires_at_two_weeks_and_not_before`, `capsule-core/src/notify/evaluate/tests.rs::pre_arm_deadlines_arms_each_class_independently`.

Background execution is not built and not tested.

## Gaps

Background transfer [#1298](https://github.com/Capsulsaurus/Capsule/issues/1298), one-tap sync [#1797](https://github.com/Capsulsaurus/Capsule/issues/1797), alert adapters [#913](https://github.com/Capsulsaurus/Capsule/issues/913).
