---
title: Peering
description: A direct, verified channel between one user's own devices, and syncing over it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:93834ccc9d77d738826543a4c9df95bd63d79d255690e6e020f92d75c28cb591
  basis: sha256:02817947a2eec01e97b73b09e3e9470f150b236e3fc27154bc651dae61bf85a6
governs:
  - capsule-sdk/src/peering.rs
  - capsule-sdk/src/peering/channel.rs
  - capsule-sdk/src/peering/channel/**
  - capsule-sdk/src/peering/delta.rs
  - capsule-sdk/src/peering/discovery.rs
  - capsule-sdk/src/peering/session.rs
  - capsule-sdk/src/peering/transfer.rs
  - capsule-sdk/src/peering/discovery/mdns.rs
  - capsule-cli/src/peer/sync.rs
  - capsule-cli/src/peer/discover.rs
  - capsule-cli/src/peering_state.rs
---

A phone and a laptop of one user sit on the same network, and everything the phone imports goes up a slow line and down again. Peering lets the two talk directly. It has two uses: **sync**, where each ends up with what the other had, and **delegation**, where one device uploads sealed bundles for another ([](/design/peering-delegation/)). Sharing between servers is [](/design/federation/).

## Threat

The network is not trusted. A hotel or campus puts strangers on the same private range, who can see traffic, attempt handshakes and sit in the middle. The other device may be compromised or revoked, or may present an old directory that still lists it.

Peering is an accelerator and never a replacement for the server. A copy on another device is never custody: only a server's receipt releases a local original (invariant 7 of [](/design/versioning/#system-invariants)). Two limits apply today:

- **Dialing names this device.** The dialer speaks first, with its device id and a proof, so whoever advertises could collect both from a device that dials every answer. No build does: the user picks the address (:rule[D4]).
- Anyone on the network can spend the handshake budget of their own address, and learns from an advertisement that some Capsule device is listening. They do not learn whose.

## Trust Model

Both devices hold keys listed in the same signed device directory ([](/design/cryptography/devices/#device-directory)). Knowing who a peer is does not make its content trusted.

:::rules[Trust]{complete}

T1. Everything received is verified again: content hash, STREAM tags and `verify_asset`. A peer can withhold or delay what it carries and can never alter it.

T2. Each device persists the highest directory version it has verified and refuses a lower one, so a stale directory cannot readmit a revoked device. A store that cannot be read, or that has lost its floor while other peer state remains, is refused and never read as zero.

T3. Revocation is checked on every request against the directory pinned at that moment. A device removed during a session is cut off at its next request, and what it delivered after its revocation took effect is quarantined. An unknown or unreadable revocation time quarantines everything.

T4. A manifest behind the local chain head is quarantined, and a schema, suite or protocol version above the receiver's maximum is refused at decode.

:::

## Discovery

:::rules[Finding a peer]{complete}

D1. A device dials and admits only loopback, RFC 1918 and IPv4 link-local addresses, and IPv6 unique-local and link-local ones. The carrier-grade range `100.64.0.0/10` and every public address are refused. This filters what is reachable and is no trust boundary.

D2. An advertisement never names a user or device. It is an opaque instance name, derived one way from a secret, the boot and the day, so it changes at every boot and at least every 24 hours. Same-user is established only inside the channel.

D3. Handshakes are limited per full source address, in a table of bounded size. A new source that finds the table full evicts the least recently active one and is never refused. A prefix would be the wrong key, because every IPv6 host on a link shares one. A host with more addresses than the table holds can reset budgets, but it gets a fresh budget with every address anyway.

D4. The command line advertises over mDNS while it listens, unless told not to or bound to its own machine alone, and says goodbye when it stops. The advertisement holds the opaque name, a host of the same name, the port and this device's local addresses on that link: no TXT record and never the machine's name. `capsule peer discover` lists who answers and dials nobody. It drops a name that is not of the opaque shape, since it would print a stranger's text, and an address :rule[D1] refuses. Failing to advertise is said and stops nothing.

D5 (planned #1814). The apps advertise and browse by themselves. A device stops on a network the platform reports as public or captive, and the user can turn it off per network. No answer means a silent return to ordinary sync.

:::

## Establishing the Channel

TLS 1.3 authenticates both sides, with no certificate authority. It can prove only the classical half of a device key, because TLS has no certificate path for ML-DSA. The hybrid proof therefore runs inside the session. Each side signs a value that only this TLS session can produce, with its hybrid device key. A party in the middle that ends TLS on both sides gets two different values and can sign neither as the victim.

```mermaid title="Handshake"
sequenceDiagram
    participant D as Dialer
    participant L as Listener
    D->>L: TLS 1.3, both present a self-signed leaf
    Note over D,L: both derive the exporter value
    D->>L: hello: device, versions, directory version, hybrid proof
    L->>L: version window, directory, not stale, not self, enrolled, proof
    L->>D: hello with its own proof
    D->>D: the same checks
    Note over D,L: first payload byte only now
```

:::rules[The channel]{complete}

C1. Every payload byte travels inside the verified TLS session. A failed check returns no channel at all.

C2. The hybrid proof covers the TLS exporter and the sender's role, so a hello reflected at its sender never verifies. A hello that names the receiving device is refused.

C3. Every decision uses the identity the handshake verified and never an id that a frame claims.

C4. Each length is checked against its ceiling before a byte is allocated or read. The handshake, every read and every write are bounded in time, and a ranged pull must sustain a minimum rate.

C5. The secret that seals a sync artifact is 256 bits from the TLS exporter under its own label. It is fresh per session, never stored and never a passphrase.

:::

## Wire Format

The channel is the one Capsule surface that is not an HTTP API, so nothing generates its contract. This section and the types it embeds are the contract. Every constant is protocol surface.

::source{file="capsule-sdk/src/peering/channel.rs" symbol="PeerHello"}

::source{file="capsule-sdk/src/peering/channel.rs" symbol="Message"}

:::rules[Bytes on the wire]{complete}

W1. One TCP connection carries one TLS 1.3 session with mandatory client authentication. Each side presents a fresh self-signed leaf. Chains are not validated, handshake signatures are. The client sends the SNI `capsule-peer.local`, which nothing checks, and no ALPN is offered.

W2. Both exporters are RFC 5705 exporters of 32 bytes with a context of 32 zero bytes. The value a hello proves has the label `EXPORTER-capsule-peering-hybrid-v1`, and the secret that seals an artifact `EXPORTER-capsule-peering-artifact-v1`.

W3. Each side sends one hello: a big-endian 32-bit length and that many bytes of JSON, at most 64 KiB. The dialer writes first. The proof signs `capsule/peering-hello/v1`, a zero byte, the sender's role as `dialer` or `listener`, a zero byte and the exporter. The whole handshake is bounded at 15 seconds.

W4. Every later frame is a one-byte tag, a big-endian 32-bit length and a payload: tag 1 for a JSON control message of at most 64 KiB, tag 2 for at most 1 MiB of raw bytes. A wrong tag or an oversized length ends the channel. Byte strings in JSON are arrays of integers.

W5. The exchange is strict request and response. The pulling side opens with its offer, in at most 256 pages. The serving side answers with at most 256 artifacts of at most 4 GiB each, and then answers ranges of at most 16 MiB for exactly those.

W6. An offer page is a 12-byte header, the cursor as 64 bits and the count as 32, big-endian, and then 32-byte address slots, at most 4,096, zero-padded to a power of two of at least 64.

W7. A read or write after the handshake is bounded at 30 seconds. A listing is awaited 10 minutes longer, because it may have to be cut and sealed first. A ranged answer must arrive within the bound plus its length at 64 KiB/s. While an offered hand-off is unacknowledged, the serving side waits the bound plus the largest hand-off's length at 1 MiB/s.

W8. For every version a build speaks, byte-exact fixtures of each hello, message, offer page and data frame, made from fixed keys and a fixed exporter, decode and encode to the same bytes, and a change that alters one without a new version fails the build. They are in `capsule-sdk/src/peering/channel/golden`, one file for each version, and another implementation can be checked against them.

W9. A refusal has a stable name. A receiver treats one it does not know as a refusal it cannot act on.

:::

## Versioning

:::rules[Versions]{complete}

V1. Each hello carries a window, and the pair speaks the highest common version. Only disjoint windows end the connection, with an error that names the device to update. Peering versions are dates and are compared only with each other.

V2. The offer is an additive version. A pair that predates it exchanges none, and the sender offers everything, which the receiver's ingest makes a no-op for what it holds.

:::

Artifact formats are versioned by [](/design/backup-recovery/#backup-artifact).

## Sync

Sync adds no engine and no format. It moves a backup artifact ([](/design/backup-recovery/#backup-artifact)) cut to what the receiver lacks and ingests it through the restore path.

1. The receiver opens with its offer: the head record hash of every asset it holds, and its cursor. The offer is padded, so record sizes reveal only a coarse bucket.
2. The sender cuts the artifact to the rest, within the receiver's synchronization scope, seals it and lists it. It writes the artifact to a file in the library's staging directory, a chunk at a time, serves it from there, and removes it when the session ends, so a large original is never whole in memory.
3. The receiver pulls it in ranges and checks it against its address. A severed transfer resumes on the next channel. A session dials again at most three times, spaced as bulk transfer is ([](/design/networking-adverse/#retry-policy-classes)), so two devices cut off by one fault do not return in step.
4. The receiver ingests it, and later reconciles with the server, which deduplicates ([](/design/transfer/upload/)).

:::rules[Ingest]{complete}

S1. An asset applies whole or not at all: its manifest, its metadata and every blob its scope requires. An asset at the same head is never sent. An older copy is quarantined.

S2. A purged asset is never resurrected. A device keeps a tombstone for every asset it has purged and refuses anything it has one for. A device that cannot read its tombstones refuses before it opens a session.

S3. An asset in trash is not a tombstone, because it can be restored. Its delete is the local head, so an older copy from a peer is stale.

S4. A tombstone learned from the server rests on one of two things. The delete's signed window closed, or the feed's entry carries the purge flag ([](/design/sync/)). A delete entry with neither the record nor the flag proves nothing and records nothing.

S5. A closed window is judged only once a sync has drained the feed to its head, so a later restore is applied first, and by the server's clock as the drain saw it and never the device's own. A delete the server has not indexed has no window running and is never purged on expiry.

S6. An asset no device has uploaded is uploaded by whichever holds it first, unless it is in the trash. A device that learns of a delete over peering uploads no create only so that the delete can follow.

:::

## Delegation

How a device hands its sealed bundles to another for upload is on [](/design/peering-delegation/).

## Failure handling

A vanished peer equals no peer. A ranged transfer resumes, and the order of transfers cannot change state. Local deadlines use monotonic time, so clock skew between devices changes nothing.

## Validation

Channel: `peering/tests.rs::mtls_handshake_rejects_a_revoked_device`, `peering/tests.rs::mtls_handshake_rejects_a_foreign_ik`, `peering/tests.rs::a_reflected_own_hello_is_refused`, `peering/tests.rs::rolled_back_directory_cannot_readmit_a_revoked_device`, `peering/tests.rs::peer_revoked_mid_session_is_cut_off_and_its_later_deliveries_quarantined`, `peering/tests.rs::handshake_limiter_many_addresses_in_one_prefix_cannot_lock_out` and `peering/tests.rs::only_local_network_addresses_are_lan`. Discovery: `peering/tests.rs::mdns_advert_rotates_at_least_every_24h_and_never_collides_across_boots`, over a mock, and over real multicast on one machine `capsule-sdk/src/peering/discovery/mdns/tests.rs::one_device_finds_another_and_forgets_it_when_it_leaves`. What is said and accepted: `a_record_says_the_opaque_name_and_nothing_of_the_machine` and `an_answer_is_a_peer_only_with_an_opaque_name_and_a_local_address` in the same file. Sync: `peering/tests.rs::tombstoned_asset_is_not_resurrected`, `peering/tests.rs::partial_asset_is_not_applied`, `peering/tests.rs::stale_revival_is_quarantined_not_overwritten`, `peering/tests.rs::ranged_transfer_resumes_across_a_lan_drop_with_zero_duplicate_bytes` and `sync/tests.rs::an_unreadable_tombstone_store_refuses_the_pull`. The floor: `peering_state/tests.rs::peer_state_that_outlives_its_floor_is_refused_not_started_at_zero`. `peering/tests.rs::e2e_lan_sync_then_server_reconciliation` runs two devices and a server.

The wire format: `peering/channel/tests.rs::the_wire_format_matches_its_fixtures` and `peering/channel/tests.rs::every_fixture_decodes_and_encodes_to_the_same_bytes`.

What a session holds: `peering/tests.rs::a_large_original_is_sent_without_being_held_whole` sends an original larger than the largest range, and `capsule-cli/src/peer/sync/tests.rs::a_pull_leaves_no_staged_artifact` finds neither side's file afterwards.

Nothing tests an advertisement between two machines.

## Gaps

:rule[D5] ([#1814](https://github.com/Capsulsaurus/Capsule/issues/1814)).
