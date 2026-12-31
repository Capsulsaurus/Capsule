---
title: Quick Path
description: From a disk full of photos to edited picks, for photos that are already on the library's own disk.
audit: none
---

This is for you if all your photos are on one large local disk, another copy is elsewhere, and none is a Google Photos
export. The files move into the library, so the disk needs no room for a second copy, only about 0.6 MB for the previews
of each photo. In every other case follow
[](/guides/local-library/). Its step 1 says how to get `capsule`: from a current `master`, because older builds make
libraries that newer ones refuse.

The example has a ZFS dataset `tank/photos` at `/tank/photos`, with the folders `2019` and `2020`, and the other copy at
`/mnt/backup/photos`. After step 1 every command asks for a passphrase and opens the whole library first. With 250,000
photos that took 3 to 6 minutes on a fast disk, and up to 9.8 GiB of memory in a build that needed more than this one.

**Look at the room on the backup disk now.** It keeps your old copy, and step 6 puts the library beside it, which needs as
much room again: for 10 TB another 10 TB. Without that room, step 6 has a small copy that works together with the old one.

**1. Prepare.** Afterwards the library has the only copy on this disk, and your old folders are empty. So first:

- Put files that belong together, a RAW with its HEIC or JPEG, into one folder. Later is too late.
- Decide if you want your folders as albums. `--folders-as-albums` in steps 2 and 3 makes one of each folder right below
  the one you name, and only of those. Capsule keeps no other trace of a folder but its import records.
- Check the other copy, and list your files:

```sh
cd /tank/photos
find . -type f > /mnt/backup/photos-before.txt        # which folder each file was in
rsync -rnc --itemize-changes ./ /mnt/backup/photos/   # compares both copies; good: names no file
sudo zfs snapshot tank/photos@before-capsule          # your way back
capsule library init ./library --name "Photos"        # inside the dataset of the photos
```

Library and photos must be in one dataset, because files only move within one. Capsule refuses anything else before the
first file. Make no dataset inside the library either, not even for `derivatives/`.

While the snapshot is there, a photo that you delete frees no space. ZFS rolls back to its newest snapshot only. If there
is a newer one, such as an automatic one, `zfs rollback` refuses and names `-r`, which destroys every newer snapshot.

**2. Try the smallest folder.** You choose the passphrase here. Write it down, because nobody can reset it.

```sh
capsule import ./2019 --library ./library --relocate --dry-run | tee -i /mnt/backup/dry-run-2019.txt   # changes nothing
capsule inspect --decode ./2019 | tee -i /mnt/backup/inspect-2019.txt    # finds more damage; as slow as an import
capsule import ./2019 --library ./library --relocate | tee -i /mnt/backup/import-2019.txt   # good: "Done:", the same numbers
capsule library check --content --library ./library              # good: "0 problem(s) found"
```

Keep the `-i` of `tee`, because Ctrl-C ends `tee` before the report without it, and give each run a file name of its own.
The import also keeps its report in the library, and `capsule imports report --library ./library` prints the last one.

**Read the first two outputs before the import.** Now you can still take a whole file from the other copy. The import checks
how a JPEG, HEIC, TIFF, MP4, MOV or most RAW files are built and says of the others, such as PNG or CR3, that they "could
not be checked for damage". `inspect --decode` decodes every photo it can. Look yourself at what neither can tell, and
play a few videos, which nothing here decodes.

Both imports list under `Needs attention:` what to look at. An import that left a photo or any other file ends with exit
code 8, not 0, so `&&` after it does not go on, and after `| tee` the code is that of `tee`. A file that
could not be read is not in the library. An empty photo or video is not either: it is probably a failed copy and stays
where it is. Look for a whole one on the phone or in a backup, put it at the same place, and import again.

**3. Import the rest.** Close programs that use the files, and stop sync tools. Name the folders beside `library`, not the
one around it. **Import sorted folders first, and unsorted ones in a run after them.** Of a photo that is there twice, one
run takes the copy that was changed last, whichever folder it is in, and that folder decides its album. Only a RAW with
its JPEG in one folder goes before a copy of one of the two elsewhere, and also before the same two in subfolders such as `raw/` and `jpg/`, even if yours are the sorted ones. The other copies stay where they are.

An import with `--relocate` needs 256 MiB free, 64 KiB for each file and up to 640 KiB for the preview of each photo. For
100,000 photos that is up to 67 GiB. It stops before it runs out of room, and goes on when you run it again.

```sh
capsule import ./2020 --library ./library --relocate | tee -i /mnt/backup/import-2020.txt   # takes several folders too
capsule library check --content --library ./library              # reads every photo back
find . -path ./library -prune -o -type f -print                  # what stayed behind, such as copies and empty files
capsule library previews --library ./library                     # makes the previews that are missing, if any
```

**4. Cull in the Linux app**, which you
[build from source](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-desktop/README.md): `capsule-desktop
/tank/photos/library`. `P` picks, `X` rejects, `U` takes the flag away, `Ctrl+Z` takes back. `Ctrl+Backspace` shows the
rejects on a page of their own, and there it moves them to the trash. `Escape` goes back. You can restore them for 30 days. Only `capsule trash empty` deletes.
A RAW and its JPEG are one stack and get the flag together. Press `Show 2 Versions` to reject one of them.

**5. Edit on another computer.** Close the library in the app (`Ctrl+W`), and send the picks to a folder that the other computer can write to.

```sh
capsule edit-folder send /tank/edit --library ./library --search is:pick
capsule edit-folder collect /tank/edit --library ./library       # after editing; good: "Took" each result
```

Save each result there under a name that starts like its photo's: `IMG_1_edited.jpg` for `IMG_1.NEF`.

**6. Copy the library** while no Capsule program runs: `rsync -a ./library/ /mnt/backup/library/`. Keep the old copy of
your photos as well. `media/` and `.library/` must be in the copy: the photos with their records, and the keys. You can
leave out `derivatives/` and `index/`. `capsule library rebuild ./library` makes the index again, and then
`capsule library previews` the previews.

Without room for that, copy everything but the photos themselves, and keep the old copy for good:

```sh
rsync -a ./library/.library /mnt/backup/library-records/
rsync -a --include='*/' --include='*.cbor' --include='*.bin' --exclude='*' ./library/media /mnt/backup/library-records/
```

If the disk is lost, copy both folders to `./library` on a new one. Then `capsule library rebuild ./library` and the repair
below bring the photos back from the old copy. The old copy lacks the photos you import later and the results you collect
in step 5, so copy those files elsewhere too. Run the two `rsync` lines again after each change.

**If it stops**, read the last line and run the same command again. It goes on where it was, after Ctrl-C or a power cut
too. If the check finds a problem, `capsule library check --content --repair --from /mnt/backup/photos --library ./library`
takes the photo from the other copy. Everything else is in [](/guides/local-library/#when-something-is-wrong).
`--relocate` has not been tested on ZFS, so do not skip step 2.
