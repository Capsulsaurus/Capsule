---
title: Account Activity Log
description: The durable record of an account's security events, what it may hold, and how it can lose some
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:55ab3d075d022a6da6ef17ae5dc522254e1bbbc43127a87fb89108a4de8f956a
  basis: sha256:d86f309c44ab52bf0636d90a09b9c4ee3520bc39c90d57bd9385901c9e9b1a98
governs:
  - capsule-server/src/activity
  - capsule-server/src/routes/activity.rs
---

A user who sees an unfamiliar session wants to know whether it was theirs, and what else was done. The activity log is the owner's record of what was done to and with the account on this server: sign-ins, sign-outs, revocations, changes of credentials, device enrollment, and the links that open the account to someone else. It is not the provenance chain ([](/design/cryptography/provenance/)), which signs changes to library data, and not the moderation record ([](/design/moderation/#the-moderation-record)), which says what an operator did.

## Threat

A log of security events is an attractive target and a possible leak. It must not disclose content, or that an address has an account. Someone who floods it must not be able to push out the evidence of what they did. And keeping it must never block the act it records, or an outage of the log becomes an outage of signing out.

**The log can lose events, by design.** An event is written after the action, and a store that cannot record it loses the event and lets the action stand. Events written off the response path are dropped past a bound, and when the server stops. The age and count bounds remove old ones. Coalescing lives in memory, so a restart may write an event again. The operator with the database can read and change the table. It is a record for the user and no proof against the operator.

Today it also lacks events that its design calls for: a lineage revoked for reuse ([#1438](https://github.com/Capsulsaurus/Capsule/issues/1438)) and an operator's revocation ([#1440](https://github.com/Capsulsaurus/Capsule/issues/1440)).

## Design

```mermaid title="From an act to an event"
flowchart LR
    A[Act happens] --> K{Kind}
    K -->|the account's own act| W[Write, after the act]
    K -->|refused sign-in| C1[Coalesce per hour] --> D[Write off the response path]
    K -->|blob served to a link or peer| C2[Coalesce per link or peer] --> D
    W --> B[Bound: 90 days, 1,000 events]
    D --> B
    B --> R[Owner reads, newest first]
    A --> Q[Request log, every attempt]
```

## Invariants

:::rules[The log]{complete}

I1. An account reads its own log and nobody else's, over a route with no account parameter. There is no admin read over HTTP.

I2. An event is never updated and leaves only by the retention bound, never by a user or a request.

I3. An event carries identifiers the server already holds and no content: no album name, caption, label, file name, content address or key. It carries no client address and no user agent. The request id ties it to the operator's request log, which holds those for as long as the operator keeps it.

I4. Recording never refuses the act. An event that cannot be recorded is logged as an error with its fields.

I5. Recording never discloses an account. A refused sign-in is recorded only for an address that has an account, and off the response path, so the answer and its timing are those of an unknown address.

I6. The set of kinds is closed per server version. A client renders a kind it does not know as a generic entry and never refuses the listing.

:::

## Events

The kinds and what each is written for are in the code. The subject of an event is the session, link or peer it is about.

::source{file="capsule-server/src/activity/mod.rs" symbol="ActivityKind"}

Not recorded, and this list is complete: a sign-in against an address with no account, a refused re-authentication or password change, the account's own and its members' downloads on this server, a first escrow and the identity and album-key slots beside it, and token refresh.

:::rules[Account events]{complete}

E1. Every fetch of the master-key escrow or the sealed identity is recorded, with which one and the fetching session, and never the bytes.

E2 (planned #1374). A sign-in refused by the address delay is recorded as throttled. It replaces the event for a locked account, which the server writes today.

E3 (planned #1438). A lineage revoked for reuse records one event per closed session.

E4 (planned #1440). An operator's revocation of every session is recorded.

E5. A provider identity that the operator linked to the account is recorded, once per link or move.

:::

## Retention

Anyone who knows an address can cause refused sign-ins, and anyone with a link can cause serving. Without a bound, either would push the account's older events out within minutes. Both are therefore coalesced.

:::rules[Bounds]{complete}

R1. A log keeps events for 90 days and at most 1,000, whichever comes first. Recording one deletes the account's events beyond either bound, in the same operation, and a read never returns an expired one.

R2. Expired rows of an account that records nothing more are deleted by the operator's sweep in bounded batches. A dry run, the default, deletes nothing. The sweep never deletes an event inside the window.

R3. A refused sign-in is written at most once an hour per account and kind, and later ones are counted into it. Every attempt is still in the request log. Such a flood adds at most two events an hour, so it needs weeks to displace the rest.

R4. Writes off the response path are bounded in number. One past the bound is dropped and logged as an error with its fields. A stopping server waits a few seconds for those in flight.

R5. Coalescing is per process, decides nothing about an answer, and holds a bounded number of open windows, in separate sets for sign-in and serving, so serving can never crowd a sign-in out.

:::

::source{file="capsule-server/src/activity/mod.rs" symbol="MAX_EVENTS_PER_ACCOUNT"}

## Serving

A viewer paging an album fetches one blob per thumbnail. What matters to the owner is that serving started, when, and through which link.

:::rules[Serving events]{complete}

S1. The first delivery of bytes in an hour through a share link, or to a peer under a capability, writes one event that names the link or peer. Later ones in that hour are counted and not written. A revalidation, a refused range and a refused fetch record nothing.

S2. An account's serving names at most 8 links and peers an hour. Further ones share one unnamed event per kind. Serving thus adds at most ten events an hour, and displacing an earlier event takes about four days of it.

S3. A serving event names nothing about what was read: no address, album or size.

S4. No blob request makes a store write of its own or waits on one.

:::

## Failure handling

| Failure                             | Effect                                                         |
| ----------------------------------- | -------------------------------------------------------------- |
| Store cannot record                 | Event lost and logged; the act stands                          |
| Store down during a refused sign-in | The answer is unchanged                                        |
| Restart                             | Open windows are forgotten, so the next event is written again |
| Flood of the count bound            | Older events leave the log; the request log still has them     |

## Validation

`activity.rs::an_account_reads_only_its_own_log`, `activity.rs::an_unknown_address_records_nothing`, `escrow.rs::every_fetch_of_the_recovery_blobs_is_in_the_owners_log`, `activity.rs::a_refused_sign_in_is_answered_the_same_when_the_log_is_down`, `activity.rs::a_refused_sign_in_is_answered_without_waiting_for_its_write`, `share.rs::serving_a_links_blobs_leaves_one_event_per_window_naming_the_link_only` and `federation.rs::a_peers_fetches_land_in_the_owners_log_once_per_window_naming_the_peer_only`. Both stores pass one suite, `capsule-server/src/activity/conformance.rs`.

`activity.rs::a_sign_in_to_a_locked_account_is_recorded_against_it` pins the event that :rule[E2] replaces.

## Gaps

:rule[E2] to :rule[E4].
