---
title: Key Management
description: The key hierarchy, the account's roots, how everything is recovered from one secret, and what a compromise costs
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c87368b50637d10e5634be6d5e199798a66692d01a10524876a755ea5701ce92
  basis: sha256:a990186df3dc3ae992f068e66385860bd5b9427d3c3cb8b16f089848d3929266
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/account_revocation.rs
  - capsule-core/src/crypto/keys/master.rs
  - capsule-core/src/crypto/keys/master/**
  - capsule-core/src/crypto/keys/keystore.rs
  - capsule-core/src/crypto/keys/keystore/**
  - capsule-core/src/crypto/keys/mod.rs
  - capsule-core/src/crypto/keys/sealed_secret.rs
  - capsule-library/src/account.rs
  - capsule-app/src/remember.rs
  - capsule-app/src/remember/**
  - capsule-app/src/recent.rs
  - capsule-app/src/recent/**
  - capsule-cli/src/unlock.rs
  - capsule-desktop/src/remember.rs
  - capsule-desktop/src/remember/**
  - capsule-desktop/src/window/recent.rs
---

Someone who loses every device must get every photo back, and a server that holds all the ciphertext must learn nothing. Both follow from one shape: a hierarchy of keys with a single root that only the user can open.

## Threat

The server operator reads everything the server stores. A thief has a device, or a copy of one. A user forgets a passphrase or loses all devices. Two limits come first, because the rest does not remove them.

- **An enrolled device holds the whole account.** It stores the master key and so opens the identity key and every album key. A compromised device is a compromised account ([](#taking-the-root-off-the-devices)).
- **Nothing here protects the past.** Album keys are kept for as long as the photos are, so whoever takes a device reads what that device could read.

## Key Chain

**The master key is :size[MasterKey]{file="capsule-core/src/crypto/keys/master.rs"} from the operating system's random generator.** Nothing is computed to make it, it is not derived from a password, and everything else in the account hangs from it. It encrypts no photo.

Open an entry to see how each key is made, what opens it and where it is specified. Sizes are read from the code. An entry hangs from the key that opens or makes it.

:::key-tree

- **Recovery secret**: at least 128 random bits, held by the user

  Capsule mints 256 bits and shows them once. Argon2id turns the secret into a wrap key ([](/design/cryptography/primitives/#password-based-kdf)). The server stores what it wraps and never sees it ([](/design/backup-recovery/#master-key-escrow)).
  - **Master key**: :size[MasterKey]{file="capsule-core/src/crypto/keys/master.rs"}, random

    Opened by the recovery secret, or on a device by the library passphrase. It seals each secret below under a subkey of its own (:source[SealPurpose]{file="capsule-core/src/crypto/keys/master.rs"}).
    - **Identity key**: private :size[SEED_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs" times="2"}, public :size[ED_PK_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"} and :size[ML_PK_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"}

      Two random seeds, one for Ed25519 and one for ML-DSA-65. Signs the list of the account's devices ([](#user-identity-keys-user-iks)). :source[HybridSigningKey]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"}

    - **Device signing key**: the same shape, one pair per device

      Signs manifests as this device. With a secure element the classical half is a P-256 key that never leaves it, and only the ML-DSA-65 seed is sealed here ([](/design/cryptography/devices/#device-keys)). :source[P256HybridSigningKey]{file="capsule-core/src/crypto/keys/p256.rs"}

    - **Device encryption key**: private :size[DEK_SEED_LEN]{file="capsule-core/src/crypto/keys/kem.rs"}, public :size[DEK_PUBLIC_LEN]{file="capsule-core/src/crypto/keys/kem.rs"} or :size[DEK_P256_PUBLIC_LEN]{file="capsule-core/src/crypto/keys/kem_p256.rs"}

      Enrollment hands this device its keys by encapsulating to it (:rule[design/device-enrollment#A5]). Nothing else uses it ([](/design/cryptography/primitives/#kem)). The larger public key is the one with a P-256 half in hardware. :source[DekKeypair]{file="capsule-core/src/crypto/keys/kem.rs"}

    - **Album escrow**: one sealed blob per album

      Holds every epoch's album key, the write and admin seeds and the album's authority ([](/design/backup-recovery/#album-key-escrow)). :source[PersistedAlbum]{file="capsule-core/src/crypto/keys/albumstore.rs"}
      - **Album master key (AMK)**: :size[Amk]{file="capsule-core/src/crypto/keys/album.rs"} per album and epoch

        Random today. In an MLS album it will come from the group's key schedule ([](/design/cryptography/album-keys/#where-an-amk-comes-from)). Every member holds it, and it opens the album for one epoch. :source[Amk]{file="capsule-core/src/crypto/keys/album.rs"}
        - **File key**: :size[derive_file_key]{file="capsule-core/src/crypto/keys/album.rs"}, one per encryption

          HKDF-SHA512 of the AMK, salted with the file id and the random nonce prefix of that one encryption ([](/design/cryptography/encryption/#asset-key-derivation)). :source[derive_file_key]{file="capsule-core/src/crypto/keys/album.rs"}

        - **Metadata key**: :size[derive_blob_key]{file="capsule-core/src/crypto/keys/album.rs"}, one per write

          The same derivation under another label, salted with the asset id and that write's nonce ([](/design/cryptography/encryption/#metadata-encryption)). :source[derive_blob_key]{file="capsule-core/src/crypto/keys/album.rs"}

        - **Wrap key of an adopted drop**: :size[derive_wrap_key]{file="capsule-core/src/crypto/keys/album.rs"}

          Wraps the random file key a guest chose ([](/design/web-upload/)). :source[derive_wrap_key]{file="capsule-core/src/crypto/keys/album.rs"}

      - **Write-tier key**: private :size[SEED_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs" times="2"}, one pair per epoch

        Random. Signs manifests as someone allowed to write, and only writers hold it ([](/design/cryptography/write-authorization/)).

      - **Admin-tier key**: private :size[SEED_LEN]{file="capsule-core/src/crypto/keys/hybrid_sig.rs" times="2"}, one pair per album

        Random. Signs the album's epoch ledger. Only the owner's devices and this escrow hold it ([](/design/cryptography/album-keys/#album-master-keys-amks)).

    - **Drop Key**: private :size[DEK_SEED_LEN]{file="capsule-core/src/crypto/keys/kem.rs"}, one pair per upload link

      A guest seals to its public half ([](#non-registered-accounts)). The private half waits on the server for whichever device reviews ([](#keys-kept-on-the-server)).

  - **Backup wrap key**: :size[derive_wrap_key]{file="capsule-core/src/crypto/pwkdf.rs"}, one per artifact

    Derived from the same secret with a salt of its own ([](/design/backup-recovery/#backup-artifact)).

:::

The direction matters. Keys open downward and never up: no album key depends on a device key, so losing a device loses nothing.

:::rules[The hierarchy]{complete}

K1. The master key is the only root that is escrowed, and it encrypts no asset.

K2. Backup and recovery use stored keys. Losing MLS state loses no data.

K3. Each album has one server-side key escrow, sealed under the master key.

K4. A file key is derived from an AMK, or it is carried wrapped under one. Wrapped is only for bytes that are already sealed: an adopted drop ([](/design/web-upload/)), and an original another album of the same owner holds ([](/design/organization/#several-albums)). The signed `key_mode` says which, and it has no effect on authorization.

K5. Every key is generated on a client from the operating system's generator.

K6. Every asymmetric key a user or device holds is hybrid, and both halves must verify, except the MLS leaf key ([](/design/cryptography/devices/#the-mls-leaf-key)).

K7. The default album's id is derived from the account's first master key and then stored, sealed with the identity key. Nothing derives it again, so another master key keeps the album. A seal made before the id was stored holds the key alone, and opening it derives the id that build used.

:::

## User Identity Keys (User IKs)

The identity key is what "this is Alice" means. It is drawn at random and deliberately not derived from the master key, so that replacing a leaked master key does not make the user a stranger to everyone who verified them.

**In code:** :source[HybridSigningKey]{file="capsule-core/src/crypto/keys/hybrid_sig.rs"}, published in the :source[DirectoryCore]{file="capsule-core/src/crypto/keys/directory.rs"}.

:::rules[Identity key]{complete}

I1. An account has one hybrid signing key, drawn at account creation and independent of the master key.

I2. Its private half is stored only sealed under the master key, for that account's id.

I3. Contacts compare identity keys by safety numbers ([](/design/cryptography/devices/#safety-numbers)). The enrollment safety code ([](/design/cryptography/devices/#enrollment-and-safety-codes)) is between one account's own devices and does not do this.

I4. An account is ended by a revocation certificate that its identity key signs, served to anyone at `/.well-known/capsule/account-revocations/{user_id}`. It is irreversible and the last resort when the recovery secret is lost too. It names no successor, because a thief with the key could name one.

I5. The identity key signs the device directory, identity and recovery-key changes, the revoke-all proof, the registration proof, a change of account id, an account revocation certificate and a moderation appeal, and nothing else. Every everyday write, a sidecar, an album, stack or group document, is signed by the device that made it and names that device and its account. A reader verifies it under the key the account's directory lists for the device ([](/design/cryptography/devices/#device-directory)), and refuses one whose device is not listed. A routine edit then needs no root key in memory, says which device made it, and is bounded by that device's revocation.

:::

## Registered accounts

A device keeps its account in one file. The master key in it is wrapped under the library passphrase, and the identity and device seeds are sealed under the master key.

::source{file="capsule-core/src/crypto/keys/keystore.rs" symbol="AccountFile"}

:::rules[Roots and recovery]{complete}

R1. The server never holds the master key in the clear. A device stores it wrapped under the library passphrase, and the server stores it wrapped under the recovery secret ([](/design/backup-recovery/#master-key-escrow)).

R2. A new device obtains it by enrollment ([](/design/device-enrollment/)) or from the escrow.

R3. The sealed identity holds the identity key and the default album's id, and is stored in one record with the escrow. The two are replaced together, so no crash leaves a wrapped master key beside an identity it does not open.

R4. Each album's escrow holds every epoch's AMK, the album's signing seeds and its authority. It is stored again before any asset of a new album or epoch is uploaded ([](/design/backup-recovery/#album-key-escrow)).

R5. Neither the sealed identity nor the album escrows is a second root: only the master key opens them.

R6. Recovery opens the escrow, then the sealed identity, creates the library from both, and adopts every escrowed album, all before anything resolves the default album.

R7. An escrow with no sealed identity cannot recover as itself. The error is `error.escrow.identity_not_stored`, and the remedy is to finish backup from a device that holds the identity.

R8. A library passphrase is wrapped in composed Unicode (NFC), so that `é` is one passphrase whether a keyboard types it as one character or as two. Opening tries the passphrase as it was typed and then its NFC form, because an older library is under what was typed. It never leaves the device. An account's password only signs in, is a secret of its own, and is sent as it was typed.

R9. Where a person sets a library passphrase, they type it twice, and are told first that nobody can reset it, before anything is imported. A caller that sends it on stdin sends it once. The password of a new server account is typed twice too.

:::

### A Library Remembered on a Computer

A passphrase that has to be typed for every command ends up short and easy. A strong one that the computer remembers is better, so a person can let a computer remember a library. The system's key store then holds what opens it, under the lock of that person's own login. On Linux this is the freedesktop Secret Service, which GNOME Keyring and KWallet provide.

What is stored is the **unlock key**: the key that Argon2id makes of the passphrase and the salt in the account file, and that unwraps the master key there.

| What could be stored | What the key store alone gives away                  |
| -------------------- | ---------------------------------------------------- |
| The passphrase       | A secret a person chose, and may use elsewhere       |
| The master key       | The root of the account                              |
| **The unlock key**   | Nothing without an account file that it was made for |

The salt is new each time the master key is wrapped, so an unlock key does not open an account file that was wrapped later. It still opens an older copy of the file, in a backup or a copied library, and the master key in that copy is the one in force unless the account's keys were replaced since. So forgetting a library does not take back a key that somebody already took. Only new keys do ([](#replacing-the-accounts-keys)).

With the library beside it, each of the three opens everything. So the person chooses this, and the threat model says what it means (:rule[design/threat-model#N8]).

:::rules[Remembered libraries]{complete}

M1. Nothing is remembered unless the person asks for it, for one library at a time, on one computer. The place that offers it says what it costs: "Any program you run on this computer, and anyone who can sign in as you, could then open this library."

M2. Only the unlock key is stored, never the passphrase or the master key, and only after it has opened the library. It goes to the system's key store, over an encrypted session, and nowhere else. It is never written to a file, printed, or logged, and neither is its length or a hash of it.

M3. A library is known by its device's id in the account file, and never by its path. The id is there in the clear, is made with the library, moves and copies with its folder, and stays when the account's keys or its id on a server change. So a library that was moved opens, and so does a copy. Another library at the same path has another id and gets nothing. Two libraries of one account have two ids, because an enrollment and a recovery each make the keys of a new device. If the keys are replaced in one of two copies, the one item fits only one of them.

M4. There is one item for each library, in the default collection of the key store. Its attributes are the schema `com.justin13888.capsule.UnlockKey` and the library's id, and no other. Its label has the library's name, its id and the day it was remembered, for the person who looks for it in the system's password app. The label is for reading only, and nothing is found by it. Take the label and the id as readable while the key store is locked.

M5. A passphrase that a caller sends goes first, and the key store is then not asked. It is not asked either for a library that has no account file: that has no id, and gets its passphrase chosen as ever (:rule[R9]). Otherwise every item in the default collection with the schema and the id is tried. A secret that is not 32 bytes long counts as one that does not open. An unlock key is held to the same checks as a passphrase, and never makes an account. The passphrase is asked for only once the key store has answered, when no item opens the library or the key store cannot be used, or when the person does not want to wait for it. A library that does not open for a reason that no passphrase changes, such as another program that has it open, asks for none and says that reason. Why a remembered one asks is said, but for a library that was never remembered. So that this can be told when the key store does not answer, the client notes the ids of the libraries it remembered, and no more than the id, in a folder of its own. Forgetting removes the note. A note that is lost costs only the reason, which is then in the log. The reasons are: the item does not fit, no key store answers on this session, it is locked, it has no default collection, it refused, or it did not answer in time. An app that closes a library does not open it again by itself while it runs (:rule[M11]).

M6. The key store's own question to unlock it is shown for the app, and for a command that has a terminal and runs on the person's own screen and not over a remote login. Each call has a time limit, and the wait for that question can be ended: an app that waits longer than half a second says so on a page without a passphrase field, which leads back or to the passphrase. An answer that comes after that opens nothing.

M7. An item that does not open the library is left as it is until the passphrase has opened the library. Capsule offers to replace it, and replaces it only then. A command that got its passphrase on stdin or that answers in JSON offers nothing and replaces nothing.

M8. Forgetting a library deletes every item with its id, whether the library is still there or not. If one cannot be deleted, because the key store is locked or refuses, forgetting fails and says so. A listing shows the label and the id of each item, also of a library that is gone or that got a new id by a recovery or an enrollment. Deleting the item in the system's password app does the same.

M9. A remembered library opens for every command, those included that change who has access. Hidden photos and Recently Deleted stay behind a check of their own (:rule[design/local-gallery#SR1]). No command insists on the passphrase because the library is remembered. What a command asks otherwise stays: its confirmation, `--yes`, the recovery secret. Only the replacement of the account's keys needs the passphrase itself. It wraps the new master key under a new salt, and whoever took the old unlock key could open the new master key if that were kept.

M11. The app lists the libraries it opened on this computer, so that one click opens one again. The list is a file of its own beside the notes, `recent-libraries.json`, which only its user can read. It has the id and the folder of each library, the last one first, and two choices: whether a list is kept, and whether the app opens the last library when it starts, which is off until the person chooses it. Being on the list says nothing of a key and remembers none (:rule[M1]). A library is opened from it as from anywhere else, by its key or its passphrase, and only if the one in the folder has the id on the list. Another one there is named as such and not opened, and a folder that is gone is said to be gone and nothing is made in it. A library that opened at start passed no check for hidden photos (:rule[design/local-gallery#SR4]). An entry can be removed, and so can the list. Switched off, the list goes and none is kept. The list is in no log and no report. The CLI reads and changes the same file, and adds nothing to it: a script that opens a backup does not change what the app opens.

M10 (planned #2118). Before a change of who has access, or a command that writes key material out, it is recommended that the system confirms that the person is present: with the account password or a fingerprint on a desktop, with Face ID or a fingerprint on a phone. Where the system does not offer that, the command runs without it.

:::

No such check is built yet, and the key store does not stand in for it. GNOME unlocks the login keyring when the person signs in with a password, and from then on gives the item to any program of that person without a question. On Linux the check would come from polkit, which needs a file that an administrator installs ([#2118](https://github.com/Capsulsaurus/Capsule/issues/2118)).

Inside a container, such as a toolbox, the key store is that of the computer if the container is given the session bus of the person's login. Where it is not, no key store answers, and :rule[M5] says so. Nothing is then remembered inside the container instead.

The Android app does not ask for a passphrase at all and has a way of its own ([](/design/platform-integrations/)). The key stores of Apple's systems and of Windows are not used yet.

## Non-registered accounts

People without an account hold keys too, and each kind is kept to what it needs.

:::rules[Guests]{complete}

N1. A share link carries file keys and never an AMK: one key per asset it covers, under the link secret, with an optional passphrase layer ([](/design/share-links/#security-contract)).

N2. A guest cannot write into an album. A guest has no write key, so no manifest of theirs verifies.

N3. An upload link has its own **Drop Key**, an X-Wing key pair minted by the client that provisions the link. The public half is in the URL fragment. The private half is sealed under the master key, for that link, and kept on the server ([](#keys-kept-on-the-server)).

N4. A guest seals under a random key encapsulated to the Drop Key. A trusted client adopts the drop by wrapping that key under the AMK ([](/design/web-upload/#drop-and-adoption-lifecycle)). Revoking the link ends new drops. One already received can still be adopted.

:::

### Keys Kept on the Server

Some private keys are made by one device and needed by another before the two ever meet. An upload link's Drop Key is one: guests send files for weeks, and whichever device the owner picks up must open them. Such a key waits on the server, sealed.

They all use one sealed record, so there is one shape to guard and review, and not one for each feature. It names its version, the kind of secret, the object the secret belongs to and what it is sealed under, around the ciphertext. All of that is readable; the secret is not.

::source{file="capsule-core/src/crypto/keys/sealed_secret.rs" symbol="SealedSecret"}

:::rules[Keys on the server]{complete}

V1. A private key that waits on the server is a sealed secret of this shape and no other. A new kind takes a master-key purpose of its own (:rule[design/core/crypto/envelopes#S2]).

V2. The server returns a sealed secret only to the owner's own signed-in sessions. No route for a guest, a member, a peer server or an operator returns it, and it is on no feed.

V3. A client opens a sealed secret as the kind and for the object it asked about, never as what the record says it is.

:::

Whoever opens one can read what waits for the owner, and nothing else: an adopted drop is wrapped under its album's key, which this does not give.

The record says what it is sealed under because that will change. When the master key leaves the devices, a sealed secret will be sealed to the devices themselves ([](#taking-the-root-off-the-devices)). A client too old to read one still lists the upload link it belongs to, so the link can be revoked.

### Delegated/Sponsored accounts

An account whose keys a sponsor holds is a draft. Only its signed records are built, and nothing uses them. It is designed, and its damage bound stated, in [](/design/protocol/identity/sponsored-accounts/).

## Key Rotation and Revocation

| What            | How                                                                                                   |
| --------------- | ----------------------------------------------------------------------------------------------------- |
| File key        | Every encryption has a new one ([](/design/cryptography/encryption/#re-keying-on-rewrite))            |
| Album key       | A new epoch ([](/design/cryptography/album-keys/#rotation))                                           |
| Device          | Revoked in the directory, then removed from its groups ([](/design/cryptography/devices/#revocation)) |
| Recovery secret | The escrow is wrapped again under the new secret. The master key is unchanged                         |
| Master key      | [](#replacing-the-accounts-keys)                                                                      |
| Identity key    | [](#identity-rotation)                                                                                |

:::rules[Master-key rotation]{complete}

T1. Rotation wraps and seals again everything the master key protects: the device's own files, the sealed identity and the ids stored with it, and every album escrow, the ones of albums this device does not hold included. The one exception is the drop key of an upload link, which the server never lets change. The old key is therefore kept, sealed under the new one, and after the rotation it opens those and nothing else.

:::

### Identity Rotation

A thief who copies a device holds the identity key. To take the account back, the owner needs a secret that no device stores. The recovery secret is one: it is shown once and typed back. It roots a **recovery key**:

```text
seed         = HKDF-SHA512(ikm = Argon2id(recovery_secret, recovery_salt), salt = user_id, info = "recovery-anchor/v1", L = 64)
recovery_key = hybrid Ed25519 + ML-DSA-65 signing key from seed
```

The owner, not the thief, can then replace the identity key. A thief may also try to replace the recovery key, using the identity key it holds. A delay lets the owner see that and stop it. :adr[0028] and :adr[0053] have the alternatives.

```mermaid title="Replacing an identity or recovery key"
stateDiagram-v2
    state "Keys in force" as Force
    state "Change announced, locked 7 days" as Locked
    [*] --> Force: first escrow, after the secret is typed back
    Force --> Force: signed by the recovery key, at once
    Force --> Locked: recovery key change signed by the IK alone
    Locked --> Force: cancelled by the current recovery key
    Locked --> Force: lock expires, change takes effect
```

:::rules[Identity rotation]{complete}

Z1. The anchor is the recovery public key with its salt and Argon2id parameters, within the bounds of [](/design/cryptography/primitives/#password-based-kdf). The salt differs from the escrow's, so the escrow key and the recovery key never share an Argon2id output.

Z2. The recovery private key exists only while the user enters the secret.

Z3. An identity change names the user, the old and new key and the directory version, and is signed by the recovery key. The directory carries every change, newest last. The server replaces the account's anchor on nothing else, and ends every other session when it does. A peer that pinned the recovery key follows the change and shows it.

Z4. A new recovery key signed by the current one takes effect at once. One signed by the identity key alone takes effect 7 days after it was stored. Every device announces it while it waits, storing another starts the 7 days again, and the current recovery key cancels it by storing the escrow again.

Z5. The recovery key and the escrow change in one write ([](/design/backup-recovery/#master-key-escrow)), so they never name two secrets. A thief with only a device can start a change but cannot finish one the user sees.

Z6. An account with no recovery key takes its first one under the identity key alone, at once. A client stores it only after the user typed the secret back, so an account never names a secret nobody is known to hold.

Z7. A peer accepts a new recovery key only if the one it pinned signed the change. A change the identity key alone signed, the locked one included, gets a warning of first-contact grade, and the old pin stays until the user verifies again. The server's lock is no evidence to a peer that the user made the change. A peer that compared the safety number takes neither kind of change until its user compares again (:rule[design/cryptography/devices#N3]).

Z8. The directory's signed core carries the recovery key in force, so a peer can follow a later rotation without trusting anew. A publish may keep the key the last one named or take the one in force, and may neither drop it nor name another. Only an account's first directory on a server that has no escrow for it brings its key along: that server lost the account, and takes the escrow back under the key the directory names. A device names a key only after it checked that the account's own keys signed the escrow it comes from, never on the server's word. An escrow older than one it saw does not count. Nor does one the identity key alone signed, when the directory names another key, since it may be the one that key replaced. Two things show that it is not: the escrow the device last held is under the named key, or the escrow is the last one the device saw, the device made and stored it itself, and the directory still names the key it named then. One the device only saw, or stored again from its copy, is not proven new by that. A device remembers the key of an escrow it held, and a record without one shows nothing. The user who types its secret vouches for it.

:::

The recovery public key lets its holder test a guess at the recovery secret offline, for one Argon2id evaluation each, and every peer has it. The server can already do so with the escrow. Against a secret of at least 128 random bits this is infeasible. The recovery key is therefore no second root ([](/design/backup-recovery/#single-root-invariant)): it is a public commitment to the same secret.

What this does not stop:

- **A thief after the server lost everything.** Then neither the directory nor the escrow is there to say which recovery key is the owner's, and whoever holds the identity key and a session can name one first.
- **A thief before setup.** The identity key alone sets the first recovery key. Until the owner sets up recovery, whoever copies a device can do it first.
- **A thief after the secret is lost.** An owner without the recovery secret waits 7 days for a new one, and a thief with the identity key can store another change each time and restart the wait. Neither wins. What remains is a new account.
- **A server that sides with the thief.** It can skip the lock, and keep serving a peer the old directory. A peer that saw the rotation is not turned back, and one that did not sees nothing.
- **A crash between the escrow and the directory.** Another device then names the new key, without the old one's signature. Peers get the warning of :rule[Z7] though the owner did nothing wrong.

### Replacing the Account's Keys

The master key opens the identity key, so replacing one of the two alone gains nothing. `capsule auth rotate-keys` replaces both. It needs the recovery secret, which stays the same, and a device that may stop at any moment. Two things must therefore never happen: that new keys are in force and nobody holds them, and that the old keys open the new ones.

So the recovery backup changes first. It then holds both new keys under the recovery secret, and the public half of the identity key they replace. Whoever has the secret can finish from there.

```mermaid title="Replacing both keys"
sequenceDiagram
    participant D as Trusted device
    participant S as Server
    D->>S: escrow with the new keys, signed by the recovery key
    D->>S: directory under the new identity key, every other device revoked
    S->>S: end every other session
    D->>D: the library takes the new keys, in one write
    D->>S: every album escrow, sealed under the new master key
    D->>S: escrow that no longer names the replaced identity key
    D->>S: next push: a new epoch in every album
```

:::rules[Replacing the keys]{complete}

Y1. New keys are stored in the escrow before anything is signed or sealed with them, and nothing sealed under the old master key ever holds them.

Y2. A run that stopped is finished by another, on the same library with the recovery secret, or by a recovery onto a new device. Both read how far it got from the escrow, the directory and the library, and neither makes new keys again.

Y3. Two devices cannot both begin. The second finds the generation of the escrow taken, and when it runs again it finishes what the first began.

Y4. Until the end, what does not open under the new master key is opened under the one before it. The end is stored in the escrow and in the library, and from then on it is not.

Y5. A device finishes only from an escrow whose keys name its own as replaced. A device that the account went on without is told to recover.

Y6. At the end every album is due a new epoch, which the next push of the whole library opens.

:::

The other devices are out, with whatever they had not pushed. Each comes back by a recovery into a new library.

What this does not stop: a thief who also has the recovery secret, who can do all of this first. Files that guests send through an upload link made before, which the old master key opens, so those links have to be revoked. And album keys: until the epoch of :rule[Y6], what is written stays readable to whoever had the old ones and can get the ciphertext.

### Taking the Root Off the Devices

Everything above still leaves the worst case in place: one compromised device is the account. The planned answer is to stop keeping the root there (:adr[0050], [#1710](https://github.com/Capsulsaurus/Capsule/issues/1710)). The master key and the identity key will be opened only with the recovery secret, while it is needed. A device will hold its own keys and the album keys it uses.

| After a device is compromised | Today                                       | With the root off the devices                                       |
| ----------------------------- | ------------------------------------------- | ------------------------------------------------------------------- |
| Photos it could read          | Readable                                    | Readable. Nothing can take that back                                |
| Every other album             | Readable, through the escrows               | Closed                                                              |
| Signing as the account        | Possible until the identity is replaced     | Not possible                                                        |
| Enrolling devices             | Possible                                    | Not possible                                                        |
| Stopping it                   | Replace the identity, master and album keys | Refused by the server and peers at once, then a new epoch per album |

Any device may then suspend another at once, and only the root removes or reinstates one, so a thief who suspends the honest devices can be undone. The costs are real: enrolling a device needs the recovery secret, and a lost recovery secret can no longer be replaced from a surviving device. The escrow also needs a copy off the server ([](/design/backup-recovery/#recovery-kit)).

### Master-Key Compromise

Whoever has the master key can open the identity key, so a compromised master key and a compromised enrolled device are one event.

:::rules[Response to compromise]{complete}

C1. From a device the user trusts, with the recovery secret: replace the identity key and the master key, which revokes every other device, and then push, which opens a new epoch in every album the account owns. An album of another account is that owner's to re-key ([](/design/mls-resilience/#group-re-keying-ceremony)).

C2. A user who has lost the recovery secret as well can only end the account (`capsule auth end-account`, :rule[I4]) and register a new one.

C3. The server takes a certificate only from the account's current identity key. From then on it refuses every directory of the account and every upload, roster, album upgrade and hand-off its devices sign, and ends every other session. A hand-off that was started is forfeited (:rule[design/peering-delegation#H3]). Reading and exporting go on, and so do the owner's own deletes and restores: a device the last directory lists may still sign those, and nothing else. A thief may still delete too, so the owner has the server's minimum to restore what they want to export (:rule[design/organization/deletion#T8]). A delete or a restore that follows an edit the server never got cannot be taken, because the edit is refused.

C4. A client checks a certificate against the identity key it pinned, keeps it across restarts, and then takes nothing new from the account. What the account signed before still verifies. That covers its albums' group documents too. A certificate it could not judge, because it had pinned no key, is judged again once the user compares the safety number.

:::

What ending an account does not do:

- **It proves nothing about who asked.** A thief with the identity key can end the account too. The owner loses writes and keeps everything else. They take every photo out with a device the account lists, or with the recovery secret alone: `capsule auth recover` then makes a library that opens the account and adds no device to it. Such a library brings a deleted photo back only for itself.
- **It does not reach a contact by itself.** A client asks when its user looks the contact up (`capsule contact show`), and a hostile server can answer that there is no certificate. The owner tells their contacts outside Capsule.
- **It binds only the server that has it.** Deleting the account there deletes the certificate, and so does a server that loses its database: it brings the account back from its files as it was before, and the owner ends it again with the same command. Clients that saw the certificate keep it.

What the attacker already has stays readable. What its devices signed before revocation stays in the history, under their names. Writes after the response are clean.

## Deferred

### Owner Group Keys (OGKs)

Several people may one day own one library, each able to recover all of it. The key for that, an owner group key held by every co-owner and sealing each album's AMKs, is deferred past v1 and **does not exist**. No recovery path, damage bound or interface may count on it.

What it would add is recovery of an album that a co-owner never joined. v1 answers the nearby needs otherwise: one account with many devices shares the master key and the album escrows, a shared album delivers its own keys, a lost recovery secret is covered by a remaining device or recovery shares, and any device of an account opens a guest drop.

:::rules[What is reserved for it]{complete}

O1. Every schema that has both keeps `owner_id` distinct from `user_id`, though every owner is one user today.

O2. The HKDF label prefix `owner-group/`, the MLS exporter prefix `capsule ogk` and the master-seal purpose `ogk` have no other use. No label in the registry may begin with one (:rule[design/cryptography/primitives#D4]).

O3. No format carries an empty or placeholder field for it. It would be a new escrow slot and new optional keys.

:::

A later design must keep the single root (the key is reachable from each co-owner's master key), seal keys and never assets, rotate on every change of owners and say plainly that a removed one keeps what it held, be opt-in per library, be additive in every signed record under a new `protocol_version`, and never let the server add an owner.

### Project Release Keys

Capsule holds no project signing key. A model release is accepted by the hash a client build pins ([](/design/ai/#pinned-releases)), and a place-name data pack the same way (:rule[design/places#N7]), so no key exists whose theft would let someone ship weights or data to every client.

## Failure Modes

Paths are the numbered [](/design/backup-recovery/#recovery-paths).

| Failure                             | What limits it                                          | Recovery                                               |
| ----------------------------------- | ------------------------------------------------------- | ------------------------------------------------------ |
| A device is lost                    | Device keys are disposable                              | Enroll again (path 1 or 2)                             |
| A device is compromised             | Nothing: it holds the account                           | [](#master-key-compromise)                             |
| The master key leaks                | Nothing: it opens the identity                          | [](#master-key-compromise)                             |
| An AMK is lost                      | Escrow and backup hold it                               | Path 3 or 4                                            |
| An AMK or write key leaks           | One epoch of one album                                  | A new epoch, which the old key neither reads nor signs |
| A write key is lost                 | Reading is unaffected                                   | The next epoch mints one                               |
| The server is compromised           | It holds no key and authorizes nothing                  | Fetch from another copy; re-verify                     |
| One half of a hybrid is broken      | The other half holds                                    | A new suite                                            |
| A server serves hostile Argon2 cost | [](/design/cryptography/primitives/#password-based-kdf) | Refuse before any work                                 |

## Validation

- A wrong passphrase, a swapped seal or another account's id never unlocks: `capsule-core/src/crypto/keys/keystore/tests.rs::wrong_passphrase_fails_to_unlock`, `exchanged_identity_and_device_seals_do_not_unlock`, `an_account_file_naming_other_ids_does_not_unlock`, `a_sealed_identity_refuses_another_account_id`.
- One passphrase in either Unicode form, :rule[R8]: `capsule-core/src/crypto/keys/keystore/tests.rs::a_new_passphrase_opens_in_either_unicode_form`, `an_older_file_under_a_decomposed_passphrase_still_opens`, `a_passphrase_that_is_no_text_opens_what_it_locked`.
- A passphrase is chosen by typing it twice, :rule[R9]: `capsule-cli/tests/passphrase_prompt.rs::a_new_passphrase_is_typed_twice_before_anything_is_imported`, `a_new_account_password_is_typed_twice`, `capsule-cli/src/tui/ports/tests.rs::the_text_interface_sets_no_passphrase`, `capsule-cli/src/ask/tests.rs::only_a_library_that_was_never_used_gets_its_passphrase`. Not tested: the two fields of the desktop app.
- The default album outlives its master key: `capsule-core/src/crypto/keys/keystore/tests.rs::another_master_key_keeps_the_default_album`, `a_seal_without_a_stored_album_derives_its_id`.
- The escrow keeps what it must: `capsule-core/src/crypto/keys/albumstore/tests.rs::a_read_only_album_never_supersedes_an_escrow_that_carries_its_seeds`.
- Recovery adopts albums first: `capsule-library/src/lifecycle/album/tests.rs::a_recovered_library_adopts_every_escrowed_album_before_ensure_album`.
- An everyday write verifies only under the device it names: `capsule-core/src/crypto/keys/directory/tests.rs::an_authored_object_verifies_only_under_the_device_it_names`, `capsule-library/src/lifecycle/groups/tests.rs::a_group_operation_must_be_signed_by_the_albums_writer`.

- The recovery key and its lock: `capsule-core/src/crypto/recovery_key/tests.rs`, `capsule-server/src/escrow/authority/tests.rs`, `capsule-server/tests/escrow.rs::a_new_secret_the_old_one_did_not_sign_waits_and_can_be_stopped`, `capsule-library/src/lifecycle/root_escrow/tests.rs::an_escrow_between_the_one_seen_and_the_key_named_is_refused`, `a_device_names_the_key_of_the_escrow_it_stored_after_a_loss`, `a_record_without_a_recovery_key_vouches_for_none`, `a_record_written_after_the_directory_moved_does_not_vouch_for_an_old_escrow`.
- A changed identity key: `capsule-server/src/directory/succession/tests.rs`, `capsule-server/src/ledger/directory/tests.rs::a_rotation_the_recovery_key_signed_moves_the_anchor`, `capsule-library/src/lifecycle/authors/tests.rs`.
- Replacing both, stopped after every step and finished by a rerun or a recovery: `capsule-e2e/tests/case_19_replaced_keys.rs`, `capsule-library/src/lifecycle/key_rotation/tests.rs`.
- Ending an account: `capsule-server/tests/directory.rs::an_ended_account_takes_no_directory_and_its_certificate_is_public`, `only_the_accounts_identity_key_ends_it`, `capsule-library/src/lifecycle/authors/tests.rs::an_ended_account_is_refused_for_good_and_its_history_stays`, `capsule-server/tests/ops.rs::only_the_owners_delete_and_restore_go_on_after_the_account_ended`, `capsule-server/tests/hand_off.rs::an_ended_account_hands_nothing_off`, `capsule-cli/tests/with_server/ended_account.rs`, `capsule-library/src/lifecycle/groups/tests.rs::an_ended_account_adds_nothing_to_a_group`, `capsule-e2e/tests/case_22_contacts.rs`.
- A remembered library is opted into and told its cost, :rule[M1]: `capsule-cli/src/unlock/tests.rs::remembering_says_what_it_costs_and_takes_only_the_right_passphrase`, `capsule-desktop/tests/smoke.rs::a_library_that_is_remembered_opens_by_itself_until_it_is_forgotten`.
- Only the unlock key is stored, :rule[M2]: `capsule-app/src/remember/tests.rs::only_the_unlock_key_is_stored`, `capsule-core/src/crypto/keys/keystore/tests.rs::an_unlock_key_opens_only_the_file_it_was_made_for`.
- A library is known by its id, :rule[M3]: `capsule-app/src/remember/tests.rs::a_moved_library_opens_and_another_at_its_place_does_not`, `capsule-library/src/lifecycle/open/tests.rs::a_library_created_from_the_master_key_opens_as_the_account`, `binding_the_server_account_id_persists_and_re_signs_the_directory`, `capsule-library/src/lifecycle/key_rotation/tests.rs::new_keys_end_what_an_unlock_key_opens`.
- One item for each library, :rule[M4]: `capsule-app/src/remember/tests.rs::every_item_of_a_library_is_tried_and_only_one_is_left`, `a_remembered_library_opens_until_it_is_forgotten`, `capsule-app/src/remember/secret_service/tests.rs::a_real_key_store_keeps_finds_replaces_and_deletes_an_item`. The last runs by hand against the key store of a session, and was tried with GNOME Keyring only.
- What opens a library, in which order, and why the passphrase is asked for, :rule[M5]: `capsule-cli/src/unlock/tests.rs::a_passphrase_from_stdin_leaves_the_key_store_alone`, `the_prompt_says_why_it_comes_and_mentions_remembering`, `capsule-app/src/remember/tests.rs::a_remembered_library_is_noted_by_its_id_until_it_is_forgotten`, `capsule-app/src/remember/tests.rs::a_key_store_that_does_not_work_says_why`, `capsule-library/src/lifecycle/open/tests.rs::an_unlock_key_makes_no_account`, `capsule-desktop/tests/smoke.rs::a_key_store_that_fails_is_told_only_to_whom_it_concerns`, `capsule-desktop/tests/smoke.rs::a_library_that_the_cli_remembers_opens_without_a_question_however_it_is_named`, `capsule-desktop/tests/smoke.rs::a_slow_key_store_that_opens_nothing_is_followed_by_the_question_and_the_reason`, `capsule-desktop/tests/smoke.rs::a_library_that_no_passphrase_opens_says_so_on_the_first_page`, `capsule-desktop/tests/smoke.rs::a_slow_library_is_waited_for_without_a_question`.
- When the key store asks, and how long it may take, :rule[M6]: `capsule-app/src/remember/tests.rs::a_locked_key_store_asks_once_and_only_where_it_may`, `capsule-cli/src/unlock/tests.rs::the_key_store_asks_only_on_the_persons_own_screen`, `capsule-app/src/remember/secret_service/tests.rs::a_call_that_does_not_end_is_ended`, `capsule-desktop/tests/smoke.rs::a_slow_key_store_is_not_waited_for_by_who_types_or_goes_back`. Not tried: a key store's real question.
- An item that does not fit, :rule[M7]: `capsule-cli/src/unlock/tests.rs::a_key_that_does_not_fit_is_replaced_only_when_the_person_wants_it`, `capsule-desktop/tests/smoke.rs::a_key_that_does_not_fit_is_replaced_only_when_the_user_wants_it`, `capsule-desktop/tests/smoke.rs::a_key_that_fits_no_more_when_the_library_opens_is_offered_to_be_replaced`.
- Forgetting, :rule[M8]: `capsule-app/src/remember/tests.rs::forgetting_fails_while_an_item_is_left`, `capsule-cli/src/unlock/tests.rs::a_library_that_is_gone_is_forgotten_by_its_id`.
- The list of opened libraries, :rule[M11]: `capsule-app/src/recent/tests.rs::the_library_that_was_opened_last_is_first_and_each_is_there_once`, `capsule-app/src/recent/tests.rs::a_library_that_was_moved_is_listed_where_it_was_opened_last`, `capsule-app/src/recent/tests.rs::only_the_user_can_read_the_list`, `capsule-app/src/recent/tests.rs::a_list_that_is_switched_off_goes_and_takes_no_library`, `capsule-desktop/src/library/tests.rs::a_library_that_was_opened_before_is_opened_again_and_no_other_in_its_place`, `capsule-desktop/tests/smoke.rs::a_listed_library_that_is_gone_or_replaced_says_so_and_opens_no_other`, `capsule-desktop/tests/smoke.rs::the_last_library_opens_at_start_only_when_that_is_chosen`, `capsule-desktop/tests/smoke.rs::a_change_of_the_list_that_is_not_kept_is_told_and_what_is_kept_is_shown`, `capsule-desktop/tests/start.rs::the_last_library_is_opened_at_start_where_that_is_chosen`, `capsule-cli/tests/json_contract.rs::library_recent_json_shows_changes_and_clears_what_the_app_opened`.
- Every command opens, :rule[M9]: `capsule-cli/src/unlock/tests.rs::a_remembered_library_opens_with_nobody_there`.

## Gaps

- [#2117](https://github.com/Capsulsaurus/Capsule/issues/2117): the forms of the text interface still ask for the passphrase of a remembered library. A key store is used on Linux only.
- [#1710](https://github.com/Capsulsaurus/Capsule/issues/1710): root keys are on every device.
- [#1386](https://github.com/Capsulsaurus/Capsule/issues/1386): sponsored accounts.
