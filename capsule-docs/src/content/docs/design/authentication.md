---
title: Authentication
description: Accounts, the identity anchor, passwords, the second factor and sign-in limits
audit: none
governs:
  - capsule-server/src/auth
  - capsule-server/src/routes/auth.rs
  - capsule-server/src/routes/totp.rs
  - capsule-server/src/routes/profile.rs
  - capsule-server/src/discovery
  - capsule-server/src/store/sweep.rs
  - capsule-core/src/crypto/registration.rs
  - capsule-core/src/crypto/account_id.rs
  - capsule-server/src/routes/well_known.rs
  - capsule-sdk/src/auth
  - capsule-desktop/src/link.rs
---

A server has to decide which account a request belongs to, but it must not become able to act as that account. Capsule separates the two. A sign-in credential opens a session, and a session only lets a device talk to the server. The account itself is a set of keys that live on the user's devices and are never derived from a password. This page covers accounts, the password path, the second factor and the limits on guessing. Sign-in through an identity provider is on [](/design/oidc/), and tokens, expiry and revocation on [](/design/sessions/).

A server whose operator has an identity provider should turn passwords off and use it ([](/design/oidc/#provider-only-deployments)). The password rules below then never run, and the account's keys work the same way.

## Threat

The server is not trusted with content, so a password it verifies must not open anything encrypted. An attacker with a phished password, a stolen session or a copy of the database must not gain the account's write identity. A stranger who knows an address must not be able to lock its owner out.

What still gets through:

- **A hostile server** can present the registration proof it received to another server whose name it published as its own. It gains an account there under an address it knows, anchored to a key it does not hold, which it could never write to. It could register that address with a key of its own just as well, so the server's name in the proof stops confusion between honest servers and little else.
- **A stolen device** that is unlocked holds the identity key, and registration protects nothing on it.
- **A thief with the identity key** is the account ([](/design/cryptography/keys/#identity-rotation)). Registering first only decides which key that is.
- **A provider-created account** is anchored by its first publish (:rule[I4]), so whoever holds a session before that publish can pin their own key.

## Design

The **master key** is held by the client and is the root of the account. Its identity key signs the device directory ([](/design/cryptography/devices/#device-directory)), which names the devices allowed to write. The server stores the public half as the account's **identity anchor**. Everything that changes who may write verifies under the anchor, and no credential the server checks can replace it.

```mermaid title="What each secret can do"
flowchart LR
    P[Password, TOTP or identity provider] -->|opens| S[Session]
    S -->|talks to| V[Server]
    M[Master key on the device] --> I[Identity key]
    I -->|signs| D[Device directory]
    I -->|signs| R[Sign out everywhere]
    A[Identity anchor on the server] -.->|verifies| D
    A -.->|verifies| R
```

:::rules[Sessions are not identity]{complete}

A1. A login credential authenticates a session only. The master key is never derived from a login credential and is never visible to the verifier of one.

A2. The server holds no password reset. A user who loses every device recovers through [](/design/backup-recovery/).

:::

## Account Types

A **registered account** has its own identity and master key, and signs in with a password (and optionally TOTP) or through an identity provider. A **sponsored account** is a draft design that nothing implements ([](/design/protocol/identity/sponsored-accounts/)). Everyone else has no account: a share link ([](/design/share-links/)) carries keys in its secret, and an upload link ([](/design/web-upload/)) lets a guest deposit without read access.

Registration takes an address, a password and the identity key with its proof, and answers with a token pair. It asks for no name and no invitation, because the server should store as little about a person as it can.

:::rules[Creating an account]{complete}

C1. A password has at least 12 characters and no composition rule.

C2. A taken address is refused with a distinct code. That makes registration an account oracle by decision, bounded by a budget per source address (:rule[design/rate-limits#R5]). Every attempt whose body parses is charged, refused ones included.

C3. The server refuses to start with password registration enabled and no default quota limit, unless the operator sets the default to `unlimited`.

C4. An account with no published directory cannot write, so the client publishes its first directory immediately after registering ([](/design/device-enrollment/#first-device-enrollment)).

:::

::source{file="capsule-server/src/auth/registry.rs" symbol="MIN_PASSWORD_LENGTH"}

### The Identity Anchor

The anchor is the public half of the User IK ([](/design/cryptography/keys/#user-identity-keys-user-iks)). Whoever sets it owns the account's write identity for good. The design therefore sets it in the same transaction that creates the account, with proof that the registrant holds the key. A provider-created account is an exception: its first sign-in happens before any client key exists. The window is accepted because taking it requires the provider credential, and on that path the provider is the account's root by the operator's choice.

:::rules[The anchor]{complete}

I1. Every directory publish and every global sign-out verifies under the account's anchor. A publish under another key is refused.

I2. No credential and no operator command replaces an anchor. It changes only through a recovery-signed identity rotation ([](/design/cryptography/keys/#identity-rotation)).

I3. Registration carries the identity public key and a signature by it over a domain-separated message that names the address and the `server_id` this server publishes. A bad proof creates nothing. The key is stored on the account's own row, in the insert that creates it, and the account's first directory must be under it.

I4. An account created through an identity provider is anchored by its first directory publish.

I5. The account's recovery key is pinned by its first escrow and not by a publish. A publish may name that key and no other, but for the first directory on a server that lost the account (:rule[design/cryptography/keys#Z8]).

I6. An account that registered a key and publishes no directory is deleted 7 days after registration, or after it adopted a library's id if that was later, with its sessions and settings. It cannot have written an asset, so nothing is lost and the address is free again. An account a provider created or is linked to is never deleted for this, nor is one registered before registration carried a key, nor one that holds an asset, a share or a drop link. A publish and the deletion exclude each other, and whichever is first wins.

I7. The client persists its master key and identity key before it registers, so a crash resumes setup instead of orphaning the anchor.

:::

### Adopting a Library's Id

A library works without a server, and signs under an account id it minted itself. The server mints another at registration and admits nothing signed under any but its own. For a library that is still empty the client takes the server's id. One that already holds assets cannot, because every signature in it names the old id, so there the server takes the library's id (:adr[0052]).

:::rules[Changing an account's id]{complete}

N1. The request names the id the library signs under, and carries the identity key and its signature over the present id, the id asked for and this server's `server_id`. It needs a fresh credential. The key must be the one the account registered with; a provider-created account is anchored to it by this request.

N2. Only an account that holds nothing changes its id, and only once. One with a device directory, an asset, an album, an album membership, a share or upload link, or any escrow is refused.

N3. An id that is or ever was an account's on this server is refused, those of deleted accounts and the ids that accounts left included. One exception: an id whose account was deleted before it published (:rule[I6]) stays free for the identity key that held it. A library signs under that id for good, and could otherwise never be on this server.

N4. The change is one transaction, and excludes a publish for either id. The account's history, its second factor, its known devices, its quota limits and any suspension follow it. Every session of it ends, and the caller gets a new one.

N5. The client asks for this only during `capsule auth escrow`, before it publishes. If the answer is lost, signing in again finds the account under either id, and the same command finishes.

:::

An id is not derived from a key, so the signature proves who asks and not that the id was theirs to begin with. Someone who learns the id of a library that is on no server yet can take it first, with a key of their own. That keeps the owner's library off this one server. It gives the thief nothing the owner signed, since none of it verifies under the thief's key.

### Linking in Steps

Linking a library is three steps: register, publish the directory, and store a recovery key the user saved. The CLI has a command for the first and one for the other two. The Linux app walks through them on the same code, and each step can be cut by a crash, a closed window or a lost answer.

Every step can be made again, so going on means signing in and making them again. The app notes how far a link got before the server hears of the account, with a session of its own for each library, so linking one library signs nothing else out. The note holds the server, the address and the time, and no secret. While the account has no directory the app shows the time that is left (:rule[I6]). It counts from before the request was sent and takes an hour off, so it never promises more than the server gives. An address that is taken is signed in to with the password that was typed. That finds the account of a try whose answer was lost, and an account that holds something or belongs to another library is refused with that reason. A library with photos keeps its account id, and the server gives that id to one account only. When an earlier account has it already, any other one is refused, and the app says to go on with the earlier one.

A server has 5 seconds to show that it is there before a step begins, because the page cannot be left while a step runs. Closing the window cuts the step.

The recovery key is made after the directory is published. The user may take longer over writing it down than a sign-in counts as recent, so the app then signs in again and stores the same key. A key that was shown and never confirmed was stored nowhere, and the next try shows a new one. Nothing here uploads a photo.

::source{file="capsule-desktop/src/link.rs" symbol="Linker"}

## The Second Factor

TOTP is the password path's second factor. A correct password for an account with a confirmed factor is answered with a challenge, not with tokens. Nothing exists for a thief to steal until the code is checked. A provider sign-in honours the same factor, so a second door does not bypass it.

:::rules[TOTP]{complete}

T1. No session, refresh token or cohort record exists until the challenge is completed. Client code receives the challenge as its own outcome, never shaped like a failure.

T2. A login challenge lives 5 minutes, and a factor removed elsewhere invalidates it.

T3. A challenge is spent by the session it opens, and no later code reopens it.

T4. Verifying a login is charged per challenge before the code is checked, whatever the outcome.

T5. Verifying an enrolment and disabling a factor are charged too, and all three routes are charged per account as well. The first bounds one ceremony and the second bounds minting fresh challenges. A stranger cannot spend the account budget, because each route needs the password or a session first.

T6. Enrolment gates nothing until a code confirms it. It is refused over a confirmed factor and replaces a pending one.

T7. Enrolment requires a fresh credential ([](/design/authorization/#freshness-gated-operations)).

T8. Disabling a factor requires a live code, not only a session. For someone who lost their authenticator, only the operator can remove it, from the server's command line. That ends every session of the account and is recorded in its activity log. It opens no encrypted content (:rule[A1]).

T9. A code is accepted at most once, by compare-and-set on the highest step used. The confirming code is spent like any other.

T10. Parameters are fixed: SHA-1, 6 digits, a 30-second step and one step of drift.

T11. The secret is sealed at rest, bound to its account, under a server key that is independent of the token key. A database leak then yields no factor, and rotating the token key strands none. Losing the sealing key loses every factor.

T12. A failure of the factor store fails the sign-in closed.

T13. Re-authentication takes a password alone, because the session it refreshes has already passed the factor.

:::

## The Profile Surface

The profile is the whole of what the server stores about a person: id, address, optional display name and creation time. The route has no account segment, so reading another account's profile cannot be expressed. The public facts about another account are its device directory.

:::rules[Profile]{complete}

P1. Only the display name is editable. It is at most 128 characters, an absent field changes nothing, an explicit null clears it, and control characters are refused rather than rewritten.

P2. The login address never changes. Changing it without proof of control of the new address is an account takeover, so no operation for it exists.

P3. A password change requires the current password, closes every other session of the account and keeps the caller's. A wrong current password is `403` and not `401`, so a client does not discard its session.

:::

## Sign-In Limits

Locking an account after failures gives every stranger who knows an address a way to lock its owner out. The design counts and slows instead. The account is never locked. A source address has a budget. An address under guessing is slowed by a growing delay. A device that has signed in before carries a token that exempts it from the delay, so a flood slows only devices that are new to the account.

:::rules[Guessing]{complete}

L1. An account is never locked.

L2. Login, re-authentication, password change and registration are charged to the resolved client address (an IPv4 address or an IPv6 `/64`) on every attempt whose body parses, before Argon2 runs.

L3. Failed sign-ins against one presented address are free up to a small allowance. After it, each failure sets a not-before instant that doubles up to a cap, and the run decays after a quiet period. An attempt before the instant is answered `429` with `Retry-After`, without verifying the password and without a charge. A success or a password change clears the run.

L4. The delay is keyed on a keyed hash of the presented string, never on the account. The counter store holds no addresses, and an unknown address is slowed exactly like a known one. The answer depends on the presented string alone.

L5. A successful sign-in also returns a device token: server-signed, bound to the keyed hash of the address and valid for 365 days. A later sign-in presenting it for the same address spends that token's own small budget instead of the address delay, which also bounds a thief who holds the token. The token opens nothing, and one that does not verify is ignored. A client keeps it across sign-outs. A refresh and a provider sign-in return none.

L6. Re-authentication and password change are charged per session. A stranger's failures cannot block an owner's re-prove, and a stolen session's guesses are bounded by that session.

L7. At most 4 password checks run at once and 16 more wait. The next is refused at once with `503` and `Retry-After`, the same for a known and an unknown address. A check costs 19 MiB, so a flood can take 76 MiB and never the server's memory or the threads the file store needs.

L8. A check that ends in `503` with no decision on the password is not a failure. Its one charge to the address, the device token or the session is taken back, so an owner retrying through an outage earns no wait. Earlier failures stay counted, or whoever can fill the pool could clear them. Where the charge can no longer be told from a later one it stays, and a request dropped before its answer keeps its charge. The source budget is never given back.

:::

One risk remains and is accepted. An attacker who knows an address and holds its delay at the cap from many sources can slow the first sign-in of a brand-new device to one attempt per cap. Refused sign-ins on an existing account reach its activity log ([](/design/activity-log/)).

## Identity and Discovery

A handle has the form `user@server.tld`. Discovery documents describe the server and never its users.

:::rules[Discovery]{complete}

D1. Every `.well-known/capsule/*` path is public, takes no credential and never enumerates users: a record about one account answers only for an id the caller already has. A new path adds a row below.

D2. Reading another account's device directory requires a session. A federation capability opens only the federated reads ([](/design/federation/#federation-capabilities)).

D3 (planned #1612). Anonymous WebFinger returns only what the user opted into, by default nothing, limited to handle and display name. It never returns keys, devices or album hints.

:::

| Path under `.well-known/capsule/` | Contents                                                                                        | Owner                                                      |
| --------------------------------- | ----------------------------------------------------------------------------------------------- | ---------------------------------------------------------- |
| `server-info`                     | API base, authentication and federation endpoints, server signing key, accepted protocol window | this page                                                  |
| `moved/{user}`                    | Signed moved certificate; not built                                                             | [](#account-portability)                                   |
| `revoked-jti`                     | Federation capability revocations                                                               | [](/design/federation/#token-lifecycle-and-chain-of-trust) |
| `account-revocations/{user_id}`   | The certificate that ended an account; `404` for any other id                                   | [](/design/cryptography/keys/#master-key-compromise)       |
| `deprecation`                     | Minimum-supported-client announcements                                                          | [](/design/threat-model/schema-rules/)                     |
| `attestation-keys`                | Storage-attestation keys and their append-only history                                          | [](/design/transfer/durability/)                           |

## Account Portability

Moving an account between servers is work for after v1. The identity key is already independent of any server, and only the handle is bound to a host. There is no DID system.

:::rules[Moving an account]{complete planned="#1612"}

M1. The new server registers the account under the same identity key, so the key hierarchy does not change.

M2. The old server publishes a moved certificate naming the old handle, the new handle and the time, signed by the identity key. It is the only discovery record that names a user, and the user signs and initiates it.

M3. A resolver verifies the certificate against the identity key in the signed device directory before it follows the move. An unverifiable certificate is ignored and surfaced, and the old handle keeps resolving. No server can forge a move.

:::

## Session Expiry and Revocation

### Explicit Revocation

Listing, single revocation, the signed global sign-out and the operator's levers are on [](/design/sessions/#explicit-revocation).

## Device Cohorts

The advisory hash that groups the sessions of one physical device is on [](/design/cohorts/).

## Failure handling

A directory or session store that cannot answer is a server error, never a refusal of the credential, and nothing is opened. An unknown address and a wrong password are the same answer. Passkeys do not exist in v1: building them is new work and reopens the rustls-only rule ([](/design/networking/#transport-security)), because the available library needs OpenSSL for attestation parsing.

## Validation

- Registration proof: `capsule-core/src/crypto/registration/tests.rs::a_proof_names_its_server_and_its_address`, `auth.rs::a_registration_without_a_valid_proof_creates_nothing` and `directory.rs::a_registered_accounts_first_directory_is_under_the_key_it_registered`.
- A library's id: `directory.rs::an_account_that_holds_nothing_takes_its_librarys_id_once`, `an_id_is_not_taken_from_another_account_or_under_another_key` and `a_stale_session_does_not_change_an_account_id`, `capsule-server/src/auth/account_id/conformance.rs` over both adapters, `capsule-server/src/auth/account_id/tests.rs::an_id_is_never_lost_to_the_library_that_signs_under_it`, and `capsule-cli/tests/escrow_publishes_directory.rs::a_library_that_began_offline_is_backed_up_and_recovered` end to end.
- Linking in steps: `capsule-desktop/src/link/tests.rs::a_library_with_photos_is_linked_after_a_stop_half_way`, `capsule-desktop/src/link/tests.rs::an_account_whose_answer_was_lost_is_found_again`, `capsule-desktop/src/link/tests.rs::a_key_whose_answer_was_lost_is_not_asked_for_again`, `capsule-desktop/src/link/tests.rs::an_account_that_is_in_use_is_refused_and_left_alone` and `capsule-desktop/src/link/tests.rs::the_time_left_is_never_more_than_the_server_gives`, and through the window `capsule-desktop/tests/smoke.rs::a_library_is_linked_to_a_server_after_the_window_was_closed_half_way`.
- Unpublished accounts: `capsule-server/src/store/sweep/tests.rs::only_an_account_that_registered_a_key_and_never_published_is_deleted` and `a_publish_under_way_keeps_its_account`.
- Identity anchor: `directory.rs::a_second_identity_key_cannot_take_over_an_anchored_account` and `directory.rs::a_document_that_does_not_verify_under_its_declared_key_is_refused`.
- Registration: `auth.rs::a_password_under_the_floor_is_refused_before_anything_is_written`, `auth.rs::a_taken_address_is_refused_and_writes_nothing`, `auth.rs::registration_is_rate_limited_per_source_address` and `auth.rs::an_ipv6_source_is_limited_per_slash_64`.
- Second factor: `totp.rs::a_confirmed_factor_makes_a_password_alone_insufficient`, `totp.rs::a_code_is_good_once_even_inside_its_own_window`, `totp.rs::five_wrong_codes_exhaust_one_challenge_and_not_the_account`, `totp.rs::a_challenge_opens_one_session_and_a_later_code_reopens_nothing`, `totp.rs::confirming_and_removing_a_factor_are_charged_like_a_sign_in`, `totp.rs::fresh_challenges_do_not_buy_an_account_more_than_ten_codes_an_hour`, `totp.rs::disabling_needs_a_live_code_and_not_just_a_session`, `totp.rs::an_operator_removes_a_lost_second_factor_and_ends_the_sessions`, `totp.rs::a_stale_session_cannot_bind_an_authenticator`, `capsule-server/src/auth/account_key/tests.rs::a_sealed_secret_opens_for_its_own_account_alone` and `totp.rs::a_second_factor_store_outage_fails_the_sign_in_closed`.
- Profile: `profile.rs::an_email_cannot_be_changed_through_the_profile` and `profile.rs::a_password_change_ends_every_other_session_and_keeps_this_one`.
- Bounded password checks: `capsule-server/src/auth/credential/tests.rs::a_full_pool_refuses_a_check_and_a_miss_alike` and `capsule-server/src/auth/credential/tests.rs::no_more_than_the_pool_runs_at_once`.
- Limits on guessing: `auth.rs::failures_make_the_next_sign_in_wait_and_never_lock_the_account`, `auth.rs::an_unknown_address_is_slowed_exactly_like_a_known_one`, `auth.rs::a_device_that_has_signed_in_before_gets_in_while_strangers_are_slowed`, `auth.rs::sign_ins_are_limited_per_source_whatever_address_they_try`, `auth.rs::a_strangers_failures_do_not_stop_an_owner_proving_a_password_again`, `auth.rs::an_outage_is_not_counted_as_a_wrong_password`, `profile.rs::a_session_guesses_the_current_password_a_bounded_number_of_times` and `profile.rs::a_password_change_ends_the_wait_at_the_address`.
- Refusals: `auth.rs::a_wrong_password_and_an_unknown_account_are_the_same_answer`.

Nothing tests the planned rules.

## Gaps

None beyond the planned rules.
