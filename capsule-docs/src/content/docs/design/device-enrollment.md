---
title: Device Enrollment
description: First-device bootstrap and cross-device add ceremonies for Capsule accounts
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:dfa3a3c3de0428104c2efd70460f49f3b34cc20a012c85907a301381f39ee642
  basis: sha256:5e0e782872b6c68ba6faba21b88c1b1f840eaa2eddb2046e785854753add1a28
governs:
  - capsule-core/src/enrollment.rs
  - capsule-core/src/crypto/keys/safety_code.rs
  - capsule-library/src/lifecycle/enrollment.rs
  - capsule-server/src/enrollment
  - capsule-server/src/routes/enroll.rs
  - capsule-sdk/src/directory.rs
---

Each device has its own signing and encryption keys, listed in the account's signed device directory ([](/design/cryptography/devices/#device-directory)). Two ceremonies put a device there. The first device creates the account's keys. Every later device is admitted by one that is already listed. Coming back after losing every device is recovery and not enrollment ([](/design/backup-recovery/)).

## Threat

Signing in says who owns the account and gives no access to data. Data authority comes from keys, so the question in both ceremonies is which key the account ends up trusting. A stolen session must not admit a device. The relay that carries messages between two devices is assumed to be hostile: it may read, drop, reorder and replace them. An attacker may guess codes.

What is missing today matters more than what is there:

- **The master key is never transferred.** The channel's key agreement and seal are not specified ([#1514](https://github.com/Capsulsaurus/Capsule/issues/1514)). A device added now is listed in the directory and cannot decrypt the library.
- There is no recovery key, no confirmation of the recovery secret and no unconfirmed-setup state ([#1361](https://github.com/Capsulsaurus/Capsule/issues/1361)).
- Registration does not carry the identity key ([#1441](https://github.com/Capsulsaurus/Capsule/issues/1441)).
- A relay mailbox has no bound on the number of payloads, and redemption has no budget per source (:rule[design/rate-limits#B5]).
- No client has a command or a screen for adding a device. The ceremony runs only in tests.

A server cannot check a fingerprint or a passcode. What it checks is that the account holder proved a credential within a few minutes. The local prompt is the client's own and the server takes it on trust.

## First-Device Enrollment

Keys are made before anything is sent, and each server step needs the one before it. Registration pins the identity key. The first publish verifies under it and pins the recovery key. The escrow stores are signed by keys those two steps pinned.

```mermaid title="First device (target)"
sequenceDiagram
    participant D as Device
    participant S as Server
    participant U as User
    D->>D: master key, recovery secret, identity key, device keys
    D->>D: persist everything except the recovery secret
    D->>S: register(address, password, identity key, proof)
    D->>S: publish directory (identity key signs, pins recovery key)
    D->>S: master-key escrow and sealed identity
    D->>D: default album, this device the sole writer
    D->>U: show the recovery secret
    U->>D: type it back
    D->>S: confirmation signed by the recovery key
```

:::rules[Bootstrap]{complete}

F1. The master key comes from the operating system's random source. The identity key is random and never derived from the master key.

F2. The directory's first publish is signed by the identity key, and the account can write from then on.

F3. The classical half of a device key is non-exportable in the secure element where one exists. A refusal by the element fails with an actionable error and leaves no partial state. Where the hardware path is not available, which today is everywhere but the Android app, both halves are software ([](/design/cryptography/devices/#device-keys)).

F4 (planned #1441). The master key, the identity key and the device keys are persisted before anything is sent, and registration carries the identity key with a proof of possession. On a provider deployment the first publish pins the anchor instead.

F5 (planned #1361). The directory carries the recovery verification key, derived from the recovery secret, and the first publish pins it.

F6 (planned #1444). The master-key escrow is stored under a signature by the recovery key, and the sealed identity under one by the device ([](/design/backup-recovery/#master-key-escrow)). Both use the session that registration opened, which is fresh.

F7 (planned #1477). The default album's id is derived once from the first master key and stored in the sealed identity, so rotating the master key keeps the album. A failure to create it leaves the account valid, and the album is created before the first import.

F8 (planned #1361). The recovery secret is shown behind a gate the user passes only by typing it back. The typed secret derives the recovery key, which signs a confirmation the server records.

:::

### Unconfirmed Setup

The recovery secret is never persisted. Until the user types it back, nobody is known to hold it, so a time lock keyed on it would protect nothing. Between the first publish and the confirmation the account is in **unconfirmed setup**.

:::rules[Unconfirmed setup]{complete planned="#1361"}

U1. While unconfirmed, a resumed setup generates a new recovery secret and key, republishes the directory under the identity key and stores a new escrow. The server accepts that at once, without the 7-day lock.

U2. Confirmation is one-way. From then on every change of recovery key or escrow follows the rule of :rule[design/cryptography/keys#Z4]: at once when the current recovery key signs it, after the time lock otherwise.

U3. Lock-free replacement ends 7 days after the first publish. After that the server applies the lock anyway and the client keeps prompting, so an abandoned setup does not stay open.

U4. While unconfirmed, the device neither invites, shares nor accepts an invitation, so no peer has pinned a recovery key that may still change.

:::

## Cross-Device Add

Device A is signed in and holds the master key. Device B has nothing. The server gives them a code to find each other and a mailbox to talk through, and neither is trusted. What makes the ceremony sound is a short code that both devices derive from what they received and the user compares.

A short code alone can be ground: an attacker in the middle chooses the keys it shows each side, so it can search for two sets that give the same code. The order of messages prevents that. B commits to its keys first. A then reveals its keys with a fresh nonce. Only then does B reveal what it committed to. Every input the attacker controls is fixed before it learns an input it needs, so it gets one blind guess at twelve digits.

```mermaid title="Adding device B"
sequenceDiagram
    participant A as Device A
    participant S as Server relay
    participant B as Device B
    A->>S: issue code (fresh credential)
    S-->>A: QR code and 8-digit fallback, 10 minutes
    B->>S: redeem code
    S-->>B: channel handle
    B->>A: commitment to B's keys and nonce
    A->>B: A's keys, identity key, nonce
    B->>A: B's keys and nonce
    A->>A: check against the commitment
    Note over A,B: both show a 12-digit safety code, the user compares
    A->>A: cross-sign B into the directory
    A->>S: publish directory
    A->>B: signed directory
    Note over A,B: master key under the channel key, not built
```

:::rules[Finding each other]{complete}

C1. Issuing a code requires a fresh credential (:rule[design/authorization#F1]). A session token alone does not suffice.

C2. A code is single-use, expires after 10 minutes and has two spellings that burn together: a QR form with 122 random bits, and an 8-digit fallback that a person can type. An expired code is indistinguishable from one that never existed.

C3. Redemption is charged before the code is looked up, successes included, and the key is the spelling and not the value. Every fallback guess from every source spends one deployment-wide budget, so at most about 330 guesses reach any one code in its life, a chance of about 3 in a million. The QR form has its own bucket, so a flood of typed guesses does not stop scanning.

C4. The limiter fails closed. An unreachable counter store refuses the redemption and never admits it unbudgeted.

C5 (planned #1542). Redemption is charged per source before the shared bucket, and the relay per channel.

C6. The relay stores opaque payloads up to a fixed size, delivers each once, in order and only in its direction, and closes with the ceremony's window or when A says so. Anyone who holds the channel handle may post. The integrity of the ceremony never rests on the code or on the relay.

C7 (planned #1542). A mailbox holds at most 16 payloads, so a leaked handle cannot fill the server's storage.

C8 (planned #1582). The client that asks for a code first asks for local authorization on that device.

:::

::source{file="capsule-server/src/counter/budgets.rs" symbol="ENROLLMENT_REDEMPTION"}

:::rules[Admitting the device]{complete}

A1 (planned #1582). B commits to its keys before A reveals its own, and A checks what B reveals against the commitment. Each side draws a fresh nonce once per ceremony, and both the commitment and the code cover it.

A2 (planned #1582). Both devices derive the safety code from what they received. The user confirms on both devices that the codes match and that the device is the one meant. A mismatch aborts before anything is signed.

A3 (planned #1582). A admits B only by cross-signing B's public keys into the next directory version under the identity key, and then publishes it. An entry whose id or signing key is already listed, or that is revoked, is refused. The entry is dated by A's clock and not by a claim of B's.

A4 (planned #1582). B verifies the directory it receives under the identity key that the safety code covered.

A5 (planned #1514). A sends B its keys by encapsulating to B's device encryption key, which is hybrid, and sealing them under the shared secret with the ceremony's nonces and both device ids as context. The safety code already covers that key (:rule[A2]), so a relay cannot substitute its own. An ephemeral X25519 exchange alone is not enough: whoever recorded it could open the master key once X25519 falls.

A6 (planned #1359). B joins every album of the account ([](/design/cryptography/mls/)). Where the account is a reader, A only proposes B's leaf, and an owner or writer commits it.

:::

::source{file="capsule-core/src/crypto/keys/safety_code.rs" symbol="SAFETY_CODE_DIGITS"}

Recovery from another device reuses the channel and the key transfer, but replaces a device instead of adding one.

## Failure handling

| Failure                                          | Outcome                                                                  |
| ------------------------------------------------ | ------------------------------------------------------------------------ |
| Abandoned midway                                 | The code expires and nothing is persisted                                |
| Safety codes differ                              | Abort, nothing signed                                                    |
| Stolen session token                             | Cannot issue a code                                                      |
| Counter store unreachable at redemption          | Refused; B retries later                                                 |
| Fallback budget spent by a flood                 | Typing waits for the next minute, scanning still works                   |
| Directory cannot be persisted after a cross-sign | The directory is unchanged                                               |
| Crash between registering and publishing         | Planned: the persisted keys resume setup under the same anchor           |
| Crash before the recovery secret is typed back   | Planned: a new secret replaces the pinned key and any escrow (:rule[U1]) |
| Server unreachable at publish                    | The device keys stay valid locally and the publish is retried            |
| Never published                                  | Planned: the account is swept (:rule[design/authentication#I6])          |

## Validation

Server: `enroll.rs::a_stolen_session_token_cannot_start_a_device_add`, `enroll.rs::a_code_is_single_use_and_both_spellings_burn_together`, `enroll.rs::a_code_expires_and_is_then_indistinguishable_from_one_that_never_existed`, `enroll.rs::brute_forcing_the_fallback_with_distinct_guesses_is_rate_limited`, `enroll.rs::the_fallback_budget_is_shared_by_every_pending_enrollment` and `enroll.rs::a_code_opens_a_channel_and_the_two_mailboxes_do_not_cross`. Client: `enrollment/tests.rs::a_relay_that_swaps_the_enrollee_keys_diverges_the_codes`, `enrollment/tests.rs::each_ceremony_draws_fresh_nonces_that_the_code_and_commitment_cover`, `enrollment/tests.rs::cross_signing_a_listed_device_is_refused_and_changes_nothing` and `enrollment/tests.rs::a_cross_sign_that_cannot_be_persisted_changes_nothing`. `safety_code/tests.rs::the_code_is_pinned` fixes the code's derivation. `capsule-e2e/tests/case_12_enrollment.rs` runs the ceremony over a real relay, with a variant that swaps keys.

Nothing tests crash recovery during the bootstrap, the recovery secret or the master-key transfer.

## Gaps

[#1514](https://github.com/Capsulsaurus/Capsule/issues/1514), [#1361](https://github.com/Capsulsaurus/Capsule/issues/1361), [#1441](https://github.com/Capsulsaurus/Capsule/issues/1441), [#1444](https://github.com/Capsulsaurus/Capsule/issues/1444), [#1477](https://github.com/Capsulsaurus/Capsule/issues/1477) and [#1359](https://github.com/Capsulsaurus/Capsule/issues/1359).
