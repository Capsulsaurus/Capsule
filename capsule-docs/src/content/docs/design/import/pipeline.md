---
title: Import Pipeline
description: How a folder, an export or a camera becomes signed assets in a library, and how a small device does it without room for the whole import
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:4633e28ee11a9d87c03c58eb7309a403c13b897621c5f6aecdd4c4ca6f8c2bb1
  basis: sha256:35761a347dcfbdeab4e7526237d834be7d659e36edf4e11121f25ec9d7c4867c
governs:
  - capsule-library/src/import/mod.rs
  - capsule-library/src/import/scanner.rs
  - capsule-library/src/import/walk.rs
  - capsule-library/src/import/steady.rs
  - capsule-library/src/import/roots.rs
  - capsule-library/src/import/planner.rs
  - capsule-library/src/import/dry_run.rs
  - capsule-library/src/import/exclude.rs
  - capsule-library/src/import/folders.rs
  - capsule-library/src/import/staging.rs
  - capsule-library/src/import/sources.rs
  - capsule-library/src/import/executor.rs
  - capsule-library/src/import/streaming.rs
  - capsule-library/src/import/enrichment.rs
  - capsule-library/src/import/record.rs
  - capsule-library/src/import/relocate.rs
  - capsule-library/src/import/rejoin.rs
  - capsule-library/src/import/importers
  - capsule-library/src/lifecycle/import.rs
  - capsule-library/src/lifecycle/relocate.rs
  - capsule-library/src/library/space.rs
  - capsule-core/src/import
  - capsule-cli/src/import_run.rs
  - capsule-cli/src/import_stop.rs
  - capsule-cli/src/import_report/dry_run.rs
  - capsule-cli/src/import_report/folders.rs
  - capsule-cli/src/imports.rs
---

Import takes files someone else arranged, a folder, a card, another service's export, and makes them signed, encrypted assets in one library. It runs entirely on the device. A server is involved only when the bytes are uploaded ([](/design/transfer/upload/)).

## Risk

An import can lose a photo in quiet ways. It can skip a format it does not know, stop half way and not resume, or delete a source it only believed was copied. It can fill the disk. It can read from a network share that fails for a moment, or goes away, and take that for the end of the collection. And it can write another service's guess over what the camera recorded.

So planning is separate from execution, a plan can be derived again after any interruption, every file is either imported or reported, and releasing a source is a separate act with its own gate. **Imported files are untrusted input.** They are kept byte for byte, and what decodes them is bounded ([](/design/clients/#sandboxed-decoder)).

## Pipeline Stages

```mermaid title="Import pipeline"
flowchart TB
    initiate["Initiate"]:::client
    scan["Scan and extract"]:::client
    plan["Plan and confirm"]:::accent
    execute["Execute"]:::client
    upload["Upload protocol"]:::server
    initiate --> scan
    scan --> plan
    plan -->|confirmed| execute
    execute -->|hand off blobs| upload
```

### Scan & Extract

:::rules[Scanning]{complete}

S1. A file is walked, grouped with its companions and becomes a candidate whatever its format. Left out are operating-system folder metadata, version-control directories, and what the user names (:rule[S8]). Neither an unknown format nor a missing codec keeps it out, and what cannot be read is reported by its path, not skipped: a file, a link that leads nowhere, and a folder that could not be listed to its end. The files found in such a folder are still imported, except from a Takeout export, where such a folder stops the run (:rule[A3]). An exporter's sidecar that pairs with no file, or that cannot be parsed, is reported too, and the photo beside it still imports. The files the exporter ships that are neither media nor sidecars are a named list, and are left out. Capsule's own export is recognised in any folder, without naming an exporter (:rule[design/export#I2]).

S2. A RAW with the JPEG of the same name forms a stack ([](/design/organization/#stack-types)). A sidecar of any type is attached to the photo it is named after (:rule[design/organization#F2]). One with no photo beside it is a candidate of its own.

S3 (planned #1299). A motion photo is imported byte for byte as one original. Its clip, a pure slice of the original, becomes a second asset, and the two are stacked as a Live Photo. Detection is Rawshift's.

S4 (planned #1299). An edited file the platform links to its original, or an `-edited` or `_edited` sibling with the same capture time, is stacked over the original. Today only the Google Takeout importer does this, for Google's `-edited` copies, as a custom stack.

S5. The server enforces its own closed set of content types. A file outside it uploads as opaque bytes.

S6 (planned #1298). An import can start by itself, when the platform reports new media. Today the user starts every one, on files or directories.

S7. A HEIC or JPEG still and a MOV or MP4 that carry the same Apple content identifier are stacked as a Live Photo, whatever their names. Rawshift reads the identifier: a still has it in Apple's MakerNote, a clip in its QuickTime metadata. Two copies of a Live Photo are two pairs, and an edit keeps the identifier of its original, so a still goes with the clip beside it and of its own name first. What is left without a partner is kept as a file of its own. At most 1 MiB of a still is read for this, and no still at all where no clip has an identifier. The media data of a clip is not read. A video over 64 MiB is not looked at, because a clip lasts three seconds.

S8. An import leaves out what matches a pattern the user gives (`--exclude`), because an old disk also holds documents, caches and the thumbnail folders of a NAS. A pattern without a `/` matches the name of a file or folder at any depth, and of a source itself. One with a `/`, such as `./*.mov`, matches the path below the source, or the whole path if it is absolute. A repeated `/` and a `.` part are dropped from a pattern. A `..` part in the source or in an absolute pattern is resolved first. Any other pattern with a `..` part is refused before anything is read, because where it leads depends on the source and on the links in it, and a pattern that matched nothing would import what the user meant to leave out. A folder is left out with all it holds, and a `/` at the end matches folders only. The case of ASCII letters makes no difference, because cameras write `.MOV` where a user types `.mov`. Every file left out is reported by its path, also those in a folder that is left out, so a wrong pattern shows. It is not read, and it is in no stack. A photo of an export that is left out keeps its record, so that no other photo is given it. A record that is left out is not read. A numbered part of an export that is left out while others are read from their archives stops the run, the last part too, because it can hold the records of their photos; the error says that the part was left out.

S9. A symbolic link to a folder is not followed, because it can lead back into the source or out of it. The report names it. A source that is itself a link is followed, and a link to a file is that file.

S10. A read of a source that fails as a lost connection or a failing device does is tried again, three times, after 1, 2 and 4 seconds. That holds for looking at a path, listing a folder, and opening and reading a file, in the scan, the plan and the import. The file is opened again and read on from where it stopped, and only if its size and modification time are what they were, so no original is put together from two versions. An answer that will not change, such as a missing file or a refused permission, is not asked for again. One read is not reported when it fails for good: that of the identifier that pairs a Live Photo (:rule[S7]). It is logged, and the two files are imported unpaired.

S11. After a read that failed for good, the run looks whether the source itself is still there. If it cannot be opened, or another file system is in its place, as under the folder a share was mounted on, the run stops and names the source. The system can go on opening a folder from memory when the disk is gone. So after a read that failed as a failing disk does, up to eight other files from all over the source are read from the disk, once each. The run stops as well when at least three were tried and none reads. The first that reads settles it, so a damaged file or folder stops nothing. Otherwise every file left would fail one by one, after a wait for each. This holds for every read of the scan, the plan and the import, and for those of a dry run. A scan or a plan that stops so imports nothing. An import keeps what it has, and says how many files it did not come to. A source that was not there to begin with is one file that cannot be read. The Linux app names it as gone and imports nothing, so that the import can go on once it is back.

:::

### Plan & Confirm

:::rules[Planning]{complete}

P1. The planner writes nothing. It puts the scanned files in the order of the import, with the album they go to and a total size, and opens none of them, so the import can start at once. The total is an estimate: a file counts unless an original in the library has its size. What is imported and what is skipped is decided as each file is read (:rule[R2]). Plan and decisions are deterministic over the files, the library and the configuration.

P2. A file already in the library, by the SHA-256 of its bytes, is skipped as a duplicate, and the report names the asset that holds it. Of identical files in one run, the first in the order of :rule[O2] is imported and counted. The others are duplicates that name the asset it became. If that asset is not made, or no longer has those bytes, the next copy is imported instead. A path that two sources share is one file. A run told to import duplicates (`--force`) imports every copy, except a second copy of one file of an export (:rule[A3]).

P3. Every member of a candidate is compared, not only its primary file. The members the library does not hold are imported, and join the stack of the members it does, so a RAW copied later than its JPEG becomes the stack one import would have made. They stay outside it when the held member is in the trash or in another album, and a member of that stack in the trash keeps its place. The same holds for the copies of one run, so a RAW and its JPEG that also lie apart in other folders still become one stack. The bytes of a sidecar or of an empty file do not say which photo it belongs to. Within a run such a file is a copy only beside the same photo. For a sidecar that is the photo it is attached to, so equal sidecars of a RAW and of its JPEG are two files. For an empty file, one of the files it lies with, the RAW or the JPEG, has a copy beside the other. The report then names the asset of that other file, and no photo is brought into the stack of another. A sidecar the library holds is a copy only when it is attached to this photo. One of this name that is attached to none is attached to it, and one of another photo is left there, and this photo gets its own.

P4. A file that exists remotely under different ciphertext is imported and resolves as a merge ([](/design/transfer/upload/#deduplication-and-merge)).

P5. Each import has one container album, resolved as :rule[design/organization#D4] says from inputs captured at planning, except for the files that :rule[F1] gives another. A later change of the default does not retarget a confirmed plan.

P6. The free-space probe is outside the planner. It compares the total with the space left and recommends streaming when the import would not comfortably fit.

P7. A dry run (`--dry-run`) reads the sources, decides as the import does, and says what would become of each file: its outcome, its size, what would date it, and whether this build has a codec for its previews. It also counts the files to import by extension and by folder. Which files are duplicates shows only in their bytes, so it reads every file whole, and the import reads them again. Its output says so. In the Linux app a dry run can be stopped, and one that follows another, with something else left out, reads only the files that the first did not. It imports nothing, makes no album and leaves no record, though opening a library does the upkeep every open does. A library without an account gets none. If neither the sources nor the library change, the import that follows has the same counts, with one exception. A dry run decodes nothing, since that would take as long as the import. So only the import finds a file that is damaged, or in a variant of a format this build does not decode, and counts it as without previews.

P8. An import that is sure not to fit the free space of the library's volume is refused before the first file, and the error says how much is missing. No file is read by then, so only bytes that cannot be duplicates count: files of a size no original in the library has, and one of each such size. With `--force` every file counts. Thumbnails and records come on top and are not in the sum. An import that turns out not to fit stops at the first file with no room, keeps what it has, and says how many files are left. The next run goes on from there. It is the same when the volume fills up under any other write, such as a record or the index: after a failed write the library is tried with a file of 1 MiB. If the volume is full, the run stops with the space to free, which then includes 256 MiB for the records and the index. If the volume is gone, fails or became read-only, the run stops and names the library. A commit of the index that fails ends the run with the same message and without its report. What was imported is on disk, and the next open puts it in the index. The streaming mode has its own check (:rule[T2]), and so has an import that relocates (:rule[M9]).

:::

### Folders as Albums

An old collection is often sorted into folders already, and some of them hold only photos someone chose to keep. The user can carry both over in one run (`--folders-as-albums`, `--flag`). It is a choice for that run. Nothing remembers it, and no folder becomes an album without it.

:::rules[Folders as albums]{complete}

F1. Each folder right below a source gives its files the container album of its name. What is in a deeper folder goes with its top folder. A file right in a source, or a source that is itself a file, goes where the import goes (:rule[P5]). Where one source is inside another, the outer one counts. A stack goes whole into the album of its primary file.

F2. The name follows the label rule ([](/design/organization/#labels)), and case counts. An album of that name is used, and two folders of one name share it. Where the library has several albums of the name, the import refuses before it imports anything, and names the folder and the albums. It also refuses a folder whose name no album can have.

F3. A new album is made with the first file that goes into it, once that file has been read whole, so a folder that brings nothing, or whose files cannot be read, makes none. Its name is on disk with its keys, so a run after a cut finds it and makes no second. If an album cannot be made, the files that needed it are reported as failed, and the rest are imported.

F4. A photo in two folders is one asset, in the album of the copy that :rule[P2] imports, and a photo the library holds stays in the album it is in. The report counts the duplicates that are not in the album of their folder, and names the asset of each. The user can add it to the other album ([](/design/organization/#several-albums)). Files that :rule[P3] makes one stack are stacked in the album this run put them in, whichever folder shows that they belong together. A stack never spans two albums.

F5. A culling flag for the run is part of the record that creates each asset, each member of a stack included, so a cut leaves no asset without it. An asset the library already holds is not changed. A file attached to a photo is not culled and has no flag.

F6. The dry run and the report of the import list each folder with its album, whether the album is new, and how many files go in. They agree, but for the id of a new album, or of the default album in a library with no account yet, which a dry run cannot know.

F7. An exporter's folders are not mapped. Its albums are labels ([](#third-party-importers)).

:::

### Staging

A source is often the slowest part of an import: a network share, or an old disk that should not be read more than needed. So a file is copied off it once, and everything else works on the copy.

:::rules[Reading the source]{complete}

R1. An import reads each source file once, from its first byte to its last. It copies the file into `.library/staging/` and hashes it on the way. The comparison with the library, the metadata, the decoder and the encryption all use the copy, which becomes the library's original by a rename. The copy of a duplicate is removed. An import that relocates makes no copy (:rule[M4]). This holds for every member of a stack and for every copy in the source. Three reads come on top, each of the start of a file: of a still that may be half of a Live Photo (:rule[S7]), of the files of an export that may lie there twice, 1 MiB at most (:rule[A3]), and 64 KiB of files of one size that are together too large to set aside. A file is read again when its copy could not be kept: there was no room for it, or it was a copy that now has to stand in for one that failed.

R2. The import starts with the first file, before the rest is read. Each file is decided in the order of the plan, by one thread, against the library as it was before the run and the files that came earlier. So the result does not depend on which file was read first, and is what a dry run says. The files that may be copies of a photo, which have its size, are read right after it, because the earliest of their dates may be the one that is signed (:rule[design/metadata#M2]), and in an export their records are merged into it (:rule[A1]).

R3. The files that wait in staging come to at most 16 GiB, and at most a quarter of the space that was free when the run began. The copies that are read early may take as much again. The file whose turn it is does not wait for this room. A streaming import stages only the files of one stack, and up to 64 MiB of such copies.

R4. When a run ends, nothing of it is left in staging. What a killed run left is plaintext, and the next open removes it (:rule[design/filesystem/maintenance#S2]). An original that is relocated is never in staging.

:::

### Execute

Each file is encrypted under the album's key and signed, given its thumbnail, and left for upload as one bundle.

:::rules[Execution]{complete}

E1. A run can be cancelled between files. The next run finds what was completed as duplicates and skips it, so a crash or a cancel costs only the file in flight.

E2. Each file has its own outcome, and one failure does not stop the others.

E3. The local commit never deletes a source. Move mode releases one only as :rule[design/transfer/durability#W1] allows. An import that relocates renames its sources and deletes none (:rule[M1]).

E4. Execution reports progress for each candidate, with its outcome.

E5. Each stage of a file reports its own typed event, named by asset: queued, processing, thumbnail ready, encrypting, signing, then done or failed (:rule[development/performance#M7]). Uploading is the transfer's to report, blob by blob.

E6. While someone listens, a still that decodes is shown before its original is sealed: a thumbnail is written inside the library and announced. It is unsigned, is never uploaded, indexed or listed as a derivative, and is deleted when the import of the file ends, when the signed derivative stands in for it. What a crash leaves is swept at the next open.

E7. The program that imports can go on editing the library meanwhile, because the library admits one process. It is served between two files, when no file is half imported, and what it writes then is as durable as at any other time.

E8. Files are read, decoded and given their thumbnails on all cores, ahead of their turn. One thread then seals, signs and commits them in the order of the plan, so neither the order nor what is kept depends on the number of cores. What they hold in memory for this is held to an allowance of 4 GiB, by an estimate from the size a file states. A file that is not decoded takes its own size while its facts are read, and a video at most 256 MiB. The file whose turn it is never waits for the allowance, so one larger than all of it is still imported.

E9. The preview is made after the import (:rule[design/thumbnails#M6]). The report counts and names the photos that still need one.

E10. A file whose size or modification time changes while it is read is reported as failed and not imported, because its copy may be parts of two versions, and something may still be writing to it. So is one that is read again (:rule[R1]) and has other bytes than it was decided by. The next run takes it as it is then. One that changed between the scan and its read is imported as it is.

E11. In the CLI, the first Ctrl-C during the import ends the run after the file in hand, with its stack. What is being read ahead by then is given up part way. The run then reports what it did and how many files are left, exits as `partial`, and does not go on to the push that `--push` asks for. The second ends the process at once, which costs no more than a crash (:rule[E1]). Before the first file nothing is written, so there one is enough. An import from a camera and one in the TUI do not have this. In the Linux app a button stops the import after the same file, and so does closing the window, which is hidden until then.

E12. A file whose write fails leaves nothing in the library. Its original gets its name after its sidecar and before its chain ([](/design/filesystem/maintenance/#atomic-writes-and-crash-recovery)), so a crash in between leaves no original without a sidecar that names it. When the write fails and the program goes on, it removes what it had written of the file.

E13. An import that stopped in the Linux app, by its user, for a source that is gone or for want of space, can be continued there. It is then the same import with unchanged files skipped (:rule[J5]), so that what it has already is not read again over a network. A plain import from the app reads everything unless it is told otherwise, as in the CLI.

:::

## Relocating

A copy needs the room of the original. A disk that holds 10 TB of photos has no room for another 10 TB, and its owner may have no second one. So an import can rename each original into the library instead (`--relocate`). The bytes stay where they are on the disk, and only their name changes.

**The library then holds the only copy on this disk.** Emptying the trash deletes it like any other original. The help and the guide say so, and ask for another copy to be made first.

```mermaid title="Relocating one file"
flowchart LR
    record["Record line and<br/>original flushed"]:::client --> sidecar["Sidecar and blob<br/>renamed, flushed"]:::client
    sidecar --> original["Original renamed,<br/>both folders flushed"]:::accent
    original --> chain["Provenance chain<br/>renamed, flushed"]:::accent
    chain --> row["Index row"]:::server
```

:::rules[Relocating]{complete}

M1. No original is copied, rewritten or deleted. At every moment it is whole, at its source path or in the library. Where a rename is not possible the file stays, and nothing is copied in its place.

M2. The run is refused before its first file when the source is on another file system or another mount than the library, when the source contains the library or lies in it, by their resolved paths and through a `media` folder that is a link, and when the source is an archive, an export with an importer of its own, or a camera. It is also refused on a system or a file system that offers neither a rename that replaces nothing nor hard links. It excludes `--move` and `--stream`, which delete originals.

M3. A file stays where it is, and the report says why, when it is a symbolic link, is no plain file, has more than one hard link, belongs to another user than the library, lies in a folder that cannot be written to, lies on another mount deeper in the source, or lies in another Capsule library. No ending is reserved or too long (:rule[design/filesystem/client#L16]). When the primary file of a group stays, the whole group stays. A file that is marked read-only can be relocated, and is never opened for writing.

M4. The file itself is read, not a copy: once for its hash, by which duplicates are found, and once to be sealed. The two hashes must agree. A still that is decoded is read a third time. A file that stays where it is is read only when another of its size is in the run, for its hash and its dates, because the earliest date of identical files is the one that is signed (:rule[design/metadata#M2]). The file is held open from the second read on. Its inode, link count, size and times are compared right before the rename, and its inode, size and modification time after it. If anything differs the file stays at its source path or goes back there, and is reported as changed. A program that has the file open can still write to it later, and nothing prevents that. The guide says to close such programs, and `capsule library check --content` finds the damage.

M5. Each step is on disk before the next begins: the line of the record and the original, the sidecar and the sealed metadata, the original's new name and the loss of its old one, the chain. The rename replaces nothing. With its chain on disk the file is in the library, also when its index row could not be written; the next open writes that.

M6. An original in the library without a chain goes back to its source path, which the record names. A run that fails and goes on does this at once. After a kill or a power cut the next open does it, before the record is closed and before a sidecar without a chain is reported. The sidecar and the sealed metadata are removed only once the original is back and that is on disk. An index row it may have is removed too, so that the next import does not take the file for a duplicate of itself. If the records cannot be listed, no original is put back and no record is closed at that open.

M7. If something else is at the source path by then, or its folder is gone, nothing is replaced and nothing is deleted. The original stays in the library, every CLI command that opens the library names both paths and what would let the file go back, and each open tries again. The TUI names it only in the report of an import, and the Linux app only in its log. The report of a later import lists such an original under `stranded`, and that import is `partial`. An original is said to be in the library only when it was seen there.

M8. A run that was cut inside a group goes on as if it had not been. The record names the files of the group, and the next run joins those that are left to the assets already made, with the same stack and the same attached files. A file is joined if it has the size and time it had, and a sidecar by its name alone. An asset that is gone or in the trash is not joined.

M9. The originals need no free space. The run asks for 256 MiB, and for 64 KiB for each file, for the records, the thumbnails and the index. It stops before a group when less than 256 MiB are free.

M10. A duplicate stays at its source path and is listed. So does a file that failed. A folder that is empty afterwards stays. The original name is in the sidecar and the whole path in the record.

M11. The report counts the files that were relocated and those that were left, and gives the reason for each. A run that left a file is `partial`. The files that no import takes (:rule[S1]) are counted and named too, each file in a version-control directory by itself, because the user may delete the source afterwards. The dry run names the files that would stay. It does not know of a group that an earlier run took a part of, and counts the rest as files of their own.

:::

## Import Record

An asset keeps the name its file had and nothing of its folder, though in an old collection the folder is often all that says what a photo is of. A report printed at the end of a run is lost when the run is killed. So each run also writes down, as it goes, which source path became which asset. A purge of the asset does not take that back (:rule[design/organization/deletion#P8]).

:::rules[Import record]{complete}

J1. Each run, streaming or not, has one file in `.library/imports/`, named by its run id, a UUIDv7. It is only appended to, one JSON object per line. The first line has the format version, the run id, the start and whether the run copies, moves or relocates. A run that copies or moves writes format 1. One that relocates writes format 2, in which the line that begins a file also names the files of its group. Then each file has its absolute path, size, modification time, outcome and asset, and the SHA-256 of its bytes where the run knew it. A path that is not valid UTF-8 also has its bytes in hexadecimal. A file reported without being imported has a line too: a duplicate, one that cannot be read, one that could not be relocated, a sidecar without a photo, one the run was told to leave out, a link to a folder. For a camera the path is that of the staged copy. A run that imports nothing is recorded as well. A file takes up to about 500 bytes.

J2. The line of a file is on disk before its import starts, and has the id its asset will get. If the line cannot be written, the file is not imported and is reported as failed. So no asset of a run is without its source.

J3. The next open closes the record of a run that was killed. A file whose import had begun is recorded as imported if its asset is in the library, and as interrupted if not. A record is closed only after the originals of its run are back at their paths (:rule[M6]), and it stays open while one is not. Half a line that a kill or a power cut left is ended and skipped. A record that ended is not changed again, so it says what the run did and not what became of the asset later; a lookup adds that.

J4. A record of a later format is not changed and not guessed at. A lookup says that it could not be read, because the answer may be in it. This is why a run that relocates has a format of its own: a version of Capsule that cannot put a file back does not close its record.

J5. A re-run reads and hashes every source again, unless it is told to skip unchanged ones (`--skip-unchanged`). It then takes the recorded hash of a file whose path, size and modification time are as recorded, and decides as if it had read the file, so an asset that is gone from the library is imported again. This misses content that changed while the size and the time stayed the same, as a program that restores the time, a file system with coarse times or a failing disk can cause. That is why it is not the default. The time is taken before the bytes are read, so a change during a run shows.

J6. `capsule imports` lists the runs and shows one by its id, and finds the asset of a path and the paths of an asset. A path is compared as text: one reached through another mount point or link is another path.

:::

## Import-Upload Streaming Mode

A phone may not have room for what it is importing. Streaming bounds peak disk to one asset in flight: import it, upload it, pass the release gate, release the local original, go on. The CLI runs it as `capsule import --stream`; the apps do not offer it.

:::rules[Streaming]{complete}

T1. The window imports one file, uploads its bundle, passes the gate ([](/design/transfer/durability/#verify-before-destroy)), and only then releases the local original and any Move source. It then advances.

T2. The largest stack must fit, or the run fails before anything is imported and names how much to free. A file in no stack counts as one of its own. The size of a stack is the sum of its files that are sure to be new, as :rule[P8] counts. A file that turns out not to fit pauses the window.

T3. On lost connectivity or an exhausted quota the window pauses and admits no new file. The upload in flight resumes from what the server has committed.

T4. Streaming and a staged upload policy exclude each other, since staging defers the very upload that release waits for. Both the plan and the executor refuse the pair.

T5. A client offers streaming when the plan recommends it, and the user starts it. It never starts by itself: it is a large reconciliation ([](/design/transfer/auto-sync/#synchronization-criteria)), and it needs the server before it admits the first file. What an earlier run imported and could not upload goes up first.

T6. An original the window could not release is listed on the device, and the next run puts it to the gate before its first file. It is listed before its import commits, so a run that is killed has listed it too. An original imported any other way is never listed, so streaming never releases it.

:::

## Third-Party Importers

Moving from another service is an import and not a new pipeline. A **source adapter** yields entries into [](#scan--extract) with the metadata the exporter kept outside the file. It adds no stage and no server surface. Google Takeout and cameras ([](/design/import/camera-import/)) are implemented. iCloud Photos and Immich are not, and have no issue of their own beyond their guides ([#886](https://github.com/Capsulsaurus/Capsule/issues/886)).

| Takeout field         | Written as                                    | Reason                                                                                              |
| --------------------- | --------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| Favourite             | `rating` 5                                    | There is no favourite flag, and a cull pick would invent a review the user never made               |
| Album membership      | `tags_user` entries                           | An import does not invent container albums. A tag can be searched and can be saved as a smart album |
| Exporter GPS fix      | `GpsSource::Manual`                           | `Exif` would be false inside a signed record                                                        |
| Over-long description | truncated on a character boundary, and logged | Truncating loses less than dropping                                                                 |

:::rules[Source adapters]{complete}

A1. Embedded EXIF wins over the exporter's metadata, except for what the exporter is the authority on: album membership, favourites and descriptions the user typed. Where it has none of these, the photo's own caption and rating are taken, and its keywords in any case (:rule[design/metadata#T2]). The records are paired when the export is scanned, and the EXIF is weighed against them when the import reads the photo, whose time and place then also go before the records of the other files of its stack. The time in the container of such a video comes after a time in their records, and before the one in their own containers, which can be when they were edited. Where an export holds a photo in several folders, the one copy that is imported takes the albums of all of them, a favourite of any, and what else its own record lacks.

A2. The capture time written is the file's own EXIF time, with an offset or without (:rule[design/metadata#A8]), else the adapter's folded value, else the time the container of a video states, else the date of the file (:rule[design/metadata#M2]), else the import clock. The local time of recording that Apple writes in a MOV or MP4 (`com.apple.quicktime.creationdate`) counts as the file's EXIF time. The container's is the creation time in the header of a MOV or MP4, which is in UTC, or the text a camera wrote in an AVI, which has no offset and stays floating. It comes after an exporter's record because a program that wrote the video anew can have changed it, and before a folded value that itself only stood in for a time. A time that cannot be true (:rule[design/metadata#M3]) is none, such as a header at zero. The time in a Matroska or WebM file is not read. The signed sidecar says which (:rule[design/metadata#A11]), and the original goes into the month folder of that time. The report names and counts the photos and videos dated by their file and those that got the time of the import, and `capsule repair capture-time` lists them later, until the user dates them. The files attached to a photo are not counted. An exporter's instant never fills in the offset a camera left out: it is a different claim about the photo, and an exporter that read the same clock as UTC would confirm its own mistake.

A3. A Takeout ZIP is read in place, as :rule[design/export#D1] requires, whether a run names the parts or the folder that holds them. Parts and extracted folders give the same plan, because a file is known by its folder below the `Takeout` folder and never by the part it is in. A record pairs only with a photo of its own folder, since a photo of the same name in another folder is another photo. The same folder in two places is one folder only when the two are parts of one export: they have one export's timestamp in their names, they were unpacked beside each other (`Takeout`, `Takeout 2`), or they have no such name and hold no two different files under one path, which one export never does. Two people's exports that pass this last test are read as one, so a photo without a record can take the other person's; the migration guide says to import them apart. The folder of the photos is the last one whose name starts with `Google`, not counting an album in it or a `Google Drive`, so a user can keep exports below folders with such names. A `Takeout` folder is the exporter's own when the folder of the photos is right in it, and otherwise a folder the user keeps exports in. A file that two parts hold with all the same bytes is imported once, and the other copy is reported. Two that differ in any byte are two photos. A record that fits several photos, or a photo of what may be another export, is reported as ambiguous and used for none. A part that cannot be read, a folder that cannot be listed to its end, or a gap in the numbers of the parts, stops the run before it plans anything, because the parts share metadata. A missing last part leaves no gap, so nothing notices it. `--move` is refused, because one file cannot be deleted out of an archive.

:::

## Upload Prioritization

:::rules[Order]{complete}

O1. A sidecar is imported after the photo it is attached to, in the same candidate.

O2. Recently modified files start first, then those in shallower directories, then the smaller ones, each judged by a candidate's primary file. The path settles a tie, so the order is the same on every run. File type is not a criterion. A push follows the order of import. How a started upload streams belongs to [](/design/transfer/upload-client/#adaptive-chunk-sizing).

:::

## Validation

- Scan and plan: `capsule-library/src/import/scanner/tests.rs::an_unreadable_source_is_a_candidate_not_a_silent_skip`, `capsule-library/src/import/planner/tests.rs::undecodable_stills_are_never_skipped_at_plan_time`, `capsule-library/src/import/planner/tests.rs::plan_records_the_resolved_album_and_the_rule_that_chose_it`.
- A source that fails: :rule[S1]: `capsule-library/src/import/scanner/tests.rs::every_path_that_cannot_be_read_is_named`, `capsule-library/src/import/walk/tests.rs::a_folder_that_cannot_be_read_to_its_end_is_told_of_with_the_files_found`. :rule[S10]: `capsule-library/src/import/steady/tests.rs::a_read_that_fails_for_a_moment_gives_the_same_bytes`, `capsule-library/src/import/steady/tests.rs::a_read_is_given_up_after_the_last_attempt`, `capsule-library/src/import/steady/tests.rs::a_file_replaced_during_a_failure_is_not_read_on`, `capsule-library/src/import/walk/tests.rs::a_folder_that_fails_for_a_moment_is_listed_whole`, `capsule-library/src/import/executor/tests.rs::a_read_that_fails_during_the_import_is_tried_again_and_then_reported`, `capsule-library/src/exif/tests.rs::a_read_that_fails_is_not_a_file_without_exif`. :rule[S11]: `capsule-library/src/import/roots/tests.rs::a_disk_that_reads_no_file_is_gone_though_its_folder_opens`, `capsule-library/src/import/roots/tests.rs::a_damaged_folder_is_not_a_disk_that_is_gone`, `capsule-library/src/import/executor/tests.rs::a_source_whose_disk_dies_stops_the_run`, `capsule-library/src/import/roots/tests.rs::a_source_is_gone_when_it_cannot_be_found_or_another_file_system_is_there`, `capsule-library/src/import/walk/tests.rs::a_walk_ends_when_its_source_is_gone`, `capsule-library/src/import/planner/tests.rs::a_failed_read_is_retried_then_reported_and_a_gone_source_ends_the_plan`, `capsule-library/src/import/executor/tests.rs::a_source_that_disappears_stops_the_run_and_the_next_goes_on`, `capsule-library/src/import/streaming/tests.rs::a_streamed_run_stops_when_its_source_is_gone_and_refuses_a_changed_file`, `capsule-library/src/import/scanner/tests.rs::a_scan_ends_when_its_source_goes_away_while_live_photos_are_paired`, `capsule-library/src/import/importers/capsule_export/tests.rs::an_export_that_goes_away_ends_the_scan_at_any_read`, `capsule-library/src/import/importers/takeout/tests.rs::an_export_that_goes_away_stops_the_run_at_any_read`, `capsule-library/src/import/dry_run/tests.rs::a_forecast_ends_when_its_source_is_gone`, `capsule-app/src/session/tests.rs::a_source_that_is_not_there_is_told_and_does_not_stop_the_session`, `capsule-desktop/tests/smoke.rs::an_import_whose_source_disappears_says_so_and_goes_on_when_it_is_back`. The failures are injected. No test mounts a share.
- Identical files: `capsule-library/src/import/planner/tests.rs::identical_files_are_planned_and_counted_once`, `capsule-library/src/import/planner/tests.rs::a_path_from_overlapping_sources_is_one_file`, `capsule-library/src/import/executor/tests.rs::another_copy_is_imported_when_the_first_cannot_be`, `capsule-library/src/import/executor/tests.rs::a_pair_and_its_copies_become_one_stack`, `capsule-library/src/import/executor/tests.rs::a_pair_whose_first_copy_fails_is_still_one_stack`, `capsule-library/src/import/executor/tests.rs::a_sidecar_beside_either_file_of_a_pair_is_a_copy`, `capsule-library/src/import/executor/tests.rs::a_copy_of_a_sidecar_names_the_one_beside_the_same_photo`, `capsule-library/src/import/executor/tests.rs::a_copy_without_a_record_takes_what_the_others_have`, `capsule-library/src/import/executor/tests.rs::equal_sidecars_or_empty_files_never_stack_two_photos`, `capsule-library/src/import/executor/tests.rs::a_photo_in_several_albums_keeps_every_album`, `capsule-library/src/import/streaming/tests.rs::identical_files_stream_once_and_a_failed_copy_is_replaced`, `capsule-cli/tests/import_round_trip.rs::a_second_copy_in_the_sources_is_reported_as_a_duplicate_of_the_first`.
- Left out: :rule[S8]: `capsule-library/src/import/exclude/tests.rs::a_name_matches_at_any_depth_in_any_case_and_a_folder_with_all_it_holds`, `capsule-library/src/import/exclude/tests.rs::a_path_is_matched_from_the_source_and_an_absolute_one_whole`, `capsule-library/src/import/exclude/tests.rs::a_pattern_that_starts_at_the_source_is_a_path`, `capsule-library/src/import/exclude/tests.rs::a_parent_in_the_source_or_the_pattern_is_resolved`, `capsule-library/src/import/exclude/tests.rs::a_repeated_separator_and_a_dot_part_in_a_relative_pattern_are_dropped`, `capsule-library/src/import/exclude/tests.rs::a_parent_in_a_relative_pattern_is_refused`, `capsule-library/src/import/scanner/tests.rs::an_excluded_file_is_a_note_and_joins_no_stack`, `capsule-library/src/import/importers/takeout/tests.rs::an_excluded_file_is_named_and_its_record_goes_to_no_other`, `capsule-library/src/import/importers/takeout/tests.rs::an_excluded_record_gives_nothing`, `capsule-library/src/import/importers/takeout/tests.rs::an_excluded_part_stops_the_run_and_the_error_says_so`, `capsule-library/src/import/record/tests.rs::an_excluded_file_and_a_link_to_a_folder_are_recorded`. :rule[S9]: `capsule-library/src/import/scanner/tests.rs::a_link_to_a_folder_is_a_note`, `capsule-library/src/import/importers/takeout/tests.rs::a_link_to_a_folder_is_reported_and_one_to_a_file_is_imported`.
- Dry run: :rule[P7]: `capsule-cli/tests/import_round_trip.rs::a_dry_run_and_the_import_agree_on_every_count`, `capsule-cli/tests/import_round_trip.rs::a_dry_run_of_an_unused_library_leaves_it_unused`, `capsule-library/src/import/dry_run/tests.rs::the_forecast_is_what_the_import_then_does`, `capsule-library/src/import/dry_run/tests.rs::a_date_of_the_exporter_is_a_date`, `capsule-library/src/import/planner/tests.rs::a_plan_that_reads_tells_how_far_it_is_and_can_be_stopped`, `capsule-library/src/import/planner/tests.rs::what_one_plan_read_the_next_does_not_read_again`, `capsule-desktop/src/import/tests.rs::a_check_says_what_an_import_would_do_and_writes_nothing`, `capsule-desktop/src/import/tests.rs::a_check_that_skips_imported_files_does_not_read_twice_what_the_last_one_read`, `capsule-desktop/tests/smoke.rs::a_check_shows_what_an_import_would_do_and_what_it_should_leave_out`.
- Dates: :rule[A2]: `capsule-library/src/lifecycle/import/tests.rs::a_capture_time_comes_from_the_first_that_has_one`, `capsule-library/src/lifecycle/import/tests.rs::the_time_of_a_container_goes_before_every_stand_in`, `capsule-library/src/import/dry_run/tests.rs::a_video_is_dated_by_the_first_of_its_times`, `capsule-library/src/import/dry_run/tests.rs::the_container_of_a_video_goes_before_a_stand_in_of_its_record`, `capsule-core/src/media/video/tests.rs::a_movie_gives_the_time_of_its_clock_and_that_of_its_header`, `capsule-core/src/media/video/tests.rs::a_time_of_a_video_that_cannot_be_true_is_none`, `capsule-core/src/media/video/tests.rs::the_time_of_an_avi_is_what_its_clock_showed`, `capsule-cli/tests/import_round_trip.rs::a_video_is_dated_by_its_container_and_a_rebuild_gives_the_same_dates`, `capsule-library/src/lifecycle/import/tests.rs::a_photo_without_a_time_of_its_own_is_dated_by_its_file`, `capsule-library/src/lifecycle/import/tests.rs::a_date_that_says_nothing_of_the_file_is_not_recorded`, `capsule-library/src/import/executor/tests.rs::identical_files_are_dated_by_the_earliest_of_them`, `capsule-library/src/import/streaming/tests.rs::a_streamed_file_is_dated_by_the_earliest_of_its_copies`, `capsule-library/src/import/executor/tests.rs::a_copy_with_an_earlier_date_in_a_later_run_changes_no_signed_date`, `capsule-cli/src/import_report/tests.rs::the_report_names_the_files_that_do_not_say_when_they_were_taken`, `capsule-cli/src/repair/tests.rs::assets_with_a_stand_in_date_are_listed_until_the_user_dates_them`.
- Folders as albums: :rule[F1]: `capsule-library/src/import/folders/tests.rs::a_file_belongs_to_the_top_folder_it_is_under_and_a_loose_one_to_none`, `capsule-library/src/import/folders/tests.rs::of_sources_inside_each_other_the_outermost_names_the_folder`, `capsule-library/src/import/streaming/tests.rs::a_streamed_folder_becomes_an_album_and_its_files_have_the_flag`. :rule[F2]: `capsule-library/src/import/folders/tests.rs::names_that_the_label_rule_writes_alike_are_one_album`, `capsule-library/src/import/folders/tests.rs::a_folder_whose_name_no_album_can_have_is_refused`, `capsule-cli/tests/import_round_trip.rs::a_folder_that_fits_two_albums_stops_the_import`. :rule[F3]: `capsule-library/src/import/executor/tests.rs::an_album_is_made_only_for_a_file_that_goes_into_it`, `capsule-library/src/import/executor/tests.rs::a_folder_whose_album_cannot_be_made_fails_alone`, `capsule-library/src/import/executor/tests.rs::an_album_without_its_label_record_takes_the_files`, `capsule-cli/tests/import_round_trip.rs::an_import_of_folders_that_is_killed_is_finished_by_the_next`. :rule[F4], :rule[F5], :rule[F6]: `capsule-cli/tests/import_round_trip.rs::folders_become_albums_and_only_what_is_new_is_flagged`, `capsule-library/src/import/executor/tests.rs::folders_become_albums_once_and_only_new_assets_are_flagged`. An attached file has no flag: `capsule-library/src/lifecycle/attachments/tests.rs::a_flag_for_the_run_is_not_given_to_an_attached_file`. :rule[F7]: `capsule-cli/tests/json_contract.rs::import_json_of_an_export_does_not_map_its_folders`.
- Live Photos: :rule[S7]: `capsule-library/src/import/scanner/tests.rs::iphone_stills_pair_with_their_clips`, `capsule-library/src/import/scanner/tests.rs::every_copy_of_a_live_photo_pairs`, `capsule-library/src/import/scanner/tests.rs::a_still_without_a_clip_left_for_it_is_kept_alone`, `capsule-library/src/import/scanner/tests.rs::a_still_pairs_with_a_clip_in_another_folder`, `capsule-library/src/import/scanner/tests.rs::no_still_is_read_without_a_clip_to_pair`, `capsule-library/src/import/executor/tests.rs::a_live_photo_and_its_copy_become_one_stack`, `capsule-core/src/exif/live_photo/tests.rs::a_still_is_read_up_to_the_limit`, `capsule-core/src/exif/live_photo/tests.rs::the_media_data_of_a_clip_is_not_read`, `capsule-core/src/exif/live_photo/tests.rs::a_video_too_large_for_a_clip_is_not_read`. The files are generated. No iPhone's own file is in the tests.
- Sidecars: :rule[S2] and :rule[P3]: `capsule-library/src/lifecycle/attachments/tests.rs::photos_with_equal_files_keep_their_own_across_runs`, `capsule-library/src/import/streaming/tests.rs::a_streamed_file_is_attached_to_its_photo`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_that_was_alone_goes_to_one_photo_only`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_of_another_name_is_not_taken_for_a_photos_own`, `capsule-library/src/lifecycle/attachments/tests.rs::both_photos_of_a_pair_have_their_own_of_two_equal_files`, `capsule-library/src/import/executor/tests.rs::equal_sidecars_or_empty_files_never_stack_two_photos`.
- One read of the source: :rule[P1]: `capsule-library/src/import/planner/tests.rs::an_import_is_planned_without_reading_a_file`. :rule[R1], by counting the bytes read of each file: `capsule-library/src/import/executor/tests.rs::an_import_reads_each_source_file_once`, `capsule-library/src/import/streaming/tests.rs::a_streamed_import_reads_each_source_file_once`, `capsule-library/src/import/importers/takeout/tests.rs::an_export_is_read_once`. :rule[R2]: `capsule-library/src/import/executor/tests.rs::the_import_starts_before_the_source_is_read_whole`, `capsule-library/src/import/executor/tests.rs::what_is_kept_does_not_depend_on_the_threads`. :rule[R3]: `capsule-library/src/import/executor/tests.rs::staging_is_bounded`. :rule[R4]: `capsule-library/src/import/executor/tests.rs::a_kill_leaves_nothing_in_staging`, `capsule-library/src/import/staging/tests.rs::a_file_that_changes_or_fails_during_its_read_leaves_no_copy`.
- Execute: `capsule-library/src/import/executor/tests.rs::sigkill_after_the_library_write_loses_neither_copy`, `capsule-library/src/import/executor/tests.rs::a_new_file_beside_a_held_one_is_imported_and_stacked_with_it`, `capsule-library/src/import/executor/tests.rs::move_mode_keeps_the_source_until_the_server_holds_it`, `capsule-cli/tests/import_round_trip.rs::an_import_is_reconstructed_by_a_later_process_from_disk_alone`.
- Refused, changed, stopped or failed: :rule[P8]: `capsule-library/src/import/executor/tests.rs::a_library_that_takes_no_writes_stops_the_run_at_any_write`, `capsule-library/src/import/executor/tests.rs::a_catalog_that_is_full_is_told_like_any_full_volume`, `capsule-library/src/import/executor/tests.rs::a_plan_that_does_not_fit_is_refused_before_the_first_file`, `capsule-library/src/import/planner/tests.rs::only_sizes_that_nothing_has_are_sure_to_be_new`, `capsule-library/src/import/executor/tests.rs::a_run_stops_at_the_file_that_has_no_room_and_the_next_goes_on`. :rule[E10]: `capsule-library/src/import/executor/tests.rs::a_file_that_changes_during_its_read_is_reported_and_the_next_run_takes_it`, `capsule-library/src/import/executor/tests.rs::a_spoiled_copy_is_refused_and_a_file_read_again_must_be_the_same`. :rule[E1]: `capsule-library/src/import/executor/tests.rs::a_cancelled_run_finishes_its_file_and_the_next_goes_on`. :rule[E11]: `capsule-cli/tests/import_round_trip.rs::an_import_that_is_interrupted_reports_and_the_next_goes_on`, `capsule-cli/tests/import_round_trip.rs::an_import_that_is_interrupted_does_not_push`, `capsule-cli/tests/with_server/stream_interrupt.rs::a_streaming_import_that_is_interrupted_stops_and_the_next_goes_on`, `capsule-library/src/import/streaming/tests.rs::a_streamed_run_that_is_cancelled_finishes_the_file_in_hand`, `capsule-cli/src/import_stop/tests.rs::the_first_interrupt_stops_the_run_and_the_second_the_process`, `capsule-library/src/import/sources/tests.rs::a_file_read_ahead_is_given_up_when_the_run_is_over`, `capsule-library/src/lifecycle/derivatives/ahead/tests.rs::a_job_under_way_learns_that_the_run_is_over`, `capsule-desktop/tests/smoke.rs::a_window_that_is_closed_during_an_import_finishes_its_file`. :rule[E13]: `capsule-desktop/tests/smoke.rs::photos_are_flagged_while_an_import_runs_which_is_stopped_and_continued`, `capsule-app/src/session/tests.rs::an_import_that_skips_unchanged_files_goes_by_their_size_and_time`. :rule[E12]: `capsule-library/src/lifecycle/unanchored/tests.rs::a_failed_write_leaves_no_file_of_the_asset`, `capsule-library/src/lifecycle/unanchored/tests.rs::a_failure_before_the_chain_rename_leaves_a_reported_chainless_sidecar`.
- On all cores: :rule[E8]: `capsule-library/src/import/executor/tests.rs::what_is_kept_does_not_depend_on_the_threads`, `capsule-library/src/lifecycle/derivatives/ahead/tests.rs::results_come_in_the_order_of_the_jobs`, `capsule-library/src/lifecycle/derivatives/ahead/tests.rs::memory_stays_within_the_allowance_and_one_job_more`, `capsule-library/src/lifecycle/import/stream_tests.rs::a_photo_read_ahead_takes_memory_for_all_it_holds`, `capsule-library/src/lifecycle/import/stream_tests.rs::a_file_that_is_not_decoded_takes_memory_while_its_facts_are_read`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_job_takes_memory_for_the_file_and_the_decode`. :rule[E9]: `capsule-cli/tests/import_round_trip.rs::the_previews_command_makes_what_an_import_left`.
- Import record: :rule[J1]: `capsule-library/src/import/record/tests.rs::a_run_records_every_file_with_its_asset`, `capsule-library/src/import/record/tests.rs::a_path_that_is_not_text_is_kept_exactly`, `capsule-library/src/import/streaming/tests.rs::a_streamed_run_is_recorded_like_any_other`. :rule[J2]: `capsule-library/src/import/record/tests.rs::a_file_that_cannot_be_recorded_is_not_imported`, `capsule-library/src/import/streaming/tests.rs::a_streamed_file_that_cannot_be_recorded_is_not_imported`. :rule[J3]: `capsule-library/src/import/record/tests.rs::a_run_killed_at_any_stage_agrees_with_the_library_after_the_next_open`, `capsule-library/src/import/record/tests.rs::a_record_cut_at_any_byte_is_settled_from_the_library`. :rule[J4]: `capsule-library/src/import/record/tests.rs::a_record_of_a_newer_version_is_left_as_it_is`. :rule[J5]: `capsule-library/src/import/record/tests.rs::an_unchanged_source_is_skipped_without_being_read_and_a_changed_one_is_not`. :rule[J6]: `capsule-cli/tests/json_contract.rs::imports_json_names_the_asset_of_a_path_and_the_paths_of_an_asset`.
- Relocating: :rule[M1], :rule[M5] and :rule[M6], with the process killed by `SIGKILL` before every step and with every write, flush and rename failing: `capsule-library/src/import/relocate/tests.rs::a_kill_at_any_step_loses_no_file_and_the_next_run_goes_on`, `capsule-library/src/import/relocate/tests.rs::a_kill_while_a_file_is_put_back_loses_nothing`, `capsule-library/src/import/relocate/tests.rs::a_failure_at_any_step_loses_no_file`, `capsule-library/src/import/relocate/tests.rs::a_failure_while_a_file_is_put_back_is_made_good_by_the_next_open`, `capsule-library/src/import/relocate/tests.rs::a_file_with_a_chain_is_in_the_library_without_its_index_rows`, `capsule-library/src/import/relocate/tests.rs::a_rename_that_is_done_and_reported_as_failed_is_undone`, `capsule-library/src/import/relocate/tests.rs::records_that_could_not_be_listed_are_not_settled`, `capsule-library/src/import/relocate/tests.rs::a_file_that_is_back_is_flushed_before_its_records_go`, `capsule-library/src/import/relocate/tests.rs::a_file_that_went_back_is_no_duplicate_of_itself`, `capsule-library/src/import/relocate/tests.rs::every_original_is_renamed_in_and_makes_the_library_a_copy_would`, `capsule-cli/tests/import_round_trip.rs::a_relocating_import_that_is_killed_is_finished_by_the_next`. :rule[M2]: `capsule-library/src/import/relocate/tests.rs::another_file_system_is_refused_and_nothing_is_copied`, `capsule-library/src/import/relocate/tests.rs::a_source_that_holds_the_library_or_lies_in_it_is_refused`, `capsule-library/src/import/relocate/tests.rs::an_archive_is_refused`, `capsule-library/src/import/relocate/tests.rs::a_source_that_holds_the_media_of_the_library_is_refused`, `capsule-cli/tests/import_round_trip.rs::a_source_that_holds_the_library_is_not_relocated`. :rule[M3]: `capsule-library/src/import/relocate/tests.rs::links_and_hard_links_stay_and_the_rest_goes`, `capsule-library/src/import/relocate/tests.rs::a_file_of_another_user_mount_or_kind_stays`, `capsule-library/src/import/relocate/tests.rs::files_on_a_mount_below_the_source_stay`, `capsule-library/src/import/relocate/tests.rs::a_read_only_file_goes_and_one_in_a_read_only_folder_stays`, `capsule-library/src/import/relocate/tests.rs::another_library_in_the_source_is_left_whole`, `capsule-library/src/import/relocate/tests.rs::files_with_the_endings_of_records_go_and_outlive_the_scrub`, `capsule-cli/tests/import_round_trip.rs::awkward_names_come_through_a_relocating_import`. :rule[M4]: `capsule-library/src/import/relocate/tests.rs::a_file_that_changes_is_left_as_it_is_now`, `capsule-library/src/import/relocate/tests.rs::a_file_is_read_and_not_copied`, `capsule-library/src/import/relocate/tests.rs::a_file_that_stays_dates_its_copy_that_goes`. :rule[M7]: `capsule-library/src/import/relocate/tests.rs::an_original_whose_place_is_taken_stays_in_the_library`, `capsule-library/src/import/relocate/tests.rs::a_file_that_did_not_move_is_never_said_to_be_in_the_library`, `capsule-library/src/import/relocate/tests.rs::an_original_that_cannot_be_looked_at_is_put_back_by_a_later_open`, `capsule-cli/tests/import_round_trip.rs::an_import_names_an_original_that_an_earlier_one_stranded`. :rule[M8]: `capsule-library/src/import/relocate/tests.rs::a_file_that_stayed_joins_its_group_later`, and the kill tests, whose files are a pair, its sidecars and a Live Photo. :rule[M9]: `capsule-library/src/import/relocate/tests.rs::the_room_asked_for_is_that_of_the_records`. :rule[M10]: `capsule-library/src/import/relocate/tests.rs::a_duplicate_stays_where_it_is`. :rule[M11]: `capsule-cli/tests/import_round_trip.rs::a_relocating_import_moves_what_it_can_and_names_the_rest`, `capsule-library/src/import/relocate/tests.rs::every_file_that_stays_is_told_of`.
- Stages: `capsule-library/src/lifecycle/import/stage_tests.rs::a_thumbnail_shows_before_the_original_is_committed_and_goes_with_the_commit`, `capsule-library/src/lifecycle/import/stage_tests.rs::a_failure_is_a_stage_and_nothing_is_made_for_nobody`, `capsule-cli/tests/import_round_trip.rs::a_stage_log_times_each_stage_and_names_no_file`.
- Streaming: :rule[T2]: `capsule-library/src/import/streaming/tests.rs::insufficient_headroom_is_a_hard_error_before_import`, `capsule-library/src/import/streaming/tests.rs::a_streamed_run_pauses_at_the_file_that_has_no_room`. The others: `capsule-library/src/import/streaming/tests.rs::streaming_halts_on_disconnect_then_resumes_without_reimport`, `capsule-library/src/import/streaming/tests.rs::streaming_move_source_released_only_on_durable`, `capsule-library/src/import/streaming/tests.rs::what_a_run_kept_is_released_by_the_next_and_nothing_else_is`, `capsule-e2e/tests/case_23_streaming_import.rs::e2e_case_23_a_streaming_import_keeps_no_local_original_and_loses_none`, `capsule-e2e/tests/case_23_streaming_import.rs::e2e_case_23_a_paused_streaming_import_releases_what_it_kept`.
- Order: `capsule-library/src/import/planner/tests.rs::candidates_run_newest_first_then_shallowest_then_smallest`.
- Takeout: :rule[A1]: `capsule-library/src/import/enrichment/archive_tests.rs::embedded_exif_beats_the_exporter_and_the_exporter_authoritative_fields_land`, `capsule-library/src/import/enrichment/archive_tests.rs::an_edited_file_takes_the_time_and_place_in_its_original`, `capsule-library/src/import/executor/tests.rs::copies_too_large_to_wait_together_still_share_their_records`. The others: `capsule-library/src/import/importers/takeout/tests.rs::every_layout_of_an_export_gives_the_same_plan`, `capsule-library/src/import/importers/takeout/tests.rs::a_missing_part_stops_the_run`, `capsule-library/src/import/importers/takeout/tests.rs::a_folder_that_cannot_be_read_stops_the_run_and_a_short_failure_does_not`, `capsule-library/src/import/importers/takeout/tests.rs::a_folder_named_as_the_exporters_own_above_the_parts_is_not_the_root`, `capsule-library/src/import/importers/takeout/tests.rs::an_album_named_as_the_exporters_own_is_not_the_root`, `capsule-cli/tests/takeout_import.rs::a_photo_that_two_parts_hold_is_reported_as_a_duplicate_of_the_first`, `capsule-library/src/import/importers/takeout/tests.rs::a_part_there_twice_gives_each_photo_once`, `capsule-library/src/import/importers/takeout/tests.rs::a_copy_that_differs_in_one_late_byte_stays_a_photo_of_its_own`, `capsule-library/src/import/importers/takeout/tests.rs::exports_that_contradict_each_other_nowhere_are_read_as_one`, `capsule-library/src/import/importers/takeout/tests.rs::taken_time_prefers_embedded_exif_over_exporter`, `capsule-library/src/import/enrichment/archive_tests.rs::re_running_the_enriched_import_skips_completed_work`, `capsule-cli/tests/takeout_import.rs::a_takeout_export_imports_through_the_cli_with_its_exporter_metadata`, `capsule-cli/tests/takeout_import.rs::a_takeout_export_imports_from_its_zip_parts_without_extraction`, `capsule-cli/tests/takeout_import.rs::a_sidecar_that_reaches_no_photo_is_named_in_the_json_report`.
- Editing during an import: :rule[E7]: `capsule-library/src/import/executor/tests.rs::the_workspace_is_lent_out_between_candidates`, `capsule-app/tests/kill.rs::so_does_every_flag_saved_while_an_import_runs`, `capsule-desktop/tests/smoke.rs::photos_are_flagged_while_an_import_runs_which_is_stopped_and_continued`.
- Not tested: a disk that really fills up during execution (its failed write is injected), a streaming import the server refuses for quota, and for an import that relocates a real power cut, a disk that really fills up, a library on ZFS, and a file of another user, for which only the decision is tested.

## Gaps

Motion photos and edited copies [#1299](https://github.com/Capsulsaurus/Capsule/issues/1299), automatic import [#1298](https://github.com/Capsulsaurus/Capsule/issues/1298), a real Takeout archive [#452](https://github.com/Capsulsaurus/Capsule/issues/452).
