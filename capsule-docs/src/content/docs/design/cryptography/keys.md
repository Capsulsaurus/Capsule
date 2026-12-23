---
title: Key Management
description: The key hierarchy, the account's roots, how everything is recovered from one secret, and what a compromise costs
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c87368b50637d10e5634be6d5e199798a66692d01a10524876a755ea5701ce92
  basis: sha256:cd221e2c9a6142df7a54adcfd834c7c991ee31af37a0a7ba0ca280c5cd943ad3
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/keys/master.rs
  - capsule-core/src/crypto/keys/master/**
  - capsule-core/src/crypto/keys/keystore.rs
  - capsule-core/src/crypto/keys/keystore/**
  - capsule-core/src/crypto/keys/mod.rs
  - capsule-library/src/account.rs
---

Someone who loses every device must get every photo back, and a server that holds all the ciphertext must learn nothing. Both follow from one shape: a hierarchy of keys with a single root that only the user can open.

## Threat

The server operator reads everything the server stores. A thief has a device, or a copy of one. A user forgets a passphrase or loses all devices. Two limits come first, because the rest does not remove them.

- **An enrolled device holds the whole account.** It stores the master key and so opens the identity key and every album key. A compromised device is a compromised account.
- **Nothing here protects the past.** Album keys are kept for as long as the photos are, so whoever takes a device reads what that device could read.

## Key Chain

```mermaid title="Key hierarchy: the master key wraps downward to the per-encryption file key"
flowchart TB
    RS["Recovery secret<br/>held by the user"]:::accent
    MK["Account master key"]:::accent
    IK["User identity key (IK)"]:::client
    DEV["Device keys<br/>DSK / DEK, software halves"]:::client
    AMK["AMK_v{n}<br/>one per album and epoch"]:::client
    FK["File key<br/>one per encryption"]:::client
    BLOB["Sealed blob"]:::server
    RS -->|"Argon2id, wraps (escrow)"| MK
    MK -->|seals| IK
    MK -->|seals| DEV
    MK -->|"seals (album escrow)"| AMK
    AMK -->|derives| FK
    FK -->|keys| BLOB
```

The **master key** is 32 random bytes and the only key with a copy off-device that a person can open. It encrypts no photo. It seals the identity key, the software halves of device keys, and each album's key escrow. The **identity key** signs the list of the account's devices. **Device keys** sign writes and receive wraps. An **album master key** (AMK) opens one album for one epoch. A **file key** opens one encryption of one file.

The direction matters. Keys wrap downward and never up: no album key depends on a device key, so losing a device loses nothing.

:::rules[The hierarchy]{complete}

K1. The master key is the only root that is escrowed, and it encrypts no asset.

K2. Backup and recovery use stored keys. Losing MLS state loses no data.

K3. Each album has one server-side key escrow, sealed under the master key.

K4. A file key is derived from an AMK, or it is carried wrapped under one. Wrapped is only for bytes no member authored: an adopted drop ([](/design/web-upload/)). The signed `key_mode` says which, and it has no effect on authorization.

K5. Every key is generated on a client from the operating system's generator.

K6. Every asymmetric key a user or device holds is hybrid, and both halves must verify, except the MLS leaf key ([](/design/cryptography/devices/#the-mls-leaf-key)).

K7 (planned #1477). The default album's id is derived from the account's first master key and then stored, sealed beside the identity key. Nothing re-derives it. Today it is derived on demand, so rotating the master key would change it.

:::

## User Identity Keys (User IKs)

The identity key is what "this is Alice" means. It is drawn at random and deliberately not derived from the master key, so that replacing a leaked master key does not make the user a stranger to everyone who verified them.

:::rules[Identity key]{complete}

I1. An account has one hybrid signing key, drawn at account creation and independent of the master key.

I2. Its private half is stored only sealed under the master key, for that account's id.

I3 (planned #1581). Contacts compare identity keys by safety numbers. The enrollment safety code ([](/design/cryptography/devices/#enrollment-and-safety-codes)) is between one account's own devices and does not do this.

I4 (planned #1584). A global account reset is an identity-signed revocation certificate at a well-known location. It is irreversible and the last resort when the recovery secret is lost too.

I5 (planned #1591). The identity key signs the device directory, identity and recovery-key changes, the revoke-all proof, the registration proof, an account revocation certificate and a moderation appeal, and nothing else. Every everyday write, a sidecar, an album, stack or group document, is signed by the device that made it ([](/design/cryptography/devices/)). A routine edit then needs no root key in memory, says which device made it, and is bounded by that device's revocation. Today the identity key signs sidecars and documents too.

:::

## Registered accounts

A device keeps its account in one file. The master key in it is wrapped under the library passphrase, and the identity and device seeds are sealed under the master key.

::source{file="capsule-core/src/crypto/keys/keystore.rs" symbol="AccountFile"}

:::rules[Roots and recovery]{complete}

R1. The server never holds the master key in the clear. A device stores it wrapped under the library passphrase, and the server stores it wrapped under the recovery secret ([](/design/backup-recovery/#master-key-escrow)).

R2 (planned #1514). A new device obtains it by enrollment ([](/design/device-enrollment/)) or from the escrow. Enrollment does not transfer it yet, so the escrow is the only way today.

R3. The sealed identity is stored beside the escrow. There is one per account, replaced atomically and independent of the escrow, so a new recovery secret leaves it alone.

R4 (planned #1632). Each album's escrow holds every epoch's AMK, the album's signing seeds and its authority. It is stored again before any asset of a new album or epoch is uploaded ([](/design/backup-recovery/#album-key-escrow)). The CLI does; the SDK and FFI uploads do not.

R5. Neither the sealed identity nor the album escrows is a second root: only the master key opens them.

R6. Recovery opens the escrow, then the sealed identity, creates the library from both, and adopts every escrowed album, all before anything resolves the default album.

R7. An escrow with no sealed identity cannot recover as itself. The error is `error.escrow.identity_not_stored`, and the remedy is to finish backup from a device that holds the identity.

:::

## Non-registered accounts

People without an account hold keys too, and each kind is kept to what it needs.

:::rules[Guests]{complete}

N1 (planned #1365). A share link carries file keys and never an AMK: one key per asset it covers, under the link secret, with an optional passphrase layer ([](/design/share-links/#security-contract)). An asset link does this today, and an album link still carries the AMKs of the epochs it covers.

N2. A guest cannot write into an album. A guest has no write key, so no manifest of theirs verifies.

N3. An upload link has its own **Drop Key**, an X-Wing key pair minted by the client that provisions the link. The public half is in the URL fragment. The private half is sealed under the master key, for that link.

N4. A guest seals under a random key encapsulated to the Drop Key. A trusted client adopts the drop by wrapping that key under the AMK ([](/design/web-upload/#drop-and-adoption-lifecycle)). Revoking the link ends new drops. One already received can still be adopted.

:::

### Delegated/Sponsored accounts

An account whose keys a sponsor holds is a draft with open flaws, and nothing of it is built. It is designed, and its damage bound stated, in [](/design/protocol/identity/sponsored-accounts/).

## The Keys Below the Root

### Device Keys

Each device has a signing key and an encryption key, classical half in hardware where there is any: [](/design/cryptography/devices/).

### Device Directory

The identity key signs the list of a user's devices, which is how anyone else learns which device keys to trust: [](/design/cryptography/devices/#device-directory).

### Album Master Keys (AMKs)

One 32-byte key opens an album for one epoch: [](/design/cryptography/album-keys/).

### Where an AMK Comes From

In an MLS album, from the group's key schedule, once: [](/design/cryptography/album-keys/#where-an-amk-comes-from).

### Key Delivery and Who May Send It

A joiner is handed the keys it cannot compute, and checks who sent them: [](/design/cryptography/album-keys/#key-delivery-and-who-may-send-it).

### Write Authorization

Reading needs an AMK. Writing needs a separate key, which the album attests per epoch: [](/design/cryptography/write-authorization/).

## Key Rotation and Revocation

| What            | How                                                                                                   |
| --------------- | ----------------------------------------------------------------------------------------------------- |
| File key        | Every encryption has a new one ([](/design/cryptography/encryption/#re-keying-on-rewrite))            |
| Album key       | A new epoch ([](/design/cryptography/album-keys/#rotation))                                           |
| Device          | Revoked in the directory, then removed from its groups ([](/design/cryptography/devices/#revocation)) |
| Recovery secret | The escrow is wrapped again under the new secret. The master key is unchanged                         |
| Master key      | :rule[T1]                                                                                             |
| Identity key    | [](#identity-rotation)                                                                                |

:::rules[Master-key rotation]{complete planned="#1583"}

T1. Rotation wraps and seals everything the master key protects again (device wraps, the sealed identity and the ids stored with it, every album escrow, live library settings) and discards the old key only then. Signed-in sessions are unaffected.

:::

### Identity Rotation

A thief who copies a device holds the identity key. To take the account back, the owner needs a secret that no device stores. The recovery secret is one: it is shown once and typed back. It roots a **recovery key**:

```text
seed         = HKDF-SHA512(ikm = Argon2id(recovery_secret, recovery_salt), salt = user_id, info = "recovery-anchor/v1", L = 64)
recovery_key = hybrid Ed25519 + ML-DSA-65 signing key from seed
```

The owner, not the thief, can then replace the identity key. A thief may also try to replace the recovery key, using the identity key it holds. A delay lets the owner see that and stop it. :adr[0028] has the alternatives.

```mermaid title="Replacing an identity or recovery key (planned)"
stateDiagram-v2
    state "Keys in force" as Force
    state "Change announced, locked 7 days" as Locked
    [*] --> Force: first directory publish pins IK and recovery key
    Force --> Force: signed by the recovery key, at once
    Force --> Locked: recovery key change signed by the IK alone
    Locked --> Force: cancelled by the current recovery key
    Locked --> Force: lock expires, change takes effect
```

:::rules[Identity rotation]{complete planned="#1361"}

Z1. The anchor stores `recovery_salt` and the Argon2id parameters, within the bounds of [](/design/cryptography/primitives/#password-based-kdf). The salt differs from the escrow's, so the escrow key and the recovery key never share an Argon2id output.

Z2. The recovery private key exists only while the user enters the secret.

Z3. An identity rotation names the user, the old and new IK and the directory version, and is signed by the recovery key. The server replaces the account's anchor on nothing else. A peer that pinned the recovery key accepts the new IK and shows the change.

Z4. A new recovery key signed by the current one takes effect at once. One signed by the IK alone takes effect after a 7-day lock, announced on every device, and the current recovery key can cancel it.

Z5. The escrow is wrapped again under the rule of :rule[Z4], so a thief with only a device can start a change but cannot finish one the user sees.

Z6. Until the user has typed the secret back once, a resumed setup replaces the recovery key and the escrow under the IK at once ([](/design/device-enrollment/#unconfirmed-setup)). Confirmation is one-way.

Z7. A peer accepts a new recovery key only if the one it pinned signed the change. A change the IK alone signed, the locked one included, gets a warning of first-contact grade, and the old pin stays until the user verifies again. The server's lock is no evidence to a peer that the user made the change.

Z8. The first directory publish pins the recovery key, and the directory's signed core carries it, so a peer can follow a later rotation without trusting anew.

:::

The recovery public key lets its holder test a guess at the recovery secret offline, for one Argon2id evaluation each, and every peer has it. The server can already do so with the escrow. Against a secret of at least 128 random bits this is infeasible. The recovery key is therefore no second root ([](/design/backup-recovery/#single-root-invariant)): it is a public commitment to the same secret.

### Master-Key Compromise

Whoever has the master key can open the identity key, so a compromised master key and a compromised enrolled device are one event.

:::rules[Response to compromise]{complete planned="#1361, #1583"}

C1. From a device the user trusts, with the recovery secret, in this order: rotate the identity key and publish a directory that revokes every device not enrolled again since; rotate the master key; open a new epoch in every album the account belongs to ([](/design/mls-resilience/#group-re-keying-ceremony)).

C2. A user who has lost the recovery secret as well can only reset the account.

:::

What the attacker already has stays readable. What its devices signed before revocation stays in the history, under their names. Writes after the response are clean.

## Deferred

### Owner Group Keys (OGKs)

Several people may one day own one library, each able to recover all of it. The key for that, an owner group key held by every co-owner and sealing each album's AMKs, is deferred past v1 and **does not exist**. No recovery path, damage bound or interface may count on it.

What it would add is recovery of an album that a co-owner never joined. v1 answers the nearby needs otherwise: one account with many devices shares the master key and the album escrows, a shared album delivers its own keys, a lost recovery secret is covered by a remaining device or recovery shares, and any device of an account opens a guest drop.

:::rules[What is reserved for it]{complete}

O1. Every schema that has both keeps `owner_id` distinct from `user_id`, though every owner is one user today.

O2 (planned #1535). The HKDF label prefix `owner-group/`, the MLS exporter prefix `capsule ogk` and the master-seal purpose `ogk` have no other use. Nothing checks this today.

O3. No format carries an empty or placeholder field for it. It would be a new escrow slot and new optional keys.

:::

A later design must keep the single root (the key is reachable from each co-owner's master key), seal keys and never assets, rotate on every change of owners and say plainly that a removed one keeps what it held, be opt-in per library, be additive in every signed record under a new `protocol_version`, and never let the server add an owner.

### Project Release Keys

Capsule holds no project signing key. A model release is accepted by the hash a client build pins ([](/design/ai/#pinned-releases)), and a place-name data pack the same way (:rule[design/places#N7]), so no key exists whose theft would let someone ship weights or data to every client.

## Failure Modes

Paths are the numbered [](/design/backup-recovery/#recovery-paths).

| Failure                             | What limits it                                                            | Recovery                                               |
| ----------------------------------- | ------------------------------------------------------------------------- | ------------------------------------------------------ |
| A device is lost                    | Device keys are disposable                                                | Enroll again (path 1 or 2)                             |
| A device is compromised             | Nothing: it holds the account                                             | [](#master-key-compromise)                             |
| The master key leaks                | Nothing: it opens the identity                                            | [](#master-key-compromise)                             |
| An AMK is lost                      | Escrow and backup hold it                                                 | Path 3 or 4                                            |
| An AMK or write key leaks           | One epoch of one album                                                    | A new epoch, which the old key neither reads nor signs |
| A write key is lost                 | Reading is unaffected                                                     | The next epoch mints one                               |
| The server is compromised           | It holds no key and authorizes nothing                                    | Fetch from another copy; re-verify                     |
| One half of a hybrid is broken      | The other half holds                                                      | A new suite                                            |
| A server serves hostile Argon2 cost | [](/design/cryptography/primitives/#password-based-kdf), unenforced today | Refuse before any work                                 |

## Validation

- A wrong passphrase, a swapped seal or another account's id never unlocks: `capsule-core/src/crypto/keys/keystore/tests.rs::wrong_passphrase_fails_to_unlock`, `exchanged_identity_and_device_seals_do_not_unlock`, `an_account_file_naming_other_ids_does_not_unlock`, `a_sealed_identity_refuses_another_account_id`.
- The escrow keeps what it must: `capsule-core/src/crypto/keys/albumstore/tests.rs::a_read_only_album_never_supersedes_an_escrow_that_carries_its_seeds`.
- Recovery adopts albums first: `capsule-library/src/lifecycle/album/tests.rs::a_recovered_library_adopts_every_escrowed_album_before_ensure_album`.

Not tested, because unbuilt: master-key rotation, identity rotation and its lock, and the stored default album id.

## Gaps

- [#1361](https://github.com/Capsulsaurus/Capsule/issues/1361): recovery-rooted identity rotation.
- [#1477](https://github.com/Capsulsaurus/Capsule/issues/1477): the default album id is not stored.
- [#1365](https://github.com/Capsulsaurus/Capsule/issues/1365): album links carry AMKs.
- [#1444](https://github.com/Capsulsaurus/Capsule/issues/1444): escrow writes are not signed and have no time lock.
- [#1478](https://github.com/Capsulsaurus/Capsule/issues/1478): Argon2id bounds.
- [#1386](https://github.com/Capsulsaurus/Capsule/issues/1386): sponsored accounts.
