---
title: Moderation
description: What an operator can do about abuse on an encrypted server, and how the user sees that it was done
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:eb0bd932a984152e17c0dcb85a9ff0134e69d0cd7c1ba4ede5d18c8422dd67af
  basis: sha256:d6bf044902ae7df623edb615677e08b079a327f30dae7456bc0c93a84ea588db
governs:
  - capsule-server/src/moderation
  - capsule-server/src/routes/moderation.rs
  - capsule-core/src/crypto/moderation_record.rs
  - capsule-library/src/library/moderation_evidence.rs
  - capsule-sdk/src/moderation
  - capsule-server/src/federation/report.rs
  - capsule-server/src/federation/peers.rs
---

An operator has legal duties and has to deal with abuse. The operator's server holds only ciphertext. It cannot look at content, and nothing will be built that does: no server-side scanner of any kind. Moderation works with what remains, which is reports, the standing of accounts, what the server serves, and the reputation of other servers. Analysis such as the sensitive-content flag runs on the client, over the user's own library, when the user wants it ([](/design/ai/)).

## Threat

Moderation power is itself a threat. An operator may act in silence, a peer may file false reports in bulk, a report may become a way to see content, and a takedown may hit somebody else's photo that happens to have the same bytes.

Read this before relying on it: **moderation is not finished**. The report intake, the operator's commands, the signed record, the peer blocklist and the enforcement of holds on members, peers and share links exist. The apps do not show the moderation record; the command-line client does. A user's own block is enforced by the server and does not change an album's keys yet ([#1837](https://github.com/Capsulsaurus/Capsule/issues/1837)). No appeal exists.

Two limits stay whatever is built. Bytes a peer or viewer has already fetched cannot be recalled. And a record cannot stop a dishonest operator from acting silently. It makes an honest operator's actions provable, and a silent one visible to the user it affects.

## Design

The admin is whoever holds the deployment's database credentials, acting through commands on the host. No admin can authenticate over HTTP, and inventing that would add the most sensitive sign-in on the server.

```mermaid title="From a report to an effect"
flowchart LR
    P[Peer server] -->|signed report| I[Intake: verify, then charge]
    I --> Q[Queue]
    Q --> O[Operator on the host]
    O -->|command on the host| A[Action]
    A --> E[Effect: standing or serving hold]
    A --> R[Moderation record]
    R --> U[The user reads it]
```

## What Moderation Cannot Do (Structural)

:::rules[Limits on the operator]{complete}

C1. An action and its record are written in one operation, so neither exists without the other. The user reads the record of their own account and nobody else's.

C2. The server authors no provenance. It holds no key that could sign one, so an action never touches an asset's chain. It changes what is served, and the record says so.

C3. Moderation actions have no wire surface. The operator reads the report queue with a command on the host, oldest first, with every peer-supplied text escaped.

:::

### The Moderation Record

:::rules[Record]{complete}

M1. The record is per account and append-only, and covers suspension and its lifting, each hold placed or released, and each appeal decision. An entry is kept for the life of the account, never for a time window, because it is the user's evidence. A reason is given where policy permits.

M2. An entry is a versioned map of the server, the account, a sequence number, the hash of the previous entry, the action, the assets, the reason and the server's time, signed under the attestation key. The server signs it in the operation that carries the action out, so two actions at once never share a number. Its version and fields differ from a custody receipt's, so neither can be read as the other.

M3. The client checks signature and chain, keeps verified entries in the library as evidence, and surfaces a gap or a fork. A kept entry is never replaced or dropped, whatever the server says later. The client also surfaces an effect that no entry explains: a suspension, or a photo the server stores and does not serve. The command-line client does this (`capsule moderation record`).

M4. An action from before entries were signed stays in the record without one, and is shown as such. The server never signs it afterwards, since that would vouch for a time it cannot show. The same holds for what was done to an account before it took its library's id, since those entries name the id it had.

:::

::source{file="capsule-server/src/moderation/mod.rs" symbol="ModerationAction"}

The activity log ([](/design/activity-log/)) is a separate record of the account's own security events.

## What Moderation Can Do (Operational Hooks)

### Federated Reporting

A report about a user goes to that user's home server, the only party that can act. The intake has no caller account. A signature by a key the operator pinned is what stands in for one.

::source{file="capsule-server/src/federation/report.rs" symbol="ReportClaim"}

:::rules[Intake]{complete}

R1. A report is signed by the reporting server's operational key over canonical CBOR of every other field, each trimmed and otherwise exactly as sent. It is verified under the pinned key before any budget is charged. An unsigned or invalid one is refused and never filed. A key is never fetched on first report.

R2. A report names this server as its recipient, is at most 5 minutes from the receiver's clock either way, and carries a nonce accepted once per peer for as long as the report could still be fresh. A replay spends nothing.

R3. Budgets hold per peer and reported account, per peer across all accounts, because the peer chooses the account, and per peer on total intake. Each is charged to the verified peer, so nobody spends a peer's allowance in its name.

R4. A report about an account this server does not host gets the answer of an accepted one and is filed nowhere, so intake does not reveal who has an account.

R5. A report carries a content hash and an album pointer, never plaintext or keys. It never widens who can read content, and accepting it never changes the account's standing.

R6. The signed bytes are stored verbatim, so the signature can be verified again.

:::

### Blocklists

:::rules[Blocking]{complete}

B1. A blocked peer is refused at mint, presentation, refresh and report intake, and blocking cuts and publishes every live grant it holds (:rule[design/federation#K2]).

B2. A user's own block takes effect at once on the user's home server. It refuses the blocked account every read of the blocker's albums and every write to them, as a membership refusal, and every new share or invite between the two, and cuts a remote user's grants for those albums. This needs no key and holds while every device of the blocker is offline.

B2.1. The rosters stay as they are while a block stands, so lifting it gives back what they say. A cut grant stays cut and is minted again. A roster that lists only who is listed already is not refused, so a block never stops its owner from publishing.

B2.2. Placing a block answers the same whether or not the account exists, and only the blocker can list it. Somebody who tries to share with a person who blocked them is told that one of the two blocked the other, and not which. One account blocks at most 10,000 others.

B3 (planned #1837). The blocker's admin device then removes the blocked user's devices from each album it administers and shares with them, one commit and one epoch per album. Epochs already held are not clawed back. An album the blocker does not administer is its admin's to change, and the blocker can leave.

B4. A user's block never becomes a block of the server.

:::

Exchanging server blocklists between operators is work for after v1 and would be opt-in.

### Account Suspension

A suspension limits what an account can spread. It must not trap the user's data or lock out the one action a compromised user needs most.

:::rules[Suspension]{complete}

S1. A suspended account opens no upload session, issues no share or upload link, adopts no drop and mints no federation capability. The refusal has a code of its own, distinct from quota and permission. Share links already issued keep serving.

S2. A suspended account publishes only rosters that grant nothing. Withdrawing access is never refused for standing. The owner's standing and what the roster grants are decided inside the roster's transaction, under the lock a suspension is written under, so no granting roster commits after the suspension.

S3. A suspended account still deletes, restores, edits metadata and reads, and still signs out everywhere, which is gated by an identity-key signature (:rule[design/sessions#R2]) and not by standing. Its data is untouched and the suspension can be lifted.

S4. The operator suspends, reinstates, holds and releases with commands that record what they did. Each is a dry run until it is told to apply, and one that would change nothing records nothing. Applying one needs the server's attestation key, since an act that cannot be signed into the record is refused.

:::

### Takedown

A takedown is a **serving hold on an asset** and never on a content address. Two assets may reference the same bytes, and holding the address would take down a stranger's photo.

:::rules[Holds]{complete}

T1. A blob is served only through an asset that references it, that the caller is entitled to read, and that is not held. A held asset is never a path to its bytes, and another asset with the same bytes is decided by its own hold.

T2. A share link reaches a blob through the issuing account's assets and applies the same rule.

T3. A peer that fetches a held asset is told it is gone, since it already knows the asset. A stranger gets the answer for an unknown address.

T4. Bytes are never deleted by a takedown, and not kept by one either: the owner's delete purges them when its window ends (:rule[design/filesystem/server#GC7]). Storage verification reports a held blob as stored and not retrievable, so a client never releases its only copy on the strength of bytes the server will not serve.

T5. Placing a hold lists every other asset that references the bytes, with account and album, and the operator decides each. A hold never extends to one implicitly. A takedown can be reversed, and a legal hold ends with the legal obligation.

:::

## Appeals

:::rules[Appeals]{complete planned="#1612"}

A1 (planned #1612). An appeal is signed by the account's identity key, under a context of its own (:rule[design/cryptography/keys#I5]), and not authenticated by a session, since the session may be what is disputed. It lands in the operator's queue.

A2. The decision is an entry in the moderation record, and a granted appeal lifts the constraint.

:::

## Failure handling

A moderation store that cannot answer refuses the upload, the share link or the roster it was asked about, and never admits it.

## Validation

Suspension: `moderation.rs::a_suspended_account_is_told_why_and_keeps_every_recovery_path`, `moderation.rs::a_suspended_user_can_still_sign_out_everywhere`, `moderation.rs::a_suspended_account_publishes_only_rosters_that_grant_nothing`, `moderation.rs::one_accounts_record_is_not_another_s` and `moderation.rs::an_unreachable_moderation_store_refuses_the_upload_rather_than_admitting_it`. Holds: `blob.rs::a_held_holder_does_not_hide_an_unheld_one_the_caller_is_entitled_through`, `blob.rs::a_stranger_cannot_tell_a_takedown_from_an_unknown_address`, `federation.rs::a_takedown_answers_a_peer_the_same_410_and_leaves_the_bytes_alone` and `storage.rs::a_held_asset_is_stored_but_not_retrievable`. Intake: `federation.rs::a_report_is_refused_unsigned_from_an_unknown_peer_and_from_a_blocked_one`, `federation.rs::a_signed_report_is_accepted_once_and_a_replay_spends_nothing`, `federation.rs::a_peer_cycling_accounts_meets_a_ceiling_the_per_account_budget_cannot_give` and `federation.rs::a_report_about_an_account_this_server_does_not_host_is_accepted_and_dropped`. Blocklist: `federation.rs::a_blocked_peer_is_refused_before_anything_is_charged`. A user's block: :rule[B2], :rule[B2.1] and :rule[B2.2]: `federation.rs::a_block_shuts_the_account_out_of_the_album_and_cuts_its_grant`, `moderation.rs::a_block_is_listed_to_its_owner_alone_and_tells_nothing_of_the_account` and `capsule-server/src/membership/conformance.rs::a_block_closes_the_blockers_albums_until_it_is_lifted`.

Record: :rule[M2]: `moderation.rs::a_record_is_served_with_its_signed_entries`, `capsule-server/src/moderation/conformance.rs::every_entry_is_signed_and_chained` and `capsule-server/src/moderation/conformance.rs::actions_at_once_are_one_chain`. :rule[M3]: `capsule-core/src/crypto/moderation_record/tests.rs::a_record_cut_short_is_a_gap`, `capsule-core/src/crypto/moderation_record/tests.rs::a_rewritten_record_is_a_fork` and `capsule-cli/src/moderation/tests.rs::an_effect_without_an_entry_is_reported`.

Commands: :rule[S4]: `capsule-server/src/moderation/administration/tests.rs::a_suspension_and_its_end_are_recorded_once_each`, `capsule-server/src/moderation/administration/tests.rs::nothing_is_done_that_cannot_be_recorded`, `capsule-server/src/moderation/conformance.rs::a_hold_is_recorded_exactly_when_it_changes_something` and `capsule-e2e/tests/case_25_operator_acts_are_explained.rs::e2e_case_25_the_operators_acts_are_explained_to_the_account`. :rule[T5]: `capsule-server/src/moderation/administration/tests.rs::a_hold_lists_the_others_with_the_bytes_and_leaves_them`.

Nothing tests the planned rules.

## Gaps

The planned rules above. A backup of the library leaves the kept entries out. [#1339](https://github.com/Capsulsaurus/Capsule/issues/1339) is the Android surface.
