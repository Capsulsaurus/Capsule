---
title: Threat Model
description: What Capsule protects, who can attack it, what it assumes, where its trust boundaries lie, and what it does not defend
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:46d9586255dcc149c2b72a3ce1b72e4ab95b1fbfacd0ea9b24d64107f3d8e875
  basis: sha256:6e64e28bf661fd980d6812249a3bf219785be4f77a49fdebad7dd6bc6b13b8d9
governs:
  - capsule-core/src/crypto/keys/keystore.rs
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-core/src/validation/**
  - capsule-server/src/upload/finalize.rs
  - capsule-server/src/limits.rs
  - capsule-server/src/client_addr.rs
---

The server holds no keys, and clients write the canonical state. That removes one attacker and creates another: nobody
on the server can read a photo, and nobody on the server can tell a correct write from a wrong one. So the design has
to bound what a client can break, and has to say plainly what it trusts in order to do so. This page is where a
reviewer should start, and where a claim made anywhere else has to fit.

| Page                                   | What it holds                                                                |
| -------------------------------------- | ---------------------------------------------------------------------------- |
| [](/design/threat-model/scenarios/)    | Each damage scenario, grouped by attacker, with its defense and status       |
| [](/design/threat-model/validation/)   | The checks every receiver runs before it accepts anything                    |
| [](/design/threat-model/schema-rules/) | How a field may evolve, and what a client never does                         |
| [](/design/threat-model/risks/)        | Faults in our own code that those checks cannot see, and the tests that must |

## Security Goals

| Goal                | Statement                                                                                           | Weakest point today                                                                                                                                                                                                   |
| ------------------- | --------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Confidentiality     | Originals, derivatives and metadata are readable only by devices that hold the album's keys         | A browser runs code the server serves (:rule[A3]); on a device the library is plaintext by design                                                                                                                     |
| Write authenticity  | A client accepts a record only if an enrolled device of an authorized writer signed it              | The client compares the device's enrolment time with a time the signer asserts ([](/design/threat-model/validation/#gaps)); MLS receivers do not check the hybrid leaf binding (:rule[design/threat-model/risks#R22]) |
| History             | A device that has seen a record notices when it is withheld, reordered or replaced by an older one  | A device seeing an account for the first time cannot tell a truncated history from a short one                                                                                                                        |
| No irreparable loss | No single faulty party destroys the last copy of an original, or an edit, without anyone being told | A value the client and server compute wrongly in the same way passes every check ([](/design/threat-model/risks/))                                                                                                    |
| Recovery            | Losing every device loses nothing that was backed up, if the recovery secret survives               | A stolen session can replace the escrow ([#1444](https://github.com/Capsulsaurus/Capsule/issues/1444))                                                                                                                |

:::rules[The containment invariant]{complete}

G1. A faulty, malicious or version-mismatched client never causes irreparable damage: lost original bytes, a lost audit
trail, or an undetected overwrite of what a user meant. It can cause only transient damage: a quarantined asset, a
write rejected with a clear error, or a divergence that is detected and reconciled. A compromised device of the account is
the exception, because it holds the account's keys: it can delete and wait out the retention, and it can replace the
escrow. The first leaves a signed record. The second leaves none until :rule[design/backup-recovery#E4] is built.

:::

This page covers writes and the assumptions under them. Losing keys is [](/design/backup-recovery/#recovery-paths).

## Data Flow

```mermaid title="What crosses each trust boundary, and in what form"
flowchart LR
  subgraph device [Enrolled device]
    lib[(Plaintext library<br/>and catalog)]:::store
    keys[Master key, identity key,<br/>device keys, album keys]:::client
    core[capsule-core<br/>seal, sign, verify]:::client
    lib --> core
    keys --> core
  end
  subgraph op [Operator's host]
    proxy[Reverse proxy]:::server
    srv[Server]:::server
    pg[(PostgreSQL:<br/>signed manifests,<br/>key-free facts)]:::store
    blob[(Sealed blobs)]:::store
    proxy --> srv
    srv --> pg
    srv --> blob
  end
  other[Other devices<br/>of the account]:::client
  member[Other members]:::client
  web[Browser: share<br/>and guest drop]:::accent
  peer[Peer server]:::server
  os[OS, map and<br/>backup services]:::external

  core -- "TLS: ciphertext,<br/>signed records" --> proxy
  srv -- "ciphertext, receipts" --> other
  srv -- "ciphertext" --> member
  srv -- "code and ciphertext" --> web
  srv -- "pulled entries" --> peer
  device -. "LAN, mutual TLS" .- other
  lib -- "exports only" --> os
```

## Adversaries

Each cell says what the attacker achieves at best, with today's code. "Detected" means a client that has seen the
truth notices.

| Adversary                         | Read content                                                                                         | Forge or alter a write                                                                                                                                                                       | Destroy data                                                                          | Roll back or withhold                                | Learn metadata                                         |
| --------------------------------- | ---------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | ---------------------------------------------------- | ------------------------------------------------------ |
| Network attacker                  | No                                                                                                   | No                                                                                                                                                                                           | No                                                                                    | Can delay and drop                                   | Sizes, timing, endpoints                               |
| Hostile server                    | Not from native clients; from a browser, through the code it serves                                  | No                                                                                                                                                                                           | Its own copy; provable from receipts ([](/design/transfer/durability/#proof-of-loss)) | Yes, and detected, except by a device on first sight | Everything it stores in the clear, and access patterns |
| Hostile peer server               | What was shared with its members                                                                     | No                                                                                                                                                                                           | No                                                                                    | Its own feed, and detected                           | What the grant covers                                  |
| Stolen session token              | Escrow blobs, to attack offline                                                                      | No manifest; can replace the escrow ([#1444](https://github.com/Capsulsaurus/Capsule/issues/1444)) and enroll a second factor ([#1373](https://github.com/Capsulsaurus/Capsule/issues/1373)) | Cannot sign a delete                                                                  | No                                                   | What the session reads                                 |
| Album member, reader              | That album                                                                                           | Not as a writer; key deliveries are applied unchecked ([#1360](https://github.com/Capsulsaurus/Capsule/issues/1360))                                                                         | No                                                                                    | No                                                   | That album                                             |
| Compromised enrolled device       | Everything the account can                                                                           | Yes, signed and therefore attributable                                                                                                                                                       | Soft deletes, and purges once retention ends                                          | Can stop reporting                                   | Everything                                             |
| Delegation courier                | Everything: it is a device of the account                                                            | Not the origin's signed bytes                                                                                                                                                                | No: the origin releases only on custody it fetched itself                             | Can delay a hand-off                                 | Everything                                             |
| Guest with an upload link         | No                                                                                                   | Only drops, into the owner's inbox                                                                                                                                                           | Can fill the link's caps                                                              | No                                                   | That the link is live                                  |
| Supply-chain attacker             | As the process that links it                                                                         | As that process                                                                                                                                                                              | As that process                                                                       | As that process                                      | As that process                                        |
| Operating system and map services | What the user exports; the library root if the OS backs it up (:rule[design/threat-model/risks#R20]) | No                                                                                                                                                                                           | No                                                                                    | No                                                   | Viewed map regions                                     |

## Assumptions

Each defense holds only while these hold. A broken assumption is not a bug in a defense; it moves the line of what
Capsule can promise, so each one says what is lost.

:::rules[Assumptions]{complete}

A1. An enrolled device is the account. Every device holds the master key and the user identity key while unlocked, and
through them every album key the account holds. _If it fails:_ a compromised device reads everything and signs as the
account. Containment is [](/design/cryptography/keys/#master-key-compromise); ciphertext already taken stays readable.

A2. The server is untrusted for confidentiality and authorization, and trusted only to be available. Durability is
checked ([](/design/transfer/durability/#verify-before-destroy)). _If it fails:_ this is the design point. What a hostile
server still can do is in the table above.

A3. Server-served code is honest, on every browser surface. _If it fails:_ the server reads a share link's fragment, a
passphrase or a drop's plaintext. Share links and drops are server-blind only within this bound. Native clients opening
links themselves is [#1469](https://github.com/Capsulsaurus/Capsule/issues/1469).

A4. The server's clock is right, and is the only clock that decides anything
([](/design/filesystem/server/#server-clock)). _If it fails:_ a clock ahead purges trash before its retention ends, which
is irreparable. A clock behind keeps sessions, links and counters alive too long. Nothing checks the clock yet, at boot
or at runtime ([#1480](https://github.com/Capsulsaurus/Capsule/issues/1480)).

A5. A completed `fsync` is durable on the server's storage ([](/design/transfer/#assumptions)). _If it fails:_ receipts can
name bytes that never reached the disk. The deep verify and the scrub find it afterwards.

A6. The reverse proxy is configured as documented ([](/guides/self-hosting/#reverse-proxy)). _If it fails:_ naming no
trusted hop puts every client in one rate-limit bucket. Trusting a hop that does not append its own forwarding field
lets a caller choose its bucket. A proxy that compresses on its own reopens BREACH on the excluded routes.

A7. The shared implementation is correct. Where the server re-checks a value with the same code the client used, the
check is not independent: finalization recomputes a content address with the client's own hasher. _If it fails:_ the
fault passes every server check and every custody gate. [](/design/threat-model/risks/) names each such fault.

A8. Dependencies and build inputs are not hostile ([](/development/supply-chain/)). _If it fails:_ a hostile dependency
in a client is :rule[A1] on every install. In the server it is :rule[A2], and it controls the code browsers run (:rule[A3]).

A9. The OS and platform services see no plaintext unless the user exports it
([](/design/platform-integrations/#the-plaintext-boundary)). _If it fails:_ an OS cloud backup of the library root puts
the plaintext library in a provider's cloud, and a map renderer tells its tile provider what the user looks at.

A10. A secure element protects only the classical half of a device key. The ML-DSA half and the MLS leaf key are
software keys sealed under hardware-protected material. _If it fails:_ reading a device's sandbox lets an attacker sign
MLS operations as that device until it is removed, and is in any case :rule[A1].

A11. The operating system's random generator is unpredictable and does not repeat
([](/design/cryptography/primitives/#randomness)). _If it fails:_ a forked process or a restored VM snapshot can repeat a
nonce prefix, which breaks the seal of both files (:rule[design/threat-model/risks#R4]), and keys become guessable.

A12. The primitives hold, and so do their implementations. Several have never been independently audited, and the
hybrid combiners are composed in this repository ([](/design/cryptography/)). _If it fails:_ where a construction is
hybrid, both halves must break before it does. MLS leaf signatures are classical only.

A13. The recovery secret has at least 128 bits of entropy and only the owner has it. _If it fails:_ whoever reads the
escrow blob opens the account, and the server always can read the blob.

A14. A sign-in identity provider is honest, where one is configured. _If it fails:_ it can open a session as the user.
It gets no key, but it has everything the stolen-token row lists, and for an account with no identity anchor yet it
could pin its own ([#1441](https://github.com/Capsulsaurus/Capsule/issues/1441)).

A15. The channel that delivers the app is honest: the store, the package or the download. _If it fails:_ :rule[A8], on every
install that updates. A release's checksums and
provenance (:rule[development/supply-chain#N4]) let a careful downloader notice a swapped file. They do not help against
a dishonest build, and nobody is made to check them.

A16. Nobody compels or watches the person using the device. _If it fails:_ an unlocked device is :rule[A1].

:::

## Client Class Taxonomy

A class names a device's behavior and not its key material: every enrolled device of an account holds the same keys
(:rule[A1]).

| Class         | Holds                                                                                                                                           | Stopped by                                                                                                                                                                                                                                 |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Honest**    | Session and access token; the master key and User IK; its DSK and DEK; the AMKs of its albums; each epoch's write-tier key where it is a writer | Baseline                                                                                                                                                                                                                                   |
| **Faulty**    | Same real keys; buggy writes                                                                                                                    | Server structural checks ([](/design/threat-model/validation/#server-side-validation-invariants)), client `verify_asset` ([](/design/cryptography/write-authorization/)), quarantine. A bug the server shares is not stopped by the server |
| **Malicious** | Everything an honest device holds, and the ability to enroll more devices                                                                       | Nothing stops its reads. Its writes are never silent: signed records, soft deletes, per-album and per-event compartments. Recovery is [](/design/cryptography/keys/#master-key-compromise)                                                 |
| **Old**       | Real keys; `X-Capsule-Protocol` below the server window                                                                                         | Protocol handshake ([](/design/threat-model/validation/#protocol-and-capability-negotiation)): `426` before any state is written                                                                                                           |
| **New**       | Real keys; version, suite or schema above the receiver's max                                                                                    | Refuse-by-default on unknown enums, schemas and versions ([](/design/threat-model/schema-rules/))                                                                                                                                          |
| **Web guest** | Only an upload-link capability ([](/design/web-upload/)); no keys, no manifest                                                                  | Drops land only in the owner's inbox under per-link caps, quota and rate limits, and enter the library only by adoption ([](/design/web-upload/#drop-and-adoption-lifecycle))                                                              |

:::rules[Classes]{complete}

C1. No class is trusted to enforce its own correctness.

C2. Nothing a malicious key-holder does to the library is silent: every write to an asset is a signed provenance record, deletes are soft by
default, and history is append-only. Confidentiality and authentication cannot stop it, so this is the goal instead.

:::

## Trust Boundaries

| Boundary                        | What crosses it                                 | What the inside trusts                                                                           | Owner                                                           |
| ------------------------------- | ----------------------------------------------- | ------------------------------------------------------------------------------------------------ | --------------------------------------------------------------- |
| Client ↔ server                 | Ciphertext, signed records, key-free facts      | Nothing the server says about authorization; the server's clock for deadlines, sent as durations | [](/design/filesystem/server/#postgresql-what-the-server-knows) |
| Proxy ↔ server                  | Source address, content coding                  | Only the hops the deployment names                                                               | [](/guides/self-hosting/#reverse-proxy)                         |
| Server ↔ browser                | Code and ciphertext                             | The served code (:rule[A3])                                                                      | [](/design/clients/#web-client)                                 |
| App ↔ OS                        | Exports, opt-in indexes, backups, tile requests | Nothing: crossing is an export                                                                   | [](/design/platform-integrations/#the-plaintext-boundary)       |
| Device ↔ device of one account  | Sealed bundles, sync artifacts                  | The peer's directory entry; it holds the same keys (:rule[A1])                                   | [](/design/peering/#trust-model)                                |
| Server ↔ peer server            | Capabilities, pulled entries                    | Signatures and pinned keys, never peer order                                                     | [](/design/federation/)                                         |
| Implementation ↔ implementation | Hashes, ciphertext, encodings, derived keys     | Independent known-answer vectors, never a second copy of the same code (:rule[A7])               | [](/design/threat-model/risks/)                                 |
| Build ↔ dependencies            | Third-party code                                | Admission, pinning and advisory gates (:rule[A8])                                                | [](/development/supply-chain/)                                  |

## Not Defended

Stated so that nobody relies on them.

:::rules[Not defended]{complete}

N1. Reads by a compromised device, and every ciphertext it took before re-keying (:rule[A1]).

N2. A hostile server's browser code (:rule[A3]). The published hashes of the web client narrow it
(:rule[design/share-links#L2]): they catch a server that serves everyone the same altered code, and not one that singles
out a visitor.

N3. Traffic analysis: sizes, timing, and which addresses a client fetches.

N4. Availability against a hostile or failed server.

N5. Decoder exploits in v1. The sandboxed decoder is post-v1, so bytes of remote origin are decoded in process, guest
drops only by the core's codecs, most of them memory-safe Rust ([](/design/clients/#sandboxed-decoder)).

N6. What is on an unlocked device. The local library and its catalog are plaintext by design
([](/design/filesystem/client/)).

N7. A truncated history served to a device that has seen nothing of the account before.

:::

## Damage Containment Layers

:::rules[Shells]{complete}

L1. A bug or compromise on one side of a shell does not cross it.

:::

The shells, and no others:

| Shell                 | Boundary                                                                                                                                         | Owner                                                  |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------ |
| Per-version           | Album protocol pinning isolates a buggy version from the albums of another                                                                       | [](/design/versioning/#album-protocol-version-pinning) |
| Per-album             | MLS group, per-epoch AMK and write-tier key. Production albums are not on MLS yet ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)) | [](/design/cryptography/mls/)                          |
| Per-event             | Each lifecycle action is its own signed, chained record                                                                                          | [](/design/cryptography/provenance/)                   |
| Per-account           | Each account has its own master key, identity key and recovery secret                                                                            | [](/design/cryptography/keys/)                         |
| Per-peer (federation) | Capability tokens, error budgets, new-peer quarantine                                                                                            | [](/design/federation/)                                |
| Per-device (peering)  | Device directory enforced in the TLS handshake; identity only, since every device holds the account's keys                                       | [](/design/peering/#establishing-the-channel)          |
| Per-link (web upload) | Link caps and inbox isolation                                                                                                                    | [](/design/web-upload/#security-contract)              |

## Validation

Every defense is tested where it is owned; [](/design/threat-model/validation/) names the test of each check and
[](/design/threat-model/scenarios/) the one of each scenario. Nothing tests that this model is complete.

## Gaps

- MLS receivers do not verify the hybrid leaf binding: :rule[design/threat-model/risks#R22].
- Escrow and second-factor writes need no fresh proof ([#1444](https://github.com/Capsulsaurus/Capsule/issues/1444), [#1373](https://github.com/Capsulsaurus/Capsule/issues/1373)).
- No response body is capped after decoding ([#1461](https://github.com/Capsulsaurus/Capsule/issues/1461)).
- The server's clock is checked nowhere ([#1480](https://github.com/Capsulsaurus/Capsule/issues/1480)).
