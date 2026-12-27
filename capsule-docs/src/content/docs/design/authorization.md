---
title: Authorization
description: Who may change an asset, what the server may decide, and which operations need a fresh credential
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:9015e9ef3ccc79b787eec1cfa26b35180cef949cd59c35c9263040f086cec0a7
  basis: sha256:c3123ed7c14056d940ca507957f90427660ffbfbb4b6f31d379e0731bbf71d8e
governs:
  - capsule-core/src/crypto/provenance/action.rs
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-core/src/crypto/membership.rs
  - capsule-server/src/auth/freshness.rs
  - capsule-server/src/membership
  - capsule-server/src/routes/ops.rs
  - capsule-server/src/routes/roster.rs
  - capsule-server/src/index/authority.rs
  - capsule-server/src/album/authority.rs
---

Adding a photo, editing its metadata, deleting it and bringing it back are all changes that someone has to be allowed to make. If deleting needed less proof than adding, the weakest path would decide what survives. Capsule gives every lifecycle change the same proof: a signed manifest that extends the asset's history.

## Threat

The server stores the data and is not trusted to decide what may change. A hostile server, a removed member, a reader, or a thief with a session token must not be able to change or destroy an asset. Three limits are real and stay:

- The server holds no keys and cannot verify a manifest's signatures. It checks the caller, the claimed device and the structure. Whether a record is authentic is decided by each client in `verify_asset`.
- The server's roster controls who may move bytes. It is not confidentiality, which comes from keys.
- Any current writer can move every asset of a shared album to trash, including other members' assets. Every such delete is a signed, attributed record, and any member can restore it while the retention lasts. The owner's remedy is to remove the writer and restore. A writer cannot shorten another member's retention (:rule[D4]).

## Design

Every transition is an asset manifest ([](/design/cryptography/provenance/#asset-manifest)), signed by the device and by the album's write key for its epoch, that names the previous link of the asset's provenance chain. Reader or former member, a person without the current write key cannot produce one. The chain is append-only, so each change stays visible and attributed.

```mermaid title="One lifecycle write"
sequenceDiagram
    participant W as Writer's device
    participant S as Server
    participant C as Another client
    W->>W: sign manifest on the chain head
    W->>S: POST ops
    S->>S: session, album write access, author and device, structure
    S->>S: one transaction: chain head check, append, sequence numbers
    S-->>W: accepted
    C->>S: sync
    S-->>C: manifest, byte for byte
    C->>C: verify_asset, then apply or quarantine
```

## The Closed Action Set

The set of actions is closed and small, so every reader knows every action. The manifest commits to a metadata blob for a create, a replace and a metadata update, and for nothing else.

::source{file="capsule-core/src/crypto/provenance/action.rs" symbol="Action"}

:::rules[Actions]{complete}

A1. An unknown action is a structural error and never a value to ignore.

A2. Adding an action requires a new protocol version. An album stays pinned to its original set.

:::

## Authorizing a Lifecycle Operation

:::rules[Acceptance]{complete}

O1. A client accepts an operation only if `verify_asset` accepts it: signed with the album's write key for its epoch, carrying a valid device signature by a device of the named author, and naming the current chain head as its predecessor (a create names none). A stale or forked position is quarantined.

O2. An asset's operations are totally ordered by their position on its chain. A writer can extend the chain only at its head, and the server enforces that inside the write's critical section (invariant 17 of [](/design/threat-model/validation/)).

O3. Every merge that needs an order reads chain position and no self-asserted time. Metadata registers order writes by their position in signed history ([](/design/metadata/merge/#register-order)).

O4. An edit made offline against an old head is refused as a fork and signed again on the new head. A writer whose clock says 2099 gains no position it did not append.

:::

## The Lifecycle Write Surface

The server has one endpoint for every lifecycle write that moves no blob bytes. Writes that move bytes are uploads ([](/design/transfer/upload/)). One surface means one place where the checks run.

:::rules[Server side of a write]{complete}

W1. A new action never adds an endpoint. It is a manifest change under a new protocol version.

W2. The server checks the caller's session, then write access to the album, then that the author is the caller and the device is one the caller published. A reader, a former member and a stranger get one indistinguishable refusal.

W3. The structural checks (invariants 16 to 18 and 25) decide before any row is written. A refusal writes nothing a client can observe and carries an error code.

W4. A replay of an accepted manifest returns the identical answer and writes nothing.

W5. The provenance append and the owner and album sequence numbers are one transaction, so an operation is visible on the sync feed ([](/design/sync/)) exactly when it is durable.

W6. The server carries out deletes and replaces. It never permits one that a manifest does not authorize.

W7. Operations from a federated peer pass the same checks as local ones. A peer's order and times are never trusted ([](/design/federation/pull/)).

:::

## Deletes Are Soft First

:::rules[Deletion]{complete}

D1. A delete moves the asset to trash. The blob is purged only after the retention window.

D2. The retention window is signed into the delete manifest and runs from the server's receipt of it, so no server setting shortens it. Two things lengthen it: :rule[D4], and the server's minimum, which nobody's delete goes under (:rule[design/organization/deletion#T8]).

D3. A restore inside the window is itself a signed, audited manifest. The server refuses one that arrives after it.

D4. Only the creating account or the album's owner gets a window shorter than the album's, and never one shorter than the server's minimum (:rule[design/organization/deletion#T8]). The server counts a delete by any other account as asking for at least the album's window, never less, and a second delete by one of them never moves a window that is running. The delete itself is accepted, so a member with an older app or another setting still trashes the photo. The server takes the deleter from the authenticated request and the creator from the upload. A name it only read in a stored record decides nothing: a delete that somebody else re-announces is by nobody, and a lost asset restored that way has no creator on record unless its `create` names the owner. One case is left: when a row is lost and a member with write access uploads the photo anew under its id, that member is its creator and may shorten the window. It takes a lost row and an authenticated upload, and the owner's own device restoring the row first prevents it.

:::

## Album Membership on the Server

The server cannot read the MLS group, so it cannot know who is a member. The owner tells it, with a signed **roster**.

:::rules[Roster]{complete}

R1. A roster lists the members with the role reader or writer, a strictly increasing version and the AMK epoch, signed by a live device of the owner. Only the owner's account publishes it.

R2. A version may rise by at most a fixed step over the held one, so one publish cannot push the counter out of reach and freeze membership.

R3. A removal is a later roster that omits the member and carries a higher epoch. The member's row is marked with the version and epoch and is never deleted.

R4. A current writer may upload and post operations, filed under the owner and billed to the uploader. Any current member may fetch blobs. A former member gets a distinct refusal, and an account never listed gets the answer for an unknown address.

R5. Removing a writer reclaims nothing. The writer's uploads stay, billed to the writer, until the owner or a current writer deletes them ([](/design/quota/)).

R6. The roster mirrors MLS and has the same author. The group context holds the role map, and adding or removing another user or changing a role is a commit only the owner makes ([](/design/cryptography/album-keys/#who-may-commit)). The group of an album holds only the device that founded it so far ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)). A writer's commits touch only its own account's leaves, which the per-account roster does not list. Members check committers against MLS state and never against the roster.

R7 (planned #1787). The roster moves before the commit. An added member is listed before the welcome is sent. A removed member is omitted before the remove commit, so transport is cut no later than keys. A failed commit is retried, and until then the member is cut off holding only the keys it already had.

R8 (planned #1787). The owner's devices reconcile roster and group on every sync, in both directions, so a disagreement lasts at most one sync interval of an owner device.

:::

::source{file="capsule-server/src/membership/mod.rs" symbol="MAX_ROSTER_VERSION_STEP"}

## Partner Sharing

A partner grant shares a user's albums with one other user as a standing rule: every album created from then on, and existing albums in one step. The server cannot do this, because adding a member needs the album's keys.

:::rules[Partner grants]{complete planned="#1294"}

P1. The grant names the partner, the role and the scope, is signed by an owner device and lives in the owner's library settings ([](/design/metadata/)). The server never learns who is a partner.

P2. On album creation and on every sync, an owner device adds the partner to each covered album that lacks them. An album created while no owner device is online is shared at the next sync, and a client never says it is shared before that.

P3. Revoking removes the partner from every album the grant added them to, each by an ordinary removal that advances the epoch. Albums shared by hand are left alone.

P4. Whether a partner's albums appear in the partner's own timeline is the viewer's setting. A partner on another server is added like any federated member.

:::

## Freshness-Gated Operations

A session token alone must not authorize an operation that would let a thief keep the account or destroy its recovery. Such an operation needs a **fresh credential**: one presented on this session within the window. Other operations are gated by stronger proof. Disabling TOTP takes a live code, changing the password takes the current password, and signing out everywhere takes an identity-key signature (:rule[design/sessions#R2]). Album key escrow slots are not gated, because every push writes them ([](/design/backup-recovery/)).

:::rules[Fresh credentials]{complete}

F1. Issuing an enrollment code requires a fresh credential. Otherwise a stolen session enrolls its own device.

F2. Beginning TOTP enrolment requires one. Otherwise a thief binds an authenticator and locks the owner out.

F3. Storing or replacing the escrow requires one, beside the signature that authorizes it (:rule[design/backup-recovery#E4]). The first escrow needs only a device's keys, so a fresh credential keeps a thief who has the device alone from making it.

F6. Changing an account's id requires one (:rule[design/authentication#N1]). Otherwise a thief gives a new account an id of the thief's choice.

F4. A refresh carries the credential instant forward and never resets it. Re-authentication resets it, by password or through a provider (:rule[design/oidc#O15]), and so does changing the password, which proves the current one. A provider sign-in is as fresh as the provider says it is (:rule[design/oidc#O14]).

F5. A stale session is refused with a code that tells the client to prove a credential again.

:::

::source{file="capsule-server/src/auth/freshness.rs" symbol="FRESH_AUTH_WINDOW"}

## Rate Limits

Budgets, how they are charged and what happens when the counter store fails are on [](/design/rate-limits/).

## Failure handling

An index or ledger that cannot answer refuses the write and applies nothing. The blobs of a refused bundle may stay behind unreferenced. They are unreachable and the collector removes them ([](/design/filesystem/server/)).

## Validation

Client: `verify_asset/tests.rs::accept_valid_non_create_chaining_to_head`, `verify_asset/tests.rs::reject_reader_signed_no_write_capability`, `verify_asset/tests.rs::reject_removed_writer_wrong_epoch_key`, `verify_asset/tests.rs::reject_unknown_device` and `verify_asset/tests.rs::reject_forged_chain_stale_prior`. Write surface: `ops.rs::a_manifest_that_does_not_chain_is_a_stale_revival`, `ops.rs::a_replayed_manifest_returns_the_same_response_and_writes_nothing`, `ops.rs::an_unknown_action_is_refused`, `ops.rs::a_restore_after_the_retention_window_is_refused`, `ops.rs::a_reader_a_former_member_and_a_stranger_cannot_apply_an_op` and `ops.rs::a_members_op_is_checked_against_the_members_own_directory`. Roster: `roster.rs::a_roster_not_attested_by_a_live_owner_device_is_refused`, `roster.rs::a_version_far_above_the_held_one_is_refused_and_the_next_roster_still_applies` and `roster.rs::a_removal_that_does_not_advance_the_epoch_is_refused_and_revokes_nobody`. Freshness: `enroll.rs::a_stolen_session_token_cannot_start_a_device_add`, `totp.rs::a_stale_session_cannot_bind_an_authenticator` and `escrow.rs::a_stale_session_cannot_overwrite_the_recovery_path`. The whole lifecycle runs in `capsule-e2e/tests/case_07_lifecycle.rs`.

Nothing tests the planned rules.

## Gaps

The planned rules above.
