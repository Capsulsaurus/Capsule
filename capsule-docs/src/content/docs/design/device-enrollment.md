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
  - capsule-core/src/enrollment/key_transfer.rs
  - capsule-core/src/crypto/keys/safety_code.rs
  - capsule-library/src/lifecycle/enrollment.rs
  - capsule-server/src/enrollment
  - capsule-server/src/routes/enroll.rs
  - capsule-sdk/src/directory.rs
  - capsule-sdk/src/enrollment.rs
  - capsule-cli/src/remote/devices.rs
---

Each device has its own signing and encryption keys, listed in the account's signed device directory ([](/design/cryptography/devices/#device-directory)). Two ceremonies put a device there. The first device creates the account's keys. Every later device is admitted by one that is already listed. Coming back after losing every device is recovery and not enrollment ([](/design/backup-recovery/)).

## Threat

Signing in says who owns the account and gives no access to data. Data authority comes from keys, so the question in both ceremonies is which key the account ends up trusting. A stolen session must not admit a device. The relay that carries messages between two devices is assumed to be hostile: it may read, drop, reorder and replace them. An attacker may guess codes.

What each of these can still do:

- **The relay** can stop a ceremony at any point, and sees who adds a device, when, and the public keys of both. It has one guess in 10^12 at taking the new device's place, and a failed guess shows as two different codes.
- **A thief of the session** gets no further than the code: issuing one needs a fresh credential.
- **A thief with an enrolled device's keys** can admit a device of its own without any of this, since that device holds the account's root keys (:adr[0050]).
- **A user who confirms without looking** gives the account away. Nothing else in the ceremony can catch that.

The command line runs the ceremony (`capsule device add`, `capsule device join`). The apps have no screen for it.

A server cannot check a fingerprint or a passcode. What it checks is that the account holder proved a credential within a few minutes. The local prompt is the client's own and the server takes it on trust.

## First-Device Enrollment

Keys are made before anything is sent, and each server step needs the one before it. Registration pins the identity key. The first publish verifies under it. The first escrow is signed under it and pins the recovery key, which the next publish names.

```mermaid title="First device"
sequenceDiagram
    participant D as Device
    participant S as Server
    participant U as User
    D->>D: master key, recovery secret, identity key, device keys
    D->>D: persist everything except the recovery secret
    D->>S: register(address, password, identity key, proof)
    D->>S: publish directory (identity key signs)
    D->>D: default album, this device the sole writer
    D->>U: show the recovery secret
    U->>D: type it back
    D->>S: escrow, signed by the identity and recovery keys
    D->>S: publish directory (names the recovery key)
```

:::rules[Bootstrap]{complete}

F1. The master key comes from the operating system's random source. The identity key is random and never derived from the master key.

F2. The directory's first publish is signed by the identity key, and the account can write from then on.

F3. The classical half of a device key is non-exportable in the secure element where one exists. A refusal by the element fails with an actionable error and leaves no partial state. Where the hardware path is not available, which today is everywhere but the Android app, both halves are software ([](/design/cryptography/devices/#device-keys)).

F4. The master key, the identity key and the device keys are persisted before anything is sent, and registration carries the identity key with a proof of possession. On a provider deployment the first publish pins the anchor instead.

F5. The recovery key, derived from the recovery secret, is pinned by the first escrow and then named in the directory (:rule[design/cryptography/keys#Z8]).

F6. The first escrow is signed by the identity key and by the new recovery key ([](/design/backup-recovery/#master-key-escrow)). It needs a fresh session, which registration opens.

F7. The default album's id is derived once from the first master key and stored in the sealed identity, so rotating the master key keeps the album. A failure to create it leaves the account valid, and the album is created before the first import.

F8. The recovery secret is shown behind a gate the user passes only by typing it back. Nothing is stored before.

:::

### Unconfirmed Setup

The recovery secret is never persisted. Until the user types it back, nobody is known to hold it, so a time lock keyed on it would protect nothing. Between the first publish and the first escrow the account is in **unconfirmed setup**. A thief with a copy of the device can set the first secret in that time, so a client asks for it early.

:::rules[Unconfirmed setup]{complete}

U1. An account without a recovery key takes its first escrow under the identity key at once. Setup that stopped before the secret was typed back starts again with a new secret, and nothing on the server has to be undone.

U2. This happens once. From then on every change of recovery key or escrow follows :rule[design/cryptography/keys#Z4].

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
    B->>A: confirmed
    A->>A: sign a directory that lists B
    A->>S: publish directory
    A->>B: signed directory
    A->>B: the account's keys, sealed to B
    B->>B: check both, then create the library
    B->>A: done
```

:::rules[Finding each other]{complete}

C1. Issuing a code requires a fresh credential (:rule[design/authorization#F1]). A session token alone does not suffice.

C2. A code is single-use, expires after 10 minutes and has two spellings that burn together: a QR form with 122 random bits, and an 8-digit fallback that a person can type. An expired code is indistinguishable from one that never existed.

C3. Redemption is charged before the code is looked up, successes included, and the key is the spelling and not the value. Every fallback guess from every source spends one deployment-wide budget, so at most about 330 guesses reach any one code in its life, a chance of about 3 in a million. The QR form has its own bucket, so a flood of typed guesses does not stop scanning.

C4. The limiter fails closed. An unreachable counter store refuses the redemption and never admits it unbudgeted.

C5. Redemption is charged per source before the shared bucket, and the relay per channel.

C6. The relay stores opaque payloads up to a fixed size, delivers each once, in order and only in its direction, and closes with the ceremony's window or when A says so. Anyone who holds the channel handle may post. The integrity of the ceremony never rests on the code or on the relay.

C7. A mailbox holds at most 16 payloads, so a leaked handle cannot fill the server's storage.

C8. The client that asks for a code first asks for local authorization on that device. The command line takes the library passphrase for it.

:::

::source{file="capsule-server/src/counter/budgets.rs" symbol="ENROLLMENT_REDEMPTION"}

:::rules[Admitting the device]{complete}

A1. B commits to its keys before A reveals its own, and A checks what B reveals against the commitment. Each side draws a fresh nonce once per ceremony, and both the commitment and the code cover it.

A2. Both devices derive the safety code from what they received. The user confirms on both devices that the codes match and that the device is the one meant. B says so to A, and A signs nothing before both have confirmed. That message is not authenticated: it saves a useless directory entry, and A's own user is the check that counts.

A3. A admits B only by cross-signing B's public keys into the next directory version under the identity key, and then publishes it. An entry whose id or signing key is already listed, or that is revoked, is refused. The entry is dated by A's clock and not by a claim of B's.

A4. B verifies the directory it receives under the identity key that the safety code covered, and finds itself in it under its own keys.

A5. A sends B the account's keys by encapsulating to B's device encryption key, which is hybrid, and sealing them under the shared secret with everything the two compared as context ([](#the-key-transfer)). The safety code already covers that key (:rule[A2]), so a relay cannot substitute its own. An ephemeral X25519 exchange alone is not enough: whoever recorded it could open the master key once X25519 falls.

A6 (planned #1787). B joins every album of the account ([](/design/cryptography/mls/)). Where the account is a reader, A only proposes B's leaf, and an owner or writer commits it.

A7. B creates its library only once it holds the keys and the directory. A ceremony that stops leaves B with nothing.

:::

::source{file="capsule-core/src/crypto/keys/safety_code.rs" symbol="SAFETY_CODE_DIGITS"}

### The Key Transfer

The message that carries the keys names how it was made, so another construction can be added later and an old build refuses it by name.

::source{file="capsule-core/src/enrollment/key_transfer.rs" symbol="SealedKeys"}

```text
kem_ct, shared = Encapsulate(B's device encryption key)
context        = canonical CBOR of { suite, kem, purpose: "own-device", kem_ct, initiator, enrollee }
key            = HKDF-SHA512(ikm = shared, salt = SHA-256(context), info = "enrollment-key-transfer/v1", L = 32)
sealed         = key envelope under key over { master_key, sealed_identity }
```

`initiator` and `enrollee` are what the two devices advertised, whole: account and device ids, public keys and nonces.

:::rules[The sealed keys]{complete}

X1. `kem` follows from B's key: X-Wing for a software one, and ML-KEM-768 with P-256 for one a secure element holds. A message whose suite is unknown, or whose KEM is not the one B's key calls for, is refused. Nothing falls back to a weaker one.

X2. The purpose and both sides' advertisements are under the seal, so keys sealed in one ceremony open in no other, and keys sealed for one purpose are refused for another.

X3. B takes the keys only if the identity key they open is the one the safety code covered. The seal alone does not say who made it, because anyone can encapsulate to a public key.

X4. A seals the keys only after the user has confirmed the code, and sends them only after the directory that lists B is published.

:::

The transfer has no forward secrecy of its own. Whoever recorded it and later takes B's device encryption key can open it, and by then that device holds the master key anyway.

Recovery from another device reuses the channel and the key transfer, but replaces a device instead of adding one.

## Failure handling

| Failure                                          | Outcome                                                                  |
| ------------------------------------------------ | ------------------------------------------------------------------------ |
| Abandoned midway                                 | The code expires and nothing is persisted                                |
| Safety codes differ                              | Abort, nothing signed                                                    |
| A stops between publishing and handing over      | B is listed and has no keys. `capsule device remove` takes it off again  |
| Stolen session token                             | Cannot issue a code                                                      |
| Counter store unreachable at redemption          | Refused; B retries later                                                 |
| Fallback budget spent by a flood                 | Typing waits for the next minute, scanning still works                   |
| Directory cannot be persisted after a cross-sign | The directory is unchanged                                               |
| Crash between registering and publishing         | The persisted keys resume setup under the same anchor                    |
| Crash before the recovery secret is typed back   | Nothing was stored; setup shows a new secret (:rule[U1])                 |
| Server unreachable at publish                    | The device keys stay valid locally and the publish is retried            |
| Never published                                  | The account is swept (:rule[design/authentication#I6])                   |

## Validation

Server: `enroll.rs::a_stolen_session_token_cannot_start_a_device_add`, `enroll.rs::a_code_is_single_use_and_both_spellings_burn_together`, `enroll.rs::a_code_expires_and_is_then_indistinguishable_from_one_that_never_existed`, `enroll.rs::brute_forcing_the_fallback_with_distinct_guesses_is_rate_limited`, `enroll.rs::the_fallback_budget_is_shared_by_every_pending_enrollment` and `enroll.rs::a_code_opens_a_channel_and_the_two_mailboxes_do_not_cross`. Client: `enrollment/tests.rs::a_relay_that_swaps_the_enrollee_keys_diverges_the_codes`, `enrollment/tests.rs::each_ceremony_draws_fresh_nonces_that_the_code_and_commitment_cover`, `enrollment/tests.rs::cross_signing_a_listed_device_is_refused_and_changes_nothing` and `enrollment/tests.rs::a_cross_sign_that_cannot_be_persisted_changes_nothing`. `safety_code/tests.rs::the_code_is_pinned` fixes the code's derivation. `capsule-e2e/tests/case_12_enrollment.rs` runs the ceremony over a real relay, with a variant that swaps keys.

The key transfer: `key_transfer/tests.rs::keys_sealed_in_one_ceremony_open_in_no_other` and its neighbours, for both kinds of device key. The commands: `capsule-e2e/tests/case_20_add_device.rs`, over a real server, with a "no" on either side and a wrong code.

Nothing tests crash recovery during the bootstrap.

## Gaps

[#1787](https://github.com/Capsulsaurus/Capsule/issues/1787).
