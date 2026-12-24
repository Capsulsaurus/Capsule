---
title: MLS Resilience
description: How a group recovers from a lost commit, diverged state or a suspected compromise, and what of that is wired
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:1d348fd9de804ca6df0940c98e7f39805568580609642dff2d85a97101deecf2
  basis: sha256:f732bd02eb6217c00db89842ecadd29b54c0e3435e29560c96d7cce740f2c188
governs:
  - capsule-core/src/crypto/authority/openmls_authority/resilience.rs
  - capsule-core/src/crypto/authority/openmls_authority/resilience/**
---

MLS assumes that every member sees every commit in one order. Phones go out of coverage, apps are killed between a write and its acknowledgement, and restored backups bring old state back. This page covers the honest failures that the base protocol leaves to the application. Steady state is [](/design/cryptography/mls/), and attacks are [](/design/threat-model/).

## Threat

A device's commit is lost, or a device falls behind or ahead of the others, and without a rule it would write under an epoch nobody else has. The cost of a wrong answer is photos nobody can open. The cost of giving up is small, because keys are stored apart from MLS state: a device that loses its group state can be added again and loses no photo.

**Status.** An album is founded as an MLS group whose only member is the device that created it, so nothing has gone missing between members yet. The functions below exist in the core with unit tests and **nothing calls them**. There is no server chain to reconcile with: the caller supplies its comparison with a chain as a value, and only tests construct one. The server stores no commits ([#1786](https://github.com/Capsulsaurus/Capsule/issues/1786)), and no client adds a member ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)).

## Recovery Posture

```mermaid title="Bringing one device up to date"
flowchart TB
    A{"Local state against the server's chain"} -->|equal| U["UpToDate"]:::client
    A -->|behind| R["Replay missed commits"]
    R -->|all apply| OK["Reconciled"]:::client
    R -->|one does not| X["Unrecoverable:<br/>be added again"]:::server
    A -->|ahead| F{"Has the server moved past<br/>the parent with another commit?"}
    F -->|yes, a fork| X
    F -->|no, perhaps lost| D["Diverged: send again,<br/>then show the user"]:::accent
```

:::rules[Posture]{complete planned="#1786"}

P1. The server's chain decides the order of commits. The server can order them and cannot forge one.

P2. A device whose state cannot be repaired is removed and added again by another device ([](/design/cryptography/mls/#add-new-device-for-existing-member)). It is never partly repaired.

P3. A divergence is shown to the user and never merged in silence.

:::

## Failure Modes

### Lost commit

:::rules[Lost commits]{complete planned="#1786"}

L1. A device that does not see its own commit on the server's chain within a timeout sends it again, with growing pauses. A duplicate is refused, so a repeat is safe.

L2. When the attempts are used up, the change is shown to the user and not dropped.

:::

The schedule is in code, as a value object with no clock of its own:

::source{file="capsule-core/src/crypto/authority/openmls_authority/resilience.rs" symbol="LostCommitTracker"}

### State divergence

:::rules[Divergence]{complete planned="#1786"}

D1. A device that is behind replays the missed commits in order.

D2. A device that is ahead treats its commit as lost first. It discards its state and is added again only when the attempts are used up or the server has provably forked away.

:::

One entry point answers all of it, with one of four outcomes:

::source{file="capsule-core/src/crypto/authority/openmls_authority/resilience.rs" symbol="ReconcileOutcome"}

### Concurrent commits with the wrong ordering

:::rules[Concurrency]{complete planned="#1786"}

O1. When two members commit against one epoch, the order decides. The loser drops its commit and its write key, applies the winner's, and proposes its change again without asking the user.

O2. An epoch has one write-tier key. The key minted for a losing commit is discarded.

:::

### Group re-keying ceremony

After a suspected compromise the whole group moves to a new epoch at once. Two steps can be separated by a crash: the commit, and the delivery of the new epoch's keys. The ceremony has an id, so a resumed run finishes the second step and does not open another epoch.

:::rules[Re-keying]{complete}

K1 (planned #1787). A re-key opens a fresh epoch. Every member exports its AMK and stores it in the escrow before first use ([](/design/cryptography/album-keys/#where-an-amk-comes-from)).

K2 (planned #1787). It runs for an owner's decision, a suspected compromise or a schedule, and is idempotent under its `intent_id`. The commit is the cutover: until a member applies it, the album stays on the earlier epoch for that member. A crash after the commit resumes with the delivery.

K3. The new write key goes to the remaining writers only (:rule[design/cryptography/album-keys#M4]).

K4. A re-key after a compromise, or at the owner's word, replaces **every** leaf in one commit. It removes each other device's leaf and adds the device again from a fresh KeyPackage. The committer's own leaf takes a new encryption key and a new signature key. It is refused before it starts if one device has no fresh KeyPackage, because one leaf left in place leaves the attacker in. A schedule suspects nobody, so its re-key is an ordinary commit.

K5 (planned #1787). If a run stalls, any of the owner's devices recovers the AMKs from the album's escrow ([](/design/backup-recovery/#album-key-escrow)) and drives a clean epoch.

K6. A member whose leaf was replaced comes back by the Welcome. It keeps every AMK it held, whatever the album's history policy gives a newcomer, and refuses an album whose history is not the one it was in. The committer keeps the commit and the Welcome until the ceremony is finished, because a member has no other way back.

:::

:rule[K4] matters: an attacker that holds another member's leaf secrets can process the new commit like that member and compute the new epoch. The device's own key signs the fresh KeyPackage, so an attacker who holds that key as well comes back with it. Revoke the device first ([](/design/cryptography/devices/)).

## Validation

In `capsule-core/src/crypto/authority/openmls_authority/tests.rs`, against a chain the test supplies:

- `lost_commit_recovery_is_idempotent_and_converges`, `lost_commit_tracker_follows_the_backoff_schedule`
- `state_divergence_is_detected_and_reconciled_from_the_chain`, `local_ahead_diverges_or_is_unrecoverable_never_silently_merged`
- `concurrent_rotation_serializes_and_loser_replays`
- `rekey_group_makes_precompromise_keys_useless`, `rekey_atomicity_resumes_after_a_mid_ceremony_crash`
- in `resilience/tests.rs`: `a_rekey_after_a_compromise_shuts_out_whoever_holds_any_leaf`, `a_rekey_is_refused_while_a_member_has_no_fresh_package`, `only_the_owner_replaces_every_leaf`, `an_interrupted_rekey_still_has_the_welcome`, `a_member_comes_back_with_every_key_it_held`

Not tested: anything over a network or a real server chain.

## Gaps

- [#1786](https://github.com/Capsulsaurus/Capsule/issues/1786): the chain on the server, and reconciliation against it.
- [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): re-keying from a client.
