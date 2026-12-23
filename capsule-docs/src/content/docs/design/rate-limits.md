---
title: Rate limits
description: The budgets the server enforces, how each is charged, and what happens when the counter store fails
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:93f0dedccf76a72a0f42d40d0dfd43adc6df4606cd9449023849bf7a029023ac
  basis: sha256:18d305d00d3a9302cf4670ff2051fa87447f62eb145ffb3d689a249d9deccaca
governs:
  - capsule-server/src/counter
  - capsule-server/src/client_addr.rs
---

Some requests are guesses: a password, a code, an unguessable address. Others are expensive: a re-hash of a whole blob, a page pulled from a peer. A budget bounds how many of either one caller gets. It is a security control only where the key it counts by cannot be renewed by the caller.

## Threat

An attacker sends many requests from one address, from many addresses or under many accounts, and picks every value in them. A limiter keyed on such a value gives each request a fresh budget. A limiter that reads, decides and then counts admits every request of a burst. A limiter that fails open is switched off by loading its store.

Two limits are stated first. **Not every budget this site describes exists, and no test pins every budget to a row of documentation or every row to a budget.** The embedded code below is the list that is enforced. The planned rules are the ones that are not. And the windows are fixed, so a caller can spend up to twice a budget across a window boundary. Where that would matter, the number is halved.

## Design

A budget is a limit and a window, declared once in code. A key names what is counted. One operation charges and decides. Each kind of key has its own partition with its own ceiling, so a flood that fills one refuses new callers of that surface only.

```mermaid title="Charging a request"
flowchart LR
    Q[Request] --> V{Key from caller input?}
    V -->|valid| S[Charge source]
    V -->|invalid| F[One fixed bucket]
    S --> T[Charge target or account]
    T -->|admitted| W[Do the work]
    T -->|spent| L[429 with Retry-After]
    S -->|partition full| C[429 at capacity]
    S -->|store unreachable| E[Refuse]
```

## Rules

:::rules[How a budget is charged]{complete}

R1. A charge and its decision are one atomic operation. A budget is charged before the work it protects, on every attempt whatever the outcome, so a caller who guesses right on the last try has paid for every try.

R2. A key derived from caller input is built only after the input is validated, or goes to one fixed bucket.

R3. Each kind of key has its own partition and ceiling. A full partition refuses keys it does not hold yet and keeps counting the ones it does.

R4. A source is the client address resolved through the proxies the deployment trusts: an IPv4 address or an IPv6 `/64`, because one subscriber is routinely handed a whole `/64`. Without a named proxy, no forwarding header is believed.

R5. Where an anonymous route has a per-source and a per-target budget, the source is charged first, so one caller cannot spend a bucket that others share. An upload charges the account first and then the source.

R6. Windows are measured on the server's clock and never the database's.

R7. Every budget is counted in PostgreSQL, one count across replicas, except the two per-chunk throughput budgets. Those protect disk and CPU rather than a secret and are counted in the process that owns the upload's stage ([](/design/filesystem/server/)).

R8 (planned #1542). A new route names the budget that bounds it, and a test pins every key to a documented budget and every documented budget to a key.

:::

Behind a proxy the operator must name it, or every client shares the proxy's budget ([](/guides/self-hosting/)).

## What is enforced

The number, the window and the argument for each are in the code, which is the only copy. Every variant of the key is charged somewhere.

::source{file="capsule-server/src/counter/mod.rs" symbol="CounterKey"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="REGISTRATION_SOURCE"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SIGN_IN_SOURCE"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SIGN_IN_ADDRESS"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SIGN_IN_DEVICE"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SESSION_REAUTH"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SECOND_FACTOR"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SECOND_FACTOR_ACCOUNT"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="ENROLLMENT_REDEMPTION"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SHARE_SOURCE"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SHARE_LINK"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SHARE_SOURCE_KIBIBYTES"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="SHARE_LINK_KIBIBYTES"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="DROP_SOURCE"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="DROP_LINK"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="UPLOAD_SESSIONS"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="DEEP_VERIFY_KIBIBYTES"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="PEER_REQUESTS"}

A signed-in route without a budget is bounded by its structural caps: body size, live sessions, slots and quota. Three routes that need no session have no budget either: token refresh, the provider callback and the device-grant poll. The rules below close that gap.

## The numbers

Each rule states a budget. One marked planned is not enforced yet. The numbers are the design's starting point.

:::rules[Budgets]{open="numbers are unmeasured"}

B1. Login, re-authentication and password change share 60 attempts per source per 15 minutes. A presented address has 5 free failures, then a delay doubling from 1 second to 15 minutes that decays after 24 hours. A sign-in device token has 10 failures per 24 hours. Re-authentication and password change have 5 failures per session per 15 minutes.

B2. Checking a TOTP code is 5 per ceremony per 5 minutes on every route that checks one, and 10 an hour per account across them. A ceremony is a login challenge, or the session that confirms or removes a factor. Beginning an enrolment is 10 an hour per account.

B3 (planned #1542). Refreshes are 20 an hour per lineage, and global sign-out challenges 10 an hour per account.

B4 (planned #1542). Beginning a provider sign-in is 10 a minute per source, charged before the shared buckets, and the callback 30 a minute per source.

B5 (planned #1542). Issuing an enrollment code is 10 an hour per account. Redeeming one is 10 a minute per source, charged before the shared bucket. The relay is 120 a minute per channel, with at most 16 payloads in a mailbox.

B6 (planned #1542). Fetching the escrow or the sealed identity is 10 an hour per account.

B7. Deep verification is charged by bytes, blob by blob: 16 GiB re-read an hour, at most 100 assets a request, and 64 MiB for a signed attestation. Releasing an original needs one deep verdict each, so a request count would throttle honest use and not cost. An original larger than the window is admitted alone, so none is ever unreleasable.

B8. Ciphertext served through a share link is charged its length, a range the length of the range: 4 GiB an hour per source, then 16 GiB an hour per link, both configurable. A delivery that does not fit is refused before its first byte.

B9 (planned #1296). Starting a trusted-contact claim is 3 per 24 hours per claiming account, with at most 5 open claims per target. A blocked claim cannot be restarted by the same contact for 7 days.

:::

## When the Counter Store Fails

Every shared budget fails closed. The counters live in the same database as accounts, sessions and directories, so they add no point of failure of their own: without PostgreSQL there is nothing to sign in to. There is deliberately no degraded mode for sign-in or writes. Availability is bought with a database replica and failover, not with a second store. A restore brings counters and sessions back with everything else. During an outage a client keeps its local library fully usable and queues its writes ([](/design/local-gallery/)).

:::rules[Failure]{complete}

F1. An unreachable counter store refuses the request.

F2. That refusal is `503` with the surface's unavailable code and `Retry-After`.

F3. A full partition is `429` with an at-capacity code and a retry time, because it is the limiter working and not an outage.

F4. Discovery and the version endpoint answer without the database.

:::

## Validation

The counter contract runs against both stores: `counter/conformance.rs::concurrent_hits_admit_exactly_the_budget` and `counter/conformance.rs::a_window_admits_exactly_its_budget_and_then_refuses`. `counter/split/tests.rs::only_the_per_chunk_throughput_budgets_are_process_local` pins :rule[R7]. `client_addr/tests.rs::a_spoofed_forwarded_for_from_an_untrusted_peer_is_ignored` and `auth.rs::an_ipv6_source_is_limited_per_slash_64` cover :rule[R4]. `share.rs::a_saturated_limiter_partition_is_a_429_and_not_an_outage` covers :rule[F3]. `storage.rs::the_deep_budget_throttles_the_deep_half_and_keeps_the_structural_one` covers :rule[B7] and `share.rs::served_bytes_are_limited_per_source_and_then_per_link` covers :rule[B8]. `conformance.rs::an_unreachable_store_is_503_with_retry_after_on_every_route` covers :rule[F2].

`counter/tests.rs::every_budget_is_declared_in_one_place` checks the relation of a few numbers. It does not enumerate the budgets, despite its name.

## Gaps

The planned rules above.
