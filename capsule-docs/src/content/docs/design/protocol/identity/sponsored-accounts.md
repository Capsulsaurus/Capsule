---
title: Sponsored Accounts
description: How a user could provision, control, pay for and release an account whose keys they hold
maturity: draft
audit: none
governs: none # nothing is built
---

A **sponsor**, a registered account, would provision an account for a **sponsoree**, such as a child, and be able to open its keys. Nothing here is built ([#1386](https://github.com/Capsulsaurus/Capsule/issues/1386)). It does not depend on any other deferred feature.

## Four Flaws and Their Design

An earlier design had four flaws, each needing cryptography rather than wording. The answers below were accepted in
[ADR-0045](https://github.com/Capsulsaurus/Capsule/blob/master/adr/0045-sponsored-accounts-hand-over-keys-only-over-an-authenticated-channel.md).
The page stays a draft while the default limits and the loss of a sponsor's master key are open, and nothing is built
before the enrollment channel's key agreement and device revocation exist.

**1. The claim carried the key.** A claim was a code plus the account's key encryption key (KEK) sealed under a second
secret in the same claim, so whoever copied it held the account forever. Now a claim carries no key at all. It is an
introduction: the server's origin, the account id, a single-use code and a fingerprint of the sponsor's identity key. The
KEK crosses only the device enrollment channel between one of the sponsor's devices and the new device, after both
people have compared the safety code ([](/design/cryptography/devices/#enrollment-and-safety-codes)). A copied claim
yields an enrollment attempt that the sponsor's device sees and refuses.

**2. Graduation did not bind the new identity.** Anyone holding the old identity key could complete a takeover, and an
account with only software keys had no key the sponsor never held. Now the request names the new identity, the new
recovery key and the requesting device, and is signed by the new identity key and by a device key that hardware holds,
which the KEK never wrapped. The sponsor's release signs the hash of that request. Without hardware, graduation needs the
release, because no key would prove the request came from the sponsoree.

**3. Lifecycle changes were not signed.** A server could forge a close and purge. Now every grant, change, suspend,
resume, close and revocation is a numbered record signed by the sponsor's identity key and chained to the previous one,
and the server purges only on a signed close whose window has passed.

**4. Joined albums.** The sponsor holds the keys of albums that other people shared with the sponsoree. Graduation cannot
take back what the sponsor could already read, so the design promises less: it replaces the sponsoree's devices in each
of those albums, which opens a new epoch the sponsor cannot read, and says plainly that earlier epochs stay readable.

:::rules[Hand-over]{complete planned="#1538"}

F1. A claim holds no key material. Its code is single-use, expires after 7 days, and is stored on the server only as a
hash.

F2. The KEK reaches the sponsoree's first device only over the enrollment channel ([](/design/cryptography/devices/#e4)),
after the safety code matches on both devices, and only from a device of the sponsor.

F3. Reissuing a claim revokes the old code. Because no claim carried the KEK, it does not rotate the KEK, unless the
sponsor reports that an enrollment channel was compromised, in which case the KEK, the identity key and every album epoch
rotate.

:::

:::rules[Graduation]{complete planned="#1538"}

F4. A graduation request names the account, the sponsorship, the new identity key, the new recovery key, the requesting
device and a fresh nonce. It is signed by the new identity key and by that device's key.

F5. A request is valid without the sponsor's release only if the requesting device's signing key is held by hardware
and was never wrapped under the KEK, and the directory says so.

F6. The release signs the hash of one request. The server swaps the account's anchor only for a request together with its
release, or for a request whose 30-day notice has passed without a signed refusal.

F7. One request is pending at a time. A new request cancels the pending one and restarts the notice, and every device of
both accounts is told.

:::

:::rules[Signed lifecycle]{complete planned="#1538"}

F8. The grant, every permission change, suspend, resume, close and revocation is a sponsorship record: its kind, the
sponsorship id, a number one above the previous record's, that record's hash and its content, signed by the sponsor's
identity key.

F9. The server applies a record only if it follows the current one, so none can be replayed, reordered or dropped
without the break showing.

F10. Data is purged only after a signed close, and only once its 30-day window has passed, measured from the server's
receipt and announced to every device of both accounts.

:::

:::rules[Albums at graduation]{complete planned="#1538"}

F11. Graduation replaces the sponsoree's devices in every album it has joined, which opens a new epoch there, and shows
which albums have not yet committed the change.

F12. What the sponsor could read before graduation stays readable to it, and the sponsoree is told so before
graduating.

F13. The KEK never seals a secret directly. Each secret it protects is sealed under a subkey derived for that purpose.

:::

## Threat

The trust is explicit and one-way: the sponsor can read everything the sponsoree owns, and the sponsoree cannot verify what the sponsor does with it. Decryption by the sponsor happens on its own device and is **not observable**. Use sponsorship only where that trust already exists. A user who needs integrity independent of anyone holds a registered account.

A compromised sponsor holds the KEK of every sponsoree. It can impersonate their devices, rewrite their provenance history ([](/design/cryptography/provenance/#provenance-of-library-modifications)) and write to their albums. This is bounded and not eliminated.

| Threat                                               | Bound                                                                             |
| ---------------------------------------------------- | --------------------------------------------------------------------------------- |
| Coercive sponsor                                     | Cannot hide the sponsorship or disable export, delete or graduation requests      |
| Intercepted claim                                    | Yields no key; the enrollment it starts is refused on the sponsor's device        |
| Server forges a grant, or drops the sponsorship mark | Both are signed, and the directory has a version floor                            |
| Sponsor compromise                                   | Limited to its own sponsorees                                                     |
| Unseen reader in a shared album                      | The directory says so before an invite, and an album may refuse sponsored members |

## Design

```mermaid title="Sponsored account lifecycle"
stateDiagram-v2
    [*] --> Provisioned: sponsor creates
    Provisioned --> Active: first device enrolls
    Provisioned --> Expired: 7 days unclaimed
    Active --> Suspended: sponsor suspends
    Suspended --> Active: sponsor resumes
    Active --> Graduating: sponsoree requests (F4)
    Graduating --> Independent: re-key completes
    Graduating --> Active: cancelled
    Active --> Closed: export window ends
    Suspended --> Closed: export window ends
    Expired --> [*]
    Closed --> [*]
    Independent --> [*]
```

:::rules[Invariants]{complete planned="#1386"}

I1. A sponsor is a registered account with a confirmed recovery secret. A sponsoree cannot sponsor. A registered account never becomes sponsored. An account has at most one sponsor, with no transfer.

I2. The server never holds the sponsoree's keys in the clear and cannot create a sponsorship. A grant and a release are signed by the sponsor's identity key. Every other change to the sponsorship is a signed record too (F8).

I3. Sponsorship is never hidden. The sponsoree always sees the sponsor and the permissions, and the directory carries the sponsorship under its signature, so an album owner sees it before inviting.

I4. Graduation never deletes data. Closing purges only after its export window.

:::

## Keys

:::rules[Key handling]{complete planned="#1386"}

K1. Each sponsoree has a KEK of 32 random bytes, wrapped under the sponsor's master key. It is never derived: a derivation would let the sponsor reproduce it after revocation. It takes one server slot per sponsoree, under the write rules of the album key escrow ([](/design/backup-recovery/)).

K2. The sponsoree's identity key, device keys and album keys are generated normally on its own device. Their private halves are wrapped under the KEK, except halves that hardware holds. There is no recovery secret before graduation.

K3. Access to a shared album is ordinary group membership. The KEK is never a content key.

K4. Revocation is signed by the sponsor's identity key. It rotates the KEK and wraps the survivors again, publishes a revocation certificate that clients and federated peers check, and removes the sponsoree's devices from every group, which advances the album epochs. The sponsor's master key is untouched.

K5. Recovery is only through the sponsor. The sponsoree has no passphrase or escrow of its own, and a sponsor who loses the master key loses every sponsoree's data. Whether a sponsoree's devices may then graduate by timeout is open.

K6. The blast radius of a sponsor stops at its own sponsorees. Other users verify a sponsoree's directory and provenance like any peer's.

:::

The sponsor can decrypt every asset in albums the sponsoree owns, and assets in albums others share with it, which the other members must be shown. It cannot learn the password, hardware-held keys, or data sealed after graduation in owned albums.

## Lifecycle

### Create

The sponsor proves a fresh credential ([](/design/authorization/#freshness-gated-operations)). Its client draws and seals the KEK and sends a grant signed by its identity key: version, sponsorship id, both account ids, permissions, quota cap and time. The server verifies it under the sponsor's anchor and limit, and creates the account with no anchor and no password.

### Hand Over

A claim is a QR code or file with the server's origin, the sponsoree's id, a single-use 128-bit code and a fingerprint of the sponsor's identity key, and nothing else (F1). The KEK follows over the enrollment channel (F2).

### First Device

1. The device redeems the code, receives the KEK from a sponsor device over the enrollment channel once both have confirmed the safety code, and sets a password or links an identity provider.
2. It shows the sponsor's safety number and what the sponsor can decrypt, and requires acceptance.
3. It draws the identity and device keys, seals them under the KEK and pins the anchor with a proof of possession ([](/design/authentication/#the-identity-anchor)).
4. It publishes the directory with the sponsorship, creates the default album and stores its escrow.

Later devices use [](/design/device-enrollment/#cross-device-add), with the KEK in place of the master key.

### Graduation

1. The sponsoree starts on an enrolled device, which draws a master key, a recovery secret and a new identity key, completes the type-back, and sends the signed request of F4.
2. The sponsor answers with a signed release of that request or a signed refusal, which delays graduation and cannot end it. No answer within 30 days, or closing, is consent, where F5 allows it.
3. The server accepts the new identity key only as F6 allows, because the sponsor held the old one, and peers show it as a first contact.
4. Every device enrolls again with new keys, and the new directory drops the sponsorship and pins the recovery key.
5. The device re-keys every owned album and escrows under the master key.
6. The server moves the charge to the account's own quota atomically, or refuses.

Afterwards the former sponsor still reads what it already fetched, permanently, and opens old-epoch blobs it obtains later. It cannot open what is sealed after the re-key in owned albums, nor sign as the account. Joined albums are F11 and F12.

## Permissions

The set is closed, carried in the grant, changed only by a newer signed grant and enforced by the server. Deleting, restoring, exporting, signing out and asking to graduate are always allowed.

| Permission   | Default | When off                                      |
| ------------ | ------- | --------------------------------------------- |
| Upload       | on      | Session creation is refused                   |
| Join albums  | on      | Roster entries naming the account are refused |
| Share links  | off     | Issuing one is refused                        |
| Upload links | off     | Provisioning one is refused                   |

## Quota

Usage counts against the sponsor. A grant may set a cap below the sponsor's limit. Session creation is refused when either is exceeded, and the refusal names which. The sponsor sees totals per sponsoree, and the sponsoree sees only its own.

## Failure handling

| Loss                           | Path                                                         |
| ------------------------------ | ------------------------------------------------------------ |
| All of the sponsoree's devices | The sponsor reissues a claim and the old devices are revoked |
| The sponsoree's password       | The sponsor resets it, and no key changes                    |
| The sponsor's master key       | Open: graduate by timeout, or the data is lost               |
| Both                           | The data is lost                                             |

Suspending refuses growth and leaves keys alone. Closing leaves read, export and delete for 30 days and is announced to every device, and the sponsoree may graduate meanwhile without consent. Every act of either side is an event in both accounts' activity logs ([](/design/activity-log/)).

## Validation

Nothing is tested, because nothing is built.

## Gaps

[#1386](https://github.com/Capsulsaurus/Capsule/issues/1386) covers the whole page. The default sponsoree limit and quota cap are open, and so is K5's question. The design for the four flaws is accepted; its rules are planned under [#1538](https://github.com/Capsulsaurus/Capsule/issues/1538).
