---
title: Federation pull
description: How a server fetches from a peer, checks what it got, bounds the cost and survives failure
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:fbe674d79111f75b31836d0a51ea7b0b8f120f72ebb7bf1792dc0cb616c796cb
  basis: sha256:b6b292e7b2fdc7aacb321d1e4606d18d2896cd5368274c92d85bceff94812ba1
governs:
  - capsule-server/src/federation/pull.rs
  - capsule-server/src/federation/pull
  - capsule-server/src/federation/hints.rs
  - capsule-server/src/federation/rejected_hashes.rs
  - capsule-server/src/federation/breadcrumbs.rs
  - capsule-server/src/routes/hints.rs
  - capsule-server/src/routes/subscriptions.rs
---

When a member subscribes to an album on another server, their own server has to fetch it, repeatedly, from a machine it does not trust. This page is that receiving half. Trust, capabilities and signatures are on [](/design/federation/).

## Threat

The peer chooses every byte it returns. It may send malformed or huge input, old state presented as new, an endless feed, or valid input in quantities meant to exhaust storage or processor time. It may be slow on purpose. It may try to learn which albums this server follows, or to make a refusal vanish from the record.

Three limits apply:

- The server cannot verify signatures of writers on a pull (invariant 7), because a capability does not reach their directories. Each receiving client does.
- A hint is best effort. One that is lost, or an album that changed while its home server was restarting, is at most one interval behind.
- The consent gate for untrusted servers (:rule[V6]) does not exist. The command line shows the degraded mark (:rule[F5]), and no app does.

## Design

The unit of work is a **job**: one local album subscription and its source peer. A worker inside the server runs due jobs under a lease, so two replicas never pull one job. One pull reads pages, then the blobs they need, validates, and commits a page whole or not at all.

```mermaid title="One job"
flowchart TD
    D[Due] --> B{Peer blocked or circuit open?}
    B -->|yes| S[Skip]
    B -->|no| C[Claim the lease]
    C --> U{CPU budget left?}
    U -->|no| Q[Queue to the window's end]
    U -->|yes| P[Fetch, validate]
    P -->|page passes| W[Write page]
    P -->|unreachable, timeout, 5xx| T[Back off]
    P -->|validation failure| V[Back off, spend error budget]
    P -->|over a subscriber's storage| O[Wait one interval]
    V -->|budget spent| X[Open the peer's circuit]
```

## Validation at the Boundary

Federation never loosens a rule. Every invariant the feed carries enough to check is checked again, and the list of what is and is not re-applied is kept with the code.

:::rules[Protocol — What a pull accepts]{complete}

V1. Everything a peer sends is validated before anything of it is written (invariants 20 and 25 of [](/design/threat-model/validation/)). A page that fails leaves no trace but its refusal.

V2. The protocol date is inside this server's window and equals the album's pin. Suite, digest length, sizes, action and timestamp drift are checked, and a manifest must decode in its one canonical encoding. Unknown keys inside a known schema are kept verbatim and never interpreted.

V3. A page names only the subscribed album, its sequence strictly increases, and it is no longer than asked for. A response past its bound and a cursor too long to keep are refused.

V4. A manifest the asset has already moved past, and a second create, are refused. A manifest beyond heads this server never saw is accepted, because the feed serves only the current one.

V5. An asset's epoch never regresses along its chain. A record that binds no metadata blob cannot replace or roll back the one the asset holds.

:::

:::rules[Capsule policy — Untrusted media]{complete}

V6 (planned #1614). Assets from a server the user has not trusted are not loaded without explicit consent. A client decodes them only in the sandboxed decoder ([](/design/clients/#sandboxed-decoder)).

V7. The server never decodes media.

:::

A peer on probation is read in smaller steps, must carry a manifest on every entry, and may use no manifest field this build does not know.

## Budgets on the receiving side

:::rules[Capsule policy — Receiving budgets]{complete}

B1. Cached blobs are charged to the receiving user's quota and to a caching budget per user and source peer, 25% of the user's hard limit by default. Every subscriber of an album is charged its blobs in full, once per blob and peer ([](/design/quota/)).

B2. A page that would take any subscriber past the budget writes nothing and waits one interval. It is not a failure and costs the peer nothing, because the peer did nothing wrong. Pages before it stay written.

B3. Validation time is charged per source peer, in milliseconds and at least one. A pull that overruns the window spends what is left, so the peer's other jobs read it as spent. A spent peer's jobs wait for the window's end, neither failed nor backed off.

B4. A pull is abandoned at a deadline that is half of its lease, so a live holder always finishes inside it. It counts as a transport failure and charges no processor time, and its back-off bounds how often a peer can cost a deadline's worth.

:::

## Egress Pull Worker

:::rules[Protocol — Transport]{complete}

E1. The worker runs only when the deployment federates. Every request goes to the peer's pinned origin over `https`, signed anew.

:::

:::rules[Capsule policy — Schedule]{complete}

E2. A job is claimed under a lease in the database beside its schedule. A holder whose lease lapsed and was claimed by another records nothing. Losing a schedule only makes a job due.

E3. A job runs every 15 minutes with a jitter of 20% either way. A blocked peer's jobs do not run.

E4. A failure backs off from 1 minute, doubling to 6 hours, with full jitter. A transport failure does only that.

E5. A validation failure also spends the peer's error budget. A spent budget, or one that cannot be charged, opens the peer's circuit for the back-off earned, and an opening never shortens one already open.

E6. A capability near its end is refreshed first. A successor is kept only if it verifies and names the same album, and an unsubscribe during the refresh stays an unsubscribe.

:::

::source{file="capsule-server/src/federation/pull.rs" symbol="PULL_LEASE"}

### Pull Hints

A home server may say that an album has news. The hint can only move a schedule, and answering it must not reveal which albums this server follows.

::source{file="capsule-server/src/federation/hints.rs" symbol="HintClaim"}

:::rules[Protocol — Hints]{complete}

H1. A hint names the job by the album and the signer, so a peer can hint only about albums pulled from it. It adds no job and changes nothing about what is pulled.

H2. The signature is the home server's operational key over canonical CBOR of the other fields and a context label that no other signature shares. It verifies in this order: bounds, addressed to this server and within 5 minutes, the pinned key and no block, the signature, the per-peer budget, and only then the nonce. Nothing is charged before the signature verifies.

:::

:::rules[Capsule policy — Acting on a hint]{complete}

H3. A hint brings a pull no closer than 1 minute after the last, never shortens a back-off or an open circuit, and is ignored from a peer on probation.

:::

:::rules[Protocol — Answering and sending hints]{complete}

H4. A verified and admitted hint gets one answer whether it moved a job, found it due, named a job this server does not hold or came from a peer on probation, and the store does the same work for each.

H5. When an album changes, its home server sends one hint to each peer that holds a live grant over it. It finds a change by comparing the album's sequence with the one it last saw, once every half minute, so a burst is one hint and no write waits on a peer. A hint that fails is not repeated, and that peer gets no other in the same round.

:::

## Soft-Fail Semantics

An event that fails validation is not applied, not shown and grants no authority. Forgetting it would let this server's view diverge from a peer that accepted it without anyone noticing.

:::rules[Capsule policy — Refusals]{complete}

F1. A refused stale revival's hash is remembered, in a table bounded by a count and an age that the operator can set. The row that was presented least recently goes first.

F2. The table is a correctness cache. The refusal rests on the heads the asset has moved past and not on the row, so eviction forgets only that it happened.

F3. Every refusal is also logged with the peer, album and hash, and counted against the peer's error budget, which eviction does not touch. A flood that cycles the table loses neither.

:::

## Robustness Against Connectivity Loss

:::rules[Capsule policy — Unreachable peers]{complete}

F4. An unreachable peer never removes an index entry. The job stays and is retried.

F5. A subscription says since when its pulls have failed, and after 30 days it is marked degraded. The time is kept with the subscription and not with the schedule, because a peer that is gone also stops renewing the capability, and the job then stops running. A fresh capability does not clear the mark. The next pull that succeeds does, and it validates everything as any pull does.

:::

## Federated Breadcrumb Index

For each pulled album the server keeps one small row per asset: hash, time, author, size and album. A client can list a remote album without fetching it.

:::rules[Capsule policy — Breadcrumbs]{complete}

I1. A breadcrumb is read from the asset's latest committed entry, so it is built only from validated input. An asset whose latest entry is a delete has none. Reads are paged.

I2. Only a live subscriber of the album reads it, and everyone else gets the answer for an album that does not exist.

I3 (planned #1770). Viewing a remote album promotes its assets into the normal indexing pipeline. Nothing is indexed wholesale beforehand.

:::

## Failure handling

A peer store that cannot answer runs nothing for that peer. An error budget the counter store cannot charge is read as spent, and a processor budget it cannot read defers the job. A stale cursor restarts the album from zero and keeps its heads, so a restart cannot be used to roll an asset back.

## Validation

Screening: `validate/tests.rs::a_refused_page_leaves_the_state_it_was_given`, `validate/tests.rs::a_successor_is_accepted_and_the_head_it_replaced_cannot_return`, `validate/tests.rs::a_second_create_for_a_held_asset_is_refused`, `validate/tests.rs::a_non_canonical_encoding_is_refused` and `validate/tests.rs::a_record_binding_none_that_skips_the_held_head_cannot_roll_back_its_metadata_blob`. Pull: `puller/tests.rs::a_page_that_fails_validation_writes_nothing_and_spends_the_error_budget`, `puller/tests.rs::every_request_goes_to_the_pinned_origin_presenting_a_signed_capability`, `puller/tests.rs::an_unsubscribe_during_the_refresh_stays_removed` and `puller/tests.rs::a_stale_revival_is_refused_and_its_hash_remembered`. Worker: `worker/tests.rs::validation_failures_spend_the_error_budget_and_open_the_circuit`, `worker/tests.rs::a_spent_cpu_budget_queues_the_job_without_failing_it` and `worker/tests.rs::the_deadline_is_half_the_lease`. Storage: `pulled/conformance.rs::a_page_past_a_subscribers_budget_writes_nothing`. Hints: `federation_hints.rs::a_verified_hint_is_answered_the_same_whatever_became_of_it` and `hints/tests.rs::a_report_signature_never_verifies_as_a_hint`; sending them: `sender/tests.rs::a_changed_album_is_hinted_once_to_each_peer_holding_a_grant` and `sender/tests.rs::what_is_sent_verifies_as_the_receiving_side_verifies_it`. Degraded albums: `subscriptions.rs::an_album_whose_pulls_fail_for_thirty_days_is_degraded_until_one_succeeds`. Refusals: `rejected_hashes/conformance.rs::the_table_evicts_at_its_cap`. Reads: `subscriptions.rs::a_pulled_album_reads_only_for_its_live_subscribers_and_says_nothing_to_anyone_else`.

The CBOR decoders a pull reaches have fuzz targets in `capsule-core/fuzz`. No fuzz target drives a whole page.

## Gaps

The planned rules above.
