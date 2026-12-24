---
title: Sponsored Accounts
description: How a user could provision, own, pay for and release an account whose keys they hold
maturity: draft
audit: none
governs:
  - capsule-core/src/crypto/sponsorship.rs
---

A **sponsor**, a registered account, would provision an account for a **sponsoree**, such as a child. The account belongs to the sponsor: its data counts against the sponsor's quota, the sponsor can open its keys, and only the sponsor can make it independent. The signed records exist in the core library. Nothing uses them: no server, client or command knows a sponsorship ([#1386](https://github.com/Capsulsaurus/Capsule/issues/1386)).

## The Problem

Sponsoring is handing out part of one's own storage under another name. A parent makes an account for a child, pays for it, and answers for it. So the question of who may end the arrangement has one answer: the person whose quota it is.

The sponsoree still has a person behind it, who may one day want the account for themselves. They can ask, from their own device, and the sponsor sees exactly what is asked. They cannot force it (:adr[0054]). What nobody can take from them is a copy of their photos: exporting and deleting always work.

Three parts of this need cryptography and not only wording:

- **The hand-over.** Whoever intercepts an invitation must not get the account's key.
- **The release.** The sponsor held the account's keys, and so may have anyone who copied them. A release must bind the new keys that the sponsoree made, or a third person could put theirs in the place.
- **The lifecycle.** A server must not be able to forge a close and purge an account.

## Threat

The trust is explicit and one-way: the sponsor can read everything the sponsoree owns, and the sponsoree cannot verify what the sponsor does with it. Decryption by the sponsor happens on its own device and is **not observable**. Use sponsorship only where that trust already exists. A user who needs integrity independent of anyone holds a registered account.

A compromised sponsor holds the key encryption key (KEK) of every sponsoree. It can impersonate their devices, rewrite their provenance history ([](/design/cryptography/provenance/#provenance-of-library-modifications)) and write to their albums. This is bounded and not eliminated.

| Threat                                         | Bound                                                                             |
| ---------------------------------------------- | --------------------------------------------------------------------------------- |
| Sponsor who will not let go                    | None. The sponsoree exports its photos and starts an account of its own           |
| Coercive sponsor                               | Cannot hide the sponsorship or disable export or delete                           |
| Intercepted claim                              | Yields no key; the enrollment it starts is refused on the sponsor's device        |
| Server forges a grant, a close or a release    | Each is signed by the sponsor's identity key and numbered                         |
| Server withholds the newest record             | Shows to a reader who saw it, and to nobody else                                  |
| Server or thief puts its own keys in a release | The release signs the hash of one request, which the sponsor compared             |
| Sponsor compromise                             | Limited to its own sponsorees                                                     |
| Unseen reader in a shared album                | The directory says so before an invite, and an album may refuse sponsored members |

## Design

```mermaid title="Sponsored account lifecycle"
stateDiagram-v2
    [*] --> Provisioned: sponsor creates
    Provisioned --> Active: first device enrolls
    Provisioned --> Expired: 7 days unclaimed
    Active --> Suspended: sponsor suspends
    Suspended --> Active: sponsor resumes
    Active --> Closing: sponsor closes
    Suspended --> Closing: sponsor closes
    Closing --> Active: sponsor resumes
    Closing --> Closed: 30-day export window ends
    Active --> Independent: sponsor releases what the sponsoree asked for
    Suspended --> Independent: sponsor releases
    Expired --> [*]
    Closed --> [*]
    Independent --> [*]
```

A sponsorship is one chain of signed records, from the grant to a release or a close. The chain is the whole state: a reader who has it needs nobody's word.

::source{file="capsule-core/src/crypto/sponsorship.rs" symbol="SponsorshipAct"}

:::rules[Invariants]{complete planned="#1386"}

I1. A sponsor is a registered account with a confirmed recovery secret. A sponsoree cannot sponsor. A registered account never becomes sponsored. An account has at most one sponsor, with no transfer.

I2. The server never holds the sponsoree's keys in the clear and cannot create a sponsorship. A grant, a release and every other change to the sponsorship is a record the sponsor's identity key signed (:rule[F8]).

I3. Sponsorship is never hidden. The sponsoree always sees the sponsor and the permissions, and the directory carries the sponsorship under its signature, so an album owner sees it before inviting.

I4. A release never deletes data. Closing purges only after its export window.

I5. A sponsored account belongs to its sponsor, and everything it stores counts against the sponsor's quota. Only the sponsor's signed release makes it independent. No wait, no key of the sponsoree and no act of the server does.

I6. The sponsoree can always read, export and delete what it owns, and ask for its release, whatever the sponsor permitted, suspended or closed. Only the purge after a close ends this.

:::

### Records

:::rules[Signed lifecycle]{complete}

F8. The grant, every permission change, suspend, resume, close, release and revocation is a sponsorship record: its kind, the sponsorship id, both accounts, a number one above the previous record's, that record's hash and its content, signed by the sponsor's identity key.

F9. A reader applies a record only if it follows the last one it has, so none can be replayed, reordered or dropped without the break showing. A chain begins with a grant, and nothing follows a release or a revocation.

F10 (planned #1386). Data is purged only after a signed close, and only once its 30-day window has passed, measured from the server's receipt and announced to every device of both accounts. A signed resume within the window takes the close back.

:::

### Asking for a Release

:::rules[Release]{complete}

F4. A request names the account, the sponsorship, the new identity key, the new recovery key, the requesting device and a fresh nonce. It is signed by the new identity key and by that device's key. It changes nothing by itself.

F6. The release signs the hash of one request. An account's identity key is replaced only for a request together with its release. A release does not follow a close.

F7 (planned #1386). One request is pending at a time. A new request replaces the pending one, and every device of both accounts is told. The sponsor's device shows the safety number of the new identity key, and the sponsor compares it with the sponsoree's before releasing.

:::

The device's signature shows that the request comes from the account. It shows nothing about who sits at the device: the sponsor's KEK opens that key too. The sponsor is the one who decides, so the comparison of :rule[F7] is made by them.

### Hand-Over

A claim is an introduction and carries no key: the server's origin, the account id, a single-use code and a fingerprint of the sponsor's identity key. The KEK crosses only the device enrollment channel between one of the sponsor's devices and the new device, after both people have compared the safety code ([](/design/cryptography/devices/#enrollment-and-safety-codes)). A copied claim yields an enrollment attempt that the sponsor's device sees and refuses.

The KEK travels in the same sealed message as the account's keys do for the sponsor's own next device ([](/design/device-enrollment/#the-key-transfer)), with another purpose and the sponsoree's account id under the seal. A message made for one is then refused as the other.

:::rules[Hand-over]{complete planned="#1386"}

F1. A claim holds no key material. Its code is single-use, expires after 7 days, and is stored on the server only as a hash.

F2. The KEK reaches the sponsoree's first device only over the enrollment channel (:rule[design/cryptography/devices#E4]), after the safety code matches on both devices, and only from a device of the sponsor.

F3. Reissuing a claim revokes the old code. Because no claim carried the KEK, it does not rotate the KEK, unless the sponsor reports that an enrollment channel was compromised, in which case the KEK, the identity key and every album epoch rotate.

:::

## Keys

:::rules[Key handling]{complete planned="#1386"}

K1. Each sponsoree has a KEK of 32 random bytes, wrapped under the sponsor's master key. It is never derived: a derivation would let the sponsor reproduce it after revocation. It takes one server slot per sponsoree, under the write rules of the album key escrow ([](/design/backup-recovery/)).

K2. The sponsoree's identity key, device keys and album keys are generated normally on its own device. Their private halves are wrapped under the KEK. A device may hold a key in hardware, and no rule depends on it. There is no recovery secret before the release.

K3. Access to a shared album is ordinary group membership. The KEK is never a content key.

K4. Revocation is a record of the chain. It rotates the KEK and wraps the survivors again, publishes a revocation certificate that clients and federated peers check, and removes the sponsoree's devices from every group, which advances the album epochs. The sponsor's master key is untouched.

K5. Recovery is only through the sponsor. The sponsoree has no passphrase or escrow of its own, and a sponsor who loses the master key loses every sponsoree's data. An export the sponsoree made survives that.

K6. The blast radius of a sponsor stops at its own sponsorees. Other users verify a sponsoree's directory and provenance like any peer's.

F13. The KEK never seals a secret directly. Each secret it protects is sealed under a subkey derived for that purpose.

:::

The sponsor can decrypt every asset in albums the sponsoree owns, and assets in albums others share with it, which the other members must be shown. It cannot learn the password, or data sealed after a release in owned albums.

## Lifecycle

### Create

The sponsor proves a fresh credential ([](/design/authorization/#freshness-gated-operations)). Its client draws and seals the KEK and sends a grant: the sponsorship id, both account ids, permissions, quota cap and time. The server verifies it under the sponsor's anchor and limit, and creates the account with no anchor and no password.

### First Device

1. The device redeems the claim's code, receives the KEK from a sponsor device over the enrollment channel once both have confirmed the safety code, and sets a password or links an identity provider.
2. It shows the sponsor's safety number and what the sponsor can decrypt, and requires acceptance.
3. It draws the identity and device keys, seals them under the KEK and pins the anchor with a proof of possession ([](/design/authentication/#the-identity-anchor)).
4. It publishes the directory with the sponsorship, creates the default album and stores its escrow.

Later devices use [](/design/device-enrollment/#cross-device-add), with the KEK in place of the master key.

### Release

1. The sponsoree asks on an enrolled device, which draws a master key, a recovery secret and a new identity key, completes the type-back, and sends the request of :rule[F4].
2. The sponsor compares the safety number and signs the release, or does nothing. An unanswered request stays a request.
3. The server accepts the new identity key only as :rule[F6] allows, and peers show it as a first contact, because the sponsor held the old one.
4. Every device enrolls again with new keys, and the new directory drops the sponsorship and pins the recovery key.
5. The device re-keys every owned album and escrows under the master key.
6. The server moves the charge to the account's own quota in one step, or refuses the release if it does not fit.

The sponsor also holds the keys of albums that other people shared with the sponsoree. Nothing takes back what it could already read, so the design promises less.

:::rules[Albums at the release]{complete planned="#1386"}

F11. A release replaces the sponsoree's devices in every album it has joined, which opens a new epoch there, and shows which albums have not yet committed the change.

F12. What the sponsor could read before the release stays readable to it, and the sponsoree is told so before asking.

:::

Afterwards the former sponsor still reads what it already fetched, permanently, and opens old-epoch blobs it obtains later. It cannot open what is sealed after the re-key in owned albums, nor sign as the account.

## Permissions

The set is closed, carried in the grant, changed only by a newer signed record and enforced by the server. It never limits what :rule[I6] keeps.

| Permission   | Default | When off                                      |
| ------------ | ------- | --------------------------------------------- |
| Upload       | on      | Session creation is refused                   |
| Join albums  | on      | Roster entries naming the account are refused |
| Share links  | off     | Issuing one is refused                        |
| Upload links | off     | Provisioning one is refused                   |

## Quota

A grant may set a cap below the sponsor's limit. Session creation is refused when either is exceeded, and the refusal names which. The sponsor sees totals per sponsoree, and the sponsoree sees only its own.

## Failure handling

| Loss                           | Path                                                                           |
| ------------------------------ | ------------------------------------------------------------------------------ |
| All of the sponsoree's devices | The sponsor reissues a claim and the old devices are revoked                   |
| The sponsoree's password       | The sponsor resets it, and no key changes                                      |
| The sponsor's master key       | The account cannot be recovered or released. Its devices export what they hold |
| Both                           | The data is lost                                                               |

Suspending refuses growth and leaves keys alone. Closing leaves read, export and delete for 30 days and is announced to every device. Every act of either side is an event in both accounts' activity logs ([](/design/activity-log/)).

## Validation

The tests of the core records cover a chain that is reordered, replayed, cut, forged or continued after its end, and a release that names another request.

Everything else on the page is unbuilt.

## Gaps

[#1386](https://github.com/Capsulsaurus/Capsule/issues/1386) covers the whole feature. The default sponsoree limit and quota cap are open.
