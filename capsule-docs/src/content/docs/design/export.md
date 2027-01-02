---
title: Export
description: The plaintext export of assets and albums to a folder or archives any tool can read
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c24381e8ea406a9fdea57d15ba838f3edaf5a4efb01da2014bace1af7c20e6cf
  basis: sha256:d5695e1691911bb5087ff186b84f02816620d8526182be116495da17c6ccfef2
governs:
  - capsule-library/src/export.rs
  - capsule-library/src/export/**
  - capsule-core/src/media/rendition.rs
  - capsule-cli/src/export.rs
  - capsule-cli/src/cli/export.rs
  - capsule-cli/src/edit_folder.rs
  - capsule-cli/src/cli/edit_folder.rs
  - capsule-app/src/edit_folder.rs
  - capsule-desktop/src/window/edit_folder.rs
  - capsule-library/src/import/archive.rs
  - capsule-library/src/import/importers/capsule_export.rs
---

A user who cannot leave with their photos in ordinary files does not own them, so export is the user's own plaintext, written where they choose, in formats any tool reads. `capsule export` does it today; the apps and the web client do not yet ([#1810](https://github.com/Capsulsaurus/Capsule/issues/1810)). It is not a backup: it carries no keys, provenance or signatures, and Capsule does not restore from it ([](/design/backup-recovery/#backup-artifact)). Importing one makes new assets, with the metadata that left ([](#reading-an-export-back)).

## Threat

Export crosses the boundary of everything else here: what leaves is plaintext. It can disclose more than the user meant, a home location or a hidden photo. It can write outside the chosen place if names come from metadata, and it can look complete when it is not. And **an original exported byte for byte carries whatever its file embeds**, EXIF location and camera serial included, whatever the options say.

## Trust Boundary

:::rules[What may leave]{complete}

T1. The strip follows [](/design/metadata/privacy/), strict by default. Every opt-in is chosen for one export and never stored. Two presets exist: share, the strict default, and archive, which keeps every row for a user moving their own library. The report says what was stripped.

T2. An export writes no ciphertext and changes no asset, metadata or provenance. Decryption is on the device, and the server sees only the fetches a viewer would make.

T3. A remote original is verified against its content address before its plaintext is used, and every original's plaintext against its signed digest while it is written. An entry that fails is never left looking complete.

T4. A name from metadata is used only once it is known to be one plain name (:rule[N4]), so nothing is written outside the destination.

T5 (planned #1614). Renditions of bytes that came from elsewhere decode only where [](/design/clients/#sandboxed-decoder) allows.

T6. Hidden assets are left out, with the other files of their stacks and the files attached to them, unless included for this one export. Trashed assets are never exported. One the user named is refused aloud, and one a wider choice would take in is not part of it. One hidden or trashed since the plan is left out at the run and reported.

:::

## Design

One Rust implementation in `capsule-library` plans, renders, names, writes and resumes. It writes to a folder on a file system, and the CLI drives it. An app or a browser would supply another place to write and nothing else.

```mermaid title="Export"
flowchart LR
    opts["Options"]:::client --> plan["Plan: names, parts,<br/>refusals, warnings"]:::accent
    plan -->|run| entry["Verify, strip,<br/>write one entry"]:::client
    entry --> journal["Journal"]:::store
    journal -->|next| entry
    journal -->|last| sums["Checksums and manifest"]:::accent
```

:::rules[Planning]{complete}

A1. Planning is pure over the library and the options. It fixes every entry, name, part and total, and reports refusals and warnings, before a byte is written. A run executes a plan, and a dry run is a plan alone.

A2 (planned #1810). The apps and the web client export through the same implementation. No client re-implements any of it. The read-only web client exports too, since an export is a read.

A3. A kind or size the build cannot produce is refused at planning and never replaced by another. So is a rendition of a guest's file that no decoder outside the program may read (:rule[design/thumbnails#B5]). The run asks the bytes again, and the file still leaves as the original.

:::

## Options

The table is closed. `original` writes the imported time and place, `current` the user's corrections of them. The bytes of an original are the imported ones either way. The table's defaults are the share preset's. The archive preset keeps file names, regions and the full location, writes both sidecars, and makes a folder per album.

A rendition keeps the photo's own colour profile. TIFF and conversion to sRGB are not offered yet ([#1811](https://github.com/Capsulsaurus/Capsule/issues/1811)), and JPEG XL refuses a photo whose profile does not describe sRGB. A grey photo's profile is never put into a rendition, which is RGB: one with sRGB's tones becomes plain sRGB, and any other is refused.

| Option                | Values                                                                             | Default                      |
| --------------------- | ---------------------------------------------------------------------------------- | ---------------------------- |
| Scope                 | assets, albums, a smart album or search result, a date range, the whole library    | the selection                |
| Version               | `original`, `current`                                                              | `current`                    |
| Kind                  | `original`, `jpeg`, `png`, `jxl`                                                   | `original`                   |
| Quality (JPEG, JXL)   | low, medium, high, maximum                                                         | high                         |
| Size (renditions)     | full; at most a width, a height or a long edge, in pixels                          | full                         |
| Video                 | `original`                                                                         | `original`                   |
| Paired files          | together, still only                                                               | together                     |
| Stacks                | all members, primary only                                                          | all members                  |
| Hidden assets         | excluded, included                                                                 | excluded                     |
| File names            | `original`, `title`, `sequential` with a prefix, `id`                              | `original`                   |
| Subfolders            | `none`, `album`, `month` (`YYYY/MM`), `day` (`YYYY-MM-DD`), or an album and a date | `none`                       |
| Sidecars              | none, XMP, JSON, both                                                              | none                         |
| Metadata fields       | title and caption, labels, rating, people (regions)                                | all but people               |
| Location              | strip, coarse (1,000 metres), full                                                 | coarse                       |
| Container             | folder, `zip`, `tar` (POSIX pax), `tgz`                                            | `zip` for more than one file |
| Split size (archives) | none, or any size in MB or GB                                                      | 4 GB                         |

:::rules[Options]{complete}

O1. The plan counts the originals whose place came from the file itself, and the run warns before it starts. It also says how many videos leave as they came in, because nothing reads a place out of a video. A search that was read otherwise than typed, or that stopped early, is a warning too, since a misspelt exclusion excludes nothing. Removing what a file embeds needs a rendition kind, whose output carries its colour profile and no other metadata.

O2. A Live Photo's still and clip, and a RAW and its JPEG, form one file group: one folder, one archive part, never split. They share one name stem, unless they were imported under names with two. "Still only" drops the clip, and "primary only" keeps each stack's primary.

O3. Coarse location is the grid of [](/design/metadata/privacy/#coarse-location). Strip removes location from the sidecars. A rendition never holds one.

O4 (planned #991). The user's exclusion zones apply to an export as to a share.

O5 (planned #1291). Where the library has edits, `current` renders them and `original` stays byte-identical.

O6 (planned #907). Video can be exported as a rendition. Until then it is exported as the original.

O7. HEIC output is not offered, because its encoders are LGPL-3.0, which a static artifact may not link (:rule[design/licensing#L1]).

:::

## File and Folder Names

:::rules[Names]{complete}

N1. One plan always gives the same names. An original that leaves under its imported name (:rule[N2]) has exactly that name, in the same case and with the same ending, or with none if it has none. There are two exceptions: a name the destination cannot hold (:rule[N4]) and a name that is taken (:rule[N5]). The plan and the report list each original that has another name than it was imported with, and why. A rendition keeps what is before the ending and has the ending of its kind. Under any other name an original has the ending of its content type.

N2. `original` is the imported file name, or the capture time as `YYYY-MM-DD_HHMMSS` when none is recorded or the name may not leave. The share preset uses the capture time unless this export keeps the names.

N3. `title` is the first line of the caption, or else `original`. `sequential` is the prefix with a zero-padded counter, oldest first. `id` is the asset id.

N4. A name is NFC and UTF-8. An imported name is written as it is where the destination can hold it. An archive, a network drive and a Windows filesystem (FAT, exFAT, NTFS) hold a name that every common system takes. A folder on a Unix filesystem holds any other too, but for one with a `/`, a `\`, a control character or a character that turns text around. No name of more than 220 bytes is held, so that the endings of its sidecars fit. In a name that is not held, and in any that is not an imported one, each of `<>:"/\|?*` and every control character becomes `_`, trailing dots and spaces and Windows device names are escaped (`nul.txt` is `nul_.txt`), and a stem or folder is cut to 220 bytes at a character boundary, so that a counter and extensions still fit the 255 a file system takes. No name is absolute, contains `..` or is a link.

N5. Collisions are resolved in plan order, and neither case nor the way an accent is written tells two names apart. A later one gains a space and `(2)`, then `(3)`, before its ending, shared by a file group. Imported names are compared whole, so `a.jpg` and `a.png` both stay. Names that Capsule makes up are compared without their extension. No two files of a plan have one path, sidecars, the checksums and the manifest included.

N6. A folder is a sanitized album name, or a date from the effective capture time in the asset's own offset. An asset is written once. A photo in several albums is written once per album when folders are albums, and else once. A copy of the whole library that is not in album folders lists every album in the JSON sidecar, and any other export only the asset's own.

N7. A file's modification time is its effective capture time, in a ZIP as the UTC extended timestamp and the DOS field.

:::

## Sidecars

:::rules[Sidecars]{complete}

S1. A sidecar is made from the stripped copy and never from the library's own.

S2. XMP is `{stem}.xmp`, or `{name}.{ext}.xmp` where two photos share a stem or the user's own file has the first name. Where a file of the user has that one too, XMP is `{name}.{ext}.capsule.xmp`, for which other programs do not look. The plan and the report count the photos with such a file. A file that is attached to the photo never gives way to it (:rule[S4]). It carries caption, title, labels, rating, effective capture time, location and, when kept, regions as Metadata Working Group regions.

S3. JSON is `{name}.{ext}.json`, or `{name}.{ext}.capsule.json` where a file of the user that is attached to the photo has the first name (:rule[S4]). Of a photo with an attached `.json`, no file gets the name `{name}.{ext}.capsule`, because the second name would be that of its sidecar. It is a `capsule-export-sidecar/v1` object: asset id, imported and effective capture times, what the imported one was taken from, caption, labels, rating, location with its precision in metres, albums, stack, kept regions and the plaintext digest. The format is its first key.

S4. Another program's files attached to a photo leave beside its original as they are, under their imported names. Where that name would not say which photo a file is of, it is named after the photo, so `a.jpg.dop` goes with `a (2).jpg` as `a (2).jpg.dop`. That is a rename the report lists (:rule[N1]). These files are named before the XMP and the JSON that Capsule writes, because another program looks for its file under the name it gave it. Only an attached `a.jpg.capsule` gives way where the photo has a `.json` of the user too (:rule[S3]): it gets another name of :rule[design/organization#F2], and the report lists it. An import attaches the file again, and the options for what these sidecars hold do not touch them (:rule[design/organization#F6]).

:::

## Archive Format

Archives are written with `zip`, and its directory parser reads them (:adr[0055]).

:::rules[Archives]{complete}

Z1. A ZIP follows PKWARE APPNOTE 6.3.10 and is written front to back with no seek. Media is stored, sidecars and the manifest may be deflated, and every entry has a data descriptor. Entries are regular files, with no encryption, symlink or executable mode.

Z2. ZIP64 is used from the all-ones value of each field and not past it: an entry of `0xFFFFFFFF` bytes or more, a part with 65,535 entries or more, or any offset of `0xFFFFFFFF` or more.

Z3. Each part is a complete archive with its own directory, named `{name}-001.zip` and so on, and never a spanned ZIP. A single one is `{name}.zip`. Sizes are decimal, so a 4 GB part fits FAT32.

Z4. A part closes before an entry or file group that would pass its size, and at 250,000 entries in any case, which bounds memory. A file group larger than the size gets its own part, which the plan reports. Nothing foretells how well a rendition compresses, so planning counts its raw pixels.

Z5. One plan writes the same order, names and bytes, however often it is stopped. The export time in the manifest is the plan's.

:::

## Manifest and Checksums

:::rules[Integrity record]{complete}

M1. Every export carries `SHA256SUMS` in GNU coreutils format, so it can be checked without Capsule.

M2. `capsule-export.json` holds the format version, the options but for what was chosen and whether hidden photos were included, the time, the part index and count and, for each entry, its path, asset id, role in its group, size, SHA-256, the provenance head it was written from and what was stripped.

M3. Both are the last entries of each part. In a folder they are written last, through a rename, so their presence means the export is complete.

:::

## Resumable Export

:::rules[Jobs]{complete}

R1. A run is a job with a UUIDv7, kept in the library with its plan, options and a journal of finished entries. It can be listed, resumed and cancelled, and is deleted when finished or cancelled.

R2. A folder export writes through a temporary name, always into a new file. Resume skips each journaled file whose size still matches. It first removes the temporary an earlier run left, which can be a second name of a finished file.

R3. An archive resumes by part. A finished part whose size still matches is never rewritten. An unfinished one is written again from its start, so at most one part is lost. A journal entry that this version does not know refuses the resume, and listing jobs changes none.

R4. An entry that fails midway cannot be taken back from a streamed archive, so the part is rewritten without that asset and the asset is reported. A folder deletes the temporary.

R5. An asset that changed since planning is written as it is, with that head in the manifest. One deleted since is skipped and reported.

R6. A remote original is verified in a staging file before its entry starts. The cost is one asset of disk, and a failed fetch touches no archive. A lost connection or sign-in, or a server that is down or limits the rate, would fail every later fetch too and stops the run in a resumable state. A server that is there and fails on one original, with a `500`, fails that asset alone.

R7. No original is held in memory unless it is decoded for a rendition. Beside that, memory holds the plan, which grows with the number of files, and one part's directory.

R8. Progress is one set of typed events for every client: planned, entry started, bytes written (at most ten a second), entry finished with its outcome, part finished with its digest, and finished.

R9. Fetches run as user-requested originals, so a metered path asks first ([](/design/networking-admission/)).

R10. Stopping, by an interrupt or by the caller, leaves the job resumable. Cancelling a job forgets it and leaves its finished files where they are.

R11. A full destination stops the run in a resumable state.

R12. An export writes over no file, on its first run or a resumed one. One in the way stops it in a resumable state. The only file it replaces is its own, which a killed run left: one whose digest the journal announced before the file got its name, or whose every byte begins the file it writes. A finished file gets its name in one step that fails when the name is taken. A file system with neither such a rename nor hard links, as some exFAT and network drives, has no such step: there a file that appears between the look and the rename is replaced.

:::

## Command Line

:::rules[The export command]{complete}

L1. `capsule export` reaches every option, and `resume`, `list` and `cancel` act on jobs. A dry run prints entries, bytes, parts, refusals, renamed originals and warnings, and writes nothing. The backup artifact is another command.

L2. `--json` prints one report on standard output: job, outcomes, renamed originals and what was stripped.

L3. Progress goes to standard error. Plain progress is what every long command shows ([](/design/apps/shared/client-logs/#what-the-terminal-shows)), and JSON progress is one of the events of :rule[R8] per line.

L4. The exit status is non-zero when anything was refused or failed. A resumed job exits as an uninterrupted one would, and a run cut off before it could stop exits as a partial one.

:::

## Edit Folder

A program that edits photos must not work inside the library, because a changed original no longer matches its signature. So `capsule edit-folder send` copies photos to a folder, which can be on a drive that another computer opens, and `capsule edit-folder collect` brings back what was made there. The program knows nothing of Capsule: files are matched by name.

:::rules[Edit folder]{complete}

E1. A send writes what an archive export of the same photos writes into one folder, without the JSON: each original under its imported name, the current version of each file attached to it, and an XMP. Its names are always those that every common system takes (:rule[N4]), because another computer opens the folder. Hidden photos need their option, and trashed ones never leave (:rule[T6]). An original that is not on this device is reported and not fetched. No two photos there have names that differ in their endings alone, unless they are a pair such as a RAW and its JPEG. So `IMG_1.NEF` and an unrelated `IMG_1.JPG` become `IMG_1.NEF` and `IMG_1 (2).JPG`, and what is made of one is not taken for the other's.

E2. `capsule-edit.json` in the folder says for each file which asset it is, what it is, and the digest it was written or collected with. Of a sent photo that came back changed it also names the asset that became. The library keeps nothing of an edit folder, so the folder can be renamed, moved or deleted. The record is written before the files, so that the folder has no file it does not name. A path in it is only compared, unless it is one plain name. A record of a later version is refused and left as it is.

E3. Neither command writes over a file or removes one, but for the record and its own temporary file. A temporary file is always a new one, so a link that another computer put under its name is removed and not followed. A send into a folder that has files and no record is refused, but for files that are hidden or that an operating system writes for itself. So is one into the library.

E4. Both can be repeated. A send writes the files of the chosen photos that are not in the folder, which also finishes one that was cut off, and gives new photos names that are free. A file that is there stays as it is, whatever changed in the library since. A file attached to a photo after the photo was sent is written by the next send of the photo. Where the folder has one of that name with other bytes than the current version, the report names it as `differing`, and it stays.

E5. A collect judges a file by its bytes. One with the digest in the record is unchanged, as long as this library has what the record names: the asset with that digest, and for a sidecar that it is attached. Otherwise the file is collected as if there were no record of it. So a folder that was collected into a library which was then restored from an older copy, or into another library, is never taken for done. What was deleted here for good, itself, the photo it was attached to, or what a sent photo came back as, is not collected again while its bytes are the same, and the report names it as `deleted`. A large picture is not read again while its size and modification time are as they were. The record is written last. Without it, the next collect finds each picture and each current sidecar in the library by its digest, takes none twice, and finishes a stack that was not made yet. An edit whose stack could not be written is in the library and does not count as collected: the report names it under `failed` with the reason and its `asset`, the record leaves it out, and the next collect stacks it. So it does where the record of an earlier version has such an edit as collected. An edit that a person took out of its stack, or whose photo they took out of it, stays apart.

E6. A picture or a video that the record does not name, or that has changed since it was collected, is of the photo with the longest stem that its name begins with, where neither a letter nor a digit follows. So `IMG_1_DxO.jpg` is of `IMG_1.nef` and not of `IMG_10.nef`. Of photos with one stem it is the one whose whole name it begins with, else one of the same kind, and of one stack the RAW. A record whose spelling is not in the folder also stands for the one file there that differs from it in case or in how an accent is written. It is imported into the photo's album and joins the photo's stack, or a new one that the photo stands for. Where its file has no capture time it has the photo's, and it has the user's correction of it. The edit of a hidden photo is hidden from its first signed record on.

E7. A photo that was sent and came back with other bytes never replaces the original. It is imported as a picture of its own in the same stack, and the report says so.

E8. A sidecar that changed becomes the newest version of the attached file it was (:rule[design/organization#F4]), also when it has the bytes of an older version. A new one is attached to the picture it is named after by :rule[design/organization#F2], under the name it would have in the library. The XMP that Capsule wrote is taken only once another program has changed it. One with the last name of :rule[S2] never is: the file with the usual name is the user's, and a changed one of Capsule's is reported and left. Nothing in a sidecar is read, so a rating or a caption set elsewhere does not become the photo's.

E9. A file that is still written is left for the next collect. That is one that changes while the collect waits, three seconds unless told otherwise, or while it is read, and an empty file, a JPEG, a PNG or a TIFF without its end, and a file whose name ends in `.part`, `.partial`, `.tmp`, `.crdownload` or `~`.

E10. A file of no photo, or of several that nothing tells apart, is reported and left. So is one whose photo is in the trash or not in this library, and a picture that is in the trash already. A link is reported and not followed, as is anything else that is no plain file. The exit status is non-zero when anything was left or failed. Both commands have `--json` and `--dry-run`.

E11. An app runs the same two operations beside the user's work, one run at a time and none during an import, and the photos are looked through and culled meanwhile (:rule[design/import/pipeline#E7]). It shows how far a run is, and a run can be stopped. A send that is stopped drops the photo it is copying, and a collect finishes the file it is at. The next run goes on. A send writes the metadata a photo has when its turn comes, and notes it in the record first. What is sent is the photos that are selected, or all that the shown list is of. A list of the picks leaves out the frames of a burst that are no picks.

E12. An app can list the photos that are out: those that were sent and have no result in their stack, did not come back changed, and are not in the trash. It remembers the folder for each library in the user's settings on that computer, and not in the library.

:::

## Reading Archives

:::rules[Hostile archives]{complete}

D1. A reader treats every archive as hostile. Names are cleaned, are only compared and shown, and never reach the file system. An entry must inflate to exactly the size and checksum the directory declares, one declared empty included. Entries are streamed and never extracted to disk by the archive library. An encrypted entry, a link and an unknown compression method are reported, and an archive that names two entries alike is refused. The Takeout importer reads parts in place this way.

:::

## Reading an Export Back

A user who leaves an account exports, registers another and imports the folder. `capsule import` recognises the export without being told. An archive is extracted first.

:::rules[Reading back]{complete}

I1. An import reads each JSON sidecar, under either name of :rule[S3], and gives the photo beside it what it says: caption, labels, rating, regions and stack. The imported capture time and the place are used where the file has none of its own (:rule[design/import/pipeline#A1]). An imported time that only stood in for a capture time (:rule[design/metadata#A11]) still does. A corrected time that differs from the imported one becomes the user's correction again. So does a place in full precision that differs from the file's own. A coarse place corrects nothing. Of a photo that lies in several folders one copy is imported, and a correction made only on another copy is taken; of two corrections, that of the imported copy stands. A sidecar has one place and does not say whether it is a correction. So where the file has no place of its own, a full-precision place of the imported copy stands, even if only another copy was corrected. A full-precision place that is not taken is logged, without its coordinates. A coarse one is dropped without a log.

I2. The sidecars, their XMP twins, the manifest and the checksums are not imported. Each is recognised by what it holds and never by its name alone, so another program's `.xmp` or `.json` beside a photo is a file like any other. Where a photo has a JSON sidecar under the second name of :rule[S3], a file with the first is the user's whatever it holds, because Capsule gives the second only then. Where there is a file `a.jpg.capsule`, `a.jpg.capsule.json` is the sidecar of that one and not of `a.jpg`. A user can attach an XMP that an export once wrote, which begins as a twin does, so the role in the manifest (:rule[M2]) tells the two apart. No manifest lists the photo's sidecar in a folder copied out of an export, or where the manifest of a later part replaced it. There an XMP that a manifest lists as an original or a rendition is still imported. Any other that begins as Capsule's does is taken for the twin if it is the only such one beside the photo. A file with the last name of :rule[S2] is then the twin, because only Capsule gives that name. Of two others both are imported, because an export writes one twin at most and nothing says which is the user's. A manifest that a failing source keeps from being read counts as none that lists the photo's sidecar, but of two such files neither is imported until it reads. The report names the manifest, gives the reason, and says that an attached XMP may have been left out. A file of these kinds that has a sidecar of its own was an original, and is imported. An export with XMP sidecars alone is not read back: its XMP files are imported like any other.

I3. A sidecar whose photo is not there is reported, with its XMP twin. So is one that is damaged or has a later format, with its XMP twin, and its photo is imported without it. One that a failing disk keeps from being read is reported too, and its photo is not imported until it reads (:rule[design/import/pipeline#S10]). The sidecar of a photo the user left out is reported as left out.

I4. The files that were one stack are one again, whatever their names say. The album names are not used, since an import invents no album: a folder per album, which the archive preset writes, becomes the albums again with `--folders-as-albums` ([](/design/import/pipeline/#folders-as-albums)).

I5. A sidecar does not say whether a value was stripped, was removed by the user or never existed. So a caption, keyword, rating or place that the user removed, and that the file itself embeds, comes back.

:::

## Validation

- The edit folder: :rule[E1]: `capsule-library/src/export/edit/tests.rs::photos_that_are_no_pair_get_names_that_differ_before_the_ending`, `capsule-library/src/export/edit/tests.rs::photos_leave_under_their_own_names_with_their_files_and_an_xmp`, `capsule-library/src/export/edit/tests.rs::a_hidden_photo_leaves_only_when_that_is_asked_for`. :rule[E2]: `capsule-library/src/export/edit/collect/tests.rs::a_renamed_folder_still_knows_its_photos_and_another_has_no_record`, `capsule-library/src/export/edit/tests.rs::a_record_is_never_a_way_out_of_the_folder`, `capsule-library/src/export/edit/tests.rs::a_record_of_a_later_version_is_refused_and_left`. :rule[E3]: `capsule-library/src/export/edit/tests.rs::a_link_under_the_name_of_the_records_temporary_is_not_followed`, `capsule-library/src/export/edit/tests.rs::a_folder_with_other_files_and_one_in_the_library_are_refused`, `capsule-cli/tests/edit_folder.rs::picks_go_out_and_the_edits_come_back_to_their_photos`. :rule[E4]: `capsule-library/src/export/edit/tests.rs::a_file_attached_since_the_first_send_is_sent_and_one_that_differs_is_named`, `capsule-library/src/export/edit/tests.rs::sending_again_writes_nothing_and_more_photos_get_names_that_are_free`, `capsule-library/src/export/edit/tests.rs::a_send_that_was_cut_off_is_finished_by_the_same_command`. :rule[E5]: `capsule-library/src/export/edit/collect/tests.rs::an_edit_that_could_not_be_stacked_is_told_of_and_stacked_by_the_next_collect`, `capsule-library/src/export/edit/collect/tests.rs::an_edit_that_an_earlier_version_noted_without_its_stack_is_stacked`, `capsule-library/src/export/edit/collect/tests.rs::an_edit_that_was_taken_out_of_the_stack_stays_out`, `capsule-library/src/export/edit/collect/tests.rs::what_was_deleted_for_good_does_not_come_back`, `capsule-library/src/export/edit/collect/tests.rs::a_collected_file_whose_row_was_refused_is_not_stored_twice`, `capsule-library/src/export/edit/collect/tests.rs::what_two_albums_got_without_a_row_is_stored_twice_in_neither`, `capsule-library/src/export/edit/collect/tests.rs::an_older_library_that_was_restored_gets_what_it_does_not_have`, `capsule-library/src/export/edit/collect/tests.rs::a_file_that_was_detached_is_not_said_to_be_attached`, `capsule-library/src/export/edit/collect/tests.rs::a_collect_that_was_cut_off_is_finished_and_doubles_nothing`, `capsule-cli/tests/edit_folder.rs::a_killed_collect_is_finished_by_the_same_command`. :rule[E6]: `capsule-library/src/export/edit/collect/tests.rs::the_edit_of_one_photo_never_goes_to_another_with_its_stem`, `capsule-library/src/export/edit/collect/tests.rs::two_names_that_differ_in_case_alone_are_two_files`, `capsule-library/src/export/edit/collect/tests.rs::an_edit_is_hidden_from_its_first_record_on`, `capsule-library/src/export/edit/collect/tests.rs::a_finished_picture_is_stacked_with_the_photo_it_was_made_of`, `capsule-library/src/export/edit/collect/tests.rs::two_photos_of_one_name_each_get_their_own`, `capsule-library/src/export/edit/collect/tests.rs::a_raw_and_its_jpeg_are_one_and_the_edit_joins_their_stack`, `capsule-library/src/export/edit/collect/tests.rs::an_edited_photo_has_the_time_of_its_photo`, `capsule-library/src/export/edit/collect/tests.rs::the_edit_of_a_hidden_photo_is_hidden`. :rule[E7]: `capsule-library/src/export/edit/collect/tests.rs::a_changed_original_replaces_nothing`. :rule[E8]: `capsule-library/src/export/edit/collect/tests.rs::a_changed_sidecar_is_a_new_version_also_when_it_goes_back`. :rule[E9]: `capsule-library/src/export/edit/collect/tests.rs::an_empty_file_and_one_with_a_temporary_name_wait`, `capsule-library/src/export/edit/collect/tests.rs::a_file_that_is_still_written_waits_for_the_next_collect`, `capsule-library/src/export/edit/whole/tests.rs::a_tiff_has_its_directory_and_every_strip_in_either_byte_order`. :rule[E10]: `capsule-library/src/export/edit/collect/tests.rs::a_link_is_named_and_not_followed`, `capsule-library/src/export/edit/collect/tests.rs::a_file_of_no_photo_is_named_and_left`, `capsule-library/src/export/edit/collect/tests.rs::a_picture_that_was_thrown_away_does_not_come_back`, `capsule-library/src/export/edit/collect/tests.rs::a_result_of_a_pair_that_is_not_in_this_library_has_no_photo_here`, `capsule-cli/tests/edit_folder.rs::what_is_left_behind_makes_the_command_exit_as_a_partial_one`. :rule[E11]: `capsule-app/src/edit_folder/tests.rs::a_flag_is_saved_while_a_collect_watches_and_it_can_be_stopped`, `capsule-app/src/edit_folder/tests.rs::a_send_that_is_stopped_keeps_what_is_there_and_the_next_goes_on`, `capsule-library/src/export/edit/collect/tests.rs::a_collect_that_is_stopped_keeps_what_it_has_and_the_next_goes_on`, `capsule-library/src/export/edit/tests.rs::a_photo_that_changes_during_a_send_leaves_as_it_is_then`, `capsule-app/src/edit_folder/tests.rs::a_photo_that_cannot_be_copied_is_named_and_the_rest_is_sent`, `capsule-desktop/src/browse/tests.rs::what_is_sent_is_what_the_list_is_of`. :rule[E12]: `capsule-library/src/export/edit/tests.rs::a_photo_is_out_until_its_picture_or_a_change_of_it_came_back`, `capsule-app/src/edit_folder/tests.rs::the_folder_is_remembered_for_each_library_and_outside_of_it`. Through the window: `capsule-desktop/tests/smoke.rs::photos_go_to_an_edit_folder_and_what_was_made_of_them_comes_back`. No editor has been run against it.

- Reading back: :rule[I1]: `capsule-cli/tests/import_round_trip.rs::an_export_imported_into_another_library_brings_its_metadata`, `capsule-library/src/import/importers/capsule_export/tests.rs::an_export_is_its_photos_and_what_the_sidecars_say_of_them`, `capsule-library/src/import/importers/capsule_export/tests.rs::a_value_that_cannot_be_kept_is_dropped`, `capsule-library/src/import/importers/capsule_export/tests.rs::an_exported_stand_in_date_stays_one`, `capsule-library/src/import/enrichment/archive_tests.rs::an_exported_value_that_is_the_files_own_corrects_nothing`, `capsule-library/src/import/enrichment/archive_tests.rs::a_correction_on_the_copy_that_is_not_imported_is_kept`, `capsule-library/src/import/enrichment/archive_tests.rs::a_place_only_another_copy_has_is_dropped_and_logged_without_a_fix_in_the_file`. :rule[I2]: `capsule-library/src/import/importers/capsule_export/tests.rs::a_file_that_only_looks_like_the_exports_is_kept`, `capsule-library/src/import/importers/capsule_export/tests.rs::a_file_with_a_sidecar_of_its_own_is_an_original`, `capsule-library/src/import/importers/capsule_export/tests.rs::the_manifest_tells_an_attached_xmp_from_the_exports_own`, `capsule-library/src/import/importers/capsule_export/tests.rs::without_a_manifest_an_xmp_is_left_out_only_when_it_is_alone`, `capsule-library/src/import/importers/capsule_export/tests.rs::a_manifest_that_a_failing_source_keeps_from_being_read_is_reported`, `capsule-library/src/import/importers/capsule_export/tests.rs::two_xmp_files_wait_for_a_manifest_that_does_not_read`, `capsule-library/src/import/record/tests.rs::a_run_records_the_notes_and_the_unreadable_files_of_its_plan`, `capsule-library/src/lifecycle/attachments/tests.rs::an_attached_xmp_that_capsule_once_wrote_comes_back`. :rule[I3]: `capsule-library/src/import/importers/capsule_export/tests.rs::a_sidecar_that_describes_nothing_or_cannot_be_read_is_reported`, `capsule-library/src/import/importers/capsule_export/tests.rs::a_photo_whose_sidecar_does_not_read_is_not_imported`. :rule[I4]: `capsule-library/src/import/importers/capsule_export/tests.rs::a_stack_is_put_together_again`, `capsule-cli/tests/import_round_trip.rs::two_exported_stacks_with_equal_sidecars_stay_two`. :rule[I5] is not tested.

- Reading: `capsule-library/src/import/archive/tests.rs::an_entry_that_is_not_what_it_declares_is_refused`, `capsule-library/src/import/archive/tests.rs::names_never_leave_the_archive_and_never_merge`, `capsule-library/src/import/archive/tests.rs::arbitrary_bytes_never_panic`.

- Attached files: :rule[S3] and :rule[I1]: `capsule-library/src/lifecycle/attachments/tests.rs::the_users_json_keeps_its_name_and_capsules_is_still_read`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_with_the_other_name_of_capsules_json_is_not_lost`, and with :rule[I2]: `capsule-library/src/import/importers/capsule_export/tests.rs::a_json_sidecar_is_known_under_both_of_its_names`, `capsule-library/src/import/importers/capsule_export/tests.rs::the_other_name_of_a_json_sidecar_can_be_the_usual_one_of_a_file`. :rule[S2] and :rule[S4]: `capsule-library/src/lifecycle/attachments/tests.rs::the_users_files_keep_their_names_beside_capsules_xmp`, `capsule-library/src/lifecycle/attachments/tests.rs::the_users_xmp_follows_a_photo_with_another_name_before_capsules`, `capsule-library/src/export/edit/collect/tests.rs::the_settings_of_a_raw_beside_its_jpeg_keep_their_name_and_come_back`, and read back, :rule[I2]: `capsule-library/src/import/importers/capsule_export/tests.rs::capsules_xmp_is_known_by_its_own_name_and_a_numbered_one_is_the_users`. :rule[S4]: `capsule-library/src/lifecycle/attachments/tests.rs::an_export_writes_the_files_beside_their_photo_and_an_import_takes_them_back`, `capsule-library/src/lifecycle/attachments/tests.rs::an_exported_file_is_named_after_its_photo`.
- Names: `capsule-library/src/export/names/tests.rs::a_component_is_a_name_every_file_system_takes`, `no_text_leaves_its_folder`, `names_that_differ_in_case_alone_are_the_same_name`, `an_imported_name_is_kept_where_the_target_holds_it` and `an_archive_and_a_windows_filesystem_take_portable_names` in the same file, and `capsule-library/src/export/tests.rs::every_selection_and_scheme_has_its_names`, `capsule-library/src/export/tests.rs::an_archive_gives_originals_the_names_they_came_with`, `capsule-library/src/export/tests.rs::a_name_that_is_taken_is_said_to_be`, `capsule-cli/tests/import_round_trip.rs::awkward_names_come_through_a_copying_import`.
- What leaves: `capsule-library/src/export/tests.rs::the_share_preset_takes_away_what_the_archive_preset_keeps`, `capsule-library/src/export/tests.rs::hidden_and_trashed_photos_stay_unless_the_hidden_ones_are_asked_for`, `capsule-library/src/export/tests.rs::a_file_of_a_hidden_stack_stays_too`, `capsule-library/src/export/tests.rs::a_rendition_is_smaller_and_what_cannot_be_rendered_is_refused`, `capsule-library/src/lifecycle/drops/tests.rs::an_exported_avif_of_a_guest_reaches_no_platform_decoder`.
- Groups and parts: `capsule-library/src/export/tests.rs::a_pair_shares_one_name_and_one_archive`, `capsule-library/src/export/tests.rs::no_two_files_of_a_plan_share_a_path`.
- Formats: `capsule-library/src/export/archive/tests.rs::a_zip_streams_its_entries_and_keeps_both_times`, `a_zip_of_more_entries_than_the_old_field_holds_is_read_back` and `a_tar_keeps_long_names_and_old_dates` in the same file. `archives_past_four_gigabytes_open_in_other_tools` there writes 8 GiB and is run by hand: Info-ZIP, 7-Zip and Python read the result.
- Damage and interruption: `capsule-library/src/export/tests.rs::a_damaged_original_is_in_no_archive_and_the_rest_is`, `capsule-library/src/export/tests.rs::a_run_stopped_anywhere_resumes_to_the_same_bytes`, `capsule-library/src/export/tests.rs::a_journal_cut_off_in_a_line_and_a_file_cut_short_are_written_again`, `capsule-library/src/export/tests.rs::nothing_in_the_destination_is_written_over`, `capsule-library/src/export/tests.rs::a_resumed_export_writes_over_nothing_that_was_put_in_its_way`, `capsule-library/src/export/tests.rs::a_file_the_journal_missed_is_the_exports_own`, `capsule-library/src/export/tests.rs::a_lost_connection_stops_the_export_where_it_can_go_on`.
- Remote originals: `capsule-library/src/export/tests.rs::an_original_that_is_elsewhere_is_fetched_checked_and_not_kept`, `capsule-cli/src/restore/tests.rs::an_export_fetches_what_this_device_does_not_hold`, `capsule-cli/src/restore/tests.rs::an_archive_written_again_still_has_its_fetched_originals`.
- The command: `capsule-cli/tests/json_contract.rs::export_json_plans_writes_and_exits_by_what_is_left_out`, `capsule-cli/tests/json_contract.rs::export_json_lists_resumes_and_cancels_a_cut_off_run`.

**Windows Explorer and macOS Archive Utility are untested**, and so are bsdtar and Java. Also untested: a full disk, and a process killed rather than stopped.

## Gaps

- The apps and the web client [#1810](https://github.com/Capsulsaurus/Capsule/issues/1810), TIFF and sRGB [#1811](https://github.com/Capsulsaurus/Capsule/issues/1811).
- Archives proven in other tools, and read back before a run is finished [#1812](https://github.com/Capsulsaurus/Capsule/issues/1812).
- Exclusion zones [#991](https://github.com/Capsulsaurus/Capsule/issues/991), edits [#1291](https://github.com/Capsulsaurus/Capsule/issues/1291), video renditions [#907](https://github.com/Capsulsaurus/Capsule/issues/907), the sandboxed decoder [#1614](https://github.com/Capsulsaurus/Capsule/issues/1614).
