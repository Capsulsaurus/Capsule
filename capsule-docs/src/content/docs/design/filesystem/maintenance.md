---
title: Library Maintenance and Atomic Writes
description: How a client's library survives a crash, what it checks about itself, and what it may and may not repair
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:39d94bd88e5873e4ec1eaf609c269274701937aefabc6aab8b10bbd50fd7ce0c
  basis: sha256:8e21c5501bd143542207bb5af6eb69270922e820d49d73c3e4d12fc62a0a1f01
governs:
  - capsule-library/src/lifecycle/integrity.rs
  - capsule-library/src/lifecycle/integrity
  - capsule-cli/src/integrity.rs
  - capsule-library/src/lifecycle/duplicates.rs
  - capsule-library/src/lifecycle/lost_records.rs
  - capsule-library/src/library/scrub.rs
  - capsule-library/src/library/rebuild.rs
  - capsule-library/src/lifecycle/import.rs
  - capsule-library/src/lifecycle/import/write.rs
  - capsule-library/src/lifecycle/import/index.rs
  - capsule-library/src/lifecycle/relocate.rs
  - capsule-library/src/lifecycle/unanchored.rs
  - capsule-library/src/sidecar_io.rs
  - capsule-library/src/utils
---

A photo library lives for decades on disks that fail, under apps that are killed mid-write. A client must never leave a half-written photo behind, must find damage it did not cause, and must not "repair" its way into deleting the last good copy. One rule governs all of it: **ephemeral data is rebuilt silently; irreplaceable data is never destroyed to resolve an inconsistency.**

## Risk

A crash between two files of one photo. A row for a file that is gone, or a file with no row. An original that somebody renamed, or moved to another folder. A sidecar nobody can parse. An original whose bytes silently changed.

Nothing looks for the last three by itself yet: a user has to ask for the check (:rule[C2]). An index rebuild verifies no signature, because it holds no key; `verify_asset` does that when a workspace opens the asset.

## Atomic Writes and Crash Recovery

Every write that must not tear stages a temporary file on the destination filesystem, flushes it, renames it into place and flushes the directory. That covers every file replaced as a whole: signed artifacts, key files, label records, receipts and the library's own state. The order of the renames carries the rest of the argument.

```mermaid title="Writing one asset"
flowchart LR
    staged["Every file staged,<br/>original hashed"]:::client --> sidecar["Sidecar renamed"]:::client
    sidecar --> blob["Sealed metadata<br/>blob renamed"]:::client
    blob --> original["Original renamed"]:::client
    original --> chain["Provenance chain<br/>renamed last"]:::accent
    chain --> dir["Directory<br/>flushed"]:::store
    dir --> row["Index row"]:::server
```

The chain anchors an asset, so it lands last. A crash before it leaves a sidecar that the next open reports, never a chain that claims an asset whose files are missing. The original comes after its sidecar, so no crash leaves an original that nothing names. A write that fails while the program goes on removes what it wrote (:rule[design/import/pipeline#E12]).

:::rules[Client writes]{complete}

A1. A signed artifact is staged beside its target, flushed and renamed. All of an asset's artifacts are staged before any is renamed, in the order sidecar, metadata blob, chain.

A2. An imported original is copied and hashed as it is copied, and renamed only if it matches the signed digest. The copy on disk is re-read before a Move-mode source is deleted (:rule[design/transfer/durability#W1]). It is never a hard link to its source. An original that is relocated is not copied: it is renamed in, in the order of :rule[design/import/pipeline#M5], and goes back to its source path if its chain does not follow (:rule[design/import/pipeline#M6]).

A3. A rewrite of an asset's files commits as one bundle. What it replaces is recorded durably before the first rename, and removing that record is the commit. A failure puts the replaced versions back at once, and opening the library does so after a crash. While a record cannot be settled, no asset is rewritten.

A4. An edit of several members of a stack commits every sidecar and chain it touches as one such bundle, or none.

A5. An asset's index rows are written after its files are durable, in one transaction. A bulk import commits them in bounded batches, each asset a savepoint, and a batch commits before any source is released.

A6. Opening a workspace re-indexes, from its sidecar, any bundle on disk that has no row. A row that is older than the signed files of its asset, because a crash or a failing index came between the two, is brought in line with them. Only what an edit has signed is written, so what an app keeps in the row alone stays. An asset that a newer version wrote keeps its row. In a session the next edit or import writes both kinds of rows, with the tags, the place and the search words of each. An open puts right the place and the search words too, and not the tag table, which nothing reads yet: search has the tags.

:::

The server's order is [](/design/transfer/upload/#finalization-and-integrity): no index row without a committed blob, and no receipt without custody. Neither side publishes anything before its integrity is verified. On startup each scrubs its own incomplete work.

## Scrubbing

:::rules[Debris]{complete}

S1. On opening, at most once per interval, a client removes the unfinished writes under `media/` and `derivatives/` that are older than an age floor, so it never races a write in flight. An unfinished write has the full name of a file Capsule writes there, and `.tmp` after it. So `{asset id}.tmp` is an original (:rule[design/filesystem/client#L16]) and stays, and so does a `.tmp` file of another program. A file named `{asset id}.png.tmp` stays too when the original of that asset is not beside its records and the file has its signed size and digest: somebody renamed it, and the check lists it (:rule[L4]). When the records or the file cannot be read, it stays as well. Each removal is logged.

S2. Every open removes what an interrupted import (:rule[design/import/pipeline#R1]), or a crash of the Linux app while a video was lent to a player (:rule[design/clients#G4]), left in `.library/staging/`. Those are plaintext copies of photos and videos that no command lists. The library lock is held, so no import and no app is writing there. Nothing is lost: an original that is relocated is never here, the source of any other import is untouched until its asset is safe elsewhere, a caller that staged bytes still had them, and the original of a lent video is in the library.

:::

## Self-Validation

### Structural Validation (Cheap, at Startup)

:::rules[Structure]{complete}

L1. Opening refuses a library whose version is missing or whose catalog is newer than the build, and changes nothing.

L2. A sidecar that does not decode as the signed shape is reported and skipped, never indexed and never touched. A sidecar that its chain does not seal is left out the same way (:rule[design/metadata#P3]). A sidecar whose chain is missing or unreadable is reported and left, and never indexed: nothing then says whether the photo was in the trash, and a guess could show it again.

L3. On opening, every sidecar parses and names its own file, and every chain walks from `create` to head. `capsule library check` also verifies each sidecar's signature and each record of each chain, and finds sealed metadata that is missing or not what the chain commits to, originals with no record, originals of another size than the signed one, and originals missing from the device that owns them. Verifying takes a signature check per record, so it is not part of opening. An open may take the records from their copy (:rule[design/filesystem/client#L23]); the check, a repair and a rebuild read the files. A break is surfaced, never skipped. Date-bucket drift after a capture-date correction is expected and not a fault.

L4. `capsule library check` names every file under `media/` and `derivatives/` that belongs to nothing in the library. Such a file is no damage: it does not fail the check, and no repair moves or deletes it, because it may be the user's, but for a picture of a purged photo. A file that another program wrote about a photo, such as `{asset id}.xmp`, belongs to that photo. So does every record that has the id of a photo of the library, wherever it lies. Under `derivatives/` only the pictures of a photo of the library belong, of any tier, in the month of that photo. A picture of a purged photo is named apart, and is the one such file that a repair deletes: a purge did not find it, because `derivatives/` was missing or its folder had been moved. It stays while a part of `media/` cannot be read, and while anything of that photo is there but the chain that the purge left, because the photo may then be a held one whose records cannot be read. It stays too until the window that the photo's last delete signs has ended: a photo in the trash that lost all but its chain was not purged. No lost original is taken from there (:rule[design/filesystem/client#L24]).

L5. A library whose `index/` folder is gone is not opened. The refusal names `capsule library rebuild`, which makes the folder again, once it holds the lock of a library this build may open.

L6. The check marks each photo that is hidden by its damage, with the name it was imported under. For a lost chain it names the missing file, and says that the album, the edits and whether the photo was in the trash are lost with it. Writing such a history again is [#2033](https://github.com/Capsulsaurus/Capsule/issues/2033). Of a hidden photo that this device should have the original of, and has not, the check says that too. A photo in the trash is judged as any other. If it lost its sidecar and its original, its files look like those of a purged one, and the check tells them apart (:rule[design/organization/deletion#P3]).

L7. The unit of a check is the whole set of a photo's files, found by the id in their names at any depth of `media/`. A set, or a part of one, that is in another folder than the one it belongs in (:rule[design/filesystem/client#L19]) is reported with both folders and the names of the records that are there. It is not judged further, no part of it is moved, and none of its files is called lost or looked for elsewhere, because a set that is taken apart is worse than one in the wrong place. A user moves the folder back. Where other photos in that folder are in their place, or belong in a third, the check says not to move it, and names the photos whose files to move. A photo that is accepted there only because all of its files are does not count, when the index, its import or the photo it was made from says that it goes back too. A lone copy of the sealed metadata is no second set: the check names both files and the one the chain commits to, and judges the photo as ever. When the same record is in two folders otherwise, the check says that there are two sets and whose chain is longer, and never to move one onto the other, because that would replace newer signed records with older ones.

L8. A photo that the index has, and that has neither a sidecar nor a chain, is reported, because its files may all have other names. A lesser file that is left, such as its sealed metadata, does not change that. An import of the photo brings it in as a new one, and the old one is no longer reported (:rule[design/import/pipeline#P11]). This is not said while a folder could not be read, and it is not known when the index is lost too.

L9. A folder under `media/` that cannot be read, and a file there that may be a lost original and cannot be read, are named and fail the check: what is in them is not known. One under `derivatives/` holds no original, so the check goes on and counts the pictures as missing (:rule[L11]).

L10. `capsule library check` also names records whose loss damages no photo, so that nothing else tells of it. It names each photo of this device that waits for upload and lacks the metadata its creation signs, once an edit has replaced it (before that, :rule[R10] applies), and each album or stack document that is gone while the list of its versions is there. Each of these is certain, cannot be made again from the library, and makes the check fail. Two more are only told, because a library does not record whether there is a harmless reason: an album with photos of this device and no trace of a document, and photos of this device that no import record names. An album is left without a document by an import that was cut while it made the album. `--repair` writes one with the name the library knows, stamped older than any other, so that a name or a label from another device is kept when the two merge. If an import record cannot be read, that is told instead, since it may name them.

L11. `capsule library check` counts the thumbnails and previews that `capsule library previews` would make, and names that command. They are no damage, and the check does not fail for them. A picture counts as torn when it is gone or has not the size its manifest signed, as after a power cut, and as missing when no manifest names it. Whether a photo without one can have one is told by its ending. A picture that is not made because it may have been sent and nothing in the library says whether the server has it (:rule[design/thumbnails#M4], :rule[design/thumbnails#F4]) is counted apart, without the command. Only `--content` reads the pictures, and so finds one that has its size and not its bytes. Of the files that belong to nothing (:rule[L4]), the check names apart a kept metadata blob of a creation (:rule[design/organization/deletion#H4]) whose photo the library does not know: it is a harmless leftover of a photo that never came in, and it stays.

L12. `capsule library check` names files that one relocating import took as one photo and that are in the library without their stack, because the import was cut or could not write it (:rule[design/import/pipeline#M8]). Each file is whole and shows by itself, so it is no damage, and the check still fails, since nobody finds two photos in place of one by looking. `--repair` stacks them. The record of the import says what belongs together. An import that copies records no groups, and the next import of the same source joins its files. Names alone never make a pair, and files of which a person took one out of the stack, or put one in the trash, are left.

:::

### Content Validation (Expensive, Scheduled)

:::rules[Content]{complete}

C1. Each local original is re-hashed against the plaintext digest its signed sidecar names. Nothing else detects silent rot of an original.

C2. This never runs at startup. It runs on demand, as `capsule library check --content`. Running idle, on power, unmetered, throttled and on a rolling cadence is planned ([#1761](https://github.com/Capsulsaurus/Capsule/issues/1761)).

:::

## Server-Side Integrity Scrub

The server's equivalent is [](/design/filesystem/operations/#integrity-scrub).

## Repair

:::rules[Repair]{complete}

R1. Irreplaceable data is never removed without the user's explicit confirmation.

R2. A repair deletes the cache entries of an asset with no file in the library. An asset that merely failed to open keeps its own. Stale temporary files already go (:rule[S1]).

R3. A bundle without a row is re-indexed from its sidecar and chain. Losing the whole index rebuilds it the same way, idempotently: rows, user tags, trash state and stacks. Index-only state is lost, so a rebuild is never a way to change schemas. The rows of a stack are written anew from the signed files, whatever rows it had. Every open does so too for a stack of which a member has no row or has another role than it signs, as after an import that was cut or an index that refused a row.

R4. An asset whose original is not on this device is not a fault. It opens, is listed, edited and trashed as any other, and whatever needs the bytes is refused by name. A backup or an export to another device needs every original: it checks first, names each one that is not here, and writes nothing.

R5. An original with no sidecar, a sidecar that will not parse, one whose signature fails and one that its chain does not seal are kept byte for byte in quarantine with the reason, and shown. A sidecar is moved only once its replacement is in hand: the one the chain commits to, opened from the sealed metadata beside it. Without that it is left and reported. A sidecar with no chain is only reported.

R6. A corrupt or missing original that neither :rule[R8] nor :rule[R9] brings back, and that the server holds, is fetched again and verified before the damaged one is moved to quarantine. Its derivatives stay: they are bound to the same digest. If no server receipt is held for it, this may have been the only copy, and that is shown loudly. Each file is looked at again before anything of it moves, so an old report never costs healthy data.

R7. Every repair is logged.

R8. A lost or damaged original is first looked for in the library itself, without a server: among the files that belong to nothing, among the other damaged originals, because two may be swapped, and in quarantine. Failing those, the sound original of another photo with the same bytes is copied. What identifies it is its signed size and then its signed digest, never its name, and no file is hashed that has the size of no lost original. The check says where it is. The repair renames it to its place, with a rename that refuses to replace, and flushes both folders. A damaged file that is there goes to quarantine first. A repair that is cut leaves each file whole in one of the places the next one looks in.

R9. With `--from`, a repair then looks for what is still lost in a folder the user names, by the same size and digest. The file is copied, and the copy is hashed before it gets its name. The folder is only read, and links in it are not followed. A folder that is the library, lies in it or holds it is refused.

R10. Sealed metadata that is lost is only reported. It cannot be sealed again to the bytes its chain names, and the photo cannot be uploaded or backed up without it.

R11. Nothing takes the place of a file that is not known to be damaged. An original or a record that cannot be read, and a link that leads nowhere, a pipe or a folder at its place, are reported as unreadable, are not quarantined and stay. A user who finds that the disk cannot read it any more moves it out of the library; it is lost then, and :rule[R9] brings an original back from another copy. The original of a photo whose files a newer version wrote stays too.

:::

## Deduplication

Two other layers remove duplicates elsewhere: the server's, over ciphertext ([](/design/filesystem/server/#content-addressing-and-deduplication)), and the import's ([](/design/transfer/upload/#deduplication-and-merge)). This one is for byte-identical originals already inside one library, whose ciphertexts differ because album keys differ.

:::rules[Intra-library deduplication]{complete}

D1. The key is the plaintext digest. Entries of one photo over the same stored original are no duplicates (:rule[design/organization#E1]). It never acts on merely similar images and is not stacking ([](/design/organization/#asset-stacking)).

D2. The user chooses the copy to keep; nothing is merged automatically.

D3. The survivor takes the union of the tags, the highest rating and the earliest capture time, and a caption, place or regions where it has none. A time the user wrote counts before any other, and one that only stands in for a capture time (:rule[design/metadata#A11]) after any other. Against one whose source nobody recorded, the earlier counts. The others are soft-deleted with signed records, so each can be restored. A caption, place or region of a copy that the survivor does not say is not taken, and the outcome names each such copy and field, because it is gone once that copy is purged.

D4. The photo stays in every album. In each album a removed copy was in, the survivor gets an entry over its own original before the copy goes, so an interrupted run leaves too much and running it again finishes it.

:::

## Validation

- Write order: `capsule-library/src/lifecycle/unanchored/tests.rs::a_failure_before_the_chain_rename_leaves_a_reported_chainless_sidecar`, `capsule-library/src/lifecycle/unanchored/tests.rs::a_failure_before_the_sidecar_rename_leaves_nothing_unanchored`. For an original that is relocated: `capsule-library/src/import/relocate/tests.rs::a_kill_at_any_step_loses_no_file_and_the_next_run_goes_on`, `capsule-library/src/import/relocate/tests.rs::a_failure_at_any_step_loses_no_file`.
- Bundle rewrites: `capsule-library/src/lifecycle/commit/tests.rs::a_crash_between_renames_is_undone_on_open`, `capsule-library/src/lifecycle/commit/tests.rs::a_failed_edit_puts_every_file_back`, `capsule-library/src/lifecycle/commit/tests.rs::a_stack_edit_is_all_or_none`, `capsule-library/src/lifecycle/commit/tests.rs::an_unreadable_record_refuses_edits_and_stays`, `capsule-library/src/lifecycle/commit/tests.rs::a_power_cut_at_any_step_leaves_a_batch_old_or_new`, `capsule-library/src/lifecycle/commit/tests.rs::a_disk_that_fills_up_at_any_write_leaves_a_batch_old_or_new`, `capsule-library/src/lifecycle/rebase/tests.rs::records_made_again_land_together_without_the_original`.
- Index rows that are behind: :rule[A6]: `capsule-library/src/lifecycle/open/tests.rs::an_open_writes_a_row_that_is_older_than_the_files_of_its_photo`, `capsule-library/src/lifecycle/open/tests.rs::a_row_put_right_keeps_what_an_app_wrote_in_it`, `capsule-library/src/lifecycle/open/tests.rs::the_next_edit_writes_the_rows_that_were_refused`, `capsule-library/src/lifecycle/open/tests.rs::a_row_of_a_photo_that_a_newer_version_edited_is_left`, `capsule-library/src/lifecycle/search/tests.rs::the_next_edit_writes_all_rows_that_were_refused`, `capsule-library/src/lifecycle/search/tests.rs::the_next_edit_writes_all_rows_of_a_photo_that_had_none`.
- Integrity: `capsule-library/src/lifecycle/integrity/tests.rs::a_rotten_original_is_quarantined_and_put_back`, `capsule-library/src/lifecycle/integrity/tests.rs::a_damaged_sidecar_is_rebuilt_from_the_sealed_metadata`, `capsule-library/src/lifecycle/integrity/tests.rs::an_older_sidecar_put_back_is_refused_and_rebuilt`, `capsule-library/src/lifecycle/integrity/tests.rs::another_devices_sidecar_is_sound_and_rebuilt_as_it_signed_it`, `capsule-library/src/lifecycle/integrity/tests.rs::an_original_without_a_record_is_set_aside_whole`, `capsule-library/src/lifecycle/integrity/tests.rs::only_the_cache_of_an_unknown_asset_is_pruned`, `capsule-cli/src/restore/tests.rs::a_library_check_fetches_damaged_originals_back`.
- Files that belong to nothing: :rule[L4]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::only_files_that_belong_to_nothing_are_reported`, `capsule-library/src/lifecycle/derivatives/root_tests.rs::pictures_a_purge_did_not_find_go_with_a_repair`, `a_picture_goes_only_when_its_photo_is_known_to_be_purged`, `the_last_picture_of_a_photo_in_the_trash_stays`, `capsule-cli/tests/library_damage.rs::a_file_that_belongs_to_nothing_is_listed_and_stays`.
- Sets that are elsewhere: :rule[L7]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_moved_month_folder_is_named_and_left_whole`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_set_that_is_apart_is_named_and_left`, `capsule-cli/tests/library_damage.rs::a_renamed_month_folder_is_named_once_and_left`, `capsule-cli/tests/library_damage.rs::a_month_of_labelled_photos_goes_back_whole`, `capsule-cli/tests/library_damage.rs::two_sets_of_a_photo_are_never_sent_onto_each_other`, `capsule-cli/tests/library_damage.rs::a_moved_metadata_file_is_named_and_not_called_lost`, `capsule-library/src/lifecycle/placement/tests.rs::two_sets_that_are_both_elsewhere_are_not_sent_to_one_folder`, `capsule-library/src/lifecycle/placement/tests.rs::a_folder_that_others_belong_in_is_said_to_be_shared`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_lone_copy_of_the_sealed_metadata_is_no_second_set`, `capsule-cli/tests/library_damage.rs::a_copied_metadata_file_is_named_with_the_one_to_keep`. :rule[L8]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_set_under_another_name_is_said_to_have_no_files`, `capsule-library/src/lifecycle/integrity/tests.rs::a_photo_of_which_only_a_lesser_file_is_left_is_lost`, `capsule-cli/tests/library_damage.rs::a_photo_of_which_only_its_metadata_is_left_fails_the_check`.
- What cannot be read: :rule[L9]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::what_could_not_be_read_is_named`, `capsule-cli/tests/library_damage.rs::a_folder_that_cannot_be_read_fails_the_run`. :rule[R11]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::an_original_that_cannot_be_read_is_not_taken_for_a_changed_one`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::what_is_no_plain_file_is_named_and_stays`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::nothing_replaces_the_original_of_a_newer_version`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_record_that_cannot_be_read_is_left`, `capsule-cli/tests/library_damage.rs::a_dead_link_is_replaced_from_a_copy_as_the_check_says`.
- A lost index: :rule[L5]: `capsule-library/src/library/open/tests.rs::only_a_rebuild_of_a_library_it_may_open_makes_the_index_folder`, `capsule-cli/tests/library_damage.rs::a_missing_index_folder_names_the_command_that_rebuilds_it`.
- Hidden photos: :rule[L6]: `capsule-cli/tests/library_damage.rs::a_photo_without_its_history_is_named_as_hidden`, `capsule-cli/tests/library_damage.rs::a_photo_in_the_trash_that_is_lost_fails_the_check`, `capsule-library/src/lifecycle/integrity/tests.rs::what_a_photo_in_the_trash_lost_is_told`, `capsule-library/src/lifecycle/integrity/tests.rs::a_photo_in_the_trash_that_lost_its_files_comes_back_whole`, `capsule-library/src/lifecycle/integrity/tests.rs::a_photo_past_its_window_that_lost_its_files_is_told`.
- Originals that are elsewhere in the library: :rule[R8]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_renamed_and_a_moved_original_are_found_by_their_bytes`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::two_swapped_originals_are_put_back`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_repair_that_was_cut_is_finished_by_the_next`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::nothing_is_replaced_and_a_file_that_changed_is_not_taken`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_file_is_read_only_when_a_lost_original_has_its_size`, `capsule-cli/tests/library_damage.rs::a_renamed_original_is_named_and_then_renamed_back`, `capsule-cli/tests/library_damage.rs::two_swapped_originals_get_their_own_names_back`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::the_same_bytes_of_another_photo_are_copied`.
- Originals from another folder: :rule[R9]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::lost_originals_are_copied_from_another_folder`, `capsule-cli/tests/library_damage.rs::lost_originals_come_back_from_another_folder`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::a_folder_of_the_library_is_no_other_folder`.
- Lost sealed metadata: :rule[R10]: `capsule-library/src/lifecycle/integrity/originals/tests.rs::lost_sealed_metadata_is_reported`, `capsule-cli/tests/library_damage.rs::a_lost_metadata_file_is_reported`.
- Lost records: :rule[L10]: `capsule-library/src/lifecycle/lost_records/tests.rs::the_metadata_of_a_creation_that_is_gone_is_named_until_a_server_has_the_photo`, `capsule-library/src/lifecycle/lost_records/tests.rs::a_document_that_is_gone_is_told_by_the_versions_it_left`, `capsule-library/src/lifecycle/lost_records/tests.rs::a_record_that_cannot_be_read_is_told_and_nothing_is_concluded`, `capsule-cli/tests/lost_records.rs::a_check_names_each_record_that_was_deleted`, `capsule-library/src/lifecycle/album/tests.rs::a_missing_album_document_is_written_and_overrides_no_name`.
- Beside damage: :rule[L11]: `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_check_counts_what_a_run_would_make`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::nothing_is_signed_after_a_lost_record_until_the_feed_lists_none`, `capsule-library/src/lifecycle/lost_records/tests.rs::metadata_of_a_photo_that_never_came_in_is_no_stray`, `capsule-cli/tests/import_round_trip.rs::a_check_after_a_power_cut_names_the_command_for_torn_thumbnails`.
- Photos shown as several: :rule[L12]: `capsule-library/src/import/relocate/tests.rs::a_pair_left_apart_is_named_and_joined_from_the_record`, `capsule-library/src/import/relocate/tests.rs::a_pair_that_a_person_took_apart_or_threw_away_is_left`, `capsule-library/src/import/relocate/tests.rs::files_that_came_in_one_by_one_are_not_paired`, `capsule-cli/src/integrity/tests.rs::a_photo_that_shows_as_two_is_named_and_fails_the_run_until_it_is_whole`.
- Rebuild: `capsule-library/src/import/relocate/tests.rs::an_open_brings_the_rows_of_a_stack_in_line`, `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_is_idempotent`, `capsule-library/src/library/rebuild/tests.rs::a_rebuild_writes_the_rows_of_a_stack_anew`, `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_recovers_trash_state_and_album_from_the_provenance_chain`, `capsule-library/src/library/rebuild/tests.rs::an_unsigned_sidecar_is_skipped_not_indexed`, `capsule-library/src/library/rebuild/tests.rs::a_rebuild_does_not_index_a_sidecar_without_a_readable_chain`.
- Index batches: `capsule-library/src/db/driver/tests.rs::a_batch_commits_once_and_a_failed_scope_inside_it_rolls_back_alone`.
- Deduplication: :rule[D3] and :rule[D4]: `capsule-library/src/lifecycle/duplicates/tests.rs::the_copy_kept_is_in_every_album_with_all_that_was_written`, `capsule-library/src/lifecycle/duplicates/tests.rs::only_the_copies_named_are_removed_and_entries_of_one_original_are_no_copies`, `capsule-library/src/lifecycle/duplicates/tests.rs::a_stand_in_date_is_never_written_as_a_correction`, `capsule-library/src/lifecycle/duplicates/tests.rs::what_was_not_taken_from_a_copy_is_named`.
- Debris: `capsule-library/src/library/scrub/tests.rs::test_scrub_keeps_files_newer_than_cutoff`, `capsule-library/src/library/scrub/tests.rs::opening_removes_an_interrupted_imports_plaintext_and_no_other_staging`, `capsule-library/src/import/executor/tests.rs::a_kill_leaves_nothing_in_staging`, `capsule-library/src/library/scrub/tests.rs::an_original_whose_ending_is_tmp_is_no_debris`, `capsule-library/src/library/scrub/tests.rs::a_lost_original_with_the_name_of_an_unfinished_write_stays`, `capsule-library/src/lifecycle/integrity/originals/tests.rs::an_original_with_the_name_of_an_unfinished_write_is_found`, `capsule-library/src/import/relocate/tests.rs::files_with_the_endings_of_records_go_and_outlive_the_scrub`.
- Whole-file writes: `capsule-library/src/utils/paths/tests.rs::a_durable_write_that_cannot_stage_leaves_the_old_file`.
- Not tested: a real power cut, and a disk that returns damaged bytes.

## Gaps

A scheduled content check is [#1761](https://github.com/Capsulsaurus/Capsule/issues/1761). Near-duplicate review, a different feature, is [#1289](https://github.com/Capsulsaurus/Capsule/issues/1289).
