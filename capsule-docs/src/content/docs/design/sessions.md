---
title: Sessions and tokens
description: Access and refresh tokens, lineage, expiry and revocation
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:bff30eb8dd3ffe961a3140fd6caebde17e981c48a65b789fccfe0e3d02736dad
  basis: sha256:393854a23c8f58e133c40018a58cf850eecfc7c22345d09e068c6c65c04eed65
governs:
  - capsule-server/src/auth/tokens.rs
  - capsule-server/src/auth/scheme.rs
  - capsule-server/src/store/auth.rs
  - capsule-server/src/routes/devices.rs
  - capsule-core/src/crypto/revoke.rs
---

After a sign-in, a client works through a session. A session has to survive months of offline use, end at once when its owner says so, and be worth little to a thief. It proves only that this server issued it. It never proves who the user is, and it opens no encrypted content (:rule[design/authentication#A1]).

## Threat

Tokens leak from devices, from logs and from backups. An attacker with a stolen token must not be able to keep it alive for ever, sign the owner out of every device, or stay undetected. An attacker with a copy of the database must not get a live session.

Three limits apply today:

- A replayed refresh token is refused but not treated as theft. Its lineage stays open ([#1438](https://github.com/Capsulsaurus/Capsule/issues/1438)).
- An unreadable session ledger refuses every request, but with `401`, so a client cannot tell an outage from a revoked session ([#1439](https://github.com/Capsulsaurus/Capsule/issues/1439)).
- The operator has no command that ends one account's sessions ([#1440](https://github.com/Capsulsaurus/Capsule/issues/1440)). The only lever is rotating the token key, which signs everybody out.

## Design

A sign-in opens a session record in the ledger and answers two tokens. The **access token** lives 15 minutes and is presented on every request. The **refresh token** is presented only to obtain a new pair, and each use replaces the session with a successor. The chain of sessions from one sign-in is a **lineage**.

```mermaid title="Life of a session"
stateDiagram-v2
    [*] --> Open: sign-in
    Open --> Open: refresh (close, then open the successor)
    Open --> Closed: logout, revocation, password change
    Open --> Closed: sliding expiry or hard cap
    Open --> Closed: refresh token replayed (planned)
    Closed --> [*]
```

## Rules

:::rules[Tokens]{complete}

T1. Access and refresh tokens are EdDSA JWTs signed with the server's Ed25519 token key. They are classical only, under the carve-out for operational signatures ([](/design/cryptography/primitives/#signature-scheme)).

T2. Every token names its kind: access, refresh, or the half-finished second factor. A verifier names the kind it expects, so one kind is never accepted as another.

T3. The ledger holds session ids, accounts and timestamps and no bearer secret, so a leaked database, replica or backup yields no live session by itself.

T4. One token key is valid at a time. There is no overlap and no grace window: rotating the key invalidates every outstanding token and signs every device out. The same key signs federation capabilities and requests, so a rotation also cuts every peer until its operator pins the new key (:rule[design/federation#K1]). The key turns a leaked database into every live session, so it is the deployment's most sensitive secret ([](/guides/self-hosting/)).

T5. Token expiry is judged against the server's own clock with no leeway.

T6. The access-token lifetime is fixed and not configurable. It bounds what a lost token buys. What a revoked token buys is bounded by :rule[R3].

T7. A session id is a UUIDv7 and is not a secret.

:::

::source{file="capsule-server/src/auth/tokens.rs" symbol="ACCESS_TOKEN_TTL"}

### Token Lineage and Reuse

A refresh token that has been used and appears again means that two parties hold it. The server cannot tell which one is the thief, so the safe answer is to end the lineage and make both sign in. Only the one who holds the credentials gets back in. A lost response looks the same, so one short window exists in which an honest retry is forgiven.

:::rules[Lineage]{complete}

L1. A refresh closes the presented session before it opens the successor, so a refresh token is good once. A crash between the two costs the user a sign-in and never leaves a spent token live.

L2 (planned #1438). A lineage id is minted at sign-in and carried in every refresh token. A refresh token whose session is closed while its lineage still has a live session is reuse: the server closes every session of the lineage and records it in the account's activity log.

L3 (planned #1438). A retry within 60 seconds of the rotation receives a fresh pair for the same successor, provided the successor has not been refreshed. Outside that window it is reuse.

L4 (planned #1542). Refreshes are budgeted per lineage, so a stolen token cannot rotate faster than an honest client.

:::

## Session Expiry and Revocation

:::rules[Expiry]{complete}

E1. A session ends on sliding expiry, hard expiry, rotation, a password change, or revocation by the user or the operator, and for no other reason. The server never revokes on a heuristic. The one automatic revocation is reuse (:rule[L2]).

E2. Sliding expiry is 180 days without an issuance, by default. A refresh resets it. Activity alone does not.

E3. Hard expiry is 365 days from sign-in, by default, and nothing resets it. The sign-in instant is carried across every refresh, and re-authentication does not move it. It caps what a silently stolen token on an active device is worth.

E4. Both are whole days set per deployment. Zero, a negative count, or a cap shorter than the sliding window refuses the boot.

E5. A refresh token is issued for the session's remaining life, the earlier of the two, and never for a whole window past the cap.

E6. A changed setting applies at a session's next refresh. A lowered value then ends a session past it. A raised value lengthens nothing before that.

:::

::source{file="capsule-server/src/store/auth.rs" symbol="SessionRecord"}

### Explicit Revocation

A user can list sessions and end any one of them from any live session. Ending all of them is different. If a session token were enough, a thief could sign the owner out everywhere. It therefore takes a signature by the identity key, which no server and no stolen token holds.

:::rules[Revocation]{complete}

R1. The user can list live sessions with their last use and revoke one, authenticated by any live session of the account. Last use is written at most once a minute, so it is coarse.

R2. Signing out everywhere takes an identity-key signature over a domain-separated, single-use, server-issued challenge. The challenge is issued only to a signed-in caller, so it is no account oracle. It is redeemed without a session and verified against the account's stored identity anchor, never against a key in the request. It is burned on every attempt, and a failed redemption says nothing about why.

R3. Revocation is immediate. The bearer scheme reads the ledger on every authenticated request, so a live access token of a closed session is refused on its next use.

R4. An unreadable ledger refuses the request.

R5 (planned #1439). That refusal is `503` with `Retry-After`, never `401`.

R6 (planned #1440). A maintenance command closes every session of one account or of all accounts and records it in each activity log. It touches no key, directory or data.

:::

## Failure handling

A failed write of the last-used time never fails a request, because the credential was already checked. A store failure while opening or rotating a session is a server error. The client keeps its refresh token and tries again, except when the old session was already closed, where it signs in.

## Validation

Tokens: `auth.rs::an_access_token_cannot_rotate_a_session` and `auth.rs::refresh_refuses_an_expired_token_a_forgery_and_an_unknown_session_alike`. Rotation and expiry: `auth.rs::a_refresh_token_is_spent_by_the_first_use`, `auth.rs::each_refresh_slides_the_inactivity_window`, `auth.rs::the_hard_cap_survives_rotation`, `auth.rs::the_refresh_token_never_outlives_the_session_it_names`, `auth.rs::a_lowered_sliding_window_ends_an_idle_session_at_its_next_refresh` and `auth.rs::a_lowered_hard_cap_ends_a_lineage_past_it_rather_than_rotating_it`. Revocation: `auth.rs::an_access_token_dies_with_its_session_and_not_with_its_deadline`, `auth.rs::an_unreadable_session_ledger_refuses_rather_than_admits`, `revoke.rs::a_stolen_session_token_cannot_log_the_owner_out_of_everything`, `revoke.rs::a_challenge_is_burned_by_a_failed_attempt` and `devices.rs::another_accounts_session_is_refused_and_not_closed`.

No test covers rotating the token key. Lineage and reuse have no tests because they are not built.

## Gaps

The planned rules above, and nothing else known.
