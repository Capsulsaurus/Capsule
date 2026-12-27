---
title: Devices and the Device Directory
description: A device's keys, the signed directory that makes others trust them, the codes a user compares, and how a device is removed
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:5256ab7991974ada92fa1da754d772a0c12d226ff6ae5a4b3713205b09de7082
  basis: sha256:38c66c4ec3bde10f7ac43273f235f7b3e28b10371ad9a4b8a025dc03aac9af26
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/keys/directory.rs
  - capsule-core/src/crypto/keys/directory/**
  - capsule-core/src/crypto/keys/hardware.rs
  - capsule-core/src/crypto/keys/hardware/**
  - capsule-core/src/crypto/keys/p256.rs
  - capsule-core/src/crypto/keys/p256/**
  - capsule-core/src/crypto/keys/safety_code.rs
  - capsule-core/src/crypto/keys/safety_code/**
  - capsule-core/src/crypto/keys/safety_number.rs
  - capsule-core/src/crypto/keys/safety_number/**
  - capsule-cli/src/remote/contacts.rs
  - capsule-library/src/lifecycle/authors.rs
  - capsule-library/src/lifecycle/own_directory.rs
  - capsule-core/src/crypto/keys/signer.rs
  - capsule-core/src/crypto/keys/software.rs
  - capsule-core/src/enrollment.rs
  - capsule-library/src/signers/**
---

A photo's authorship is a device's signature. For that to mean anything, the people a user shares with must be able to learn which device keys belong to that user, from a server that would gain by lying about it. And when a device is lost, they must learn that too.

## Threat

The server can serve an old directory, hide a revocation, or offer a device key of its own. An enrollment relay can swap the keys that two devices show each other. A thief can copy what a device's storage holds. Six limits:

- **First contact is trust on first use.** Until two people compare their safety number, the server can put a key of its own between them, and nothing shows (:rule[D6]).
- **Being listed on an album is not consent.** An owner alone says who is on an album, so an account that knows another's id can list it and then fetch its directory (:rule[D11], [#1769](https://github.com/Capsulsaurus/Capsule/issues/1769)).
- **Removing a device does not cut off a thief.** It had the account's root keys, and removal takes none back (:rule[V5]).
- **A first look cannot tell an old directory.** A device that never saw a newer one takes what the server serves (:rule[D4]).
- **Every device holds the root keys.** Enrollment hands them over, so one compromised device is the account (:adr[0050]).
- **Hardware binding is partial.** It covers the classical half of the device keys and nothing of MLS. Only the Android app creates a hardware signing key today. The Apple and Windows code exists and no app calls it, so there both halves are software ([#1716](https://github.com/Capsulsaurus/Capsule/issues/1716)).

## Device Keys

| Key                         | Classical half                | Post-quantum half | Purpose                                                                      |
| --------------------------- | ----------------------------- | ----------------- | ---------------------------------------------------------------------------- |
| Device signing key (DSK)    | Ed25519, or P-256 in hardware | ML-DSA-65         | Signs manifests as this device                                               |
| Device encryption key (DEK) | X25519, or P-256 in hardware  | ML-KEM-768        | Receives the keys enrollment hands over (:rule[design/device-enrollment#A5]) |

Secure elements generate P-256 keys that cannot be exported, and none holds a post-quantum key. So the classical half is meant to live in the element (Secure Enclave, StrongBox or a TPM through Windows TBS) and the post-quantum half is software, sealed at rest. A thief with a copy of the storage and the master key has the second half and not the first, and both are needed. A device without a usable element, or with a TPM 1.2, uses software for both and says so. RSA is not supported.

:::rules[Device keys]{complete}

K1. A device key is hybrid. The public half's length selects its composition ([](/design/cryptography/primitives/#signature-scheme)).

K2. A classical half generated in hardware never leaves it. Where the element holds the key, an account opened without that element is refused and never falls back to software.

K3. Every device signature goes through one interface, so hardware and software keys sign the same objects the same way. Hardware may refuse, and a refusal is an error and not a fallback.

K4. Device keys are disposable. A lost device is removed and a new one enrolled, and no key of the old one is recovered.

:::

### The MLS Leaf Key

MLS needs an Ed25519 key that can sign at any moment, so a device's leaf key is software, even on a device with a secure element. The DSK signs it ([](/design/cryptography/mls/#identity-binding)). The consequence is a limit: hardware binding covers manifests and not MLS commits. Whoever reads the app's storage can commit as that device until it is removed.

## Device Directory

Each user publishes one signed document that lists their devices.

::source{file="capsule-core/src/crypto/keys/directory.rs" symbol="DirectoryCore"}

::source{file="capsule-core/src/crypto/keys/directory.rs" symbol="DeviceEntry"}

```mermaid title="Publishing a directory and reading it"
sequenceDiagram
    participant D as Alice's device
    participant S as Server
    participant P as Peer
    D->>D: sign directory, version n+1, with the IK
    D->>S: directory and the IK public key
    S->>S: the IK is the account's anchor, n+1 is above the stored version
    P->>S: fetch, as an account that shares an album
    S->>P: directory and the anchor
    P->>P: the anchor is the pinned IK, or is pinned now
    P->>P: verify under it, version not below the highest seen
```

The document omits the identity key, because a document that names its own signer proves nothing. Publishing sends the key beside it, in `X-Capsule-Identity-Key`, and the server checks it against the account's **anchor**: the key a password account registered with, or the one a provider-created account's first publish was under. Global sign-out depends on the same anchor ([](/design/authentication/#explicit-revocation)).

:::rules[Directory]{complete}

D1. The user's identity key signs the directory. It covers every device entry, including keys a newer writer added.

D2. `directory_version` rises on every change. The server refuses a publish that does not advance it, and one more than 65,536 ahead of the version in force. No account changes its devices that often, so a device that was offline for long still passes. Without the bound, whoever copied the identity key could publish the highest number there is, and the owner could remove no device any more. A first directory may have any version up to 2^32, because a server that lost the account takes its directory back at the version it had. A server restored from a backup more than 65,536 versions behind is not helped: it holds a directory, so the bound counts from that one, and it refuses the account's current directory until the operator restores a later backup.

D3. Every later publish must present the anchored key and verify under it. A refusal says nothing about the stored anchor.

D4. Every reader keeps the highest version it has verified for a user, across restarts, and refuses and shows a lower one: the peering handshake, a reader of another account's directory (:rule[D10]), and a device that fetches its own account's. A device that joins takes the version its ceremony gave it as the first one. For its own account a device also refuses another directory of the version it holds, and remembers only what the server served or accepted, since its own copy may be ahead.

D5. Registration carries the identity public key and a proof of possession, which pin a password account's anchor. An OIDC account is anchored by its first publish ([](/design/authentication/#the-identity-anchor)).

D6. With no pinned key, a reader trusts on first use and then pins. Another user's key is confirmed by safety numbers ([](#safety-numbers)), and an account's own by the enrollment ceremony.

D7. An unset `dek_public` or `revoked_at` is an absent key, never a `null`. Presence is inside the signed bytes, so a directory signed before a field existed still verifies.

D8. A device that signs a directory refuses to add an id or a signing key that is already listed, on a revoked entry too. Otherwise a manifest's `created_by_device` could name either of two entries.

D9 (planned #1787). Adding a user to an album adds all of their unrevoked devices. MLS orders concurrent commits and the loser proposes again.

D10. The server names the account's anchor beside a directory it serves, in `X-Capsule-Identity-Key`. The first key a reader sees for an account is pinned with its directory, across restarts. From then on the reader refuses another key, a directory that does not verify under the pinned one or names another account, and one that is older than the newest it holds. A pin that cannot be read is an error and not a first contact.

D11. The server serves a directory to the account itself and to an account that shares an album with it: one that is on an album the other is on or once was, either of them possibly as its owner. A former member's directory stays readable to the album, because the album holds what they signed, and the former member can no longer read the others'. Any other caller gets the answer for an account that never published one, though not in the same time: refusing takes longer for an account listed on many albums. The list names every device of the account and when it came and went.

:::

### What a Directory Says About a Manifest

A manifest states when it was made, and its author wrote that time. Comparing it with the time a device was added looks like a check and is not one: a thief who enrolls a device today can date a manifest to last year, and a device with a fast clock is refused for nothing.

:::rules[Judging a signer]{complete}

J1. The server admits a manifest only if its device is listed and not revoked in the directory version in force when the manifest arrives. It asks again when the asset is published, so a device revoked in between is refused too. No date in the manifest or the directory takes part.

J2. No client compares a directory's `added_at` with a time the signer wrote. The signer chooses that time, so the comparison would stop no thief, and it would refuse an honest record from a device whose clock runs behind.

J3. A client accepts an older manifest of a device that was revoked later. A revoked device's entry stays in the directory so that what it signed before stays verifiable.

:::

A client cannot tell a manifest signed before revocation from one a thief signed after it and dated back. It relies on the server's check at receipt for that, and on the epoch: the thief has no write key for an epoch opened after the removal ([](/design/cryptography/write-authorization/#closing-an-epoch)). Against a server that colludes with the thief, the remaining bound is that epoch.

## Enrollment and Safety Codes

A device joins an account through another of the account's devices ([](/design/device-enrollment/)). A relay carries the messages and could replace the keys in them. Both devices therefore show a short code computed from what each one **received**, and the user compares them.

A short code over static keys can be ground: an attacker tries keys until the two codes match. Two measures leave it one blind guess. The new device commits to its keys before the old one shows its own. And each side adds a fresh random value that the code covers, so no input is known in time to search. The guess succeeds once in 10^12.

:::rules[Safety codes]{complete}

E1. The code covers both sides' advertised keys and fresh random values, length-prefixed, in role order, under a domain separator of its own.

E2. The new device sends a commitment to its keys before it sees the other side's, and the reveal is checked against it. A mismatch aborts.

E3. The device that enrolls signs a directory with the new entry only after the user has confirmed the code.

E4. The account's keys cross the channel sealed to the new device's encryption key, which the code covers, so they are protected independently of the relay ([](/design/device-enrollment/#the-key-transfer)).

:::

::source{file="capsule-core/src/crypto/keys/safety_code.rs" symbol="safety_code"}

## Safety Numbers

Two people who share an album can make sure that no key between them is the server's. Each sees a number computed from both accounts' ids and identity keys, and one reads it to the other in person or on a call.

There is no ceremony here with fresh randomness, because the two are not online together. Whoever makes keys can therefore search for ones that give a wanted number, at leisure. So the number is long: 60 digits, about 199 bits. A server that stands between two people needs a key for each side that gives both the same number, a search of about 2^99.

:::rules[Safety numbers]{complete}

N1. The number covers both accounts' ids and identity keys, length-prefixed and ordered by id, under a domain separator of its own. Both people see the same one: twelve groups of five digits.

N2. A client takes a comparison by having the person enter the number the other one reads out, and computes its own. A wrong number confirms nothing.

N3. A key the person compared is verified, across restarts. Any other key of that account is refused until the person compares again, one that the recovery key signed included. The key held before stays in force meanwhile.

N4. A client shows whether a key is unverified, verified or changed since it was compared, and says of a changed one that somebody may be between the two.

N5. Comparing pins the identity key and the recovery key of the directory at hand. It does not excuse a directory older than one seen under the same key.

:::

::source{file="capsule-core/src/crypto/keys/safety_number.rs" symbol="safety_number"}

What it does not show: that the other person's device is sound, or that the album's owner put only people they meant on it. Each device keeps its own list of who was compared, and another device of the same account starts from nothing.

## Revocation

:::rules[Removing a device]{complete}

V1. A client removes a device by publishing a directory with the entry's `revoked_at` set. It makes every album due for a new epoch before that, so a run that stops leaves nothing undone. The next push opens the epochs once the account has one device left. With more, they wait until a new epoch can be delivered to the others ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)), and so does removing the device's leaf from the groups.

V2. A revoked entry is kept and never deleted, and it still reserves its id and signing key.

V3. Nothing is encapsulated to a revoked device.

V4. A revoked device cannot attest an album roster, propose an album upgrade, or have a manifest admitted by the server.

V5. A client that removes a device says that this does not lock out whoever has it or a copy of it, and names the command that does. It removes any device but the one it runs on.

:::

Revoking a device does not undo what it holds. It had the master key and the identity key, so whoever has it can open every album escrow, sign a directory that lists a device of theirs, and go on with the session if it still lives. A device that is lost or was copied therefore calls for [](/design/cryptography/keys/#master-key-compromise). Removal is for a device its owner gave away wiped, or that broke.

An operator who restores the server from an old backup brings an old directory back. Each device then refuses it and says so, until a device whose own copy is newer publishes again.

## Failure Handling

| Failure                                 | Outcome                                            |
| --------------------------------------- | -------------------------------------------------- |
| The server serves an older directory    | Refused with both versions named (:rule[D4])       |
| A version too far ahead                 | `409` with the version in force (:rule[D2])        |
| The directory does not verify           | Refused before the caller sees it                  |
| A publish under another identity key    | `403`, with no detail                              |
| The secure element refuses or is absent | An error that names it, never a software signature |
| A relay swaps enrollment keys           | The codes differ, or the commitment does not open  |

## Validation

- Directory: `capsule-core/src/crypto/keys/directory/tests.rs::tampering_with_a_device_key_breaks_the_signature`, `an_unset_revoked_at_is_wire_absent`, `a_directory_signed_before_dek_public_existed_still_verifies`, `a_revoked_entry_still_reserves_its_id`, `encapsulating_to_a_revoked_device_is_refused`.
- Anchor: `capsule-server/src/directory/tests.rs::the_first_publish_anchors_the_account_and_later_keys_are_refused`, `a_mismatch_refusal_discloses_nothing_about_the_anchor`.
- Rollback, in peering: `capsule-sdk/src/peering/tests.rs::rolled_back_directory_cannot_readmit_a_revoked_device`.
- Who may fetch: `capsule-server/tests/directory.rs::a_stranger_cannot_tell_a_published_directory_from_none`, `accounts_that_share_an_album_fetch_each_others_directory`.
- Another account's directory: `capsule-library/src/lifecycle/authors/tests.rs::a_changed_identity_key_is_refused_across_a_restart`, `an_older_directory_is_refused`, `an_unreadable_pin_is_never_replaced`.
- The own account's directory: `capsule-library/src/lifecycle/own_directory/tests.rs::an_older_directory_of_the_own_account_is_refused_across_a_restart`, `capsule-library/src/lifecycle/key_rotation/tests.rs::a_directory_that_went_back_is_not_rotated_nor_taken`, and while a device joins `capsule-library/src/lifecycle/enrollment/tests.rs`.
- The bound on a version's jump, and the higher one of a first directory: `capsule-server/src/directory/succession/tests.rs::a_version_does_not_jump_out_of_the_owners_reach`, `capsule-server/tests/directory.rs::a_server_that_lost_the_account_takes_its_directory_at_any_version_it_had`.
- Removing a device: `capsule-e2e/tests/case_20_add_device.rs::e2e_case_20_a_removed_device_adds_nothing_more`.
- Safety number: `capsule-core/src/crypto/keys/safety_number/tests.rs::the_number_is_pinned`, `capsule-library/src/lifecycle/authors/tests.rs::a_verified_persons_changed_key_is_refused_until_it_is_compared_again`.
- Safety code: `capsule-core/src/crypto/keys/safety_code/tests.rs::a_substituted_key_on_either_side_changes_the_code`, and over the ceremony `capsule-library/src/lifecycle/enrollment/tests.rs::a_relay_that_swaps_the_enrollee_keys_diverges_the_codes`.
- What a directory says about a manifest: `capsule-server/src/upload/authority/tests.rs`, `capsule-server/src/album/tests.rs::a_revoked_device_may_not_sign_new_manifests`, `capsule-core/src/crypto/verify_asset/tests.rs::a_manifest_dated_before_its_device_was_added_is_accepted`, `capsule-core/src/crypto/verify_derivative/tests.rs::accepts_a_derivative_dated_before_its_device_was_added`.
- Hardware: `capsule-core/src/crypto/keys/keystore/tests.rs::hardware_bound_account_refuses_to_unlock_without_the_element`, with a mock element. The tests against a real element are per platform: `capsule-core-swift/Tests/CapsuleHardwareTests`, `capsule-library/src/signers/tbs/backend/smoke.rs` and `capsule-library/src/signers/tpm/smoke.rs`.

## Gaps

- [#1710](https://github.com/Capsulsaurus/Capsule/issues/1710): root keys are on every device.
- [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): a new album epoch reaches one device only.
