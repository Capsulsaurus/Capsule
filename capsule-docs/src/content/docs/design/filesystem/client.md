---
title: Client Filesystem
description: How a client lays out a library on disk, what protects it there, and how space is reclaimed without losing a photo
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:aa2d95b769a1f4ad17efdbb1d3f633275a6858856f62b6352416e43caf717eee
  basis: sha256:810cfe20bbb78fa4b389f8a8ed1afa4dc546ca8d0efe7084206d1287e8a2ad44
governs:
  - capsule-library/src/library
  - capsule-library/src/db
  - capsule-library/src/lifecycle/open.rs
  - capsule-library/src/account.rs
  - capsule-sdk/src/cache_budget.rs
  - capsule-cli/src/cache.rs
---

**Originals and sidecars on a device are plaintext, by design.** Encryption protects a library everywhere except on the devices that hold its keys. On those, a photo is an ordinary file that any image viewer can open, so the library outlives Capsule, and a forgotten passphrase cannot lock its owner out of files on their own disk. That holds for the files, not for the keys. To open the library, change anything in it, or read what it sealed for a server or a backup takes `.library/account.cbor` and the passphrase. Without a server account and its recovery secret nothing replaces either ([](/design/backup-recovery/#recovery-paths)).

## Threat

The cost must be as plain as the benefit. Anyone who can read the device's storage as the user can read the photos. At rest they are protected by the operating system alone: file-based encryption and the app sandbox on mobile, user permissions and full-disk encryption on desktop ([](/design/local-gallery/#security-requirements)). A process running as the user, a rooted phone, an unencrypted disk or a filesystem snapshot sees everything. Keys are not stored this way: album keys and device keys are sealed on disk ([](/design/cryptography/keys/)).

Operating-system backups would copy that plaintext to someone else's cloud, so the library is meant to be excluded from them. On Apple platforms that exclusion is not set yet (:rule[M2]).

## Desktop Library Layout

The names are a contract: a rebuild assumes exactly these, and [](/design/versioning/#client-library-format) says what a change of one has to bring. The table is closed. `{uuid}` is an id and `…` the two date folders. `{ext}` is the last part of the source's name, in lowercase: `holiday.old.jpg` becomes `{uuid}.jpg`. It is kept only if it is 1 to 16 characters of `a` to `z` and `0` to `9`. Any other becomes `bin`, as in `Note 3. A long sentence`, and so does a source without an ending, such as `README`, `.hidden` or `trailing.`. It says nothing about what the file is: the type of a picture is read from its bytes. The whole name is in the signed sidecar, cleaned for safety (:rule[design/metadata#N3]), and an export names the file after it ([](/design/export/#file-and-folder-names)). The exact path, bytes included, is in the import record (:rule[design/import/pipeline#J1]).

A file beside any of these with the same name and `.tmp` after it is an unfinished write: Capsule writes a file there first and gives it its own name once it is whole, so a crash leaves the `.tmp` file. Nothing ever reads one, and nobody has to remove one by hand. Under `media/` an open removes those that are old (:rule[design/filesystem/maintenance#S1]). In the rest of the library the next write of the same file replaces it. A file named after the id of one run or entry is written once, so an unfinished `.tmp` of it can stay behind: under `.library/imports/`, `.library/quarantine/`, `.library/time-batches/` and `.library/exports/`. It is harmless and may be deleted.

A new library holds `media/`, `index/library.sqlite`, `.library/imports/`, `.library/version.cbor`, `.library/config.cbor` and `.library/lock`, and nothing else. Every other folder and file is made when something is first written there, so a missing one means that it was never needed or was lost, and the last column says what a loss costs.

| Path                                                                                     | Holds                                                                                                                                                                | Protection                                         | Status                                                                                                                                                                                  |
| ---------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `media/{YYYY}/{YYYY-MM}/{uuid}.{ext}`                                                    | The original, if it is on this device                                                                                                                                | Plaintext                                          | Canonical                                                                                                                                                                               |
| `media/…/{uuid}.sidecar.cbor`                                                            | Signed metadata sidecar ([](/design/metadata/#sidecar-schema-v1))                                                                                                    | Plaintext                                          | Canonical                                                                                                                                                                               |
| `media/…/{uuid}.provenance.cbor`                                                         | Signed, append-only provenance chain                                                                                                                                 | Plaintext                                          | Canonical, never deleted                                                                                                                                                                |
| `media/…/{uuid}.metadata.bin`, `media/…/create-metadata/{uuid}.create-metadata.bin`      | The sealed metadata blobs the chain binds                                                                                                                            | Sealed                                             | Canonical: they cannot be sealed again (:rule[design/organization/deletion#H4])                                                                                                         |
| `media/…/{uuid}.receipts.cbor`, `media/…/{uuid}.attestations.cbor`                       | Custody evidence ([](/design/transfer/durability/#custody-receipts))                                                                                                 | Plaintext                                          | Canonical, never deleted                                                                                                                                                                |
| `media/…/derivatives/{uuid}.derivatives.cbor`, `media/…/derivatives/{uuid}.{tier}.{ext}` | Signed manifests of the thumbnail and the preview, and their pictures                                                                                                | Plaintext                                          | Can be made again from the original. An import does not flush them, so a power cut can leave one short or empty: that counts as missing (:rule[design/thumbnails#M4])                   |
| `index/library.sqlite`                                                                   | Query index over the sidecars                                                                                                                                        | Plaintext                                          | Migrated in place (:rule[L6]). Lost, it is rebuilt, without what no sidecar holds                                                                                                       |
| `index/library.sqlite-wal`, `index/library.sqlite-shm`                                   | Changes the catalog has committed and not yet taken into its own file, and SQLite's index of them. Present while a library is open, and after its process was killed | Plaintext                                          | Part of the catalog: keep and copy the `-wal` with it. Lost after a kill, those changes are lost, and a rebuild returns only what a sidecar holds (:rule[L6]). The `-shm` is made again |
| `index/` (the rest)                                                                      | Cached renditions. This build makes none                                                                                                                             | Plaintext                                          | Deletable at any time                                                                                                                                                                   |
| `.library/version.cbor`                                                                  | The library version ([](/design/versioning/#client-library-format))                                                                                                  | Plaintext                                          | Lost, the library is refused                                                                                                                                                            |
| `.library/config.cbor`                                                                   | The name of the library, and when it was last opened and scrubbed                                                                                                    | Plaintext                                          | Lost, the library is refused until it is written again (:rule[L19])                                                                                                                     |
| `.library/lock`                                                                          | The name of the process that has the library open, for the message a refused opener shows. It decides nothing: the lock is on the file (:rule[L7])                   | Plaintext                                          | Made again on open                                                                                                                                                                      |
| `.library/account.cbor`                                                                  | The account: its master key, identity keys and this device's keys ([](/design/cryptography/keys/#key-chain))                                                         | Sealed under the passphrase                        | Irreplaceable (:rule[L13])                                                                                                                                                              |
| `.library/albums.cbor`                                                                   | The album keystore: the keys, signing seeds, group and epoch ledger of each album                                                                                    | Sealed under the master key                        | Irreplaceable (:rule[L18])                                                                                                                                                              |
| `.library/device_signer.cbor`                                                            | Which hardware key signs for this device, and the half of the signing key the hardware cannot hold. Only on a device that uses one                                   | That half is sealed under the master key           | Irreplaceable on that device: it has to be enrolled again                                                                                                                               |
| `.library/directory.cbor`                                                                | The account's signed device directory ([](/design/cryptography/devices/#device-directory))                                                                           | Plaintext                                          | Canonical                                                                                                                                                                               |
| `.library/directory.refused-{sha256}.cbor`                                               | A device directory this build refused (:rule[L10])                                                                                                                   | Plaintext                                          | May be the only copy of other devices and revocations                                                                                                                                   |
| `.library/directory.seen.cbor`, `.library/escrow.cbor`                                   | The newest device directory and key escrow this device took from the server, by version and hash                                                                     | Plaintext                                          | Lost, an older one the server serves is no longer noticed                                                                                                                               |
| `.library/albums.seen.cbor`                                                              | The admin key's hash and the newest epoch of each album ([](/design/cryptography/write-authorization/#write-authority-interface))                                    | Plaintext                                          | Lost, the next open takes each ledger as it is                                                                                                                                          |
| `.library/recovery-copy.cbor`                                                            | The key escrows, as the server keeps them ([](/design/backup-recovery/#recovery-kit))                                                                                | Sealed under the recovery secret or the master key | Lost, only the server has them until the next copy                                                                                                                                      |
| `.library/recovery-check.json`                                                           | When the recovery secret was last checked                                                                                                                            | Plaintext                                          | Lost, the schedule of checks starts over                                                                                                                                                |
| `.library/authors/{uuid}.cbor`                                                           | The pinned identity key and newest device directory of each other account                                                                                            | Plaintext                                          | Lost, the next key the server gives is pinned unchecked                                                                                                                                 |
| `.library/attestation-keys.cbor`                                                         | The pinned keys each server signs receipts with ([](/design/transfer/durability/#custody-receipts))                                                                  | Plaintext                                          | Lost, the next keys the server gives are pinned unchecked                                                                                                                               |
| `.library/moderation.cbor`                                                               | The moderation entries this device verified ([](/design/moderation/#the-moderation-record))                                                                          | Plaintext                                          | Lost, a server that changes its record is no longer noticed                                                                                                                             |
| `.library/docs/{albums,stacks}/{uuid}.cbor`                                              | Signed label records ([](/design/organization/#labels))                                                                                                              | Plaintext                                          | Canonical                                                                                                                                                                               |
| `.library/docs/{albums,stacks}/{uuid}.versions`                                          | Hashes of the versions verified (:rule[design/metadata/merge#R9])                                                                                                    | Plaintext                                          | Lost, an old version is merged and not refused                                                                                                                                          |
| `.library/default-album`                                                                 | The album the owner sends new photos to, as last read from the server ([](/design/organization/#the-default-album))                                                  | Plaintext                                          | Read again at the next sync                                                                                                                                                             |
| `.library/time-batches/`                                                                 | Each batch of time corrections ([](/design/metadata/#batch-time-corrections))                                                                                        | Plaintext                                          | Lost, a batch can no longer be undone as one                                                                                                                                            |
| `.library/imports/`                                                                      | Each import run: which source path became which asset ([](/design/import/pipeline/#import-record))                                                                   | Plaintext                                          | Lost, nobody can say where a photo came from; no photo is affected                                                                                                                      |
| `.library/search-names.fst`                                                              | The names that search suggests, in one sorted set                                                                                                                    | Plaintext                                          | Made again from the index                                                                                                                                                               |
| `.library/exports/`                                                                      | The plan and progress of each export that is not finished ([](/design/export/))                                                                                      | Plaintext                                          | Lost, an export cannot be resumed and starts over                                                                                                                                       |
| `.library/streaming/`                                                                    | The assets of a streaming import whose originals wait for the server                                                                                                 | Plaintext                                          | Lost, those originals stay on this device                                                                                                                                               |
| `.library/camera-staging/`                                                               | What `capsule camera import` received, kept so that the next run can skip it ([](/design/import/camera-import/))                                                     | Plaintext                                          | Lost, the camera sends it again                                                                                                                                                         |
| `.library/staging/`, `.library/provisional/`, `.library/purging/`, `.library/commits/`   | Work in progress                                                                                                                                                     | Plaintext                                          | Settled on the next open ([](/design/filesystem/maintenance/#scrubbing))                                                                                                                |
| `.library/fetch/`                                                                        | Originals on their way back from the server, decrypted                                                                                                               | Plaintext                                          | Taken up by the next fetch, removed by a purge; one naming no asset, on open                                                                                                            |
| `.library/superseded/`                                                                   | Originals a `replace` displaced ([](/design/transfer/durability/))                                                                                                   | Plaintext                                          | Irreplaceable until released                                                                                                                                                            |
| `.library/quarantine/`                                                                   | Files that failed validation (:rule[L9])                                                                                                                             | Plaintext                                          | Irreplaceable: only a person deletes from it                                                                                                                                            |

:::rules[Layout]{complete}

L1. What a library shows of an asset is reconstructible from its original, sidecar and chain alone, and needs no server. Opening the library also needs `.library/account.cbor`, the passphrase and `.library/albums.cbor` (:rule[L13], :rule[L18]). Uploading an asset or exporting it to a backup needs its sealed metadata blob too.

L2. Trash is a signed `delete` in the chain, not a place: no file moves, and a rebuild derives it ([](/design/organization/#deletion-state-machine)).

L3. Purge removes the original, the sidecar and every derivative and leaves the chain, which is the asset's tombstone. No file outside `media/` records it, so a rebuild reproduces it.

L4. Stems are UUIDv7 and extensions lowercase. The date bucket is fixed at import; a later capture-date correction does not move the files, because the sidecar is authoritative.

L5. Cached renditions are derived and never a source of truth.

L6. The index is migrated forward in place, never dropped, because a rebuild cannot recover what was never written to a sidecar ([](/design/versioning/#client-catalog-migration)).

L7. One process at a time opens a library, held by an operating-system lock on `.library/lock`. The file itself is never deleted and never decides anything: it only names the holder for the message a refused opener shows. A holder that is killed loses the lock with its process, so nobody has to judge a leftover file. A volume that has no file locks refuses the open. Creating a library takes the same lock, and a failed creation removes a directory only while it holds it.

L8. A label record is plaintext on disk like a sidecar and sealed under the album's key whenever it leaves the device.

L9. `.library/quarantine/` keeps irreplaceable bytes that failed validation, verbatim and with the reason ([](/design/threat-model/scenarios/#quarantine-surfaces)). Only a person deletes from it.

L10. A signed record in `.library/` that this build refuses is never erased by a write. An album's epoch ledger, and a signing seed that does not decode, stay in the album keystore as they were read, and each later write of the keystore carries them. A device directory is copied to `.library/directory.refused-{sha256}.cbor` before another replaces it, because it may hold the only list of the account's other devices and revocations. If the copy fails, so does the write.

L11. A library is not created on a network filesystem, such as an SMB or NFS share or an SSHFS mount: locks, atomic renames and flushes are not reliable there, and a share can keep a lock to one host. The refusal names the filesystem and writes nothing. Opening a library that is already on one logs a warning. A filesystem that cannot be identified is allowed. An import source may be on any filesystem.

L12. The import records in `.library/imports/` hold the paths of the user's files, which can name people, those of purged assets included (:rule[design/organization/deletion#P8]). They stay on this device: nothing uploads them, and a backup artifact leaves them out. A copy of the whole library directory has them.

L13. A library that was used and has no `.library/account.cbor` is not opened. Used means that it has the album keystore, the device directory, or anything that shows it had an album (:rule[L18]). A new account could open none of them and would write over the album keys. The refusal names the file to put back and writes nothing, so putting it back is enough. A library that was made and never used gets its account on the first open.

L14. The month folder is that of the capture date, which is taken from the first source that has one: the file's own metadata, an exporter's record, the file system, the clock of the import (:rule[design/import/pipeline#A2]). The signed sidecar says which source it was (:rule[design/metadata#A11]), so a rebuild recovers it.

L15 (planned #1908). A video's container is a source too, after an exporter's record and before the file system.

L16. Under `media/`, `{uuid}.{ext}` with one dot is always the user's original, whatever its ending. Everything Capsule writes there has at least two dots. So no ending is reserved, and a source that ends in `.cbor` or `.tmp` is imported like any other. A file whose name is neither is left alone.

L17. The commit of an original replaces no other file. One in the way stays, and the import of that photo fails. A restore, or the first sync of an asset, moves it to quarantine and goes on. Only a `replace` puts an original in another's place, and it holds the displaced one first.

L18. A library that had an album and has no `.library/albums.cbor` is not opened. It had one when it has `.library/albums.seen.cbor`, an album document in `.library/docs/albums/`, or a file of an asset under `media/`. New keys would open none of its photos, and photos sealed under them would be lost once the file came back. The refusal names the file and writes nothing, so putting it back is enough. A library that never had an album gets an empty keystore.

L19. A library whose `.library/config.cbor` is missing, empty or damaged is not opened. The refusal says that no photo is in it, and `capsule library repair-config` writes a new one, on request only. A newer version of the file refuses the library and is left as it is, and entries this build does not know are written back ([](/design/versioning/#system-invariants)).

L20. Making a library writes `.library/version.cbor` last, once everything before it is on the disk. So a library without it that holds only what making one leaves was never finished: opening it says so, and making a library there again finishes it. A folder that also holds a photo, a key, a catalog that lists a photo, or any other file is no unfinished library. It is refused and left alone.

:::

## Mobile Clients

:::rules[Sandbox]{complete}

M1. Mobile clients keep the same layout in the app's private sandbox. Nothing goes in a cache location the operating system may clear.

M2 (planned #1380). The library root is excluded from the operating system's cloud backup and device transfer on every platform ([](/design/platform-integrations/#the-plaintext-boundary)). Recovery is Capsule's own ([](/design/backup-recovery/)).

:::

## Local Index Staleness

:::rules[Index]{complete}

I1. The index may lag the files: a bundle is durable before its rows commit, and opening the workspace re-indexes any bundle with no row ([](/design/filesystem/maintenance/#atomic-writes-and-crash-recovery)).

I2. A client checks that a file exists before it acts on its row.

:::

## Space Recovery

Capsule reclaims space itself rather than leave it to the operating system, which cannot tell a thumbnail from the only copy of a photo.

### Automatic cache management

:::rules[Eviction]{complete}

C1. Only cached renditions and fetched, unpinned originals are evictable. An original counts as fetched only when its bytes came from the server for an asset another device made, so the server holds what is evicted. One this device made stays its own, even after a repair fetched it back. Canonical files, sidecars, chains, the index, pinned representations and originals the device owns never are.

C2. Eviction takes the least recently viewed first, and at equal recency the original, then the preview, then the thumbnail. The sidecar and LQIP are never reclaimed, so an asset always stays listable.

C3 (planned #1757). The set is held within a user budget, 2 GiB by default, which grows as the connection worsens, because what is evicted offline cannot be fetched back. Today only `capsule cache sweep` applies it; no app runs it.

C4. The client samples the connection class before each sweep and transfer and re-plans when it changes. On a class that defers bulk work a push runs staged, whatever the device's policy ([](/design/transfer/upload-client/#upload-tiering-staged-uploads)).

C5. An evicted representation is fetched again when needed ([](/design/transfer/download/#tiered-on-demand-fetch)). `capsule cache fetch` puts absent originals back in the library, those of assets in trash included, because a backup needs them all (:rule[design/filesystem/maintenance#R4]).

C6. Releasing an original the device owns passes the verify-before-destroy gate ([](/design/transfer/durability/#verify-before-destroy)). Afterwards it is an ordinary asset that can be fetched again (:rule[design/filesystem/maintenance#R4]).

C7. A sweep deletes only files of the library it sweeps, whatever path the index recorded, because a library may have been copied or moved. An entry that names none of its files is kept and does not count towards the budget.

:::

### User-driven reclamation

:::rules[Free Up Space]{complete planned="#1297"}

U1. The client shows the largest consumers and lets the user delete selectively, pinned cache included, but never canonical files.

U2. Free Up Space releases, in bulk, device copies of photos the server holds. Its filters are a cutoff date, device albums to keep (messaging albums by default), favourites, and photos or videos.

U3. A review lists every candidate and the bytes it reclaims first. A candidate that fails the gate is listed as kept, with the reason.

U4. A copy in the system photo library goes to the operating system's trash, so its own recovery window still applies. A copy in the Capsule library becomes a server-only asset.

U5. It runs only when the user confirms the review. No schedule or rule starts it.

:::

## Validation

- Layout: the table and what a new library holds are read from this page by `capsule-library/tests/golden_library.rs::a_new_library_is_what_the_layout_page_says` and `capsule-library/tests/golden_library.rs::every_file_of_a_golden_library_is_in_the_layout_table`, and those of an open catalog by `capsule-library/tests/golden_library.rs::the_files_of_an_open_catalog_have_a_row_of_their_own`. Not compared: the files that only a server, a camera, a hardware key, an export or damage makes, since no golden library has them. Also `capsule-library/src/library/init/tests.rs::test_init_creates_skeleton_dirs`, `capsule-library/src/library/open/tests.rs::test_open_refuses_a_catalog_newer_than_this_build_untouched`, `capsule-library/src/library/lock/tests.rs::test_double_acquire_fails`, `capsule-library/src/library/lock/tests.rs::racing_openers_never_both_hold_the_lock`, `capsule-library/src/library/lock/tests.rs::another_process_holds_the_lock_until_it_ends`, `capsule-library/src/library/init/tests.rs::a_failure_before_the_lock_is_held_removes_nothing`.
- Network filesystems, :rule[L11]: `capsule-library/src/library/init/tests.rs::a_library_is_not_created_on_a_network_filesystem`, `capsule-library/src/library/init/tests.rs::a_library_is_created_on_any_other_filesystem_and_on_one_nobody_identified`, `capsule-library/src/library/open/tests.rs::only_a_library_on_a_network_filesystem_opens_with_a_warning`, `capsule-library/src/library/filesystem/tests.rs::network_filesystems_are_told_from_the_others`, `capsule-library/src/library/filesystem/tests.rs::a_fuse_filesystem_without_a_name_is_told_by_its_source`.
- Import records, :rule[L12]: `capsule-library/src/import/record/tests.rs::a_backup_does_not_carry_the_record`. Not tested: that no upload carries one, because no code reads them for a server.
- A lost account file, :rule[L13]: `capsule-library/src/lifecycle/open/tests.rs::a_used_library_without_its_account_file_is_refused_and_left_alone`, `capsule-library/src/lifecycle/open/tests.rs::an_unused_library_gets_its_account_on_the_first_open`, `capsule-cli/tests/lost_account_file.rs::a_library_that_lost_its_account_file_opens_again_once_it_is_back`.
- Lost album keys, :rule[L18]: `capsule-library/src/lifecycle/open/tests.rs::a_library_that_lost_its_album_keys_is_refused_and_left_alone`, `capsule-library/src/lifecycle/open/tests.rs::a_first_open_that_was_cut_before_the_album_keystore_is_taken_up`, `capsule-cli/tests/lost_account_file.rs::a_library_that_lost_its_album_keys_opens_again_once_they_are_back`.
- A lost or newer config, :rule[L19]: `capsule-library/src/library/open/tests.rs::a_library_without_its_config_says_so_and_opens_once_it_is_written_again`, `a_sound_config_and_a_newer_one_are_left_alone`, `opening_keeps_the_config_entries_it_does_not_know`, `capsule-core/src/sidecar/library_config/tests.rs::a_config_is_written_as_it_was_before`, `capsule-cli/tests/unfinished_library.rs::a_lost_config_is_written_again_on_request`.
- A library that was not finished, :rule[L20]: `capsule-library/src/library/remains/tests.rs::whatever_a_cut_leaves_of_a_new_library_is_finished`, `a_folder_with_anything_else_in_it_is_left_alone`, `a_catalog_that_lists_a_photo_is_not_an_unfinished_librarys`, `capsule-cli/tests/unfinished_library.rs::a_library_whose_making_was_cut_off_is_finished_by_init`. Not tested here: the order of the flushes, under a real power cut.
- The month folder, :rule[L14]: `capsule-library/src/lifecycle/import/tests.rs::a_capture_time_comes_from_the_first_that_has_one`, `capsule-library/src/lifecycle/import/tests.rs::a_photo_without_a_time_of_its_own_is_dated_by_its_file`.
- Names under `media/`, :rule[L16]: `capsule-library/src/library/media_name/tests.rs::one_dot_is_an_original_whatever_its_ending`, `capsule-library/src/library/media_name/tests.rs::every_name_capsule_writes_has_two_dots`, `capsule-cli/tests/import_round_trip.rs::awkward_names_come_through_a_copying_import`, `capsule-cli/tests/import_round_trip.rs::awkward_names_come_through_a_moving_import`, `capsule-cli/tests/import_round_trip.rs::awkward_names_come_through_a_relocating_import`.
- A file in the way, :rule[L17]: `capsule-library/src/lifecycle/import/stream_tests.rs::a_staged_original_replaces_no_other_file`, `capsule-library/src/lifecycle/sync_apply/tests.rs::an_original_already_under_the_assets_name_is_kept_only_when_it_is_the_signed_one`, `capsule-library/src/lifecycle/backup/tests.rs::a_restore_sets_a_damaged_original_without_a_chain_aside_and_goes_on`.
- Refused records: `capsule-library/src/lifecycle/album/tests.rs::a_refused_authority_survives_every_write_of_the_keystore`, `capsule-library/src/lifecycle/album/tests.rs::an_undecodable_seed_survives_every_write_of_the_keystore`, `capsule-library/src/lifecycle/open/tests.rs::a_refused_directory_is_set_aside_before_it_is_replaced`.
- Rebuild: `capsule-library/src/library/rebuild/tests.rs::hidden_survives_index_loss_on_a_real_signed_library`.
- Eviction: `capsule-library/src/library/cache/tests.rs::sweep_deletes_cache_files_and_rows_but_not_canonical_media`, `capsule-library/src/library/cache/tests.rs::a_copied_library_sweeps_its_own_files_and_no_other`, `capsule-library/src/lifecycle/integrity/tests.rs::a_repaired_import_is_never_the_sweeps_to_take`, `capsule-library/src/lifecycle/sync_apply/tests.rs::an_asset_this_device_made_is_its_own_when_adopted_again`, `capsule-cli/src/restore/tests.rs::a_cache_fetch_brings_evicted_originals_back`, `capsule-cli/src/restore/tests.rs::a_cache_fetch_brings_a_trashed_original_back`, `capsule-sdk/src/cache_budget/tests.rs::class_change_mid_session_replans_without_dropping_pinned_or_owned`.
- Not tested: exclusion from operating-system backup on any platform, and the filesystem probe on a real network mount.

## Gaps

The capture date in a video's container [#1908](https://github.com/Capsulsaurus/Capsule/issues/1908), backup exclusion [#1380](https://github.com/Capsulsaurus/Capsule/issues/1380), Free Up Space [#1297](https://github.com/Capsulsaurus/Capsule/issues/1297). A library cannot be opened read-only, as from a snapshot or a read-only disk, because every open writes to it [#2044](https://github.com/Capsulsaurus/Capsule/issues/2044).
