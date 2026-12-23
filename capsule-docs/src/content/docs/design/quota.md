---
title: Quota
description: What storage costs whom, what a full account may still do, and how the count stays honest
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:41c3c8e1db69003e27e15c61c44e8bb53eadb500e37a9ad4991ab6271bb0aeb6
  basis: sha256:f266cfa716d168520e197ba94466479b6b053f5f771f51baa4d232750aea34b3
governs:
  - capsule-server/src/quota
  - capsule-server/src/upload/reservation.rs
  - capsule-server/src/routes/quota.rs
  - capsule-server/src/federation/pull/pulled
---

A server has one disk and many accounts, and cannot tell a photo from noise. Quota decides who pays for which bytes, and must do it without three things going wrong: an account that cannot delete its way back under its limit, a count that drifts from what is stored, and a charge that tells one account what another holds.

## Threat

An uploader who fills the disk for everyone, a leaked upload link, a peer server pushing without end, and an accounting error that refuses a legitimate backup.

Limits (:rule[T4]) answer the first two, and a reserve (:rule[E6]) keeps space for the last uploads to finish. An operator who sets `unlimited` gives up the first. A full disk is answered wherever it is met, finalization included.

## Accounting Model

:::rules[Accounting]{complete}

A1. Usage is the sum of the ciphertext sizes of every blob attributed to the account that uploaded it, not to the owner it was filed under. Originals, derivatives, metadata and manifests all count, and so does a guest's drop, which its link's owner is charged for.

A2. Attribution is global by content address: the first uploader is charged and the same bytes again cost nothing. Addresses are over ciphertext sealed under per-asset keys, so the same bytes mean a retry or a pull, not two people holding one photo.

A3. Trash counts in full. Bytes are credited when the collector releases a blob, to whoever the ledger charged, and not when a purge drops one reference.

A4. A departed album member stays charged for what they uploaded until a writer deletes it and the collector releases it.

:::

### Federated blobs

A server pulls a shared album's metadata on behalf of its subscribers, so a remote peer's growth becomes local bytes.

:::rules[Pulled bytes]{complete}

F1. Pulled blobs count against each subscriber in full, once across every album they follow, on top of nothing they already pay for. A blob another account uploaded is still counted, because leaving it out would reveal that someone here stored it.

F2. Each account has a budget per peer, a share of its hard limit that the deployment sets ([](/design/federation/#per-peer-compartmentalization)).

F3. The budget refuses growth, never holdings. A page that is new to some subscriber and passes their budget is not written at all, and the album is deferred without counting a failure. A page that adds nothing new is always written.

F4. The pulled charge is defined by what is held and is maintained in the transaction that changes a subscription, a held blob or an attribution. No caller writes it, so it cannot be credited twice or fall below zero, and it ends when the holding does.

F5. The stored total is a copy of a derivable fact, so an audit compares it with the derivation under one snapshot. The scrub reports a difference and `rebuild --apply` repairs it ([](/design/filesystem/operations/#integrity-scrub)).

F6. Pulled growth is not refused at the hard limit, so it can carry an account over. Unsubscribing is the way back.

:::

## Thresholds and States

::source{file="capsule-server/src/quota/mod.rs" symbol="QuotaState"}

```mermaid title="Quota states"
stateDiagram-v2
    [*] --> OK
    OK --> SoftWarning: usage reaches the soft limit
    SoftWarning --> HardExceeded: usage reaches the hard limit
    HardExceeded --> GraceExpired: still over after the grace window
    HardExceeded --> OK: delete, then collect
    GraceExpired --> OK: delete, then collect
    OK --> Suspended: operator
    Suspended --> OK: operator
```

:::rules[States]{complete}

T1. A hard-exceeded account is refused new upload sessions; every other write works. Past the grace window it is also refused metadata growth.

T2. The writes of a delete, a restore or emptying the trash are always admitted, in every state. Reads are never refused.

T3. "No quota" is an unreachable limit on the same code path.

T4. A deployment sets default limits and grace, and an operator overrides them per account. An override replaces all three, applies from the next request, and starts or stops the grace window if it moves the account across its hard limit.

T5. A server that accepts open registration refuses to start with no default limit, unless the operator says `unlimited`, which is logged at `WARN` on every start. The in-memory development profile is not asked, because it keeps nothing.

:::

### Suspension

:::rules[Suspension]{complete}

S1. Suspension is an administrative act and outranks every other state, whatever the usage. It refuses every growth write with `error.quota.suspended` and admits reads, deletes and restores.

S2. Only an operator sets or lifts it. Freeing space does not, and suspending twice keeps the first instant. It is durable.

S3. It is not the moderation suspension ([](/design/moderation/#account-suspension)), which is a different state with its own code.

:::

## Enforcement Points

Session creation is the one place a limit is checked. After that the declared size is a promise already paid for, so finalization never fails a photo for quota.

:::rules[Enforcement]{complete}

E1. Creating a session that would cross the hard limit, or for a suspended account, is refused before any row is written. Finalization checks nothing.

E2. Every way a session ends without its bytes releases its reservation, unless the bytes are stored or another live session of the same uploader declares them.

E3. A reservation whose session expired is released by a sweep that asks for a committed blob and a live session first, and again after.

E4. When the released attribution had let another account's session in free, that account is charged instead. A session already finalizing is charged past its limit.

E5. A still-uploading session is likewise charged past the limit and keeps running. A suspended account's session is failed instead, and its next chunk or `HEAD` answers `error.quota.suspended`.

E6. Below a free-space reserve on the blob root, by default the larger of 2% of the volume and 4 GiB, session creation and chunks answer `507` whatever the account's quota says. Finalization, ledger appends, deletes, purges and collection still run, so bytes already received always finish and deleting always works.

E7. A staged or streaming upload needs no special case: each session is charged at its own creation. Exhaustion refuses the next one, and no local original is released for an asset that did not upload.

E8. A guest's drop is charged to the link's owner when its session is created, so a leaked link cannot exceed the owner's limit. A drop refused, expired or failed gives the charge back, and a discarded one when its blob is collected. Adopting it charges only the new metadata and manifest.

:::

## Scope Decisions

Per-album quotas and billing are out of scope; billing would only set the limits. Sponsored accounts are a draft ([](/design/protocol/identity/sponsored-accounts/)).

## Validation

- Charging: `capsule-server/tests/quota.rs::an_upload_past_the_hard_limit_is_refused_at_creation`, `capsule-server/tests/quota.rs::a_blob_another_account_already_holds_costs_nothing`, `capsule-server/src/upload/reservation/tests.rs::a_session_opening_as_the_sweep_releases_gets_the_reservation_back`.
- Transfer of a charge: `capsule-server/src/upload/reservation/tests.rs::a_finalizing_session_is_charged_past_its_limit_and_left_to_its_finalizer`, `capsule-server/src/upload/reservation/tests.rs::another_accounts_uploading_session_is_charged_past_its_limit_and_keeps_running`, `capsule-server/tests/quota.rs::a_session_failed_for_a_suspended_quota_says_so_to_its_next_chunk`.
- States: `capsule-server/src/quota/tests.rs::a_lifecycle_write_is_admitted_in_every_state`, `capsule-server/tests/quota.rs::the_grace_window_stops_metadata_growth_but_never_a_delete`, `capsule-server/tests/quota.rs::a_drop_to_a_suspended_owners_link_is_refused_until_the_owner_is_unsuspended`.
- Guest drops: `capsule-server/tests/drops.rs::concurrent_drops_cannot_pass_the_owners_limit`, `capsule-server/tests/drops.rs::a_refused_or_expired_drop_gives_the_owner_the_charge_back`.
- Limits: `capsule-server/tests/quota.rs::an_accounts_own_limit_replaces_the_deployments`, `capsule-server/src/config/tests.rs::open_registration_without_a_default_limit_is_refused_and_unlimited_is_an_answer`.
- Credit: `capsule-server/src/gc/tests.rs::a_swept_blob_credits_its_bytes_back_to_the_account_they_were_charged_to`.
- Pulled bytes: the conformance suites of the quota ledger and the pulled-album store, on both adapters.
- Reserve: `capsule-server/src/blob/fs/tests.rs::below_the_reserve_only_new_upload_bytes_are_refused`, `capsule-server/tests/upload.rs::below_the_reserve_a_session_and_a_range_wait_and_then_land`, `capsule-server/tests/drops.rs::a_drop_below_the_free_space_reserve_is_a_507_and_costs_the_link_nothing`.
- Not tested: a disk that fills while several uploads finalize.

## Gaps

None.
