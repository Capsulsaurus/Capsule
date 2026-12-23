---
title: MLS Group Membership
description: How Capsule uses MLS for album membership, how a leaf is bound to a device, what a joiner receives, and what MLS does not give
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:21bda3ceff3742fde9bf9139b2a9e8bfdb7dd77259086618cbf01a14517e0ce5
  basis: sha256:a9a54b0578a26f44e560a217ec9a12c69b5460858cc11f29f4fd7c80aaaaf6df
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/authority/openmls_authority/mod.rs
  - capsule-core/src/crypto/authority/openmls_authority/identity.rs
  - capsule-core/src/crypto/authority/openmls_authority/identity/**
  - capsule-core/src/crypto/authority/openmls_authority/provider.rs
  - capsule-core/src/crypto/authority/openmls_authority/tests.rs
---

An album's members change. Every change must give newcomers a key and deny it to those who left, among devices that are offline at different times and through a server that nobody trusts. MLS is the standard protocol for that problem.

In MLS a **group** has a tree of **leaves**, one per device. A **commit** changes the group and opens a new **epoch** with fresh secrets. A newcomer publishes a **KeyPackage** in advance, and whoever adds them sends a **Welcome** that carries the new epoch's secrets and a signed description of the group, the **GroupInfo**. Members can also send **application messages**, encrypted to the epoch. The server orders commits and relays everything.

## Threat

The server may reorder, withhold and replay. A member may send any message the protocol lets a member send. A quantum attacker may later forge an Ed25519 signature. Limits, the important ones first:

- **No production album is an MLS group.** The ceremonies below exist in the core with tests, and no client runs them ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)). The server has no delivery of commits.
- **Commits, messages and the GroupInfo are signed with Ed25519 alone.** A member who can forge it can send as another member ([#1783](https://github.com/Capsulsaurus/Capsule/issues/1783)). Someone outside the group cannot, because those messages are encrypted to it.
- **Nothing checks that a committer was entitled to commit** ([](/design/cryptography/album-keys/#who-may-commit)), or that a key delivery came from the committer ([](/design/cryptography/album-keys/#key-delivery-and-who-may-send-it)).
- **The history policy is told to the joiner, not bound into the group.**
- **MLS secrecy does not extend to photos** ([](#forward-secrecy--post-compromise-security)).

## Ciphersuite Binding

Albums run the X-Wing suite, because a group key recorded today would otherwise fall to a quantum computer later. Interoperating with other MLS applications is not a goal, so a private codepoint costs nothing. A ratified suite is adopted by the album upgrade ceremony ([](/design/versioning/#album-upgrade-ceremony)).

:::rules[Suite]{complete}

S1. A group runs the suite of [](/design/cryptography/primitives/#mls-ciphersuite) and no other, and an authority over any other suite fails its own check.

:::

## Identity Binding

The suite signs with Ed25519 alone, so MLS by itself says nothing post-quantum about who is in the group. Capsule adds that beside MLS: the device's DSK signs the whole leaf with both halves, and the DSK is in the user's directory, which the identity key signs. Adding a device that never made the leaf then needs both algorithms broken.

**The signature covers the encryption keys, and not only the leaf's name.** A KeyPackage carries an init key and an encryption key, which the next epoch's secrets are encrypted to. If the device signed the leaf's signature key alone, an attacker who breaks Ed25519 could copy that binding out of a published KeyPackage, put their own encryption keys beside it, and be sent the album. So the device signs every byte of the KeyPackage and of the leaf (:adr[0051]).

MLS draws a leaf's new keys while it builds a commit, so the signature cannot be inside the leaf. It travels beside the message, under the hash of the leaf it covers. A signature proves itself or it is refused, so its place needs no protection.

```mermaid title="From a user's identity to a leaf"
flowchart LR
    IK["User IK"]:::accent -->|"hybrid, signs directory"| DSK["Device signing key"]:::client
    DSK -->|"hybrid, signs whole"| LEAF["MLS leaf and KeyPackage<br/>names the device, holds its keys"]:::client
    LEAF -->|"Ed25519, signs"| COMMIT["Commits and messages"]:::server
```

::source{file="capsule-core/src/crypto/authority/openmls_authority/identity.rs" symbol="LeafIdentity"}

:::rules[Leaf binding]{complete}

B1. A leaf's credential names its user and device. That device's DSK signs the leaf's whole encoding, and for a published KeyPackage the whole package as well. Each is a kind of its own, so neither signature stands in for the other.

B2. The device that adds a leaf verifies both signatures against the user's directory before it uses any key in the package: a listed device, and both halves of each signature. Otherwise nothing changes in the group.

B3. Every member that processes a commit, and every joiner, verifies the device signature of every leaf it has not verified before. A leaf that comes without one is refused. On a failure it refuses the commit or the Welcome and stays on the epoch it had.

B4. The directory a leaf is verified against is itself verified under its user's identity key, and a device it marks revoked is refused. A leaf whose user's directory the device does not hold is refused until it does.

:::

## Membership Operations

A commit also carries, in its authenticated data, the public half of the new epoch's write-tier key. Members learn it from the commit itself, under the committer's leaf signature, and so no message can substitute another.

```mermaid title="Adding Bob (planned in production)"
sequenceDiagram
    participant O as Owner's device
    participant S as Server
    participant M as Other members
    participant B as Bob's device
    O->>S: list Bob on the album's roster
    O->>S: fetch Bob's KeyPackages and directory
    O->>O: verify Bob's KeyPackages
    O->>S: Add + Commit, all of his devices, attesting the new write key
    S->>M: commit
    M->>M: verify leaves, process, export the AMK
    S->>B: Welcome
    B->>B: verify leaves, join, export the AMK
    O->>B: earlier AMKs the policy allows, and the write key if he writes
```

:::rules[Every ceremony]{complete planned="#1359"}

O1. A ceremony is idempotent ([](/design/threat-model/validation/#idempotency-invariants)). A replayed commit is refused and changes nothing.

O2. Members refuse a commit whose committer was not entitled to it ([](/design/cryptography/album-keys/#who-may-commit)).

O3. A commit attests the write-tier public key of the epoch it opens, and a commit whose attestation names another epoch is refused.

:::

### Add user Bob to album

:::rules[Adding a user]{complete planned="#1359"}

U1. The owner adds all of Bob's devices in one commit. Bob exports that epoch's AMK from his Welcome, and the committer sends what [](#history-delivery-for-new-joiners) allows.

:::

### Remove user Charlie

Removal and blocking are the same commit. Charlie keeps the AMKs he held, so it denies the future and not the past.

:::rules[Removing a user]{complete planned="#1359"}

U2. The owner removes all of Charlie's devices in one commit, so one epoch opens. Every remaining member exports an AMK that Charlie cannot compute, the committer gives the new write key to the remaining writers, and later uploads use the new epoch.

U3. Removing a user who is not a member changes nothing and opens no epoch. A device refuses to block its own user.

:::

### Add new device for existing member

:::rules[Own devices]{complete planned="#1359"}

U4. If Alice is the owner or a writer, one of her devices commits the new leaf. If she is a reader, her device proposes it and an owner or writer commits. The new device receives every AMK Alice is entitled to.

:::

### Remove lost device

:::rules[A lost device]{complete planned="#1359"}

U5. One of the user's remaining devices commits the removal, or proposes it if the user is a reader. The epoch must advance, because the device's keys are presumed taken.

:::

A lost device held the master key, so the account has to be rescued as well ([](/design/cryptography/keys/#master-key-compromise)).

## History Delivery for New Joiners

A joiner exports the epoch it joined at and can compute nothing earlier. What it receives of the past is the album's choice and not the inviter's: a policy per add would make what Bob can read depend on who added him.

Four application messages, in canonical CBOR, carry what a member cannot compute:

::source{file="capsule-core/src/crypto/authority/openmls_authority/messages.rs" symbol="MlsAppPayload"}

A key receipt and the write key are per epoch. The history bundle is sent at joining and carries earlier epochs' AMKs with their public write keys, and no private half. An upgrade intent goes to the upgrade path ([](/design/versioning/#album-upgrade-ceremony)) and key delivery refuses it. The messages are `AlbumKeyDistribution`, `WriteTierDistribution` and `AlbumHistoryBundle`. Who may send each is [](/design/cryptography/album-keys/#key-delivery-and-who-may-send-it).

:::rules[History]{complete planned="#1359"}

H1. `history_policy` is fixed per album at creation. `Full` is the default and gives every AMK since the first. `Capped(n)` gives the newest _n_ epochs, the joined one included, and older assets show placeholders.

H2. Changing the policy takes an album upgrade.

H3. A joiner takes the epoch it joined at as its ceiling, from the group and not from the server, and refuses any manifest above it.

:::

## Comments and Reactions

Members can comment on photos over the same group messages. The design is unbuilt and has a page of its own: [](/design/cryptography/comments/).

## Forward Secrecy & Post-Compromise Security

MLS gives both for its own secrets. An epoch's secrets are deleted as the group moves on, so taking a member's current MLS state yields no earlier epoch's MLS secrets. A commit with fresh randomness locks out an attacker who had an earlier state.

**Neither carries over to photos.** Each AMK is kept, in the album store, in the escrow and in backups, because the photos under it are kept. Compromising a device reveals every epoch it holds, past ones included. What an epoch change does give is the other direction: a removed member, or an attacker with an old epoch's keys and nothing else, learns nothing about later epochs. Data in transit has TLS's forward secrecy ([](/design/networking/#transport-security)).

Lost commits, divergence and re-keying are [](/design/mls-resilience/).

## Validation

All in `capsule-core/src/crypto/authority/openmls_authority/tests.rs`:

- Round trip: `four_ceremony_round_trip_converges_all_member_views`.
- History: `welcome_full_history_delivers_every_prior_amk`, `welcome_capped_history_delivers_only_last_n_epochs`, `history_policy_is_consistent_across_adds`.
- Ceiling: `joiner_adopts_epoch_ceiling_from_chain_and_rejects_beyond`.
- Replay: `replaying_a_commit_is_rejected_and_state_is_unchanged`.
- Encryption keys under the signature: `openmls_authority/identity/tests.rs::a_genuine_key_package_with_swapped_encryption_keys_is_refused`, `every_byte_of_a_key_package_is_signed`, `a_leaf_signature_is_no_package_signature`.
- Binding, at the adder: `leaf_binding_is_enforced_against_the_device_directory`, `a_revoked_device_is_not_added`.
- Binding, at a member and at a joiner: `a_member_refuses_a_commit_that_adds_an_unverified_leaf`, `a_joiner_refuses_a_welcome_into_a_group_with_an_unverified_leaf`, `a_leaf_without_a_binding_is_refused_on_both_paths`.
- Removal: `removed_member_cannot_obtain_subsequent_amks`, `per_user_block_removes_every_device_bumps_the_epoch_and_rotates_the_write_tier`.
- Concurrency: `concurrent_commits_converge_without_divergence`.

Not tested: a delivery from another leaf, and a commit its sender was not entitled to. Neither check is built.

## Gaps

- [#1783](https://github.com/Capsulsaurus/Capsule/issues/1783): commits, messages and the GroupInfo under a hybrid signature.
- [#1359](https://github.com/Capsulsaurus/Capsule/issues/1359): MLS albums in production.
- [#1360](https://github.com/Capsulsaurus/Capsule/issues/1360): sender checks and per-writer sealing.
- [#1476](https://github.com/Capsulsaurus/Capsule/issues/1476): roles.
- [#1505](https://github.com/Capsulsaurus/Capsule/issues/1505): the key history in the group context.
