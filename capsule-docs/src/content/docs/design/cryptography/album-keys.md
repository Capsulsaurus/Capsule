---
title: Album Keys
description: Where an album's keys come from, who holds them, how a member is handed the ones it cannot compute, and how they rotate
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:f68d9a20077bf52112485e7febd349fac463d508acbe9368403bc6ef595d2689
  basis: sha256:083c8283a7e0b0f582b88e58fbb0d778850ca2c976343a6d13104c4faad90073
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/keys/album.rs
  - capsule-core/src/crypto/keys/album/**
  - capsule-core/src/crypto/keys/albumstore.rs
  - capsule-core/src/crypto/keys/albumstore/**
  - capsule-core/src/crypto/authority/openmls_authority/messages.rs
  - capsule-core/src/crypto/authority/openmls_authority/history.rs
  - capsule-library/src/lifecycle/album.rs
  - capsule-library/src/lifecycle/mls_group.rs
  - capsule-library/src/lifecycle/newer_epochs.rs
  - capsule-library/src/lifecycle/rotation.rs
---

An album is shared by people who join and leave. Each must open the photos they are entitled to, and only some may add photos. A server that carries every message must not be able to read, or to hand a member a key of its choosing.

## Threat

The server delivers messages and may forge, reorder or withhold them. A reader wants to write. A removed member wants the next photo. A current member, who can send messages to the whole group, wants others to adopt a key only it knows. Two limits:

- **An album's MLS group has one member.** The device that creates an album founds its group and takes the keys from it. Every rule below marked [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787) is built and tested in the core and used by no client.
- **A removed member keeps what it had.** AMKs are stored for as long as the photos are.

## Album Master Keys (AMKs)

Reading and writing use different material, so that being able to see an album never implies being able to change it.

| Material                                           | Comes from                                                       | Held by      | Used to                     |
| -------------------------------------------------- | ---------------------------------------------------------------- | ------------ | --------------------------- |
| **AMK**, 32 bytes per epoch                        | The epoch ([](#where-an-amk-comes-from))                         | Every member | Read                        |
| **Write-tier key**, a hybrid signing key per epoch | Drawn at random by whoever opens the epoch, public half attested | Writers      | Sign manifests              |
| **Admin authority**                                | The owner's devices                                              | The owner    | Change membership and roles |

:::rules[Album keys]{complete}

A1. An AMK and a write-tier key belong to one epoch, and opening an epoch makes both at once.

A2. A write-tier private half is random. No group secret yields it, so a member who was not given it can verify and cannot sign.

A3. An album is founded as one MLS group, and `amk_version` is the MLS epoch plus one.

A4. An album has an **admin-tier key**, which signs its epoch ledger: for each epoch the write-tier public key and what the one before admitted. Only the owner's devices and the owner's album escrow hold it. A device outside the group judges by the ledger, such as one that recovered the account or restored a backup.

A5. A group's state stays in the keystore of the device whose leaf it holds. No escrow and no backup carries it, since its secrets are one device's own.

A6. An album whose group this device does not have, or whose group is not at the album's epoch, runs on its ledger and draws the keys of its next epoch at random. A group that this build cannot read is kept, and the album stays at its epoch.

A7 (planned #1787). The members of the group are the devices of the users in the album's roster ([](/design/authorization/#album-membership-on-the-server)).

:::

## Where an AMK Comes From

The AMK comes from MLS itself, so that nobody can hand anybody a different one:

```text
AMK = MLS-Exporter("capsule amk v1", context = album_id, 32)      # RFC 9420, section 8.5
```

Every member at an epoch computes the same value from a key schedule they all authenticated. A removed member never sees the secret it comes from. MLS deletes that secret as the group moves on, so the AMK is written down the moment it is computed.

:::rules[Exporting]{complete}

E1. A member exports an epoch's AMK when it processes the commit that opens the epoch, or joins at it. It never exports or derives it again, and the backup path reads stored AMKs only.

E2. The AMK is in the album keystore and the album escrow ([](/design/backup-recovery/#album-key-escrow)) before any blob is sealed under it.

E3. The album id is the exporter's context, so two albums never export the same key.

:::

## Key Delivery and Who May Send It

A joiner cannot compute an earlier epoch's AMK, and no member can compute a write-tier private half. They travel as MLS application messages, encrypted to the group. MLS proves which member sent a message. It does not say whether that member was entitled to, and any member can send anything. So the receiver checks the sender.

```mermaid title="Delivering keys to a joiner (planned)"
sequenceDiagram
    participant C as Committer
    participant J as Joiner
    participant M as Another member
    C->>J: Welcome, whose GroupInfo C signed
    J->>J: export this epoch's AMK
    C->>J: earlier AMKs and public write keys
    J->>J: sender is the signer of my Welcome
    C->>J: write key, sealed to J's leaf, if J is a writer
    J->>J: private half derives the attested public half
    M->>J: history bundle
    J->>J: sender is not the committer, refuse and show
```

| Message                 | Accepted only from                                                                        | Receiver checks                                                                                                                                     |
| ----------------------- | ----------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AlbumKeyDistribution`  | Any member                                                                                | The bytes equal the receiver's own export. It is a receipt and carries no authority                                                                 |
| `WriteTierDistribution` | The leaf that committed the epoch                                                         | The private half derives the public half the commit attested. A joiner takes the attestation from its Welcome, whose GroupInfo the committer signed |
| `AlbumHistoryBundle`    | The leaf that signed the receiver's Welcome, while the receiver is at the epoch it joined | Every earlier epoch is there, and together they are the history the group context commits to. AMKs are within the album's history policy            |

:::rules[Delivery]{complete}

M1. A receiver checks each delivery's sender leaf against the table. A mismatch is refused and shown. A history bundle reaches every member, and one that is not joining takes nothing from it, true or false.

M2. The first valid delivery wins. A second one for an epoch already held, with other bytes, is refused and shown as a key divergence, and never overwrites.

M3. A delivered AMK of an earlier epoch is also checked by the key commitment of the first blob opened under it. A forged one shows as a wrong key and not as a misread.

M4. A write-tier private half never travels where a member who is not a writer can read it. The committer seals it to each writer device's leaf encryption key.

M5. The group context commits to every earlier epoch: its write-tier public key, a commitment to its AMK, and what it admitted. Every commit carries that on, and members refuse one that does not. A joiner recomputes it over the bundle it was handed and refuses a mismatch, whoever sent it.

:::

::source{file="capsule-core/src/crypto/authority/openmls_authority/messages.rs" symbol="WriteTierDistribution"}

The history of :rule[M5] is two hash chains, over the keys and over the closings ([](/design/cryptography/write-authorization/#closing-an-epoch)). They stop at the epoch before the current one, because the current AMK comes from the key schedule that the context itself feeds.

```text
H(n) = SHA-256("capsule key history v1" || H(n-1) || album_id || n || write_tier_pub || amk_commitment)
C(n) = SHA-256("capsule closing history v1" || C(n-1) || album_id || n || digest || count)
```

The seal of :rule[M4] is MLS's own labelled encryption, under the suite's X-Wing HPKE, carried as one application message for all writers of the epoch:

```text
EncryptWithLabel(leaf_encryption_key, "capsule write-tier v1", album_id || amk_version, write_tier_private)
```

MLS prefixes the label with `MLS 1.0` and a space and uses it for nothing else, so a sealed write key cannot be replayed as a path secret or a Welcome secret, nor the reverse.

## Who May Commit

Whoever opens an epoch draws its write-tier key, so being allowed to commit is being allowed to write.

::source{file="capsule-core/src/crypto/authority/openmls_authority/context.rs" symbol="AlbumContext"}

The context is under the group's key schedule. Two members who held different ones would share no key, so nobody can be shown a role map of their own.

:::rules[Committers]{complete}

C1. Members refuse a commit unless its leaf is bound ([](/design/cryptography/mls/#identity-binding)) to the album's owner, or to a writer. A writer's commit only adds, removes or updates leaves of its own account, or commits a proposal of :rule[C2].

C2. Role changes, and adding or removing another user, are the owner's alone. A reader's change to its own devices is a proposal that an owner or writer commits.

C3. The group context holds the owner, the role of every other account and the history policy, and every commit writes it again. Members judge a commit by the context they already hold and never by the server, whose owner-signed roster mirrors it. The owner and the policy never change, and only the owner changes a role.

C4. A commit is judged whole before it is merged: who made it, what it does, the epoch it attests and every leaf it brings. This holds for a commit that removes a member and for the freeze of an upgrade as well. A refused commit changes nothing, and can be presented again.

C5. A member keeps another's proposal only if it changes the devices of its author's own account. A commit that removes an account leaves out every open proposal, so the account does not come back by one.

C6. A joiner has no earlier context to judge by. It refuses a Welcome whose signer may not commit, or a group in which some leaf's account has no role.

:::

## Rotation

:::rules[Rotation]{complete}

R1. A new epoch draws a new write-tier key and a new AMK. Assets of earlier epochs are not sealed again and stay readable under their own AMK. A later change to one is signed at the new epoch (:rule[design/cryptography/provenance#M9]).

R2. An AMK already held is never overwritten by a later merge of key material.

R3 (planned #1787). Adding or removing a member, changing a role, and adding or removing a device each open a new epoch.

R4. An album also rotates on a schedule, once its epoch is 30 days old. A push over the whole library does it at its end, and only for an album the server then has all of, because the server refuses what an epoch before the newest signed.

R5. The schedule stands still while the account has another device that is not revoked. Two devices that each opened an epoch hold different keys for it, and neither can take the other's.

R6. A device that is behind takes the later epochs from the album's escrow. It does so only if the escrow holds every key the device holds, unchanged, and the ledger in it has the root the device already trusts.

R7. No rotation closes an epoch before the device has read the account's feed to its head (:rule[design/cryptography/write-authorization#C8]). An album that is due and must wait for that is reported by the push, with the reason.

R8. A rotation whose keys could not be written to the keystore did not happen. The library goes on at the old epoch, or it would seal photos under keys that no restart finds.

:::

Only a device that holds the admin key rotates an album, because the ledger has to attest the new epoch. The commit of a group with one member is delivered to nobody.

An epoch another device opened reaches this one with the escrow: the device that rotates stores it before it sends anything sealed under the new keys ([](/design/backup-recovery/)). A push and a sync read it first. A sync that cannot read it goes on, and what waits for a key is held.

The interval is counted from when this device opened the epoch. The time stays on the device. One that is unknown, as after a recovery, or in the future starts the interval again.

A library founds its first album before the server has given the account an id. The next epoch's commit carries the new id into the leaf and the album's owner.

## Failure Handling

| Failure                                             | Outcome                                                                               |
| --------------------------------------------------- | ------------------------------------------------------------------------------------- |
| A delivery disagrees with the receiver's own export | Refused                                                                               |
| Two devices hold different keys for one epoch       | Neither escrow replaces the other. Both are kept and the divergence is reported       |
| An escrow was served under another album's id       | Refused by name                                                                       |
| An escrow does not open                             | Left alone: replacing what cannot be read could destroy epochs this device cannot see |
| The keystore cannot be written during a rotation    | The album stays at its epoch, and the push fails with the error                       |
| An AMK has not arrived                              | The asset is _pending_ ([](/design/cryptography/write-authorization/#three-outcomes)) |

## Validation

- Founding: `capsule-library/src/lifecycle/mls_group/tests.rs::an_album_takes_the_keys_of_every_epoch_from_its_group`, `the_group_follows_the_account_to_the_id_the_server_gave`, `an_escrow_carries_the_keys_and_the_ledger_and_no_group`, `a_group_left_behind_is_let_go`, `a_group_this_build_cannot_open_is_kept_and_not_rotated_past`.
- Schedule: `capsule-library/src/lifecycle/rotation/tests.rs::an_album_rotates_thirty_days_after_its_epoch_opened`, `an_album_with_something_to_send_waits_and_holds_up_no_other`, `nothing_rotates_while_the_account_has_another_device`, `an_epoch_opened_at_an_unknown_time_or_in_the_future_starts_its_interval_now`, `a_rotation_that_is_not_written_leaves_the_album_at_its_epoch`; `capsule-cli/src/remote/tests.rs::an_album_rotates_after_a_push_that_left_nothing_to_send`.
- Later epochs: `capsule-library/src/lifecycle/newer_epochs/tests.rs::a_device_behind_takes_the_new_epoch_and_seals_its_photo_again`, `an_escrow_that_may_not_be_followed_changes_nothing`.
- Exporter: `capsule-core/src/crypto/authority/openmls_authority/tests.rs::amk_export_is_deterministic_and_advances_with_epoch`, `different_albums_export_different_amks`, `removed_member_cannot_obtain_subsequent_amks`.
- Write key: the same file's `write_tier_signing_requires_explicit_distribution` and `openmls_authority/delivery/tests.rs::a_reader_is_never_handed_a_write_key_it_can_open`, `a_sealed_write_key_opens_for_its_epoch_alone`, `a_write_key_is_taken_only_from_the_leaf_that_opened_the_epoch`.
- Other deliveries: the same file's `history_is_taken_only_from_the_inviter_at_the_epoch_of_joining`, `a_history_the_album_does_not_commit_to_is_refused_whole`, `history_the_policy_withholds_is_refused` and `a_receipt_that_disagrees_with_the_receivers_own_export_is_refused`.
- Committers: `capsule-core/src/crypto/authority/openmls_authority/accept/tests.rs::a_commit_beyond_the_role_of_its_committer_changes_nothing`, `a_commit_that_attests_another_epoch_is_refused_before_it_is_merged`, `a_commit_that_does_not_carry_on_the_history_is_refused`, `a_writer_adds_and_removes_only_its_own_devices`, `a_writer_commits_a_readers_change_to_its_own_devices`, `a_block_leaves_out_the_proposals_of_the_account_it_removes`, `a_refused_commit_can_be_presented_again` and `a_joiner_refuses_an_inviter_who_may_not_invite_and_an_account_with_no_role`; `openmls_authority/context/tests.rs::only_the_owner_changes_the_devices_of_another_account`.
- Escrow: `capsule-core/src/crypto/keys/albumstore/tests.rs::an_album_key_escrow_refuses_the_wrong_key_the_wrong_kind_and_the_wrong_album`, `merge_amks_adds_missing_epochs_and_never_overwrites_a_held_one`; `capsule-library/src/lifecycle/album/tests.rs::a_device_behind_or_diverged_from_the_escrow_never_shrinks_it`, `capsule-library/src/lifecycle/album/tests.rs::a_recovery_keeps_a_refused_authority_beside_the_healthy_albums`.

## Gaps

- [#1789](https://github.com/Capsulsaurus/Capsule/issues/1789): the schedule in the apps.
- [#1786](https://github.com/Capsulsaurus/Capsule/issues/1786), [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): delivery, and albums with more than one device.
