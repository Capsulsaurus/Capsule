---
title: Sync
description: The metadata feed that tells a client what changed, and the checks that stop a server from rewinding or reviving it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:207d7347889c4ce07efb3c5da1158c23eb2b1bcfca049b9a2c69fc681443fe57
  basis: sha256:71859f0125dcbd5a86710521213dbea91d04a7a835822d985b6dacb9b24a3f4c
governs:
  - capsule-server/src/sync
  - capsule-server/src/routes/sync.rs
  - capsule-sdk/src/sync.rs
  - capsule-sdk/src/sync
  - capsule-library/src/lifecycle/sync_apply.rs
  - capsule-cli/src/syncstore.rs
---

Every device must learn what every other device did, from a server that cannot read any of it and might replay, reorder or hide it. The sync feed is that channel. A client holds one opaque cursor, reads everything after it, verifies each signed record, and only then decides which bytes to fetch ([](/design/transfer/download/)). When sync runs is [](/design/transfer/auto-sync/).

## Threat

A server may replay an older, validly signed past: an album as it was before a photo was added, or an asset as it was before it was deleted. It may feed one reader another reader's position. It may serve malformed records. Signatures alone stop none of that, because everything replayed was once genuine.

Three limits remain:

- **Withholding is undetectable.** An asset the server never serves, and a `delete` made elsewhere that it drops, look like ones never made. Nothing on this page detects that, and no gap will close it.
- **An album page discloses index facts.** A member who cannot decrypt older epochs still sees how many entries there are, their sizes, types, times, author devices and action history. The history policy bounds what they can decrypt, never what the feed lists.
- **The web client verifies no signature.** It holds no keys, so it can tell that a record is older than the one it holds, and not that nobody signed it.

## Discovering What Changed

```mermaid title="One page of the feed"
sequenceDiagram
    participant C as Client
    participant S as Server
    C->>S: GET /v1/sync, cursor
    S->>S: verify the cursor's MAC, reader, scope and epoch
    S-->>C: entries, next cursor, epoch
    C->>C: version and sequence checks over the whole page
    C->>C: verify each record and its place in the chain
    C->>C: apply, then keep the cursor and heads
    C->>S: fetch the bytes this scope wants
```

:::rules[The feed]{complete}

F1. A page returns changes after a cursor, and the next cursor. It is the caller's own feed, or one album's page for its owner, a current member, or a peer holding a capability for that album. Anyone else gets one refusal.

F2. An entry carries the signed manifest and each derivative manifest as the exact bytes uploaded, the sealed metadata's address, the content hashes and roles, and whether the original is held. It never carries original or derivative bytes.

F3. A member's album page starts at the album's first entry, whatever epoch they joined at. Group membership, not the feed, decides what they can decrypt.

:::

### Deletes

Applying a deletion needs only its signed record. Restoring one needs the photo, so a delete in trash must lead a device back to everything the asset was.

:::rules[Deletes]{complete}

D1. In the owner's feed a `delete` in trash also names the asset's live metadata blob and original. It names no derivative; the restore's own entry does.

D2. A device that first sees an asset at its delete fetches its earlier records and those blobs, adopts it from its `create` and can sign the restore. If the window has closed, or the server answers `410` or `404` on the way, it passes the delete rather than retrying. The asset's next record is asked for as any other.

D3. A device that holds the asset applies the delete against what it holds and fetches nothing.

D4. An album page serves a delete with no blob for every reader. A member's device restores from the records alone: the newest one that binds a metadata blob names it, and the delete commits to the original. A puller ignores a metadata blob on a delete.

D5. A purged asset's delete entry carries no manifest and no blob, and `purged: true`, at the entry's existing position.

D6. `purged`, or a window the client has itself seen close, is the only evidence of a purge. Either makes a client record a peering tombstone ([](/design/peering/)). An absent manifest is never read as a purge, since the server also omits one it cannot produce.

:::

### Cursor Authenticity and Anti-Rewind

Two independent layers. The server's MAC stops a client, or a thief, from forging a position. Only the client's own memory stops the server from handing back one of its older, valid ones.

:::rules[Cursors]{complete}

C1. The cursor is authenticated by a server-only key over its own bytes, the reader, and the scope with its album. Reader and album are MAC input and never cursor fields. A forged cursor, or one minted for another reader, album or scope, is refused and the client resyncs from zero.

C2. Each album has its own strictly increasing sequence, minted in the transaction that publishes a change. An owner's feed uses a separate one, and no answer to a member or peer contains an owner's number, so it does not reveal activity in other albums. The two are not comparable.

C3. A client keeps a high-water mark per feed and surfaces, never applies, a page that regresses against it. The cursor, the marks and the epoch are kept together, so a client cannot hold one without the others. The native bindings hand them over as one opaque value.

C4. An entry whose signed record is of a later protocol date or schema than the client implements is kept byte for byte and not applied. The rest of its page applies. The date the feed gives beside the record is signed by nobody and decides nothing, because a server could stop a whole feed by raising it on one entry. What is kept outlasts a resync and every other entry of the asset, another newer one included, because a server that lost it may serve what came before. While the client cannot read it, only a verified entry that follows it, the server's purge or the user (:rule[C11]) ends it. Once an update can read it, it is judged like any other. The Swift app does not keep the entry yet: it counts it, moves on, and needs a newer entry or a resync to see it again ([#1793](https://github.com/Capsulsaurus/Capsule/issues/1793)).

C5. The cursor carries the owner's sync epoch. After a rebuild changes it, an older cursor is refused `error.sync.cursor_stale`, and the client drops its cursor and marks, resyncs from zero and keeps everything it holds.

C6. A client resyncs only to an epoch above the one it persisted. The number is the server's word and proves nothing by itself, so an epoch that does not increase resets nothing.

C7. Across a resync the client keeps each asset's chain head. An entry that is that head is a no-op, one that descends from it applies, and anything else leaves what is held, which is shown and re-announced, deletions included ([](/design/filesystem/ledger/#sync-epoch-and-client-re-announce)). The command-line client also keeps one whose history it could not read, to judge it again (:rule[C9]). A purge ends an asset already deleted here and takes back nothing else.

C8. :rule[C6] and :rule[C7] hold in every client, by one implementation of each: the SDK's position for the epoch, and the core's judgement of where an entry stands in its asset's chain, which the web client reaches through the wasm module. The web client keeps the head of every asset it was served, deleted ones too, and re-announces nothing, because it holds no library. It keeps its cursor, epoch, marks and heads once per account that signed in to the browser, and signing out clears none of them: one account's epoch would read as a rewind to another, and an account that comes back is still held to its own.

C9. Every record is verified with `verify_asset` over the bytes as received. Bytes that are not a record are quarantined, never guessed at. An entry that does not verify is kept with its reason and judged again, and what was verified before it stands. One that could not be judged yet, because a key, its history, the library or a newer version of Capsule is missing, is kept beside whatever else is held for the asset, since the cursor has moved past it. How many are held for one asset has no limit, one for each different record the server served, and each sync with a library judges every one again, which can walk a history each. So a server decides how much is stored and how long such a sync takes. That is accepted, because a server can already list assets without limit, and a limit would drop an entry the cursor has moved past, which may be the user's own. The way out is :rule[C11]. One that was refused gives way to the next entry of the asset. Every entry of a page is judged by itself and in the order of the page, in a resync too, so two entries of one asset on a page can end differently. The page is not refused for having two, because refusing it would stop the feed. The Swift app holds an entry that waits for its album, its key or an admission, and lists the photo as not readable until then. It does not keep one it refused ([#1793](https://github.com/Capsulsaurus/Capsule/issues/1793)).

C10. A held entry that the client can read is let go once a later entry of the asset has verified and the held one does not follow it, or the server says that it no longer has what would show it. Only a `404` or a `410` for an earlier record says that. After any other failure, a refusal that may be of a membership included, the entry stays and the next sync asks again. Without this an entry whose history is lost would keep the asset closed for good. Later is by the order of the feed. During a resync an entry that was not served again has no place in that order and stays. The verified head never moves back by this, so a server gains nothing that it could not have by never serving the entry.

C11. The user can drop a held entry by name, in the command-line client with `capsule sync forget`. It is the way out of an entry that no version will ever read, such as one a server forged. It never drops what verified and lowers no high-water mark. Dropping the last entry held from a newer version of Capsule opens the asset again for edits, deletes and purges, and the command says so. A library that itself holds files of the asset from a newer version keeps it closed all the same (:rule[design/clients#E4]).

C12. A sync that has a library then brings it up to every verified head the client keeps, those of earlier syncs included. Nothing is marked as applied: each head is compared with the chain the library holds, and what is missing is fetched by its address, verified and adopted, originals last. The device's own unaccepted edits are made again on top ([](/design/metadata/merge/)). An asset whose original, keys or album are not there yet waits, one that fails is reported, and either way the others go on and the next sync asks again. The run stops early only where the next asset would fail too, because the connection, the sign-in or the device's disk is at fault, so that nothing is downloaded in vain. A dry run writes nothing to the library or the store.

:::

## Stale-Revival Detection

Each record names the one before it. That chain is what stops a genuine but old manifest from bringing back an asset deleted later ([](/design/cryptography/provenance/#provenance-of-library-modifications)).

:::rules[Stale state]{complete}

R1. A device keeps the latest chain hash per asset. A manifest behind it, from sync, federation, peering or a backup, is quarantined as stale ([](/design/threat-model/scenarios/#quarantine-surfaces)).

R2. The server keeps the same value and refuses any record other than a `create` whose predecessor does not match ([](/design/threat-model/validation/#server-side-validation-invariants)).

:::

## Synchronization Scope

:::rules[Scope]{complete}

S1. New local content uploads with its metadata and derivatives, in the order the upload policy sets ([](/design/transfer/upload-client/#upload-tiering-staged-uploads)). Changes and deletions update metadata.

S2 (planned #1387). New remote content is fetched per library setting: metadata only, with thumbnails, or with originals. Otherwise an original is on demand. Not wired.

:::

## Auto Syncing

### Synchronization Criteria

[](/design/transfer/auto-sync/#synchronization-criteria)

### Background Execution

[](/design/transfer/auto-sync/#background-execution)

### Notifications

[](/design/transfer/auto-sync/#notifications)

## Validation

- Cursor: `capsule-server/src/sync/cursor/tests.rs::another_owners_cursor_does_not_authenticate`, `capsule-server/src/sync/cursor/tests.rs::an_album_cursor_and_a_feed_cursor_do_not_cross`, `capsule-server/src/sync/cursor/tests.rs::every_mutation_of_an_epoch_cursor_is_refused`.
- Anti-rewind: `capsule-sdk/src/sync/tests.rs::older_valid_cursor_is_refused_by_the_high_water_mark`, `capsule-sdk/src/sync/tests.rs::an_epoch_that_does_not_increase_resets_nothing`, `capsule-sdk/src/sync/tests.rs::a_resynced_entry_is_judged_by_its_chain`, `capsule-sdk/src/sync/position/tests.rs::an_older_page_or_epoch_is_refused_after_a_restart`, `capsule-wasm/src/sync/tests.rs::an_entry_stands_only_when_its_chain_holds_the_held_head`, and `the feed is read again and only what follows the held heads applies` in `capsule-web/src/data/server/server-gateway.test.ts`.
- Disclosure: `capsule-server/tests/sync.rs::a_members_page_does_not_count_the_owners_other_albums`, `capsule-server/tests/sync.rs::a_members_cursor_does_not_state_the_owners_position`, `capsule-server/tests/sync.rs::a_non_member_a_former_member_and_an_unknown_album_get_one_refusal`.
- Deletes: `capsule-server/tests/sync.rs::a_tombstone_carries_its_delete_record_and_names_what_a_restore_needs`, `capsule-server/tests/sync.rs::a_purged_tombstone_carries_no_manifest_and_the_purge_signal`.
- :rule[D2]: `capsule-cli/tests/with_server/library_sync.rs::two_libraries_converge_through_push_and_sync`, `capsule-cli/src/syncapply/tests.rs::a_photo_first_seen_at_its_delete_can_be_restored`, `capsule-cli/src/syncapply/tests.rs::a_deleted_photo_with_nothing_left_is_passed_and_a_live_one_is_not`.
- :rule[C12]: `capsule-cli/tests/with_server/library_sync.rs::two_libraries_converge_through_push_and_sync`, `capsule-cli/src/syncapply/tests.rs::heads_of_earlier_syncs_are_brought_in`, `capsule-cli/src/syncapply/tests.rs::an_original_not_yet_uploaded_is_waited_for`, `capsule-cli/src/syncapply/tests.rs::an_edit_made_apart_is_made_again`, `capsule-cli/src/syncapply/tests.rs::an_outage_stops_the_run_and_the_next_one_goes_on`, `capsule-cli/src/syncapply/tests.rs::a_disk_that_takes_no_photo_stops_the_run`, `capsule-cli/src/syncapply/tests.rs::an_answer_waits_only_for_what_can_still_come`, `capsule-cli/src/syncapply/tests.rs::a_photo_with_no_record_in_common_diverges`, `capsule-cli/tests/with_server/library_sync.rs::a_dry_run_writes_nothing_and_a_failed_original_is_tried_again`.
- Verification: `capsule-cli/src/remote/tests.rs::a_sync_lists_only_what_verifies`, `an_entry_that_does_not_verify_replaces_nothing` and `an_unverified_store_is_judged_when_the_library_opens`.
- Held entries: `capsule-cli/src/syncstore/tests/model.rs::no_order_of_events_loses_an_entry_or_takes_the_head_back`, `capsule-cli/src/remote/tests.rs::the_entries_of_one_photo_on_a_page_are_judged_one_by_one`, `capsule-cli/src/syncverify/tests.rs::only_a_history_that_is_gone_gives_way`, `capsule-cli/src/remote/tests.rs::an_entry_served_beside_a_newer_versions_is_judged_later`, `capsule-cli/src/remote/tests.rs::a_newer_versions_entry_gives_way_only_where_it_is_read_and_unproven`, `capsule-cli/src/remote/tests.rs::a_resynced_entry_with_no_history_is_judged_again`, `capsule-cli/src/syncstore/tests.rs::a_held_entry_is_dropped_by_name_and_nothing_else_is`, `capsule-cli/src/syncstore/tests.rs::the_warning_of_a_drop_counts_only_what_a_newer_version_made`, `capsule-library/src/lifecycle/sync_apply/tests.rs::an_entry_waits_for_its_album_or_its_key_and_a_bad_one_for_nothing`, and `one photo this device has no key of stops neither its page nor the next, costs no fetch, and is listed` in `capsule-swift/Modules/CapsuleCatalogFFI/Tests/FFISyncDriverHeldTests.swift`.
- Not tested: withholding, which cannot be, and rewind against the native bindings and the web client.

## Gaps

Epoch and heads in the native bindings and the web client have no issue yet. The Kotlin drain is [#1204](https://github.com/Capsulsaurus/Capsule/issues/1204).
