---
title: Try It with Your Photos
description: Import, review and cull photos in a Capsule library on your own disk, without a server, while your files stay where they are.
audit: none
---

This guide takes you from a downloaded archive to a library of your own photos on a Linux computer. It needs no server,
no account and no earlier knowledge of Capsule. Do the steps in their order.

:::caution[This is an alpha]
**Keep the photos you import, untouched, in the place they come from**, and a second copy of them that you have checked
on another disk. A later version reads this library, or converts it without loss
([](/design/versioning/#client-library-format)). An alpha can have faults all the same, so the library made here is a
copy to work in, and never the only one.
:::

The alpha does not do these things:

- **Upload or sync.** It is for one library on one computer.
- **Show videos, or HEIC photos.** They are imported whole, and get no thumbnail or preview. RAW files get one, for most
  cameras with colours that are off.
- **Show photos in the terminal.** The command line lists and marks them. Look at them in another program (step 7), or
  build the [Linux app](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-desktop/README.md) from source.

## Before you start

- **A local disk for the library**, with room for a full copy of what you import and about a tenth more. The library
  cannot be on a network share. The photos you import can.
- **Memory.** Capsule holds the list of the whole library in memory:

  | Photos in the library | To open it                       | Where the figure comes from |
  | --------------------- | -------------------------------- | --------------------------- |
  | Up to 3,000           | 0.3 GiB                          | Measured                    |
  | 50,000                | 1.6 GiB, 8 seconds               | Measured                    |
  | 300,000               | About 10 GiB, 45 seconds or more | An estimate, never run      |

  An import of 24-megapixel photos took up to 2.5 GiB in all in a small library, and larger photos take more. Allow for
  both. With 16 GiB, stay well below 300,000 photos ([](/development/performance/)).
- **Time.** 10 TB in 300,000 files take one to two days from a fast local disk. That is an estimate too, and a network
  share or a spinning disk takes longer.
- **A passphrase**, on paper. You choose it in step 4. Nobody can reset it, and no command changes it.

## 1. Get the command line

Download the archive for your processor and `SHA256SUMS` from the newest pre-release on the
[releases page](https://github.com/Capsulsaurus/Capsule/releases). `uname -m` prints your processor: `x86_64` or
`aarch64`. The archive needs glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 and Fedora 40; `ldd --version` prints
yours. If the page lists no pre-release, build it from source ([](/development/local-development/)) with
`cargo build --locked --release -p capsule-cli`, and take `target/release/capsule`.

In the folder you downloaded to:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf capsule-v*-linux-gnu.tar.gz
mkdir -p ~/.local/bin
cp capsule-v*-linux-gnu/capsule ~/.local/bin/
capsule --version
```

The first line has to end in `OK`. If the last one says `command not found`, log out and in again, or run
`export PATH="$HOME/.local/bin:$PATH"`. `capsule demo` then tries everything on a generated photo, in a temporary folder that it names at the end.

## 2. Protect your photos

Capsule only reads the folders you import from, unless you give it `--relocate` or `--move`. **Do not use either in this
guide.** Make sure all the same that nothing can happen to your files:

- If their disk or NAS can take snapshots, take one now. On Btrfs, for a folder that is a subvolume:
  `sudo btrfs subvolume snapshot -r /mnt/photos /mnt/photos-before`.
- If it cannot, mount it read-only while you import: `sudo mount -o remount,ro /mnt/photos`.

A snapshot on the same disk does not help if the disk breaks. Have a second copy on another one.

## 3. Look at one folder first

Go to a folder on the local disk and make a library there to rehearse in. The commands below expect to be run from that
folder.

```sh
capsule library init ./rehearsal --name "Rehearsal"
```

Choose one folder of a few hundred photos, here `/mnt/photos/Norway`. See what an import would do. This
changes nothing:

```sh
capsule import /mnt/photos/Norway --library ./rehearsal --dry-run
```

It counts the files by extension and by folder. It also names duplicates and files that cannot be read, and counts photos
that do not say when they were taken. Those are dated by their file, so a copy that lost its file dates gets a wrong
one. To leave something out, add `--exclude`, with the quotes: `--exclude '*.txt'` for a kind of file, `--exclude
'@eaDir'` for every folder of that name. Give the import the same `--exclude` later. Any file you do not leave out is
imported, documents too.

## 4. Rehearse on one folder

```sh
capsule import /mnt/photos/Norway --library ./rehearsal
```

The first import asks you to choose the passphrase, twice. Every later command asks for it once. It ends with a line that
begins with `Done:` and counts what was imported, what was a duplicate and what failed.

Now interrupt one, so that you know what it does. Import another folder and press Ctrl-C once. It finishes the file in
hand and says how many are left. Run the same command again: what the library has is counted as a duplicate and the rest
comes in. The same holds after a crash, a power cut, or a share that went away.

Then check the library. This reads every photo back and compares it with what was imported:

```sh
capsule library check --content --library ./rehearsal
```

It has to say `0 problem(s) found`, and the number of photos has to be what you imported. A line about thumbnails or previews that are not made yet is no problem.

**The passphrase protects the library's keys, not the photos.** Your photos lie in the library's `media/` folder as ordinary files that
any program can open. If you lose the passphrase you keep them, and lose the library around them: its albums and flags,
and the keys that a later upload needs. Use your system's disk encryption if others can reach the disk.

Try steps 7 to 9 in this library too, if you like. When you are done, delete the folder `rehearsal`: photos that were
imported here first would otherwise miss the albums and flags of the next step.

## 5. Import your photos

Make the library that you keep. It asks for a passphrase of its own at its first import:

```sh
capsule library init ./photos --name "Photos"
```

Import in this order, one command after the other. Look first with `--dry-run` each time.

1. **Folders you have culled before.** Their photos are marked as picks, so you do not review them again:

   ```sh
   capsule import /mnt/photos/culled --library ./photos --folders-as-albums --flag pick
   ```

2. **Folders that are sorted, and not culled:**

   ```sh
   capsule import /mnt/photos/sorted --library ./photos --folders-as-albums
   ```

3. **Everything else**, such as old phones and memory cards:

   ```sh
   capsule import /mnt/photos/unsorted --library ./photos
   ```

`--folders-as-albums` makes an album of each folder right below the one you name, so name the folder that holds them. A
file that lies in it directly goes into the album `Imports`, as everything does without this option. The order matters because a photo that
is there already is a duplicate: it stays in the album, and keeps the flag, it got first.

To import a folder again faster, add `--skip-unchanged`. It does not read files whose size and date are as they were.

**A Google Photos export** needs `--provider takeout`, on the folder with all its parts
([](/guides/google-photos-migration/)). Without it the import stops before its first file and names the folders, because
the dates, places and captions that Google keeps in `.json` files would be lost. If the export lies among other photos,
as on an old drive, import it before them, and leave it out of the second command:

```sh
capsule import /mnt/drive/old/Takeout --library ./photos --provider takeout
capsule import /mnt/drive --library ./photos --exclude '/mnt/drive/old/Takeout/'
```

Keep that order. Of a photo that is in both, the library keeps the date and the caption of the first import. The export
is copied, so the disk needs room for all its photos and videos, and about a tenth more.

### If there is no room for a second copy

`--relocate` moves files into the library instead of copying them, so the place they come from is empty afterwards. With
this alpha, use it only on a copy of your photos, while another copy stays untouched on another disk. Read
[](/guides/user-guide/#import-and-back-up) first.

It refuses a Google Photos export, a folder that Capsule exported, and a camera, because their files belong together with
records beside them. Import those by copying, without `--relocate`. If they do not fit at
once, import one part at a time: name a folder of the export that Capsule wrote, or import into a library on a larger
disk. Do not split a Google Photos export, because the record of a photo can be in another part than the photo.

## 6. Check, and copy the library elsewhere

```sh
capsule library check --content --library ./photos
capsule library previews --library ./photos
rsync -a ./photos/ /mnt/other-disk/photos/
```

The second command makes the larger previews, and can be stopped with Ctrl-C and run again. It exits with an error if a
photo is damaged and cannot be opened, and names it.

Copy while no Capsule command runs, and the whole folder: `.library/` in it holds the keys, and without them the library
does not open. Keep the passphrase somewhere else than the copy. To use a copy, copy it back to a local disk first
([](/guides/user-guide/#what-to-copy-elsewhere)).

If the library's disk can take snapshots, take one of it now, before you cull.

## 7. Cull

A photo is a `pick`, a `reject`, or `neutral`, which means not reviewed. A flag deletes nothing.

Photos lie in `photos/media/` by year and month. Open a month in an image viewer, **only to look**: never change, rename or
delete anything in there. The name of a file is the id that Capsule knows the photo by:

```sh
capsule cull --library ./photos --reject 01a2c753ca2b75da9fc7002d027a92cd --pick 01a2c753ca3c7633a70ea3c8bbf4b7a4
```

Mark many at once by album, days or search, and look first with `--dry-run`. This changes only photos without a flag, and
more than 200 at once need `--confirm-many`:

```sh
capsule library list --library ./photos --view albums
capsule cull --library ./photos --album <album id> --flag pick --dry-run
capsule cull --library ./photos --from 2021-07-03 --to 2021-07-04 --flag pick
```

`capsule search query is:neutral --library ./photos` lists what is left to review.

## 8. Review the rejects, then sweep

```sh
capsule cull --library ./photos --filter reject
capsule cull --library ./photos --sweep --dry-run
```

Look at each photo in the list once more, and give one you want back `--neutral <id>`. Then move the rejects to the trash,
and check and copy the library again as in step 6:

```sh
capsule cull --library ./photos --sweep
capsule trash list --library ./photos
```

The sweep frees no space. `capsule trash restore --asset <id> --library ./photos` brings a photo back. It is still
a reject then, and the next sweep takes it again unless you give it `--pick` or `--neutral`. `capsule trash
empty --library ./photos` deletes what is in the trash for good and frees its space, unless a snapshot still holds it.
There is no hurry to do that with an alpha.

The `rsync` of step 6 has no `--delete` on purpose: it removes nothing from the copy. A photo that you deleted for good
stays there, in the trash of the copy, so `capsule library check` counts more photos in the copy than in the library.

## 9. Edit your picks, and take them out

**Never edit a file in `media/`**: a changed file there counts as damaged. Send copies to a folder of their own, and
collect what your editor makes of them. The folder needs as much room as the photos you send:

```sh
capsule edit-folder send ./edit --library ./photos --search is:pick --dry-run
capsule edit-folder send ./edit --library ./photos --search is:pick
```

Edit the photos in `./edit` with any program. Save each result there under a name that starts like the photo's:
`IMG_1_edited.jpg` goes back to `IMG_1.NEF`. Leave the file `capsule-edit.json` where it is. Then take the results into
the library:

```sh
capsule edit-folder collect ./edit --library ./photos --dry-run
capsule edit-folder collect ./edit --library ./photos
```

Each result is stacked with its photo, and the original stays as it was. Both commands write over nothing, and can be run
again. Read what the second one prints before you delete the folder: a file whose name matches no photo is named there,
and is not in the library ([](/guides/user-guide/#edit-in-another-program)).

A later `capsule library check` notes that no import record names the results you collected. That is no problem.

To give the picks to a program or a person outside Capsule, export them:

```sh
capsule export run --library ./photos --out ./picks --search is:pick --preset archive --dry-run
capsule export run --library ./photos --out ./picks --search is:pick --preset archive
```

This writes a ZIP into `./picks` with the originals under their own names, a folder for each album, and captions, flags
and dates in files beside them. Without `--preset archive` it is for somebody else: files named by date, and nothing
beside them. The ZIP needs as much room as the picks.

## When something is wrong

- **A command failed.** Its last line says why, and running it again is safe. `RUST_LOG=info` in front of it shows each
  step.
- **An import could not read files.** It names them and imports the rest. Run it again when the disk or share is back. If
  one file takes the disk away every time, leave it out with `--exclude`.
- **The check finds a problem.** It prints the command that repairs it. A lost or damaged photo comes back from the folder
  you imported it from: `capsule library check --content --repair --from /mnt/photos --library ./photos`.
- **You want to know where a file went.** `capsule imports find /mnt/photos/Norway/IMG_0001.jpg --library ./photos` prints
  the id of the photo it became.
- **You want to start again.** Delete the library's folder. Your photos are where they were.

More is in [](/guides/user-guide/) and [](/guides/troubleshooting/). To report a problem, see [](/support/).
