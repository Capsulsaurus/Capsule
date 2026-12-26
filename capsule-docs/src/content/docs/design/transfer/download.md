---
title: Download
description: Tiered, ranged blob fetch, who may fetch which bytes, how a client verifies them, and what it shows when they are missing
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:2e8b47a687ad0c902a1afd252e1a46766261701dbf7553e6facb116bb263066e
  basis: sha256:acdccc353fc66ac20bde4a683b64b37ca83fc950c4469f11584fec42bb885e73
governs:
  - capsule-server/src/serve
  - capsule-server/src/routes/blob.rs
  - capsule-sdk/src/fetch.rs
  - capsule-sdk/src/fetch
  - capsule-sdk/src/ffi/ladder.rs
---

A library of a hundred thousand photos cannot be downloaded to show a grid. A client fetches the smallest representation that serves what the user is looking at, and treats every byte it receives as hostile until it verifies. It learns _what_ exists from the sync feed ([](/design/sync/)); this page covers fetching it.

## Threat

The server may be wrong, or may substitute, truncate or withhold bytes. Verification on the client answers the first three, and withholding degrades what is shown without removing the asset. Across accounts, an address must not become a capability that works for whoever learns it, and the answers must not tell a stranger what exists.

One limit is a decision rather than a gap. **Trash is not a confidentiality boundary.** Until the retention window closes, every current member of an album can fetch a trashed asset's original and history, including a member who joined after the delete. Deleting hides an asset; withdrawing it from someone means removing them from the album, which bumps its epoch ([](/design/authorization/)).

## Tiered, On-Demand Fetch

Each asset has four rungs: the **LQIP** inside its metadata, the **thumbnail**, the **preview** and the **original**. The per-library scope ([](/design/sync/#synchronization-scope)) says which are fetched eagerly.

:::rules[What is fetched]{complete}

T1. Anything above the eager scope is fetched only when a surface needs it, and an original only on explicit demand: a full-fidelity view, an export, a share, or `capsule sync --library`, which brings a whole library up to date.

T2 (planned #1387). The cache is looked up by content hash before any request, so a representation shared between assets is fetched once. Today only an unwired planner checks the cache.

:::

### Render Ladder

What is shown follows the same order, extended with what the device already holds: an embedded preview inside a RAW original stands in for a rung until that rung's encoded tier exists ([](/design/thumbnails/#embedded-previews)).

:::rules[Render ladder]{complete}

L1. The order is computed once, in Rust, and crosses the FFI. A surface that draws a ladder keeps none of its own.

L2. From least to most faithful: the LQIP, or its dominant colour if it cannot be decoded; the thumbnail, or an embedded preview whose long edge reaches it; the preview, or on the device holding the original an embedded preview that covers the surface when the view opens; the decoded original.

L3. A surface asks for the rung its intent needs and at once shows the best rung held at or below it.

L4. A view upgrades in place and never shows blank while it waits. It downgrades only through the [](#fallback-ladder).

L5 (planned #1332). The Android app draws the ladder too. Today it shows no photo full screen.

:::

## Blob Access

`GET /v1/blob/{hash}` is scoped by membership. Knowing an address is not enough: an address that leaks would otherwise be a permanent capability, because it never changes. The roster controls only who is handed bytes; confidentiality comes from the keys, so removing a member also bumps the album's epoch.

:::rules[Who may fetch]{complete}

B1. An account fetches the blobs of assets filed under it and of every album whose current signed roster names it ([](/design/authorization/)).

B2. A former member gets `403`. Every other caller gets `404`, byte-identical to an unknown address, because a `403` confirms the address is referenced.

B3. A backup blob is served to its owner alone, decided on the role before the roster is consulted.

B4. Share-link and drop paths serve from their own capabilities and never use membership.

:::

### Trash

:::rules[Trashed blobs]{complete}

R1. Until its `delete`'s deadline (:rule[design/organization/deletion#T1]), a trashed asset's blobs serve as the live asset's did, superseded records included, so a device that first sees the asset at its `delete` can adopt and restore it ([](/design/organization/#retention-window)).

R2. The window that serves the blobs is the window that admits the restore, judged on the server's clock. A delete that signed no `retention_until` never closes its window, as it never becomes purgeable.

R3. Past the window the blobs are `410`; after the purge drops their references they are `404`.

R4. Authority is decided first in every state: a stranger gets `404` and a former member `403` whether the asset is live, trashed or past its window. A serving hold is `410` inside the window too.

:::

## Awaiting-Original

A staged upload ([](/design/transfer/upload-client/#upload-tiering-staged-uploads)) publishes an asset before its original lands.

:::rules[Awaiting the original]{complete}

O1. The state is derived from held blob roles, never stored, and travels as `original_held` on the feed entry. Other devices list the asset at once.

O2. Fetching the missing original answers the transient `409 error.blob.pending_upload` only when the fetching account itself has an active session declaring those bytes. Anyone else gets `404`, so the answer does not reveal other accounts' uploads.

O3. The collector and the index rebuild treat the missing original as expected, not as a dangling reference.

:::

## Fallback Ladder

| Failure                                                       | Client                                                                         |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| Transient: a network drop, `5xx`                              | Retry with backoff, resuming by `Range`                                        |
| `403`: an authorization change                                | Re-sync the album's membership, then degrade                                   |
| Permanent: `410`, a purged origin, an unreachable home server | Degrade to the best held representation and show "full resolution unavailable" |
| `409 error.blob.pending_upload`                               | Show the awaiting-original badge; fetch again when the feed flips              |

:::rules[Degrading]{complete}

F1. The client takes the row above for each failure, and never treats one as another.

F2. A missing representation never removes the asset's metadata or index entry and never loops the fetch. The asset is fetched again once the representation is reachable.

:::

## Resumption and Verification

A blob is fetched in bounded `Range` windows. Its address is its content, so two ranges of one address can never splice two objects together, and the final check is one hash over every byte.

:::rules[Fetching a blob]{complete}

V1. Every streamed fetch asks for bounded windows, at most 16 MiB and smaller on an adverse link. No path asks for an open-ended range into memory.

V2. Each response body goes into its destination as it arrives, so no window is held whole and a dropped connection costs only what had not been received.

V3. Bulk callers (federation, previews, peering) stream too, rather than buffering a whole blob. A preview is decrypted as it arrives, and a peer's artifact is pulled into a file. So is a delegated hand-off (:rule[design/peering-delegation#B4]).

V4. A file download is written to a partial beside its destination, flushed per window, and resumes from the partial's length, never from a separate counter that could run ahead of it. It appears under its final name only by rename after its address verifies. A full disk keeps what was flushed; a refused flush starts the download over (:rule[design/transfer#F5]).

V5. Every production download of a blob to a file uses that resumable path: the SDK's, the FFI's and the places datasets'.

V6. The client recomputes the content hash against the requested address. A mismatch discards the bytes.

V7 (planned #1388). Before extending a partial, a client holding the key verifies the held prefix chunk by chunk against the STREAM tags and truncates at the first failure. A keyless holder relies on :rule[V6].

V8. Bytes that do not hash to their address are discarded and fetched once more from the same server, because damage on the way passes. A second mismatch is reported and its bytes are discarded too, unless a receipt names the address (:rule[design/cryptography/encryption#R4]). A fetch into a caller's own writer cannot take back what it wrote, so there the caller repeats it.

V9. A blob that will not open is classified into one of the six states of [](/design/cryptography/encryption/#reading-a-blob), each with its own action. A fetch never reports one undifferentiated failure.

V10 (planned #1813). A derivative that fails authentication is discarded and the open degrades, so the client regenerates it from the original ([](/design/thumbnails/)). Today the blob is dropped and nothing regenerates it.

V11. Plaintext lands under its final name only after the whole blob verified.

V12. A restore hashes and decrypts an original in one streaming read, after its record verified and before anything is fetched for one that does not. Only plaintext touches the disk. An interrupted restore seals the whole chunks it holds again, which gives back their exact ciphertext, and goes on after them; a prefix the final hash refuses is dropped and the original fetched again.

V12.1 (planned #1756). The apps open a synced original the same way. Today they store its ciphertext and read it again.

V13 (planned #1388). A representation that is only displayed may stream into the decoder as each chunk verifies against the manifest's signed root of chunk hashes (:rule[design/core/crypto/payloads#L1]). A STREAM tag alone is not enough: it proves that a holder of the key sealed the chunk, not that the signer did. Nothing decoded this way is cached, exported or promoted before :rule[V6] passes. Today nothing is decoded before :rule[V6].

V14. Discarding the only local copy of a local-origin asset is gated by [](/design/transfer/durability/#verify-before-destroy). Re-fetchable blobs are always safe to drop.

:::

## Prefetch and Frugality

Fetched but unpinned blobs are cache, swept by [](/design/filesystem/client/#automatic-cache-management). What any fetch may do on a metered or constrained connection is the admission policy's ([](/design/networking/#admission-and-priority)).

:::rules[Prefetch]{complete planned="#1387"}

P1. Prefetch is bounded and predictive (thumbnails just past the viewport, the likely next preview) and is cancelled when focus moves.

P2. A write that fails for lack of space keeps the partial and pauses the fetch's class rather than retrying it.

:::

## Transfer Scheduler

Order, deduplication and cancellation across every transfer are [](/design/transfer/scheduler/), which is not built.

## Validation

- :rule[T1]: reading the feed asks for no original, a sync that has a library fetches those it lacks, and an export fetches the ones this device lacks. `capsule-cli/src/remote/tests.rs::a_sync_lists_an_asset_and_never_asks_for_its_original`, `capsule-cli/src/restore/tests.rs::an_export_fetches_what_this_device_does_not_hold`, `capsule-cli/src/syncapply/tests.rs::a_photo_and_what_follows_it_come_into_the_library`.
- :rule[L1]: the iOS app and the terminal library both take their answer from the one ladder. `capsule-swift/Modules/CapsuleCatalogFFI/Tests/FFIRenderLadderTests.swift::upgradesInPlace`, `capsule-swift/App/Tests/ManagedRenderLadderTests.swift::viewerUpgradesInPlace`, `capsule-cli/src/tui/library/tests.rs::the_ladder_picks_an_embedded_preview_that_covers_the_pane`.
- :rule[L2]: the rungs are in order, and an embedded preview fills one only when it is large enough. `capsule-sdk/src/fetch/ladder/tests.rs::renditions_order_by_rung_then_encoded_above_embedded`, `capsule-sdk/src/fetch/ladder/tests.rs::an_embedded_preview_fills_thumbnail_from_the_tier_long_edge`, `capsule-sdk/src/fetch/ladder/tests.rs::an_embedded_preview_fills_preview_only_when_it_covers_the_surface`.
- :rule[L3]: a view shows the best rung held at or below its intent and asks for that intent. `capsule-sdk/src/fetch/ladder/tests.rs::the_best_rung_at_or_below_the_intent_is_shown`, `capsule-sdk/src/fetch/ladder/tests.rs::with_nothing_held_the_lqip_shows_and_the_intent_is_fetched`.
- :rule[L4]: a view only climbs, and keeps what it shows when the file behind it goes. `capsule-sdk/src/fetch/ladder/tests.rs::a_view_upgrades_in_place_and_never_downgrades`.
- :rule[B1]: the owner and a member of either role are served. `capsule-server/tests/blob.rs::a_live_blob_is_served_whole`, `capsule-server/tests/blob.rs::a_member_of_either_role_reads_the_owners_blobs`.
- :rule[B2]: a former member has `403`, and a stranger the very answer an unknown address has. `capsule-server/tests/blob.rs::a_former_member_is_told_access_was_revoked`, `capsule-server/tests/blob.rs::a_never_member_is_indistinguishable_from_an_unknown_address_body_and_headers`.
- :rule[B3]: a backup is its owner's alone, also while the roster cannot answer. `capsule-server/tests/blob.rs::only_the_owner_fetches_a_backup`, `capsule-server/tests/blob.rs::a_non_owners_backup_refusal_does_not_ask_the_roster`.
- :rule[B4]: a link serves without an account, and a waiting drop through its own route only. `capsule-server/tests/share.rs::a_live_link_serves_its_metadata_and_its_blobs_without_a_credential`, `capsule-server/tests/drops.rs::a_waiting_drops_bytes_are_served_to_its_owner_only`.
- :rule[R1]: every blob a restore needs is served inside the window, older records too. `capsule-server/tests/blob.rs::a_trashed_asset_is_read_by_its_readers_until_its_window_closes`, `capsule-server/tests/blob.rs::a_superseded_record_is_served_to_whoever_reads_the_live_one`.
- :rule[R2]: the blobs go when the server's clock closes the window, and a delete with no window never closes it. `capsule-server/tests/blob.rs::a_trashed_asset_is_read_by_its_readers_until_its_window_closes`, `capsule-server/tests/blob.rs::a_delete_with_no_signed_window_stays_readable_as_it_stays_restorable`.
- :rule[R3]: past the window is `410`, and after the purge `404`. `capsule-server/tests/blob.rs::a_trashed_asset_is_read_by_its_readers_until_its_window_closes`, `capsule-server/tests/blob.rs::a_purged_asset_is_unknown_to_every_reader`.
- :rule[R4]: a stranger and a former member have the same answer on both sides of the window, and a hold is `410` inside it. `capsule-server/tests/blob.rs::a_trashed_asset_is_read_by_its_readers_until_its_window_closes`, `capsule-server/tests/blob.rs::a_held_asset_in_trash_is_gone_inside_its_window`.
- :rule[O1]: the asset is on the feed before its original, and the flag turns when the original lands. `capsule-server/tests/sync.rs::original_held_flips_when_the_original_lands`, `capsule-sdk/src/staged/tests.rs::awaiting_original_is_derived_from_original_held`.
- :rule[O2]: the account that is uploading the bytes has the `409`, and any other a `404`. `capsule-server/tests/blob.rs::an_original_still_uploading_is_transient_rather_than_unknown`, `capsule-server/tests/blob.rs::another_accounts_upload_is_not_this_accounts_pending_answer`.
- :rule[O3]: neither the collector nor a rebuild reports an original that has not landed. `capsule-server/src/gc/tests.rs::an_original_that_has_not_landed_is_no_dangling_reference`, `capsule-server/src/ledger/rebuild/tests.rs::dropping_the_index_and_rebuilding_matches_the_original_and_a_rerun_changes_nothing`.
- :rule[F1]: each row of the table is taken for its own failure. `capsule-sdk/src/fetch/tests.rs::adverse_stall_cut_resumes_with_zero_duplicate_bytes`, `capsule-sdk/src/fetch/tests.rs::forbidden_resyncs_membership_then_degrades_when_still_denied`, `capsule-sdk/src/fetch/tests.rs::permanent_unavailability_degrades_then_refetches`, `capsule-sdk/src/fetch/tests.rs::pending_upload_is_distinct_from_gone`.
- :rule[F2]: an original that is gone leaves the entry whole, and the next open fetches it once it is back. `capsule-sdk/src/fetch/tests.rs::permanent_unavailability_degrades_then_refetches`.
- :rule[V1]: every request has an end, 16 MiB at most and less on an adverse link. `capsule-sdk/src/fetch/tests.rs::a_whole_fetch_asks_for_bounded_windows_only`, `capsule-sdk/src/fetch/tests.rs::adverse_stall_cut_resumes_with_zero_duplicate_bytes`, `capsule-cli/src/restore/tests.rs::a_restore_always_asks_for_bounded_windows`.
- :rule[V2]: a connection cut inside a window costs only what had not arrived. `capsule-sdk/src/ffi/tests.rs::ffi_fetch_blob_to_path_keeps_what_a_dropped_window_delivered`.
- :rule[V3]: a peer's artifact lands in a file as it crosses, and a derivative opens from windows. `capsule-sdk/src/peering/delegation/tests.rs::a_severed_pull_resumes_on_a_new_channel_without_re_fetching_a_byte`, `capsule-sdk/src/fetch/tests.rs::preview_opens_through_the_preview_manifest`. No test measures what a preview or a federation pull holds in memory.
- :rule[V4]: the partial's length is where a download goes on, and the final name comes only by rename. `capsule-sdk/src/fetch/tests.rs::a_file_download_resumes_from_the_partial_after_a_restart`, `capsule-sdk/src/fetch/tests.rs::a_file_download_lands_by_rename_after_verifying`, `capsule-sdk/src/fetch/tests.rs::a_full_disk_keeps_the_flushed_part_of_the_partial`, `capsule-sdk/src/fetch/tests.rs::a_failed_flush_starts_the_download_over`, `capsule-sdk/src/fetch/tests.rs::a_second_failed_flush_is_a_local_storage_fault`.
- :rule[V5]: the SDK, the FFI and the places datasets each go on from a partial. `capsule-sdk/src/fetch/tests.rs::a_file_download_resumes_from_the_partial_after_a_restart`, `capsule-sdk/src/ffi/tests.rs::ffi_fetch_blob_to_path_resumes_on_the_next_call`, `capsule-sdk/src/places/tests.rs::a_fetch_goes_on_where_the_last_one_stopped`.
- :rule[V6]: bytes with another hash are refused and dropped. `capsule-sdk/src/fetch/tests.rs::ciphertext_hash_mismatch_is_discarded`, `capsule-sdk/src/fetch/tests.rs::a_corrupt_partial_is_discarded_and_never_renamed`.
- :rule[V8]: wrong bytes are fetched once more and no more, and kept only when a receipt names them. `capsule-sdk/src/fetch/tests.rs::a_mismatch_is_fetched_once_more_and_a_second_one_stands`, `capsule-cli/src/restore/tests.rs::bytes_that_disagree_with_a_receipt_are_kept_and_reported`.
- :rule[V9]: a file that does not open is in the state of the first test it fails, and the fetch reports that state. `capsule-core/src/crypto/encryption/reading/tests.rs::a_file_is_in_the_state_of_the_first_test_it_fails`, `capsule-sdk/src/fetch/tests.rs::corrupt_after_resync_is_reported_as_corrupt`.
- :rule[V11]: a file that fails its check leaves nothing under the final name. `capsule-cli/src/restore/tests.rs::a_corrupt_blob_is_refused_and_its_staging_file_discarded`, `capsule-sdk/src/ffi/tests.rs::ffi_a_tampered_ciphertext_file_quarantines_and_places_nothing`.
- :rule[V12]: a restore holds a window and not the original, asks for nothing it cannot open, goes on after the chunks it has, and drops a prefix that is wrong. `capsule-cli/src/restore/tests.rs::a_restore_holds_a_window_not_the_original`, `capsule-cli/src/restore/tests.rs::a_library_without_the_album_keys_restores_nothing`, `capsule-cli/src/restore/tests.rs::an_interrupted_restore_resumes_without_refetching_held_bytes`, `capsule-cli/src/restore/tests.rs::a_damaged_staging_file_is_dropped_and_the_original_fetched_again`.
- :rule[V14]: the gate decides over an original, and a sweep takes the cache and leaves it. `capsule-library/src/library/storage_verify/tests.rs::destructive_paths_gate_on_custody`, `capsule-library/src/library/cache/tests.rs::sweep_deletes_cache_files_and_rows_but_not_canonical_media`.

The full disk and the refused flush are injected. No test fills a real disk, has a real device refuse a flush, or measures the memory a real HTTP response takes.

## Gaps

Ranged decryption [#1388](https://github.com/Capsulsaurus/Capsule/issues/1388), scheduler and prefetch [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387), the Android viewer [#1332](https://github.com/Capsulsaurus/Capsule/issues/1332).
