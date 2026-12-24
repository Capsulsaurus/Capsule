---
title: Network admission
description: Connection classes, the path a client reports, and which requests may leave on a metered one
audit: none
governs:
  - capsule-sdk/src/net/path.rs
  - capsule-sdk/src/net.rs
  - capsule-sdk/src/staged.rs
  - capsule-sdk/src/cache_budget.rs
---

A photo library can spend a month's mobile data in an evening. The client has to know what the current network costs and decide, before a byte leaves, whether this request is worth it. The decision belongs in one place, so that no code path can spend data by forgetting to ask.

## Risk

A client that plans bulk transfer on a metered link costs the user money. A client that refuses everything on one is useless outside the home. **Today the second happens on phones.** Neither native app reports its path, and a session that has had no report plans as metered, so an app sends no preview or original by itself until its shell reports. Every request passes the admission layer described below, which reads one path snapshot.

## Design

The client never probes the network. A platform shell, or the command line's flags, reports what the operating system says. The SDK stamps the report, derives one **connection class** and computes a **plan**, a pure function of the report, the observed behaviour of the link, the server's advice and compiled bounds.

```mermaid title="From a report to a decision"
flowchart LR
    O[OS listeners] --> S[Path snapshot]
    L[Observed resets and stalls] --> P
    S --> P[Plan]
    V[Server advice, can only lower] --> P
    P --> T[Upload tiers and windows]
    P --> A{Admission per request}
    A --> Send
    A --> Hold
    A --> Ask
    A --> Refuse
```

## Where the Boundary Will Be

Reading the network is a general problem, and this page solves it a second time. [euripos](https://github.com/getkono/euripos), the HTTP client planned for the SDK, already reads the interface, the cost and the data saver on Linux, macOS, Windows, iOS and Android, and reports what it cannot read as unknown. Once the SDK's transport is euripos, what the path **is** comes from there, and what Capsule **does** about it stays here ([#1709](https://github.com/Capsulsaurus/Capsule/issues/1709)).

| Concern                                      | Today              | End goal                                                                          |
| -------------------------------------------- | ------------------ | --------------------------------------------------------------------------------- |
| Interface, cost, data saver                  | Reported by shells | euripos                                                                           |
| Notice that the path changed                 | Reported by shells | euripos ([getkono/euripos#91](https://github.com/getkono/euripos/issues/91))      |
| Connection class                             | `ConnectionClass`  | euripos ([getkono/euripos#92](https://github.com/getkono/euripos/issues/92))      |
| Power, heat, background time                 | Reported by shells | Reported by shells: they are facts about the app and the device, not about a path |
| Request classes, policy, consent, force-sync | This page          | This page                                                                         |
| The web client's path                        | Not reported       | Reported by the page, since euripos does not run in a browser                     |

:::rules[Moving the facts to euripos]{complete planned="#1709"}

E1. A path fact has one source in a build: euripos where it runs, a shell's report elsewhere. The two are never merged, because a stale report would then overrule what the client can see.

E2. A fact euripos reports as unknown is planned as metered, as a missing report is (:rule[P2]).

E3. No product decision moves. euripos never learns what a request is for, and never holds one back on Capsule's behalf.

:::

The move waits for nothing on this page, and nothing here waits for it. Reports from the native apps are built first, on today's snapshot.

## Connection Classes

The set is closed. No operating system reports `adverse`. It is derived from repeated resets and stalls in a sliding window and dropped after a clean run.

::source{file="capsule-sdk/src/net.rs" symbol="ConnectionClass"}

:::rules[Classes]{complete}

C1. The class follows from the report in a fixed order: no path, then data saver, then expensive or not explicitly unmetered, then unmetered. An offline path is never promoted to adverse.

C2. Every consumer reads the class from the one snapshot, the cache budget included.

:::

## Path Snapshot

A report carries cost, reachability, interface, power, thermal state and how long the app may run.

:::rules[The snapshot]{complete}

P1. The SDK never probes the network itself. This ends for path facts with :rule[E1].

P2. Until the first report a session plans as reachable and metered, so a shell that forgets to report loses bulk transfer instead of spending a user's data. Only a desktop shell or the command line may report unmetered without a signal from the system.

P3 (planned #1799). Every native client reports once when a session opens, before any transfer, and again whenever a listener fires.

P4. Each report is stamped with a generation, which advances only when reachability, interface or cost changes. Power, heat and execution change the plan and never the path.

P5. A new generation starts with fresh connections and a reset detector, and an outcome observed on a replaced path is dropped.

P6. A change that narrows the plan stops work the new plan forbids, which re-plans and resumes from what the server holds, so it costs at most the bytes in flight.

:::

:::rules[The plan]{complete}

L1. The plan is a pure function. The server is not in the loop, and its advice can only lower a window.

L2. No path, or a critical thermal state, runs nothing.

L3. Anything but an unmetered and well-behaved link holds the bulk tiers, as do low power, a serious thermal state and a background deadline under a minute. The index tier still runs.

L4. Low power and a serious thermal state narrow a lane to one session.

L5. The user's force-sync lifts a hold on cost or link behaviour, and a rule that allows a backup lifts one on cost. Neither lifts one on the path, power, heat or a background deadline, which the plan therefore names first.

:::

::source{file="capsule-sdk/src/net/path.rs" symbol="Hold"}

## Admission and Priority

The layer sits at the transport seam, so a hand-written path cannot skip it and a change of backend keeps it. It reads the request's class, the snapshot and the user's policy, and answers send, hold, ask or refuse.

:::rules[Admission]{complete}

A1. Every request has a class, the user's rule for that class decides, and an upload tier opens by the same rule. The SDK maps each generated operation to a default, a test fails on an operation that has none, and an operation that serves several classes defaults to its most restrictive one, which the caller may raise. A caller says what a transfer is for; it never says that a transfer is allowed.

A2. Interactive requests are the ones a person waits on: sign-in, a feed page, a control operation, a single metadata record. They keep their class inside a transfer of another, so a token refresh is not dropped with it. Bulk requests carry the priority of the transfer scheduler ([](/design/transfer/download/)).

A3. The policy is allow, ask or deny per class and connection class. Unmetered allows everything, adverse holds the bulk classes and offline holds everything, whatever the policy says. A bulk class that is denied is held, and any other is refused, because someone is waiting for the answer. The defaults for the two cost classes are the table below.

A4. Ask raises one event per user action or batch, naming the class, the count, the estimated bytes and the connection class. The answers are once, always on this kind of network, and not now. A consent covers that batch on the current path generation and no other. One question is open at a time, it closes when its path is gone, and with nobody listening the work waits. A push is the exception: it raises no question yet, so a `backup` rule of ask holds it until :rule[A7] ([#1799](https://github.com/Capsulsaurus/Capsule/issues/1799)).

A5. In the background, ask is hold.

A6. Held and refused work is counted and shown as waiting, never dropped in silence. A single request that did not leave is listed by its class and operation until one like it is sent.

A7. Force-sync answers once for every bulk class on the current generation. On the command line it is `capsule push --spend-data`; the apps offer none yet ([#1799](https://github.com/Capsulsaurus/Capsule/issues/1799)).

A8. Cancellation is per request. When the reason for a request goes, or its path stops allowing it, its body stream is dropped at once and a resume reads server truth. What costs little is finished once started.

A9. A web page has only what the browser reports. It asks before an upload the visitor started, a retry included, when the browser says the data saver is on or the link is cellular, and does not ask where the browser reports nothing.

:::

| Class                                         | Metered | Data saver            |
| --------------------------------------------- | ------- | --------------------- |
| Interactive, and index-tier records           | allow   | allow                 |
| Visible and near-view thumbnails and previews | allow   | allow, thumbnail only |
| Original the user asked for                   | ask     | ask                   |
| Prefetch, bulk reconciliation, backup         | deny    | deny                  |

## Validation

`path/tests.rs::the_plan_matches_every_golden_row`, `path/tests.rs::the_plan_is_pure`, `path/tests.rs::force_sync_lifts_only_cost_and_adverse_holds`, `path/tests.rs::only_reachability_interface_or_cost_is_a_new_path`, `path/tests.rs::a_new_path_advances_the_generation_and_resets_the_detector`, `path/tests.rs::an_outcome_on_a_replaced_path_is_dropped` and `path/tests.rs::a_new_generation_builds_a_new_client` cover the snapshot and the plan. `net/tests.rs::signals_map_to_the_expected_class` and `net/tests.rs::offline_is_never_promoted_to_adverse` cover the classes.

`capsule-sdk/src/net/admission/tests.rs` covers admission: every operation has one class, the policy is the table above, a request the path does not allow never leaves, and a body in flight ends when the path narrows. `capsule-sdk/src/ffi/tests.rs::ffi_push_asset_honours_the_users_rule_for_backup` covers the rule in a push. `capsule-sdk/src/ffi/tests.rs::ffi_push_asset_plans_from_the_reported_path` covers an unreported path, `capsule-cli/src/network/tests.rs` the command line's question, and `capsule-web/src/lib/connection.test.ts` what a page asks about.

Nothing tests a native app's reports.

## Gaps

The native apps' reports and their dialog ([#1799](https://github.com/Capsulsaurus/Capsule/issues/1799)), until which they fetch originals without asking, and the move to euripos ([#1709](https://github.com/Capsulsaurus/Capsule/issues/1709)). The command line keeps the user's rules in its own settings file, and no client syncs them.
