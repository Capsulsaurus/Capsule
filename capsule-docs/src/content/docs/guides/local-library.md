---
title: Try It with Your Photos
description: Import, review and cull photos in a Capsule library on your own disk, without a server.
audit: none
---

This guide takes you from the download to a library of your own photos on a Linux computer. It needs no server and no
account. Do the steps in their order.

If all your photos are on the library's own disk already, and another copy is elsewhere, do step 1 and then follow the
shorter [](/guides/quick-path/).

:::caution[This is an alpha]
**Keep a copy of your photos that Capsule never touches**, on another disk, and check that it is whole. An alpha can have
faults.

A library made with this version or a later one stays readable, or is converted without loss
([](/design/versioning/#client-library-format)). One made by an earlier build is refused and left unchanged. Keep the
build that made it until its photos are imported again.
:::

The alpha cannot do this yet:

- **Upload or sync.** It is for one library on one computer.
- **Show videos.** They are imported whole, without a thumbnail. RAW files have one, with colours that are off for most
  cameras.
- **Show HEIC photos by itself.** It needs a decoder of your system. `capsule decoders` says whether there is one, and
  [](/guides/troubleshooting/#heic-photos-have-no-pictures) how to get one.
- **Show photos in the terminal.** Use the Linux app, which you
  [build from source](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-desktop/README.md), or an image viewer
  (step 7).

## Before you start

- **A local disk for the library**, not a network share. It needs room for a copy of all you import and a tenth more, and
  about 0.6 MB for the previews of each photo.
  The photos can come from a share.
- **Memory and patience.** Every command opens the whole library first. Measured on a fast disk:

  | Photos in the library | Memory to open it | Time to open it    |
  | --------------------- | ----------------- | ------------------ |
  | 3,000                 | 0.3 GiB           | 1 second           |
  | 50,000                | 1.0 GiB           | 8 seconds          |
  | 250,000               | Up to 9.8 GiB     | 175 to 384 seconds |

  The last row is of an earlier build, which needed more memory than this one. On a disk slowed down to stand for a hard
  disk, 50,000 photos took 15 minutes to open the first time, and less than a minute from then on. An import of 24-megapixel photos took up to 2.5 GiB in a small library ([](/development/performance/)).

## 1. Get the command line

Download the archive for your processor and `SHA256SUMS` from the newest pre-release on the
[releases page](https://github.com/Capsulsaurus/Capsule/releases). `uname -m` prints your processor: `x86_64` or
`aarch64`. You need glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 and Fedora 40; `ldd --version` prints yours. If
the page lists no pre-release, build it from source ([](/development/local-development/)) with
`cargo build --locked --release -p capsule-cli`, and take `target/release/capsule`. Use a current `master`:
`grep CURRENT_LIBRARY_VERSION capsule-core/src/sidecar/library_version.rs` has to show 4 or more.

In the folder you downloaded to:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf capsule-v*-linux-gnu.tar.gz
mkdir -p ~/.local/bin
cp capsule-v*-linux-gnu/capsule ~/.local/bin/
capsule --version
```

The first line has to end in `OK`. If the last one says `command not found`, log out and in again.

## 2. Protect your photos

An import only reads your photos, unless you add `--relocate` or `--move`. Take a snapshot of them all the same, if their
disk can:

- ZFS: `sudo zfs snapshot tank/photos@before-capsule`
- Btrfs, for a subvolume: `sudo btrfs subvolume snapshot -r /mnt/photos /mnt/photos-before`

If it cannot, mount it read-only while you import: `sudo mount -o remount,ro /mnt/photos`.

## 3. Look at one folder first

Go to a folder on the local disk and run all commands from there. Make a library to rehearse in, and see what an import
of a few hundred photos would do. The second command changes nothing:

```sh
capsule library init ./rehearsal --name "Rehearsal"
capsule import /mnt/photos/Norway --library ./rehearsal --dry-run
```

It counts the files by type and folder, and names copies, empty files and files it cannot read. It also counts photos
that do not say when they were taken. Those get the date of their file.

Every file is imported, documents too, unless you leave it out: `--exclude '*.txt'` for a type, `--exclude '@eaDir'` for
every folder of that name. Keep the quotes, and give the import the same `--exclude`.

## 4. Rehearse on one folder

```sh
capsule import /mnt/photos/Norway --library ./rehearsal
capsule library check --content --library ./rehearsal
```

The first import asks you to choose a passphrase, twice. Later commands ask for it once. **Write it down.** Nobody can
reset it, and no command changes it. It protects the library's keys, not the photos: those are ordinary files in the
library's `media/` folder. Without it you keep the photos and lose their albums and flags.

The import ends with `Done:` and how many files were imported or are copies of another one. Below `Needs attention:` it
says what to look at, such as files it could not read. Empty photos and videos are there too. They are probably
failed copies, so they stay where they are: look for whole ones, and import again. The check reads every photo back. It
has to say `0 problem(s) found`, for as many photos as were imported.

To see that an import can be stopped, import another folder and press Ctrl-C. Run the same command again, and the rest
comes in. That holds after a crash or a power cut too.

Try steps 7 to 9 here as well, if you like. Then delete the folder `rehearsal`.

## 5. Import your photos

Make the library that you keep. It gets a passphrase of its own at its first import:

```sh
capsule library init ./photos --name "Photos"
```

Import in this order, one run for each, because a photo that comes a second time keeps the album and the flag it got
first. Within one run the copy that was changed last is taken, whichever folder it is in. Look with `--dry-run` before
each, and with `capsule inspect --decode` too if you will not keep the old copy.

```sh
# Culled before: marked as picks, so you do not review them again
capsule import /mnt/photos/culled --library ./photos --folders-as-albums --flag pick
# Sorted, not culled
capsule import /mnt/photos/sorted --library ./photos --folders-as-albums
# Everything else
capsule import /mnt/photos/unsorted --library ./photos
```

`--folders-as-albums` makes an album of each folder right below the one you name, with all that is deeper in it. Everything
else goes into the album `Imports`. A photo keeps its name, but not its folder: only the library's import records in
`.library/imports/` say where it came from. `capsule imports find` reads them.

### A Google Photos export

It needs `--provider takeout`, on the folder with all its parts ([](/guides/google-photos-migration/)). Without it the
import stops before its first file, because the dates and captions that Google keeps in `.json` files would be lost. If the
export lies among other photos, import it first, and then the rest without it:

```sh
capsule import /mnt/drive/old/Takeout --library ./photos --provider takeout
capsule import /mnt/drive --library ./photos --exclude '/mnt/drive/old/Takeout/'
```

### If there is no room for a second copy

`--relocate` moves the files into the library instead of copying them. **Use it only when another copy, which you have
checked, is on another disk.** The library must then be on the same file system as the photos, and each ZFS dataset and
Btrfs subvolume is a file system of its own. Capsule refuses anything else before the first file.
Before you start, put files that belong together into one folder, such as a RAW with its HEIC or JPEG. Decide on
`--folders-as-albums` too, and write a list of your files to another disk, because the old folders are empty afterwards.
[](/guides/quick-path/) has the commands, and [](/guides/user-guide/#import-and-back-up) says which files stay behind.

It also refuses a Google Photos export, a folder that Capsule exported, and a camera. Copy those.

## 6. Check, and copy the library elsewhere

```sh
capsule library check --content --library ./photos
capsule library previews --library ./photos
rsync -a ./photos/ /mnt/other-disk/photos/
```

The import makes a thumbnail and a preview of each photo, unless you add `--no-previews`. The second command makes those
that are missing, if any. You can stop it and run it again.

Copy while no Capsule program runs. This is in the library's folder:

| Folder         | What it holds                                                                                                                                                               | Copy it?                                                       |
| -------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| `media/`       | Your photos. Beside each are its small records: captions and flags, its history, and the signed record of its pictures in `derivatives/`, which ends in `.derivatives.cbor` | Yes. Nothing else brings it back                               |
| `.library/`    | The keys, without which no library opens, and the import records                                                                                                            | Yes. Nothing else brings it back                               |
| `derivatives/` | One JPEG thumbnail and one larger JPEG preview of each photo, by year and month                                                                                             | If you like. `capsule library previews` makes them again       |
| `index/`       | What makes opening and searching fast                                                                                                                                       | If you like. `capsule library rebuild ./photos` makes it again |

Keep the library on one file system: give no folder in it a dataset or subvolume of its own, not even `derivatives/`.

To use a copy, copy it back to a local disk first ([](/guides/user-guide/#what-to-copy-elsewhere)). Do not add `--delete`:
a photo that you lose here then stays in the copy.

## 7. Cull

A photo is a `pick`, a `reject`, or `neutral`, which means not reviewed. A flag deletes nothing.

**In the Linux app**, open the library with `capsule-desktop ./photos`. `P` picks, `X` rejects, `U` takes the flag away,
and `Ctrl+Z` takes back the last one. `Escape` goes back one level from everywhere, and `I` shows the camera, the date and
more beside a photo. Before you use the command line again, press `Close Library` or `Ctrl+W`, or close the window: only
one program at a time can have the library open.

**On the command line**, a photo has an id, which is its file's name in `photos/media/`. Look at the files there with an
image viewer, but never change, rename or delete one:

```sh
capsule cull --library ./photos --reject 01a2c753ca2b75da9fc7002d027a92cd --pick 01a2c753ca3c7633a70ea3c8bbf4b7a4
```

Or mark many at once by album or days. This changes only photos without a flag. More than 200 need `--confirm-many`:

```sh
capsule library list --library ./photos --view albums
capsule cull --library ./photos --album <album id> --flag pick --dry-run
capsule cull --library ./photos --from 2021-07-03 --to 2021-07-04 --flag pick
capsule search query is:neutral --library ./photos
```

The last one lists what is left to review.

## 8. Move the rejects to the trash

```sh
capsule cull --library ./photos --filter reject
capsule cull --library ./photos --sweep
capsule trash list --library ./photos
```

The first command lists the rejects, and the second moves them. In the app, `Ctrl+Backspace` does the first, and once more
the second. You can bring a photo back for 30 days, and `--neutral` keeps the next sweep from taking it again:

```sh
capsule trash restore --asset <id> --library ./photos
capsule cull --library ./photos --neutral <id>
```

If only the JPEG of a RAW goes to the trash, the lists show the RAW in its place.
`capsule stack trash --asset <id> --library ./photos` takes both.

The trash frees no space and never empties itself. `capsule trash empty --library ./photos` deletes what is in it for
good. A snapshot keeps the space in use until you delete that too.

## 9. Edit your picks, and take them out

Send copies to a folder of their own, edit there, and collect the results. It needs as much room as the photos you send:

```sh
capsule edit-folder send ./edit --library ./photos --search is:pick
capsule edit-folder collect ./edit --library ./photos --dry-run
capsule edit-folder collect ./edit --library ./photos
```

Save each result in `./edit` under a name that starts like the photo's: `IMG_1_edited.jpg` goes back to `IMG_1.NEF`. Leave
the file `capsule-edit.json` there. Each result is stacked with its photo, and the original stays as it was. Read what the
last command prints before you delete the folder: a file whose name matches no photo is named there, and is not in the
library ([](/guides/user-guide/#edit-in-another-program)).

To give the picks to a program or a person outside Capsule, export them:

```sh
capsule export run --library ./photos --out ./picks --search is:pick --preset archive
```

This writes a ZIP with the originals under their own names, a folder for each album, and captions, flags and dates in files
beside them. Without `--preset archive` it is for somebody else: files named by date, and nothing beside them. Add
`--container folder` for a folder instead of a ZIP.

## When something is wrong

- **A command failed.** It says why, and running it again is safe. Its last line is the path of the log of that run, which has each
  step. Logs are kept for a year ([](/guides/troubleshooting/#logs)).
- **An import could not read files.** It names them and imports the rest. Run it again when the disk or share is back, or
  leave out a file that never reads with `--exclude`.
- **The check finds a problem.** It prints the command that repairs it. A lost or damaged photo comes back from a copy you
  name: `capsule library check --content --repair --from /mnt/photos --library ./photos`.
- **You want to read the report of an import again.** `capsule imports report --library ./photos` prints the last one, with
  every file. To keep the output yourself, end the command with `| tee -i import-1.txt`. Without `-i`, Ctrl-C ends `tee`
  before the report.
- **You want to know where a file went.** `capsule imports find /mnt/photos/Norway/IMG_0001.jpg --library ./photos` prints
  the id of the photo it became.
- **You want to start again.** Delete the library's folder, but never after an import with `--relocate`: it has your photos
  then. `sudo zfs rollback tank/photos@before-capsule` puts them back, and undoes everything else since the snapshot. ZFS
  refuses that when there is a newer snapshot, such as an automatic one. The `-r` that it names destroys the newer ones.

More is in [](/guides/user-guide/) and [](/guides/troubleshooting/). To report a problem, see [](/support/).
