---
title: Adverse networks
description: Retry, stall bounds, server advice and packet marking on networks that lose, stall and interfere
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:061fc68033c48bb19fe82158a2568b249f18929e3b5f7ddf2de8bf844dcba55f
  basis: sha256:f94216022ce8c9918b7f146702a90919bc5ec5ad3d3cf536e77d6be9c730197a
governs:
  - capsule-sdk/src/net.rs
  - capsule-sdk/src/upload/advice.rs
  - capsule-server/src/upload/advice.rs
---

Some networks work badly in ways that look like failure: hotel portals, congested carriers, trains, national firewalls. A client on such a path must become slower and must not become wrong. It must also not become part of the problem by retrying in step with every other client of a struggling server.

## Risk

A transfer that only succeeds when a connection lives long enough never succeeds on a path that resets every minute. A client that cuts on total time cuts a slow and steady transfer. A queue that retries each item independently turns one failing server into thousands of requests. Capsule does not try to circumvent blocking. On a persistently bad link the remedies are a server in the region or handing originals to a better-connected device ([](/design/peering/#delegation)).

## Design

Every transfer is a series of short requests, each idempotent and each resumable from what the other side holds. Losing one costs at most a chunk or a window. Errors are classified before anything is retried, and retries are paid for twice: from the item's own cap and from a budget the whole lane shares.

```mermaid title="After a request fails"
flowchart TD
    E[Failure] --> K{Class}
    K -->|transport, 5xx, 408, 425, 429| B{Item cap and lane budget left?}
    K -->|coded refusal with a recovery action| A[Do that action]
    K -->|other refusal| T[Stop, visible]
    B -->|yes| W[Wait: full jitter, at least Retry-After] --> R[Resume from server truth]
    B -->|no| T
```

## Adverse-Network Posture

:::rules[Bad paths]{complete}

A1. No long-lived stream is needed for correctness. Any push optimization keeps the paged feed as a fallback.

A2. A transfer is cut on a stall, meaning no bytes for a bound, and never on total duration, and then resumes. The client bounds every body it sends and receives, and the server bounds a body it reads.

A3. Once a request body is sent, the client waits for the response under a separate and longer bound, which covers the server's write and sync to disk. A finalization that is still running is polled and is not a stall.

A4. While the link is adverse, fetches use bounded range windows and uploads a shorter target request duration.

A5. Racing happens only at dial. A request is never sent twice in parallel.

:::

::source{file="capsule-sdk/src/net.rs" symbol="ADVERSE_RANGE_WINDOW"}

## Retry Policy Classes

Every retrying surface declares one of three classes.

::source{file="capsule-sdk/src/net.rs" symbol="RetryClass"}

:::rules[Retry]{complete}

R1. Every class backs off exponentially with full jitter, waits at least what the server asked for, gives up into a state the user can see, and never loops without waiting.

R2. Transport failures, `5xx`, `408`, `425` and `429` are retryable. A contract refusal is terminal unless the recovery matrix of [](/design/transfer/upload/) names an action for it.

R3. Besides each item's cap, each server lane holds one shared retry budget, so a server that fails every request costs a bounded number of retries and not one ladder per queued item.

:::

::source{file="capsule-sdk/src/net.rs" symbol="DEFAULT_LANE_RETRY_BUDGET"}

## Server Advice

A server can tune clients it cannot redeploy. It sends one structured header (RFC 9651) when a session is created and when its state is read: a suggested chunk size, in-flight sessions per lane, in-flight ranges per session, and how long the advice holds. Advice is a hint from an untrusted party, so a client may only be made more modest by it.

:::rules[Advice]{complete}

S1. The client clamps every member into compiled bounds, uses its own default for a member that is absent or unreadable, and ignores members it does not know.

S2. A window can only lower the client's own. Advice past its lifetime is dropped, except a session's range count, which is fixed for the session.

S3. No advice weakens an integrity check, exceeds a memory, disk or retry budget, overrides the user's cost choices, or outlasts the time the operating system granted. None of those are server-configurable.

S4. A new member is optional, and an older client that ignores it is no worse off.

:::

The server advises one range per session today, so parallel ranges within one session are not in use.

## Packet Marking

A home router can let backup traffic yield to a video call, if the packets say so. Bulk sockets can carry the Lower Effort mark of RFC 8622. Most access networks strip it, so nothing depends on it.

:::rules[Marking]{complete}

M1. The peering channel's sockets are marked on both ends, before their first byte, by the field of the family the socket carries.

M2. Marking is best effort. A platform that refuses leaves the socket unmarked, and the transfer proceeds unchanged.

M3. Interactive traffic and the server are never marked.

M4 (planned #1099). HTTP bulk connections are marked too, once the transport backend offers a hook before connect. Capsule does not reimplement the connector to reach the socket.

:::

## Validation

`net/tests.rs::backoff_stays_bounded_jitters_and_gives_up`, `net/tests.rs::errors_are_classified_before_any_retry`, `net/tests.rs::a_lane_retry_budget_bounds_the_retries_of_every_item`, `net/tests.rs::a_slow_but_steady_request_is_never_cut`, `net/tests.rs::a_request_whose_body_stops_moving_is_cut_as_stalled`, `net/tests.rs::a_sent_request_with_no_answer_is_cut_at_the_response_wait`, `net/tests.rs::the_response_wait_outlasts_the_stall_bound`, `path/tests.rs::fresh_advice_only_lowers_the_windows` and `path/tests.rs::stale_advice_falls_back_to_the_bounds_except_ranges`. The re-dial of a severed peer: `capsule-cli/src/peer/tests.rs::a_redial_waits_as_the_bulk_transfer_class_says` and `capsule-cli/src/peer/tests.rs::a_session_is_redialed_max_redials_times_in_all`. Marking: `net/tests.rs::an_ipv4_socket_is_marked_lower_effort` and `net/tests.rs::an_ipv6_socket_is_marked_lower_effort`.

All of these are scripted faults in one process. No test runs a transfer over a real impaired link in the ordinary suite.

## Gaps

[#1099](https://github.com/Capsulsaurus/Capsule/issues/1099).
