---
title: Sign-in through an identity provider
description: OpenID Connect sign-in, the redirect and device flows, and how they bind to a client
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:ffbe8407a891a185a1fa8bb3a900baeba48228a3538387e1281fc7ec1facf12a
  basis: sha256:b164dc4bd5cfa35f30e556e18e7abf90475d708f6fc89a2829ed4dec5ca6bd4f
governs:
  - capsule-server/src/auth/oidc
  - capsule-server/src/routes/oidc.rs
  - capsule-cli/src/oidc.rs
---

A deployment may already have an identity provider and want its accounts, lifecycle policy and second factors to live there. Capsule can act as an OpenID Connect relying party. The password path and the provider path mint the same sessions and differ only in who verifies the credential. A deployment may enable either or both. **Provider-only is the recommended way to run a server** for anyone who already has a provider, and it is the deployment this project hardens first ([](#provider-only-deployments)).

## Threat

The provider decides who may sign in, so it is trusted for authentication. It is not trusted with keys: a provider sign-in opens a session and nothing more (:rule[design/authentication#A1]). The rest of the network is hostile. An attacker may try to make a victim's client finish the attacker's sign-in (login CSRF), to replay a token minted for another request, to steer the server to a different issuer (mix-up), or to fill the server with unfinished ceremonies.

A provider with a live cookie signs a person in without asking them anything, so the moment a callback arrives proves nothing about who is at the keyboard. The server therefore asks when the person last presented a credential and believes only that answer (:rule[O14]), because operations that could lose the account depend on it ([](/design/authorization/#freshness-gated-operations)).

One limit applies today. **The provider cannot end a Capsule session.** An account disabled there can open no new session here, but the sessions it has live on until they expire or the person ends them ([#1708](https://github.com/Capsulsaurus/Capsule/issues/1708)).

## Design

The client asks the server to begin, opens the provider's page itself, receives the redirect itself and hands the result back. The server holds the PKCE verifier, which binds the code to this server. It holds only a hash of a secret the client keeps, which binds the callback to that client.

```mermaid title="Redirect flow"
sequenceDiagram
    participant C as Client
    participant S as Capsule server
    participant P as Identity provider
    C->>C: fresh binding secret
    C->>S: authorize(redirect_uri, hash of secret)
    S->>S: check redirect, charge budget, store ceremony
    S-->>C: provider URL, state, 10-minute deadline
    C->>P: person signs in
    P-->>C: redirect with state and code
    C->>S: callback(state, code, secret)
    S->>S: burn state, compare secret hash
    S->>P: redeem code with PKCE verifier
    P-->>S: ID token
    S->>S: check token, resolve account, honour TOTP
    S-->>C: token pair, or a second-factor challenge
```

## Rules

:::rules[Beginning and finishing a ceremony]{complete}

O1. The only flows are authorization code with PKCE and the device grant. There is no implicit or hybrid flow.

O2. A redirect URI is admitted if it equals the configured one exactly. `http` on `127.0.0.1` or `[::1]` at any port is admitted only when the operator enables loopback redirects, which is off by default. `localhost` is refused, as RFC 8252 advises. The admitted value is stored and replayed byte for byte to the token endpoint.

O3. The counter key is chosen after the redirect is validated, and every refused redirect shares one bucket, so a caller cannot mint counter keys ([](/design/rate-limits/)). The ceremony store has a capacity of its own.

O4 (planned #1542). Beginning and calling back are charged per source address first, so one caller cannot spend the deployment-wide buckets or probe `state`.

O5. `state` is single-use and is burned on the first callback whatever the outcome. Unknown, spent and expired are one answer.

O6. The client binds itself with the S256 hash of a fresh secret of at least 256 bits. The callback compares it in constant time, after burning `state` and before contacting the provider, and a mismatch gets the answer an unknown `state` gets. This defeats login CSRF. The SDK also refuses a foreign `state` without sending it.

:::

:::rules[Trusting the provider]{complete}

O7. An ID token is accepted only with an algorithm of RS256, ES256 or EdDSA, a signature under the provider's published keys, the configured issuer exactly, an audience containing this client, an authorized party that is this client when present, `exp`, `nbf` and `iat` within 60 seconds of skew, the ceremony's nonce and a bounded subject. Several audiences without an authorized party are refused.

O8. Every token refusal is one code on the wire, with the reason in the log. An unreachable provider is a separate error from a refused exchange and from a failure of Capsule's own stores.

O9. Discovery is lazy and cached for a day, so a provider outage never blocks password sign-in. A document whose issuer differs from the configured one is refused. Endpoints must be `https`, unless the issuer is a loopback address literal, and then plain endpoints must be loopback too.

O10. Provider keys are fetched again on an unknown key id at most once a minute, and unconditionally after an hour so revoked keys drop out.

:::

:::rules[Accounts and sessions]{complete}

O11. Accounts are keyed on issuer and subject and never linked by address. The first sign-in creates an account without a password. An account without a password credential never authenticates by password.

O12. An address the provider marks verified is refused if any account holds it, and is reserved otherwise, so registering over it is refused too. An unverified address reserves nothing and collides with nothing, because anyone at the provider could have typed it. The server requests only the scopes `openid email`.

O13. A confirmed TOTP factor is honoured. Both provider flows end in the same code that settles a password sign-in.

O14. The session records the token's `auth_time` as its credential instant, capped at the callback instant, and carries it through a second-factor step. Every redirect sign-in requests the claim by sending a `max_age` too long for any cookie to reach. The device grant has no such parameter. A token without the claim opens a session that is never fresh, so a provider cookie never counts as a fresh credential.

O15. An authenticated client begins a re-authentication on a route of its own, which sends `max_age=0` and records the session's lineage from the credential. The callback must carry an `auth_time` inside the freshness window and name an identity linked to the session's own account. It then refreshes that session, which may have rotated its tokens meanwhile, and answers `204` instead of opening another. Anything else is refused and changes nothing.

O16. Only the operator links an existing account to a provider identity, from the server's own command line and never over the network. The account keeps its password, sessions and data, and an identity it had before stops signing in to it. An identity that signs in to another account is refused, so no link locks somebody else out. A bulk form moves every link from one issuer to another, all of them or none. Both are dry runs by default, and an applied one is recorded in each account's activity log.

:::

## Signing In Without a Browser

A headless client uses the device authorization grant of RFC 8628. The server proxies the provider. The client gets a server-minted handle and the code to show, and the provider's device code never leaves the server.

:::rules[Device grant]{complete}

G1. Begin checks the binding's shape, then a deployment-wide budget, then store capacity. The ceremony lives for the provider's lifetime or 15 minutes, whichever is shorter.

G2. The polling interval is enforced by the server: the provider's value, at least 5 seconds, raised by 5 on every slow-down. A poll that comes early is refused without asking the provider.

G3. The binding is checked in constant time on every poll before the provider is asked. A mismatch ends the ceremony.

G4. The ID token passes every check of :rule[O7] except the nonce, which must be absent. A token that carries a nonce was minted for another request. The server-held device code takes the nonce's place.

G5. A pending answer, a slow-down and an unreachable provider keep the ceremony. Every other answer ends it, and it is ended before the session opens, so two racing polls open one session.

G6. A verification address is held to the endpoint rule of :rule[O9], and a user code to 64 characters without control characters. A provider without the grant is reported as such and not as an outage.

G7 (planned #1542). Begin is charged per source address before the deployment-wide budget.

:::

::source{file="capsule-server/src/store/ceremony.rs" symbol="OIDC_DEVICE_TTL"}

## Signing In From the CLI

The command-line client is a native app in the sense of RFC 8252 and needs no extra server surface. It listens on a loopback port it chose, prints the address and opens it only when it safely can.

:::rules[Native client]{complete}

N1. The listener ends only for a loopback callback that carries this ceremony's `state`. Anything else is answered and ignored, so another local process cannot cut a sign-in short. A provider error for this `state` ends it.

N2. The address is always printed. It is handed to the platform opener only if it is an absolute `http` or `https` URL and, on Linux and BSD, only in a graphical session. The wait is at most 5 minutes and never longer than the ceremony.

N3. The device flow binds no port and never opens a browser. It waits one interval before every poll and gives up at the deadline.

:::

## Provider-Only Deployments

An operator can turn the password path off, and one who runs a provider should. The provider then owns credential strength, lockout and the second factor, and an account created through it has no password here. What remains here is a smaller surface to audit, so the refusal must come before anything else runs. Setting it up is in [](/guides/self-hosting/).

:::rules[Passwords disabled]{complete}

D1. The server refuses to start with passwords disabled and no provider configured. A provider configured by halves is a startup fault.

D2. Registration, login, password re-authentication and password change are refused before a charge, body validation, a directory lookup or Argon2. A malformed body, an unknown address and a known one get the same answer.

D3. Every local account is refused, including one created before the switch. There is no break-glass account, and the operator's recovery is to turn the switch off.

D4. Existing sessions are not revoked. They live out their expiry but cannot prove a password again.

D5. The server's discovery document says whether passwords are accepted and where the provider flow begins. It never publishes the issuer or client id. An unconfigured server answers the begin routes with `404`.

:::

:::caution[Changing how people sign in locks them out until you link them]
Accounts are keyed on issuer and subject (:rule[O11]). After either change below, every person is unknown until the operator links their account (:rule[O16]). A refused sign-in logs the issuer and subject to link.

- **From passwords to provider-only.** Every password account stops working, and its owner's provider sign-in is refused because the address is taken. Link each account.
- **To another provider.** Everyone is refused, or gets a new empty account if the provider does not mark the address verified. Link each account before its owner signs in, because an identity that already has an account cannot be linked to another.
- **A new issuer address of the same provider.** The subjects stay the same, so move them all at once.

:::

### What the Operator Sets Today

Capsule checks that a token is genuine. It does not check who may hold an account, or how strongly they signed in. Until it does, the operator settles it, at the provider except for the last:

1. Assign the application only to the people who may have an account. Anyone the provider lets through gets one (:rule[O11]).
2. Require a phishing-resistant factor, such as a passkey.
3. Name the redirects in use, and no wildcard. Without one of these two settings no browser sign-in works. The web client needs `OIDC_REDIRECT_URL`, one fixed address. The command line listens on `127.0.0.1` at a port that changes each time, so it needs `OIDC_ALLOW_LOOPBACK_REDIRECT=true` and a provider that admits any loopback port.
4. Choose the client type to match. The server has one client id. Some providers admit a changing loopback port only for a public client, which PKCE protects without a secret. If only the web client is used, register a confidential client and set `OIDC_CLIENT_SECRET`.
5. Shorten `SESSION_TTL_DAYS` and `SESSION_HARD_CAP_DAYS` on the server to the longest a person who has left may keep a session. When somebody leaves, disable them at the provider and then end their sessions with `capsule-server account revoke-sessions` (:rule[design/sessions#R6]).

### Hardening Order

The remaining work, most valuable first ([#1708](https://github.com/Capsulsaurus/Capsule/issues/1708)):

1. Deprovisioning: a way for a disabled account to lose its sessions. The design is open.
2. A limit on who may sign in, by a claim the operator names.
3. A required strength of login, by `acr` or `amr`.
4. Budgets per source address: :rule[O4] and :rule[G7].
5. Client authentication without a shared secret.

## Validation

An in-process mock provider covers the flow without a network: `oidc.rs::every_tampered_token_is_refused_with_its_own_reason`, `oidc.rs::a_rotated_key_is_fetched_once_and_then_trusted`, `oidc.rs::a_failed_callback_burns_the_state_too`, `oidc.rs::a_callback_from_a_client_that_did_not_begin_the_ceremony_is_refused`, `oidc.rs::a_refused_redirect_cannot_mint_a_counter_key_and_is_still_throttled`, `oidc.rs::an_address_another_account_holds_is_refused_never_linked`, `oidc.rs::an_operators_link_lets_a_password_account_sign_in_through_the_provider` and `oidc.rs::a_confirmed_second_factor_turns_the_callback_into_a_challenge`. The device grant has `oidc.rs::an_approved_device_sign_in_opens_one_session_and_ends_the_ceremony` and `oidc.rs::a_device_token_is_verified_by_every_check_but_carries_no_nonce`. The claim checks run alone in `capsule-server/src/auth/oidc/claims/tests.rs::a_token_signed_by_a_foreign_key_is_refused`. The CLI listener has `oidc/tests.rs::the_listener_binds_loopback_and_ignores_what_is_not_the_redirect`.

Passwords disabled: `auth.rs::an_oidc_only_server_refuses_before_the_account_directory_is_asked` and `profile.rs::an_oidc_only_server_refuses_a_password_change_and_leaves_the_session_as_it_was`. Fresh credentials: `oidc.rs::a_provider_sign_in_is_fresh_only_when_the_token_proves_it`, `oidc.rs::a_second_factor_does_not_make_an_old_provider_sign_in_fresh`, `oidc.rs::reauthenticating_refreshes_the_session_that_asked_and_opens_nothing` and `oidc.rs::a_reauthentication_that_proves_nothing_changes_nothing`.

Round trips against a real provider are in `oidc_dex.rs::capsule_auth_login_oidc_round_trips_against_dex` and need a container. Nothing tests :rule[O4] or :rule[G7], because they are not built.

## Gaps

The planned rules above, and the items of the hardening order that have no rule yet ([#1708](https://github.com/Capsulsaurus/Capsule/issues/1708)).
