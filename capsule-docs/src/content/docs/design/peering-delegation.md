---
title: Peering delegation
description: Handing sealed upload bundles to another of one's own devices, and why the original stays safe
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:75791caa446a9c18556058f80f565e49b3a8510133c7b474d55b844c5c66a6d0
  basis: sha256:d2126ed2da963bbbe414a92d3c46959fef12e056504cc8cf6948978f6bb1fe03
governs:
  - capsule-core/src/crypto/hand_off.rs
  - capsule-sdk/src/peering/contents.rs
  - capsule-sdk/src/peering/delegation.rs
  - capsule-sdk/src/peering/registration.rs
  - capsule-cli/src/peer.rs
  - capsule-server/src/routes/hand_off.rs
  - capsule-server/src/upload/hand_off.rs
  - capsule-server/src/upload/signer.rs
---

A phone holds originals and has a poor or metered link. A laptop on the same desk has a good one. The phone seals its upload bundles and hands them to the laptop, which uploads them later. The phone must be able to rely on none of it: it keeps its originals until it has checked the server's custody itself.

## Threat

The courier may be slow, stolen, revoked or compromised. It may lose a bundle, withhold it, alter it or lie about it. The bundle may also travel by stick or shared folder, through hands that hold no key.

Delegation gives a courier nothing it did not have. It is a device of the same account and already holds the account's keys, so it can read every album the account can. That is a property of the account and not something delegation confines, and the remedy for a compromised one is revocation.

If two devices upload the same bundle, deduplication resolves it. A courier that is slow, or that wakes up after the origin took over, therefore costs bandwidth and never correctness. That is why the server's record of a hand-off coordinates and does not guard.

## Design

```mermaid title="Released only on the origin's own check"
flowchart TB
    origin["Origin<br/>seal and sign"]:::client -->|bundle: LAN, USB, file| courier["Courier<br/>verify, persist, upload"]:::client
    origin -->|register| server["Server"]:::server
    courier -->|start, then upload| server
    server -->|custody receipt| check["Origin verifies receipt<br/>against its own hashes"]:::accent
    server -->|custody receipt| drop["Courier drops its copy"]:::client
```

:::rules[The path]{complete}

P1. The origin builds the bundle exactly as it would upload it, and records the content hashes it computed itself. It seals only for another unrevoked device of its directory.

P2. The courier never decrypts, signs, encrypts or derives anything on this path. It uploads the origin's bytes verbatim under its own sessions, and the server admits the manifest on the signer's key whoever uploads it. A bundle is all or nothing per asset.

P3. The courier verifies the whole bundle and persists it durably before it acknowledges. An acknowledgement is never custody, and the origin keeps the original pinned.

P4. Over the peer channel, a device serves only bundles it sealed itself, and an acknowledgement counts only from the device the bundle was sealed for. Integrity never rests on the carrier.

P5. The origin releases an original only through verify-before-destroy ([](/design/transfer/durability/#verify-before-destroy)), over custody it fetched with its own session, for hashes it computed itself, with a read-back of its own copy. A receipt the courier relays is never consulted.

P6. The courier deletes its copy only once its own session has fetched custody of every member, whoever uploaded them. A courier's copy is never visible as a library asset.

P7. The origin takes the upload back when the server has closed the hand-off, or no longer knows it. While the server does not answer, it goes by its own deadline: the last one the server gave it, measured on a monotonic clock. It also takes the upload back when the courier is revoked, or when the clock that deadline was set on is gone. An asset in the trash is not uploaded only so that its delete can follow.

P8. A delete the origin makes after the hand-off is held, with every record since, until the create's custody exists, and then sent in chain order. The server never sees a delete for an asset it has not indexed. The hold survives a purge on the origin. An asset with a record that cannot be read at that moment is named and not released in that run, and the others go on. A record that was released and cannot be read is kept for the next run.

P9. The courier follows its own battery, metering and scheduling policy.

P10. A courier that does not speak the bundle's protocol version refuses it.

:::

## The Bundle File

A bundle is one file, so it can travel by anything that carries files.

::source{file="capsule-sdk/src/peering/delegation.rs" symbol="HandOffHeader"}

:::rules[The file]{complete}

B1. The layout is the magic `CAPSHOF1`, the format, a bounded header length, the JSON header and the members in header order. The container is not signed. Its integrity comes from the members' addresses and from the origin-signed manifest inside it.

B2. Before acknowledging, a receiver hashes every member against its declared address, checks every derivative against a signed derivative manifest, and verifies the manifest's signature under the origin's key in the pinned directory. Nothing is decrypted.

B3. A bundle that fails verification never becomes a held copy, and a held copy replaces its file whole.

B4. The header and every member's request carry the hand-off id, and the file's own address is the one registered. A quick check reads only the header and the lengths. A member is sealed, sent, hashed, stored and uploaded a window at a time, and none is held whole in memory, except a signed manifest, which is refused above 4 MiB. A file of format 1 has no id. It is still taken, and is uploaded without naming one.

B5. Every member begins with its blob header, which the full check compares with the manifest.

:::

## Hand-off Registration

The server cannot tell which device of an account sent a request. A hand-off's parties are therefore proven by device signatures against the published directory, as a manifest's signer is. Registration is coordination and not access control. It tells an honest courier to stop and an origin that it may take over. Any device of the account may always upload the same signed bytes without naming a hand-off, and that changes nothing.

```mermaid title="A hand-off on the server"
stateDiagram-v2
    [*] --> registered: origin signs
    registered --> started: courier signs, before the deadline
    registered --> forfeited: deadline passed
    registered --> withdrawn: origin
    started --> withdrawn: origin
    started --> completed: every member held
    started --> forfeited: no progress for the liveness window
    started --> forfeited: courier revoked or account ended
```

:::rules[Registration]{complete}

H1. Before it releases a bundle, the origin registers it, signed by its device key: the hand-off id, the asset, the bundle's address, every member's hash, both devices, and a start and a liveness window as durations. The server checks the signature and that both devices are live, and sets the deadline on its own clock. An origin that cannot register does not release the bundle. An account has at most 50,000 records.

H2. Before its first create, the courier sends a start signed by its own device key that names the id and the address it computed. The server admits it only from the registered and live courier, with the right address and before the deadline.

H3. Every create of the courier names the hand-off. It is admitted only while the hand-off is started, or completed, and only for the registered asset. Recorded ranges and finalizations are progress. No progress for the liveness window forfeits it, and so does a courier that is revoked, or whose account has ended, when the record is next read.

H4. A closed hand-off refuses every create that names it. A session opened before stays, because its bytes are the ones the origin signed for. The courier stops, and keeps its copy until custody of every member exists.

H5. The origin reads the state with its own session. When it takes an upload back, or hands the asset off again, it withdraws the hand-off the server still has open. A withdrawal is taken from the origin in any open state. Once the account has ended the server takes no registration, start or withdrawal, since none of its devices signs anything new (:rule[design/cryptography/keys#C3]).

H6. Windows are judged only on the server's clock, when the record is next read, and travel only as durations. A record is kept 30 days past its final state.

:::

## Held copies that can never be uploaded

A revoked origin is often a lost phone, and then the courier's copy may be the last one. So a copy the server has not taken is never deleted by the program.

:::rules[Quarantine]{complete}

Q1. A hand-off that can never succeed is quarantined: the bytes are kept, it is not retried, it is reported once with a stable reason, and only the user deletes it.

Q2. It can never succeed when the origin is revoked or gone from the directory, when the held bytes no longer verify, or on a refusal in the closed set below, because the courier cannot change a request the origin signed.

Q3. Any other failure, such as the network, an outage, quota, a rate limit or this device's own directory state, keeps the copy for the next run.

:::

::source{file="capsule-sdk/src/peering/delegation.rs" symbol="PERMANENT_UPLOAD_REFUSALS"}

## Threat Analysis

| Threat                                             | What stops it                                                                                    | What remains                                                      |
| -------------------------------------------------- | ------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------- |
| Courier withholds or loses the bundle              | The server's deadline and liveness window; no release without custody the origin fetched         | Delay                                                             |
| Courier alters a member or the container           | Member hashes, the manifest signature, the origin's own hashes                                   | Nothing                                                           |
| Courier reads the assets                           | Nothing in delegation                                                                            | The account's keys; remedy is revocation                          |
| Bundle delivered to another device                 | It names its courier, and others refuse it                                                       | A stranger holds ciphertext                                       |
| Bundle delivered again                             | Held under its address, once                                                                     | Nothing                                                           |
| Uploaded after the origin uploaded it              | Deduplication by address, no second charge                                                       | Nothing                                                           |
| Uploaded after the asset was deleted               | The origin holds the delete until the create is indexed; a create behind a later head is refused | Nothing                                                           |
| Started after it was forfeited                     | The server refuses the start and every create that names the hand-off                            | Nothing                                                           |
| Registered, started or withdrawn by another device | The statement is signed by the device it names, and checked against the published directory      | Nothing                                                           |
| Uploaded without naming the hand-off               | Nothing: any device of the account may upload the same signed bytes                              | Wasted upload, resolved by deduplication                          |
| Courier revoked                                    | Refused at its next request on the channel, and the origin takes the upload back                 | Members already finalized are the origin's signed bytes and stand |
| Origin revoked                                     | The server refuses a revoked signer                                                              | The courier quarantines what may be the last copy                 |
| Account ended                                      | The server refuses every statement and create, and a started hand-off is forfeited               | Members already finalized stand; the rest is exported by hand     |

An edit the origin makes after the hand-off is a new manifest it uploads itself, and the delegated create stays valid.

## Failure handling

Until custody is confirmed, the origin shows the asset as handed to the courier and awaiting the server, with how many members the server holds, and as re-queued once it is taken back. `capsule push` leaves an open hand-off to its courier by the deadline `capsule peer status` last learned, and does not ask the server itself. A withdrawal that does not arrive is logged; the hand-off then lapses. A copy that cannot be quarantined is reported and kept.

## Validation

`delegation/tests.rs::a_delegate_that_alters_a_byte_of_any_member_is_refused`, `delegation/tests.rs::a_hand_off_missing_a_member_is_refused_whole`, `delegation/tests.rs::the_delegate_acknowledges_only_what_it_persisted`, `delegation/tests.rs::the_origin_releases_only_on_its_own_custody_check_of_its_own_hashes`, `delegation/tests.rs::a_deadline_set_before_a_reboot_is_not_trusted_after_it`, `delegation/tests.rs::a_delete_after_hand_off_is_held_until_the_creates_custody`, `delegation/tests.rs::an_acknowledgement_counts_only_for_the_verified_peer_and_an_offered_hand_off`, `delegation/tests.rs::a_held_hand_off_whose_origin_was_revoked_after_acceptance_is_quarantined_not_deleted` and `delegation/tests.rs::only_a_refusal_no_retry_can_change_is_permanent`. The command line has `peer/tests.rs::a_delete_purged_before_custody_is_held_from_the_tombstone`, `peer/tests.rs::a_delete_that_does_not_read_holds_up_no_other_and_is_not_released`, `peer/tests.rs::a_released_stretch_that_does_not_read_now_is_kept_and_sent_later` and `peer/tests.rs::the_quarantine_survives_a_reopen_and_only_discard_deletes_it`. `capsule-e2e/tests/case_15_upload_delegation.rs` runs two devices and a server, a courier that dies and wakes up too late included.

`capsule-server/tests/hand_off.rs` drives the record on the real server: a late start, a stall, a revoked courier, a withdrawal before and during the upload, and a wrong signer. An ended account is `capsule-server/tests/hand_off.rs::an_ended_account_hands_nothing_off`. `hand_off/conformance.rs` holds both stores to one behaviour, and `hand_off/tests.rs` the statements. `contents/tests.rs::a_file_reads_as_the_same_bytes_in_memory_do` covers the reads by window; that no step loads a member is a property of the types and has no test.

## Gaps

None known.
