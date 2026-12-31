---
title: Versioning
description: Update and versioning policy for servers and apps, and the invariants that stop any client and any server from corrupting each other's data
audit: none
governs:
  - capsule-core/src/crypto/primitives.rs
  - capsule-core/src/crypto/upgrade.rs
  - capsule-core/src/crypto/authority/openmls_authority/upgrade.rs
  - capsule-core/src/validation/protocol.rs
  - capsule-server/src/negotiation.rs
  - capsule-server/src/upload/policy.rs
  - capsule-server/src/album/**
  - capsule-sdk/src/net/negotiation.rs
  - capsule-sdk/src/upgrade.rs
  - capsule-library/src/db/**
  - capsule-library/src/library/open.rs
  - capsule-library/tests/golden_library.rs
  - capsule-cli/src/db/**
---

Any server may meet any client: an app months older than its server, a server older than a freshly updated app, a federated peer on code Capsule never shipped. Both sides hold data the other cannot recreate: the client its keys and unsynced edits, the server the only copy of uploaded ciphertext. This page fixes the rules that keep every pairing safe: **reads stay compatible forever, writes fail closed, and nothing is ever dropped to resolve a mismatch.**

## Risk

The dangerous mismatch is not the one that fails. It is the one that half succeeds: an old client reads a newer record, drops the field it does not know, signs what is left and uploads it. Every signature verifies and a user's data is gone. The other direction is as bad: a migration that resets what it cannot read. So the rules below prefer a refused write to a clever one, everywhere.

## System Invariants

Every client and server implementation, of any version, MUST uphold these. Together they make the worst outcome of any version mismatch a refused write, never lost or corrupted data. [](/design/threat-model/risks/) lists the ways an implementation can still lose or corrupt data while every check passes, and the test that guards each.

1. **Bytes are immutable and content-addressed.** A blob is named by the hash of its bytes and never changes, so its identity does not depend on any protocol version ([](/design/transfer/#invariants)).
2. **Every signed record leads with its version, and unknown fields survive.** A record's schema version is decoded before anything else. Fields a reader does not know are kept verbatim at every depth, re-emitted canonically and covered by the signature, so stripping one fails verification ([](/design/threat-model/schema-rules/#schema-evolution-and-field-grammar)).
3. **Never write what you do not understand.** A component that meets a record version, enum value, `crypto_suite_id` or `sidecar_schema` above what it implements MUST NOT apply, modify, re-sign or re-encode it. A client keeps its bytes verbatim; a server refuses the write. Reads of any version it does understand stay supported forever.
4. **The server never rewrites client-signed data.** It stores and serves signed manifests and sealed blobs byte for byte. Data leaves the server only through a signed lifecycle action followed by garbage collection after a grace window.
5. **A client never discards data to resolve a mismatch.** An entry it cannot apply is quarantined, a write it cannot send is queued, and a catalog newer than the binary is refused and left untouched. Each resumes after the user updates.
6. **Concurrent edits converge deterministically.** Metadata merges by CRDT ([](/design/metadata/)); album membership is ordered by MLS commit order, and a move is two records of two assets, each in its own chain. No merge depends on wall-clock agreement between devices or on which side is newer.
7. **Local originals are released only on server custody**: every condition of [](/design/transfer/durability/#verify-before-destroy). A copy on another device, including a delegate ([](/design/peering/#delegation)), is never custody. An import that relocates releases nothing: it renames the original into the library, where this invariant then holds for it (:rule[design/import/pipeline#M1]).
8. **One protocol version per binary.** A client sends the same `protocol_version` on every request it makes, and that value comes from one constant ([](#protocol-version-source)).
9. **Evolution is additive.** New fields are optional and absent from the wire until set; new behaviour is a new `protocol_version`. A change no window can span goes through the album upgrade ceremony ([](#album-upgrade-ceremony)), never an in-place rewrite.

## Version Identifiers

Three values decide whether two builds may write to each other: the protocol date (`protocol_version`), the crypto suite (`crypto_suite_id`) and the sidecar schema (`sidecar_schema`). Every other version in the system, with its value, its bump rule and what a reader does with a newer one, is in [](/design/foundations/version-registry/).

### Protocol Version Source

The protocol date is a promise about semantics. Two copies of it in one binary are two promises, and the second one drifts on the next bump.

:::rules[One source for the protocol date]{complete}

P1. The protocol date a build speaks is one constant in the core. Every client, and every test that means "this build's protocol", reads it from there.

P2. The core exports it over UniFFI and wasm, so Swift, Kotlin and the web client read the value. No client source holds a protocol-date literal. Fixtures that pin a historical date are the one exception, the mock world of the Apple app among them.

P3. No API of the SDK takes the protocol date as an argument. The transport sets `X-Capsule-Protocol` from the constant on every request, so no binary can send two dates (invariant 8).

P4. CI fails on a protocol-date literal in client source outside fixtures. The SDK's tests and the web client's assert that the header they send equals the constant. The apps send every request through the SDK, so its tests cover theirs.

:::

::source{file="capsule-core/src/crypto/primitives.rs" symbol="PROTOCOL_VERSION"}

## Update Policy

A server accepts a closed window `[Min, Max]` of protocol dates and says so on every response. The window is compared with the date a request, a manifest or a pulled entry declares, and never with a clock. The shipped `Max` is therefore not an expiry date: the day it names passes without effect. What it does mean is that a client built to a later protocol date is refused writes until the operator, or a server release, raises `Max`.

::source{file="capsule-server/src/upload/policy.rs" symbol="DEFAULT_PROTOCOL_MAX"}

::source{file="capsule-core/src/validation/protocol.rs" symbol="protocol_gate"}

:::rules[Servers and apps]{complete}

U1. Servers update first. The window includes every version spoken by an app release inside its support period, so a staggered rollout strands nobody. A version leaves only through the [](/design/threat-model/schema-rules/#min-supported-client-deprecation-policy): writes from it are then refused with `426` and reads keep working.

U2. A native app works against any server whose window contains its version, and keeps an unknown response field rather than failing on it. It refuses to write, and tells the user to update, when the server answers `426` or advertises a minimum client build above its own. The web client is the exception: its own server serves it, and it assumes that server's version ([](/design/clients/#web-client)).

U3. Server upgrades are forward-only. Migrations run before `serve`, which refuses an unmigrated schema, and are preceded by a backup. A failed migration means restoring the backup, never rolling back and continuing.

U4. Compatibility is checked on every request. The server gates each one against its window and answers with the window. The client remembers it per origin and refuses a write it already knows will be refused, with the same typed error. Neither side degrades softly.

:::

## Client Catalog Migration

The client catalog is the library as the user sees it, so it carries the same duty as the server's schema.

:::rules[Catalogs]{complete}

C1. The catalog has a forward-only, stepwise migrator keyed on SQLite's `user_version`: one step per version, no downgrade.

C2. Rebuilding from sidecars repairs an index known to be wrong ([](/design/filesystem/maintenance/#repair)). It is not a migration, because it returns only what the sidecars carry. Thumbnails and previews are dropped and made again instead of migrated.

C3. A catalog stamped above the binary's version is refused with an error naming both versions, and left byte for byte untouched (invariant 5). An older binary writing to it would fill columns it does not know are authoritative.

C4. The CLI's own database (the sync store, and peering's directory floor and tombstones) follows :rule[C1] and :rule[C3] with its own version. A copy an earlier build wrote is adopted in place in one transaction, and one that lists an unknown migration is refused untouched, so peering state is never discarded.

C5. A step may drop derived state that inference or generation refills, such as the vector index (:rule[design/ai#V1]), and nothing a sidecar or the user wrote.

:::

## Client Library Format

A library on a disk may be the only copy of what it holds, and no server can repair it. So its formats are pinned before the first real photo goes in: what the local alpha writes, every later build opens or migrates. Working without a server does not make this smaller, because a local library signs and seals its records like any other.

These are the pinned formats, and the list is closed. Their versions are declared in the code and listed in [](/design/foundations/version-registry/).

| Format           | What it covers                                                                                       | Described in                                                              | Version                                                                                                                                                                                                                                                                                                                                                                                                                              |
| ---------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Directory layout | Every path under `media/`, `derivatives/`, `index/` and `.library/`                                  | [](/design/filesystem/client/#desktop-library-layout)                     | :source[CURRENT_LIBRARY_VERSION]{file="capsule-core/src/sidecar/library_version.rs"}, in `.library/version.cbor`                                                                                                                                                                                                                                                                                                                     |
| Sidecar          | Every key of the signed record of a photo, with its file dates and the photo it is attached to       | [](/design/metadata/#sidecar-schema-v1) and [](/reference/metadata/)      | :source[SIDECAR_SCHEMA_V1]{file="capsule-core/src/sidecar/sidecar_v1.rs"}                                                                                                                                                                                                                                                                                                                                                            |
| Signed history   | The provenance chain and the manifests in it, and the album and stack documents                      | [](/design/cryptography/provenance/) and [](/design/organization/#labels) | :source[PROVENANCE_RECORD_VERSION]{file="capsule-core/src/crypto/provenance/record.rs"}, :source[ASSET_MANIFEST_VERSION]{file="capsule-core/src/crypto/provenance/manifest.rs"}, :source[DERIVATIVE_MANIFEST_VERSION]{file="capsule-core/src/crypto/provenance/manifest.rs"}, :source[ALBUM_DOC_SCHEMA_V1]{file="capsule-core/src/sidecar/album_doc.rs"}, :source[STACK_DOC_SCHEMA_V1]{file="capsule-core/src/sidecar/stack_doc.rs"} |
| Sealed bytes     | The metadata blobs, and every primitive that signs, seals or derives                                 | [](/design/cryptography/primitives/)                                      | :source[CRYPTO_SUITE_ID]{file="capsule-core/src/crypto/primitives.rs"}, :source[BLOB_FORMAT_VERSION]{file="capsule-core/src/crypto/encryption/header.rs"}                                                                                                                                                                                                                                                                            |
| Key files        | The account file, the album keystore with the MLS group of each album, and the hardware key's record | [](/design/cryptography/keys/#key-chain)                                  | :source[SEALED_SECRET_VERSION]{file="capsule-core/src/crypto/keys/sealed_secret.rs"}, :source[ALBUM_STORE_VERSION]{file="capsule-core/src/crypto/keys/albumstore.rs"}, :source[GROUP_STATE_VERSION]{file="capsule-core/src/crypto/authority/openmls_authority/mod.rs"}, :source[DEVICE_SIGNER_VERSION]{file="capsule-library/src/account.rs"}                                                                                        |
| Catalog          | `index/library.sqlite`                                                                               | [](#client-catalog-migration)                                             | :source[SCHEMA_VERSION]{file="capsule-library/src/db/schema.rs"}                                                                                                                                                                                                                                                                                                                                                                     |
| Import record    | The lines of `.library/imports/`                                                                     | [](/design/import/pipeline/#import-record)                                | :source[FORMAT]{file="capsule-library/src/import/record.rs"}, and :source[RELOCATING_FORMAT]{file="capsule-library/src/import/record.rs"} for a run that relocates                                                                                                                                                                                                                                                                   |

The rules hold for the other files of `.library/` as well. The registry lists the version of each that has one.

A golden library is a whole library, committed as an earlier build wrote it, with throwaway keys and generated photos. Its tests open it, edit it, rebuild its index and verify every signature and key in it.

::source{file="capsule-library/tests/golden_library.rs" symbol="Contents"}

:::rules[The pinned library]{complete}

L1. The pin starts with library version 4, whose formats, listed above, the owner approved on 2026-12-30. The steps from there to real photos are in [#1919](https://github.com/Capsulsaurus/Capsule/issues/1919). Versions 1 to 3 were those of test builds and are not pinned: they are refused (:rule[L3]), and nothing converts them. A change of the layout raises the library version, so that no build misreads or cleans up a library in another layout.

L2. A change after which a library in a pinned format would be refused, or read with anything missing, ships in the same pull request with a migration from every pinned format. A new optional key needs none, because an older file only lacks it.

L3. A library opens at the version of the build, and at each older one that is pinned. Version 4 is the only one that is, so there is no migrator yet: the change that raises the version to 5 brings the one from 4 with it. A library of any other version is refused before anything in it is written, moved or cleaned up, by an open, an import and a repair, and the message says whether to update Capsule or to export the photos with the Capsule that wrote it and import them into a new library. That Capsule still opens it, and it may hold the only copy of its photos on this disk, so it is not to be deleted before the export is checked.

L4. A migration loses nothing, and one that is cut short leaves a library that the next open finishes or finds as it was. It does not rewrite a signed or sealed record to bring it up to date: every version a pinned library can hold stays readable (invariant 3).

L5. What the key files hold and how they are sealed may change ([#1710](https://github.com/Capsulsaurus/Capsule/issues/1710)). That migration loses no album key, of any epoch, and every record signed before it still verifies.

L6. The golden library of version 4 is the first of a pinned format. A change of a pinned format adds one in the new format. The older ones stay as they were recorded, and every build passes the tests of all of them.

:::

## Album Protocol Version Pinning

An album is the unit of damage. Pinning it to one version means a faulty implementation of a newer one can corrupt only albums of that version, which matters most under [](/design/federation/), where the other implementation may not be ours.

:::rules[Pinning]{complete}

A1. An album declares a protocol version when it is created. It never changes, and every event in the album conforms to it.

A2. A client below the server's `Min` writes to no album, and one below an album's pin does not write to that album, even where the server accepts its version elsewhere.

A3. Reads are affected by neither.

:::

## Album Upgrade Ceremony

An album moves to a newer version by tombstone and fork: the old one freezes, a new one at the target version is forked from its frozen state, and members move over. The steps are atomic per client and resumable.

```mermaid title="Album upgrade ceremony"
stateDiagram-v2
    Normal: v_old normal
    Quiescing: v_old quiescing
    Frozen: v_old frozen
    Active: v_new active
    [*] --> Normal
    Normal --> Quiescing: UpgradeIntent
    Quiescing --> Frozen: drain
    Quiescing --> Normal: expiry (abort)
    Frozen --> Active: AlbumTombstone commit,<br/>queued v_old writes replayed
```

1. **Propose.** One of the album owner's devices sends `UpgradeIntent { album_id, from_version, to_version, intent_id, proposer_device, deadline }`, signed by its device key, under the owner's session. A member and the server each refuse an intent whose `album_id` is not the album it was sent to, or whose proposer is revoked in the device directory; a member also refuses one whose MLS sender leaf is not the proposer's. `deadline` is a duration (:rule[E4]). Expiry is measured on the server's clock. Only one intent may be live per album. Any of the owner's devices that holds the live `intent_id` can abort it, so one compromised device cannot hold an album read-only past an abort by another.
2. **Quiesce.** Members queue new writes locally, flagged with the `intent_id`. The server refuses writes that do not name the live `intent_id` (`409 error.upload.album_quiescing`).
3. **Drain.** The ceremony waits until no upload session against the album is in flight. On expiry it aborts by absence of state, and queued writes return to the old album.
4. **Tombstone.** The proposing device commits `AlbumTombstone { intent_id, frozen_state_hash }`, a hash over the album's members, accepted manifests and provenance head. Every member recomputes it; a mismatch aborts the upgrade for that member.
5. **Fork.** A new album at `to_version` references the existing ciphertext by content hash, with no re-encryption. Its manifests carry `upgraded_from { old_album_id, intent_id, frozen_state_hash }` in the signed core, and fresh album keys are minted.
6. **Replay.** Each member re-encodes its queued writes for `to_version` and replays them.
7. **Resume.** A client that crashed mid-ceremony reads its local pending state and the album's phase from the server and continues from there.

:::rules[Upgrade ceremony]{complete}

E1. Every step is keyed by an `intent_id` (UUIDv7), so a retried or contradictory proposal never produces two forks. One intent is live per album.

E2. The server and every member refuse an intent whose `album_id` is another album's or whose proposer is revoked. A member also refuses one whose MLS sender leaf is not the proposer's.

E3. The server does only what clients cannot: it checks the proposer against the account's device directory, runs the expiry clock, filters writes and counts the drain. It never judges `frozen_state_hash`, which is each member's own statement about its own view.

E4. The deadline is at most 7 days and the server refuses a longer one, so one device cannot hold an album read-only past it.

:::

The routes are in [](/reference/api/albums/). An album's MLS group has one member so far ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)), so the member half of the ceremony is exercised by tests only.

## Failure handling

| Failure                                | What happens                                                      |
| -------------------------------------- | ----------------------------------------------------------------- |
| Request outside the window             | `426` on a write, served on a read                                |
| Record newer than the reader           | Kept verbatim, not applied; resumes after an update               |
| Catalog newer than the binary          | Refused untouched, both versions named                            |
| Server migration fails                 | The operator restores the backup                                  |
| Ceremony expires or is abandoned       | Aborts by absence of state; queued writes return to the old album |
| Client crashes after the tombstone     | Reads the phase from the server and continues; no second fork     |
| A member computes another frozen state | The upgrade aborts for that member, with no queued write lost     |

## Validation

Each row is a rule of this page, what its tests prove, and what they do not. A blank last column means no missing case
is known, not that there is none.

| Rule                                | What is proven                                                                               | Tests                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Not tested                                                                                                                                                         |
| ----------------------------------- | -------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Invariant 1                         | An upload lands at the address of its bytes, and a fetch checks it                           | `capsule-e2e/tests/case_02_import_upload_finalize.rs::e2e_case_2_import_upload_finalize_lands_every_blob_at_its_content_address`, `capsule-sdk/src/fetch/tests.rs::fetch_into_checks_the_content_address`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |                                                                                                                                                                    |
| Invariant 2, old records            | A recorded old record decodes, verifies and re-encodes to the same bytes                     | `capsule-e2e/tests/golden_wire.rs::golden_records_decode_verify_and_round_trip_byte_identically`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |                                                                                                                                                                    |
| Invariant 2, unknown keys           | A newer writer's keys survive under the signature                                            | `capsule-core/tests/provenance_forward_compat.rs::a_record_from_a_future_writer_verifies_and_round_trips_byte_identically`, `capsule-core/tests/codec_properties.rs::sidecar_unknown_fields_survive_a_re_sign`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::unknown_keys_at_every_depth_survive_an_edit_and_a_re_sign`, `capsule-core/src/crypto/upgrade/tests.rs::an_intent_keeps_unknown_keys_under_the_signature`, `capsule-core/src/crypto/authority/openmls_authority/identity/tests.rs::a_leaf_from_a_newer_writer_verifies`, `capsule-core/src/crypto/keys/directory/tests.rs::a_directory_from_a_newer_writer_keeps_its_unknown_keys_under_the_signature`, `capsule-e2e/tests/golden_wire.rs::golden_directory_and_receipt_from_a_newer_writer_keep_their_unknown_fields` |                                                                                                                                                                    |
| Invariant 3                         | A record of a newer version is refused or held, never misread                                | `capsule-e2e/tests/golden_wire.rs::a_golden_record_from_a_newer_writer_is_refused_not_misread`, `capsule-library/src/lifecycle/sync_apply/tests.rs::a_manifest_of_a_newer_schema_is_held_not_applied`, `capsule-core/src/crypto/verify_asset/tests.rs::a_manifest_of_a_later_protocol_date_is_held`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |                                                                                                                                                                    |
| Invariant 4                         | A published directory is served back byte for byte                                           | `capsule-server/src/directory/tests.rs::a_first_publish_is_accepted_and_served_back_verbatim`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | The same for every other signed document                                                                                                                           |
| Invariant 5, :rule[C3], :rule[C4]   | A newer catalog or CLI database is refused and left untouched                                | `capsule-library/src/db/migrate/tests.rs::refusal_leaves_the_catalog_untouched`, `capsule-cli/src/db/migrate/tests.rs::a_newer_database_is_refused_untouched`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |                                                                                                                                                                    |
| Invariant 6                         | Edits merge alike in either order                                                            | `capsule-core/src/metadata/crdt/or_set/tests.rs::merge_converges_regardless_of_order`, `capsule-library/src/lifecycle/rebase/tests.rs::two_devices_edit_apart_and_converge`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | Two devices through a running server                                                                                                                               |
| Invariant 7                         | A source is released only on a verified receipt                                              | `capsule-library/src/library/storage_verify/tests.rs::destructive_paths_gate_on_custody`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |                                                                                                                                                                    |
| Invariant 8, :rule[P1] to :rule[P4] | The default window admits the version the core speaks                                        | `capsule-server/src/upload/policy/tests.rs::the_default_window_admits_the_protocol_version_core_speaks`, `capsule-sdk/src/ffi/tests.rs::the_app_reads_the_date_every_request_carries`, `xtask/src/architecture/protocol_date/tests.rs::the_check_reads_client_sources_and_not_their_fixtures`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | The header each client sends against the constant, on every platform                                                                                               |
| Invariant 9, :rule[C1]              | Every historical catalog migrates to the current version                                     | `capsule-library/src/db/migrate/tests.rs::migrating_from_each_historical_version_reaches_the_current_version`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | The old catalogs are reconstructed from their schemas: no library file written by a released build at version 10 is opened, and no process is killed inside a step |
| :rule[U1], :rule[U2], :rule[U4]     | Outside the window a write is `426` and a read is served, on both sides                      | `capsule-e2e/tests/protocol_contract.rs::e2e_case_9_a_server_outside_this_builds_window_refuses_writes_with_426`, `capsule-e2e/tests/protocol_contract.rs::e2e_case_9_reads_at_an_old_protocol_succeed_and_carry_the_window`, `capsule-server/src/negotiation/tests.rs::a_protocol_outside_the_window_is_426_on_a_write_and_admitted_on_a_read`, `capsule-sdk/src/net/negotiation/tests.rs::the_latch_refuses_writes_and_never_reads`                                                                                                                                                                                                                                                                                                                                                |                                                                                                                                                                    |
| :rule[U3]                           | `serve` refuses an unmigrated database                                                       | `capsule-server/src/boot/tests.rs::an_unmigrated_database_refuses_and_names_the_migration_command`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |                                                                                                                                                                    |
| :rule[A2]                           | The server compares a write with the album's pin and not with the version the write declares | `capsule-server/src/upload/envelope/tests.rs::invariant_6_compares_the_request_against_the_albums_pin_not_its_own`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |                                                                                                                                                                    |
| :rule[E1], :rule[E3]                | A proposal quiesces the album, one abort ends it, and a retry makes no second fork           | `capsule-e2e/tests/case_08_upgrade_ceremony.rs::e2e_case_8_a_proposed_upgrade_quiesces_the_album_until_it_is_aborted`, `capsule-server/tests/upgrade.rs::a_quiescing_album_refuses_a_write_that_does_not_name_the_ceremony`, `capsule-server/tests/upgrade.rs::the_drain_count_is_what_the_proposer_waits_on`, `capsule-core/src/crypto/authority/openmls_authority/tests.rs::upgrade_idempotency_no_second_fork_after_resume`, `capsule-core/src/crypto/authority/openmls_authority/tests.rs::upgrade_aborts_on_divergent_frozen_state`                                                                                                                                                                                                                                             | A whole ceremony on a production album ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787))                                                              |
| :rule[E2]                           | An intent for another album, from another leaf or by a revoked device is refused             | `capsule-core/src/crypto/authority/openmls_authority/tests.rs::an_upgrade_intent_is_bound_to_its_album`, `capsule-core/src/crypto/authority/openmls_authority/tests.rs::an_upgrade_intent_is_accepted_only_from_its_proposers_leaf`, `capsule-server/tests/upgrade.rs::an_intent_by_a_revoked_device_is_refused`                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |                                                                                                                                                                    |
| :rule[E4]                           | A deadline past seven days is refused and the album stays writable                           | `capsule-server/tests/upgrade.rs::a_deadline_past_the_bound_is_refused_and_the_album_stays_writable`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |                                                                                                                                                                    |

- :rule[L3]: `capsule-library/tests/golden_library.rs::the_newest_golden_library_has_the_library_version_of_this_build` and `capsule-library/tests/golden_library.rs::a_library_of_another_version_is_refused_untouched`, and the message `capsule-library/src/library/error/tests.rs::a_library_of_another_version_is_refused_with_what_to_do`.
- :rule[L6]: `capsule-library/tests/golden_library.rs::a_golden_library_opens_whole`, `capsule-library/tests/golden_library.rs::a_golden_library_takes_edits_and_imports`, `capsule-library/tests/golden_library.rs::a_golden_library_rebuilds_its_index` and `capsule-library/tests/golden_library.rs::a_golden_library_gets_its_sidecars_back_from_the_sealed_metadata`. That one of a pinned format is not recorded over: `capsule-library/tests/golden_library.rs::a_pinned_golden_library_is_as_it_was_recorded`. That the library of version 4 has what a used one has: `capsule-library/tests/golden_library.rs::the_newest_golden_library_has_what_a_used_one_has`. It names photos relocated in one run and in runs that were stopped or cut off and gone on with, files that an import left out or could not take, what was collected from an edit folder, a photo restored from the trash, a live photo, and the camera, position and zone of a phone's photo. It was made without a server, a hardware key or a camera, so the files that only those make are in none. It also lacks an import that moved its files with `--move`, one that streamed, one of another service's export, marked regions, and the line of an import record that names the first copy of a file, which only a test writes.
- :rule[L1]: `capsule-library/tests/golden_library.rs::a_pinned_golden_library_is_as_it_was_recorded`, whose table names the pinned formats.
- Not tested: :rule[L2], :rule[L4] and :rule[L5], because no change of a pinned format has needed a migration yet: a build that writes import records of a run that relocates still reads and writes the others as before. The first change that needs one fails the tests of :rule[L6] until its migration is there.

:rule[C2], :rule[C5], :rule[A1] and :rule[A3] have no test named here.

## Gaps

- No album group has a second member, and no client drives the ceremony ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)).
