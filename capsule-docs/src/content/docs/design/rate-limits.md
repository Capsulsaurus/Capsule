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

One limit is stated first. The windows are fixed, so a caller can spend up to twice a budget across a window boundary. Where that would matter, the number is halved.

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

R1. A charge and its decision are one atomic operation. A budget is charged before the work it protects, on every attempt whatever the outcome, so a caller who guesses right on the last try has paid for every try. The one exception is a password check that reaches no decision (:rule[design/authentication#L8]).

R2. A key derived from caller input is built only after the input is validated, or goes to one fixed bucket.

R3. Each kind of key has its own partition and ceiling. A full partition refuses keys it does not hold yet and keeps counting the ones it does.

R4. A source is the client address resolved through the proxies the deployment trusts: an IPv4 address or an IPv6 `/64`, because one subscriber is routinely handed a whole `/64`. Without a named proxy, no forwarding header is believed.

R5. Where an anonymous route has a per-source and a per-target budget, the source is charged first, so one caller cannot spend a bucket that others share. An upload charges the account first and then the source.

R6. Windows are measured on the server's clock and never the database's.

R7. Every budget is counted in PostgreSQL, one count across replicas, except the two per-chunk throughput budgets. Those protect disk and CPU rather than a secret and are counted in the process that owns the upload's stage ([](/design/filesystem/server/)).

R8. A new route names the budget that bounds it, and a test pins every key to a budget in the table below and every row of the table to a key.

:::

Behind a proxy the operator must name it, or every client shares the proxy's budget ([](/guides/self-hosting/)).

## What is enforced

The number, the window and the argument for each are in the code, which is the only copy.

| Budget                            | What it bounds                                                 |
| --------------------------------- | -------------------------------------------------------------- |
| `REGISTRATION_SOURCE`             | registrations from one source                                  |
| `SIGN_IN_SOURCE`                  | passwords presented from one source                            |
| `SIGN_IN_ADDRESS`                 | failed sign-ins at one address, by a growing wait              |
| `SIGN_IN_DEVICE`                  | passwords presented by one device that has signed in before    |
| `SESSION_REAUTH`                  | passwords presented on one session                             |
| `SECOND_FACTOR`                   | codes tried in one ceremony                                    |
| `SECOND_FACTOR_ACCOUNT`           | codes tried against one account                                |
| `SECOND_FACTOR_SPENT`             | uses of one code, which is one                                 |
| `SECOND_FACTOR_ENROLMENT`         | second-factor enrolments begun by one account                  |
| `REFRESH_LINEAGE`                 | token refreshes of one lineage                                 |
| `SIGN_OUT_CHALLENGE`              | global sign-out challenges for one account                     |
| `OIDC_BEGIN_SOURCE`               | provider sign-ins begun from one source                        |
| `OIDC_AUTHORIZE`                  | provider sign-ins begun for one admitted redirect host         |
| `OIDC_AUTHORIZE_REFUSED`          | provider sign-ins begun with a refused redirect, in one bucket |
| `OIDC_DEVICE`                     | device-code sign-ins begun, in one bucket                      |
| `OIDC_CALLBACK_SOURCE`            | provider callbacks from one source                             |
| `ENROLLMENT_ISSUE`                | device-add codes issued to one account                         |
| `ENROLLMENT_REDEEM_SOURCE`        | device-add codes presented from one source                     |
| `ENROLLMENT_REDEMPTION`           | device-add codes presented in one spelling, in one bucket      |
| `ENROLLMENT_REDEMPTION_MALFORMED` | presented codes of neither spelling, in one bucket             |
| `ENROLLMENT_RELAY`                | relay operations on one channel                                |
| `RECOVERY_FETCH`                  | fetches of one account's escrow                                |
| `SHARE_SOURCE`                    | share-link requests from one source                            |
| `SHARE_LINK`                      | requests to one share link                                     |
| `SHARE_SOURCE_KIBIBYTES`          | share-link bytes served to one source                          |
| `SHARE_LINK_KIBIBYTES`            | bytes served through one share link                            |
| `DROP_SOURCE`                     | guest uploads begun from one source                            |
| `DROP_LINK`                       | guest uploads begun through one link                           |
| `UPLOAD_SESSIONS`                 | uploads begun by one account                                   |
| `UPLOAD_SESSIONS_SOURCE`          | uploads begun from one source                                  |
| `UPLOAD_CHUNKS`                   | chunks sent by one account                                     |
| `UPLOAD_CHUNKS_SOURCE`            | chunks sent from one source                                    |
| `DEEP_VERIFY_KIBIBYTES`           | bytes re-read for one account                                  |
| `CAPABILITY_MINTS`                | federation capabilities minted by one account                  |
| `PEER_REQUESTS`                   | reads by one peer server                                       |
| `PEER_REQUESTS_PROBATION`         | the same, for a peer on probation                              |
| `PEER_KIBIBYTES`                  | bytes served to one peer server                                |
| `PEER_KIBIBYTES_PROBATION`        | the same, for a peer on probation                              |
| `PEER_PULL_ERRORS`                | invalid input pulled from one peer                             |
| `PEER_PULL_ERRORS_PROBATION`      | the same, for a peer on probation                              |
| `PEER_PULL_CPU_MILLIS`            | time spent validating one peer's input                         |
| `PEER_PULL_CPU_MILLIS_PROBATION`  | the same, for a peer on probation                              |
| `FEDERATED_REPORTS`               | reports by one peer against one account                        |
| `PEER_REPORTS`                    | reports by one peer against any account                        |
| `FEDERATED_INTAKE`                | signed reports accepted from one peer                          |
| `FEDERATED_REPORT_NONCE`          | uses of one report's nonce, which is one                       |
| `FEDERATED_REQUEST_NONCE`         | uses of one signed request's nonce, which is one               |
| `FEDERATED_HINTS`                 | pull hints from one peer                                       |
| `FEDERATED_HINT_NONCE`            | uses of one hint's nonce, which is one                         |
| `DROP_PROOF_NONCE`                | uses of one passphrase proof's nonce, which is one             |

::source{file="capsule-server/src/counter/mod.rs" symbol="CounterKey"}

::source{file="capsule-server/src/counter/budgets.rs" symbol="ENROLLMENT_REDEMPTION"}

A signed-in route without a budget is bounded by its structural caps: body size, live sessions, slots and quota. Polling a device-code sign-in needs no session and has no budget here. Its handle cannot be guessed, and one handle is answered at most once per polling interval ([](/design/oidc/)).

## The numbers

Each rule states a budget. One marked planned is not enforced yet. The numbers are the design's starting point.

:::rules[Budgets]{open="numbers are unmeasured"}

B1. Login, re-authentication and password change share 60 attempts per source per 15 minutes. A presented address has 5 free failures, then a delay doubling from 1 second to 15 minutes that decays after 24 hours. A sign-in device token has 10 failures per 24 hours. Re-authentication and password change have 5 failures per session per 15 minutes.

B2. Checking a TOTP code is 5 per ceremony per 5 minutes on every route that checks one, and 10 an hour per account across them. A ceremony is a login challenge, or the session that confirms or removes a factor. Beginning an enrolment is 10 an hour per account.

B3. Refreshes are 20 an hour per lineage, and global sign-out challenges 10 an hour per account.

B4. Beginning a provider sign-in is 10 a minute per source, charged before the shared buckets, and the callback 30 a minute per source.

B5. Issuing an enrollment code is 10 an hour per account. Redeeming one is 10 a minute per source, charged before the shared bucket. The relay is 120 posts and drains a minute per channel, with at most 16 payloads in a mailbox.

B6. Fetching the escrow is 10 an hour per account. Its status holds nothing to guess at and has no budget of its own.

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

The counter contract runs against both stores: `counter/conformance.rs::concurrent_hits_admit_exactly_the_budget` and `counter/conformance.rs::a_window_admits_exactly_its_budget_and_then_refuses`. A refund takes back one charge and never a later one: `counter/conformance.rs::a_refund_takes_back_one_charge_and_no_other`, `counter/conformance.rs::a_late_refund_forgives_no_later_charge` and `counter/conformance.rs::a_refunded_attempt_leaves_the_run_as_it_was`. `counter/split/tests.rs::only_the_per_chunk_throughput_budgets_are_process_local` pins :rule[R7]. `client_addr/tests.rs::a_spoofed_forwarded_for_from_an_untrusted_peer_is_ignored` and `auth.rs::an_ipv6_source_is_limited_per_slash_64` cover :rule[R4]. `share.rs::a_saturated_limiter_partition_is_a_429_and_not_an_outage` covers :rule[F3]. `storage.rs::the_deep_budget_throttles_the_deep_half_and_keeps_the_structural_one` covers :rule[B7] and `share.rs::served_bytes_are_limited_per_source_and_then_per_link` covers :rule[B8]. `conformance.rs::an_unreachable_store_is_503_with_retry_after_on_every_route` covers :rule[F2].

`counter/tests.rs::every_key_has_a_documented_budget_and_every_documented_budget_a_key` pins :rule[R8] in both directions, against the code and the table above. The budgets of :rule[B3] to :rule[B6] are covered by `auth.rs::refreshes_are_budgeted_per_lineage`, `revoke.rs::challenges_are_budgeted_per_account`, `oidc.rs::beginning_and_calling_back_are_budgeted_per_source`, `enroll.rs::a_device_add_is_budgeted_at_every_step` and `escrow.rs::recovery_fetches_are_budgeted_per_account`. `store/conformance.rs::relayed_payloads_drain_in_order_and_by_direction` holds the mailbox bound against racing posts.

## Gaps

The planned rule above.
