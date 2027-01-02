---
title: User Guide
description: Day-to-day use of a Capsule library with the capsule CLI — import, back up, verify, organize, and delete safely.
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:7736ab4eaf3d605ee04a72b377dfa1746f69fd3b80d85c47fa11d3c4bf792976
---

This guide covers the `capsule` CLI, the reference client. Read [](/guides/getting-started/) first:
Capsule is not ready for real data. `capsule <command> --help` is authoritative for flags; the
CLI reference ([](/reference/cli/)) lists them all. To go through a first import step by step, without a server, see
[](/guides/local-library/).

## Set up

1. Create a library: `capsule library init ./photos --name "Photos"`. Originals and sidecars in it
   are plaintext. This command asks for no passphrase. The first command that opens the library's keys, which is
   step 3 or an import, asks you to choose one and to type it twice. With `--passphrase-stdin` it takes the one
   line you send. The passphrase protects the keys that seal what leaves this machine. Nobody can reset it and no
   command changes it, so write it down before you import ([](#what-to-copy-elsewhere)). The commands below that work on a library also take
   `--library ./photos`.
2. Name your server, in every shell that runs a command which talks to it:
   `export CAPSULE_ENDPOINT=https://capsule.example`. Without it the CLI looks on this machine, at
   `http://127.0.0.1:3000`. If the server's certificate comes from a private CA, also
   `export CAPSULE_CA_FILE=./capsule-ca.pem`, the file its operator gave you.
3. Create your account with `capsule auth register --library ./photos`, or sign in to one you have
   with `capsule auth login`. A new account's password is typed twice. An account belongs to the library it is registered for: the key that
   proves it is yours is in there, and nowhere else until step 4. For single sign-on, `capsule auth
   login --oidc` opens a browser, and `capsule auth login --oidc --device` shows a code to enter on
   another machine.
4. Set up recovery: `capsule auth escrow --library ./photos`. It shows a secret once and asks you
   to type it back. This step also ties the library to your account where step 3 has not, so `capsule push`
   needs it. A library that already holds photos can be tied to an account that nothing uses yet, so
   register one for it in step 3. Store the printed recovery secret offline. Without it
   and your passphrase, a lost machine means a lost library, because the server cannot decrypt
   anything.
5. If you like, `capsule auth two-factor enable` adds an authenticator app: every password sign-in
   then asks for a code from it, and so does single sign-on. `capsule auth two-factor disable` takes
   it away again, with a code.

To run any of this from a script, see [](/reference/cli/#in-a-script).

## Import and back up

- `capsule import <path>` copies files into the library, signs each asset's provenance and
  metadata, and makes a thumbnail and a larger preview of each photo. `--provider takeout` imports a Google Takeout archive
  with its sidecar metadata ([](/guides/google-photos-migration/)). A caption, keywords and a star rating that
  another program wrote into a JPEG, a TIFF or most RAW files become the photo's own. What could not be taken
  is counted, and named with `--json` as `not_taken`, also when an export says it: the end of a very long
  caption, a label that is too long, or a second place. A file whose data of this kind (XMP) was not read, such as a
  PNG or a HEIC, is counted apart. An `.xmp`, a `.dop` or another
  program's file beside a photo is kept with it, as it is, and is not read.
- You can import from a network share or an external disk. A read that fails is tried again for a few
  seconds. A file or folder that still cannot be read is named in the report, and the rest is imported. If
  the share or disk goes away, the import stops and says so. Connect it and run the same command again: what
  was imported is skipped. Press Ctrl-C once to stop after the file in hand, and go on later in the same way.
  Each file is read from the source once. One that changes while it is read is not imported and is named, so
  run the command again for it. An import that is sure not to fit the free space is refused before it begins,
  and one that runs out of space stops, and goes on when you free some and run it again.
- A file is called a copy of a photo in the library only if the library still has that photo's file. If the
  library has lost it, the import puts it back from yours, and yours stays where it is. The report says so.
- `--no-previews` leaves the previews out, which take about 0.6 MB for each photo. `capsule library previews
  --library ./photos` makes them later, on all cores, but it has to read every photo again, so on a slow disk
  let the import make them. The same command makes what is missing after a power cut, and after an update what
  an earlier version could not, such as the previews of a photo format that is new to Capsule. Stop it with
  Ctrl-C when you need the machine; the next run goes on from there. Run it before `capsule push`, which
  otherwise makes them one photo at a time.
- An extracted Google Takeout among the files, or one of its archives, stops the import before its first file
  unless you add `--provider takeout`, because its photos would lose their dates and captions. The message
  names the folders and the commands for both parts ([](/guides/google-photos-migration/)).
- While it runs, a line at the bottom of the terminal shows how many files and bytes are done of all of them, how
  fast it goes, about how long it still takes, and the file it is at. `capsule library check`, `rebuild` and
  `previews`, `capsule export` and `capsule edit-folder send` show the same. Written to a file, it is a sentence
  now and then, and `--progress json` prints it for a script.
- What needs your attention is at the end of the report, with the first files by name. `capsule imports list
  --library ./photos` names each import, and `capsule imports show` lists all files of one.
- The whole report, with every file by name, is also kept in a file in the library. The last line of the import
  names it, and `capsule imports report --library ./photos` prints the last one again.
- A photo that you threw away is not imported again. If its copy in the library is in the trash, the report
  says so under what needs your attention, and the file stays where it is, also with `--move` and
  `--relocate`. Emptying the trash deletes the library's copy, so keep the file, or bring the photo back with
  `capsule trash restore`.
- To see first what an import would do, add `--dry-run`. It imports nothing, and shows what would come in by
  extension and by folder, and which files are duplicates, are empty, cannot be read, do not say when they were
  taken, or can get no preview. With `--json` it lists every file. To find duplicates it reads the whole source,
  and the import reads it again, so on a slow share you may prefer to import at once.
- To see which files Capsule can show, use `capsule inspect /mnt/photos`. It needs no library, imports nothing
  and is quick, because it reads only the start of each file. It counts the files that get previews by format,
  and names those that nothing here decodes, such as videos, and those it does not recognise. `--all` names
  every one of them. A file that is recognised can still be damaged: `--decode` really decodes the photos, which
  takes about as long as an import. The import keeps every file, whether it can show it or not.
- A photo or video of 0 bytes, or a file with nothing but zero bytes, is not imported. It is probably a copy
  that failed, for example from a phone. The report lists each one as `empty`, and the file stays where it is.
  Copy it again from where it came from and run the import again: it then takes the whole file. Other files of
  0 bytes, such as a `.nomedia`, stay too. Nothing is missing there, and they are listed as `other_empty`.
- The dry run also lists photos and videos that are damaged, such as one that a failed copy cut short or wrote
  twice into one file. It says why, and names the whole copy if it finds one. Look first at those under
  `Damaged, and no whole copy was found`, because the source may have the only one. A file under
  `Perhaps damaged` is often fine, and is imported. To keep the list, add `--json` and write it to a file:
  `capsule import <SOURCE> --library <LIBRARY> --dry-run --json > dry-run.json`. Each such file has a `verdict`
  and a `verdict_reason` there.
- **The check does not find all damage.** It looks at how a file is built and decodes no picture. It checks JPEG, HEIC,
  MP4, MOV, TIFF and most RAW files. Others, such as PNG, WebP, Canon CR3 and Matroska, are imported without a check,
  and the report says how many and which. Before you delete the only copy of such files, run
  `capsule inspect --decode <SOURCE>`. It decodes every photo it can and names those that fail. Only for a PNG
  without animation does this prove that the photo is whole. A WebP or GIF can decode although a part of it is
  lost, so it stays in the list of files that could not be checked. Look at such photos yourself. No command decodes
  videos yet.
- An import leaves damaged photos and videos where they are, and its report lists them in the same way. Before
  you delete one, make sure that you have the whole photo or video. If you want the damaged files in the library
  as they are, for example because nothing better exists, add `--include-damaged`.
- `--exclude '*.mov'` leaves files out, and can be given more than once. `'@eaDir'` leaves out every folder of
  that name with all it holds, and `'2019/raw'` that one folder below the source. Keep the quotes. An
  absolute path, such as `'/mnt/drive/old/'`, matches capital and small letters exactly; everything else does not
  tell them apart. Every file left out is named, and so is a link to a folder, which an import does not follow.
- `--folders-as-albums` puts each folder right below the source into an album of its name, and makes the
  album if there is none. Name the folder that holds them all: `capsule import /mnt/photos --library ./photos
  --folders-as-albums`. A deeper folder goes with its top folder, and files in no folder go into your default
  album or the one `--album` names. If two albums have a folder's name, nothing is imported: rename the
  folder, or leave it out with `--exclude` and import it by itself with `--album`. A photo that lies in two folders, or that you already have, stays in one album, and the report counts it.
- `--flag pick` marks every photo the import adds, for folders you have culled before. Photos you already
  have keep their mark.
- `capsule imports find <file> --library ./photos` says which photo a file became, and
  `capsule imports paths <asset id>` every place a photo was imported from, so its old folder is not lost.
  `capsule imports list` lists the imports, those that were interrupted included. This record stays in
  the library on this computer. It is not uploaded, and `capsule backup` leaves it out.
- To import a large folder again faster, add `--skip-unchanged`. A file whose size and modification time
  are as they were is then not read. If its content changed all the same, the change is not noticed.
- `capsule push` uploads the library. Uploads resume where they stopped, so re-running `push` is
  always safe. After each asset, `push` asks the server to confirm it durably holds every blob and
  keeps the server's signed custody receipts in the library. A failed asset is reported and the run
  carries on. The command exits non-zero if any asset failed, and `--json` lists each asset's
  outcome.
- `capsule import --push` does both in one step.
- `capsule import --stream` is for an import that does not fit on this machine. It imports one file,
  uploads it, and deletes the library's local copy once the server confirms it holds the file. You
  must be signed in first. If the connection drops, the run stops; run the same command again.
  Your source files stay unless you add `--move`. `capsule cache fetch` brings an original back.
- Tags and ratings that a file manager keeps in the file system, not in the photo, are not copied. The report
  counts the files that have such extended attributes, and `--json` names them. `--stream --move` deletes
  the source, and they are gone with it. `--relocate` keeps them.
- `capsule import /mnt/photos --library /mnt/library --relocate` moves your files into the library instead
  of copying them, so it needs almost no free space. It is for a collection too large to be on the disk
  twice. **Have another copy of the files first.** Afterwards the library holds the only copy on that
  disk, and emptying its trash deletes it for good.
  - It refuses a Google Photos export given with `--provider takeout`, a folder that Capsule exported, an archive
    and a camera. Import those without `--relocate`, which copies them.
  - The files and the library must be on the same file system. The library must not be inside the folder
    you import, nor the folder inside the library.
  - Close every program that has the files open, and stop sync tools that write to the folder.
  - Look first with `--dry-run`. It names the files that cannot be moved, such as links, files with a
    second hard link, files of another user, and files of another Capsule library. They stay where they
    are, and so do duplicates, files whose copy is in the trash, empty files, and files from which the
    import put a lost original back.
  - A dry run reads the whole folder to find duplicates, and the import then reads it all again. For
    10 TB on one spinning disk that is about 11 to 14 hours more. Try a dry run of one folder first.
  - Before you delete what is left of the folder, read the report. Every file in it that is not
    `imported` is still in the folder or, for `not_put_back`, whole in the library. That includes files
    Capsule never imports, such as `.DS_Store` and what a `.git` or `.dra` folder holds.
  - If the import is cut off, by a crash or a power cut, run the same command again. A file that was
    half way goes back to its folder when the library is next opened. If something new has its old name,
    both files are kept, and Capsule says where each is.
  - `capsule library check --content` afterwards reads every file and reports any that is damaged.
  - The import has not been tested on ZFS, with a real power cut, or on a disk that
    really runs full.
- **Keep your originals until custody is verified.** An asset is safely stored only once the
  server reports it durable and has issued a signed custody receipt, which `push` reports as
  verified. Do not delete source files before then. `import --move --push` deletes each source only
  after its asset is verified. Without `--push`, `--move` keeps every source and says so, and a
  later `import --move --push` over the same files releases them. A run that asked the server and
  still kept a source names it and exits with 8.
- `capsule restore` downloads originals and checks them byte for byte against what was signed at
  import.
- `capsule export run --library ./photos --out ./leaving` writes photos as ordinary files in a ZIP, for
  somebody else: named by date, with no metadata files beside them. **The photos themselves still hold what
  the camera wrote, the place included**; `--as jpeg` writes copies without it. `--preset archive` is for
  taking your own library elsewhere: the imported names, a folder per album, and the metadata as XMP and
  JSON. Choose photos with `--asset`, `--album`, `--search` or `--from` and `--to`, and look first
  with `--dry-run`. A run that was cut off goes on with `capsule export resume`. It is not a backup:
  Capsule cannot restore from it. `capsule import` of the folder, or of an extracted archive, into
  another library brings each photo with its caption, labels, rating, date and place. Add
  `--folders-as-albums` to `import` to get the albums back.
- `capsule library check --content` re-reads every photo in the library and reports files that were
  damaged or lost. With `--repair` it puts back what it can: a lost or damaged photo from elsewhere in the library, from a
  folder you name or from the server ([](#something-is-missing-or-renamed)), and a damaged record from its
  sealed copy. Damaged files are kept, not deleted: `capsule library quarantine` lists
  them.
  It also names records that are missing, such as an album's document or the record of an import. Those
  come back only from a copy of the library ([](#what-to-copy-elsewhere)). Thumbnails and previews that are missing
  or that a power cut left torn are no damage: it counts them and names the command that makes them,
  `capsule library previews`.
- `capsule cache sweep` frees space by removing thumbnails, previews and originals that came from the
  server, least recently viewed first. `capsule cache fetch` puts missing originals back, one by one or
  all of them, photos in the trash included. A computer cannot tell what its connection costs, so say so with
  `--path-cost metered`, or `--path-cost constrained` to save data. It then asks first, or refuses in a script
  without `--spend-data`. `capsule push` keeps previews and originals back there, and sends them with
  `--spend-data`. `capsule network policy` shows what may be sent on such a connection, and
  `capsule network set` changes it.
- `capsule backup export --library ./photos backup.tar` writes the whole library to one encrypted file.
  It opens with your recovery secret and nothing else, so set recovery up first. It needs every original
  on this device: it names the ones that are not, and writes nothing until you fetch them.
- `capsule backup verify --library ./photos backup.tar` reads the file through and tells you whether every
  original in it opens, and whether the history and metadata of the photos you do not have verify.
- `capsule backup restore --library ./photos backup.tar` says what the file would add, and with `--commit`
  adds it, with captions, labels, ratings and dates. It never changes a photo you already have. It names each
  photo it leaves as it is, refuses, or can restore only without its metadata, and says why. `--json` lists
  every photo. On a new machine run `capsule auth recover` first.

## What to copy elsewhere

Your photos in `media/` are ordinary files: any program can open them, without Capsule, a passphrase or a server.
What you do with them in Capsule needs the library's keys. Those are in two small files, and Capsule cannot make
either again:

| Copy                    | What it is for                                                                                                                 | If it is lost                                 |
| ----------------------- | ------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------- |
| `.library/account.cbor` | Who you are: the keys of your account and of this device, locked with your passphrase                                          | The library does not open                     |
| `.library/albums.cbor`  | The keys of your albums, locked with a key in the first file                                                                   | The library does not open                     |
| `.library/`, all of it  | Both of those, the names and settings of your albums, which file each photo was imported from, and files set aside or replaced | Those are lost, and the library does not open |
| `media/`                | The photos. Beside each one are its caption, rating and history, which the photo's own file does not have                      | The photos are lost                           |

**Copy the whole library folder**, to another disk, once the first import is done. If that is too much at once,
copy `.library/` first, and `media/` as soon as you can: `.library/` alone brings no photo back. After an import
with `--relocate` or `--move` there may be no other copy of your photos.

1. Let every `capsule` command finish, and close the app.
2. Copy the folder with its hidden files: `rsync -a ./photos/ /mnt/other-disk/photos/`. Without `--delete`, a
   photo that you lose here stays in the copy.
3. Copy it again after each import, and after you make an album or edit photos. An older `.library/albums.cbor`
   does not have the keys of newer albums.

To use the copy, copy it back to a local disk and open it there. Every command that opens a library writes to it,
so a library on a read-only disk or in a snapshot cannot be opened yet. Do not work in two copies of one library:
they do not merge. For a second computer, see [](#sync-another-machine).

**Let your computer remember a library.** On Linux, `capsule library remember --library ./photos` keeps what opens
the library in the key store of your desktop, such as GNOME Keyring. Commands then ask for no passphrase. Any program you
run on this computer, and anyone who can sign in as you, could then open this library. Choose a long passphrase and write
it down all the same: another computer needs it, and so do hidden photos, the trash and `capsule auth rotate-keys`.
`capsule library remembered` lists the libraries, and `capsule library forget --library ./photos` ends it. When a
command can't reach the key store, as over a remote login or in a container without your desktop's session, it says so for
a library that you let the computer remember, and asks for the passphrase.

In the Linux app, turn on `Remember on This Computer` where it asks for the passphrase. The app and the commands
remember the same libraries, so one that you let either remember opens in both. `Forget on This Computer` in the app's
menu ends it. When the key store
takes long to answer, `Enter Passphrase Instead` asks for the passphrase without it.

**Open a library again.** The first page of the Linux app lists the libraries you opened in it, the last one first. Click
one to open it. One whose disk is not connected stays in the list and says so. `Open the Last Library at Start` has the app
open it when it starts. It is off until you turn it on, and a library that this computer does not remember still asks for its
passphrase. The list is a file in your home folder, so whoever can read your files can see which libraries there are and
where. The button beside a library takes it off the list, `Clear List` empties it, and `List Opened Libraries` turns it off.
`capsule library recent` shows the same list, and its `--remove`, `--clear`, `--keep` and `--open-last` change it. None of
this changes a library.

**The passphrase cannot be changed.** No command does that yet, and nobody can reset it. The copies are locked with
it, so keep it written down, and not beside them.

- **Without a server account, a lost passphrase cannot be recovered.** Neither can a lost
  `.library/account.cbor` of which you have no copy. You keep the files in `media/`, and you lose what needs the
  keys: opening the library, its albums, and changing anything in it.
- With a server account and recovery set up (steps 2 to 4 of [](#set-up)), your recovery secret makes a new
  library with a new passphrase, your keys and your albums. `capsule sync` then brings in the photos that you
  had pushed. The recovery secret is another secret than the passphrase: write down both.

`capsule library check --content --library ./photos` tells you whether the library, or a copy that you brought back,
is whole.

## Organize

- `capsule album create "Norway" --library ./photos` makes an album and prints its id.
  `capsule import --album <id>` puts files straight into it, and
  `capsule library list --library ./photos --view albums` lists the albums you have.
- `capsule edit caption "Low tide" --asset <id> --library ./photos` sets a caption, `--clear` in place
  of the text takes it away, and `capsule edit rating 4 --asset <id>` gives 0 to 5 stars.
- **Albums** can share photos: `capsule album add --album <id> --asset <id>` puts one in a second album.
  The photo is stored, and counted against your quota, once. Its caption, labels and rating are kept
  per album, and the people in one album do not learn of the other. `capsule album move` takes the photo out
  of the album it was in. If the other album already has that photo from elsewhere, its caption, labels and rating
  there stay as they are, and the one you moved goes to the trash with its own. The command then says so
  (`trashed` with `--json`), and lists what the photo in the other album does not say. `capsule album default --set <id>` chooses where new photos go, on every device.
- `capsule album create <name> --keep-deleted-days <n>` makes an album that keeps deleted photos for longer than
  30 days. It cannot be changed later.
- `capsule album late --library ./photos` lists photos and edits that reached your account after their album
  had moved on to new keys, signed by a device you have since removed. Capsule holds them, because
  whoever has that device could have made them later. If you know a photo, `--admit <asset-id>` lets it in,
  and the next `capsule sync --library ./photos` brings it into the library.
- `capsule duplicates list` finds files that were imported more than once, and `capsule duplicates merge --keep <id>`
  keeps one in every album the copies were in. The others go to the trash. It names each copy whose caption, place or
  regions were not taken because the kept photo says something else: write down what you still want of it before the
  trash is emptied.
- `capsule moderation record` shows what the server's operator did to your account, such as a suspension or a photo
  they stopped serving, and why if they said. Your library keeps each signed entry, so the command also tells you
  when an entry is later missing or changed, and when a photo is not served and no entry says why.
- `capsule stack hide --asset <id>` hides a photo and every file stacked with it, such as the RAW of a JPEG or the
  rest of a burst. `unhide`, `trash` and `restore` do the same for a whole stack. `--dry-run` lists the files first,
  and a change of more than 200 files needs `--confirm-many`. The next `capsule push` sends it.
- `capsule moderation block <user-id>` shuts somebody out of the albums you own, at once, and keeps either of you from
  adding the other to one. `unblock` lifts it, and `blocks` lists whom you block. What they already downloaded stays
  with them, and an album somebody else owns is theirs to change.
- **Labels** are free-form and attach to an asset, a stack (RAW+JPEG pair, burst, bracket), an
  album or a region of an image (`capsule label add`, `capsule region add`).
- `capsule show <asset> --library ./photos` prints what an asset's signed metadata records: caption, rating,
  labels, location, capture time, camera, exposure and original file name. A field you have not set reads
  `(not set)`, and one the file never recorded `(not recorded)`. Heights and distances follow the region of your
  terminal (`LC_MEASUREMENT` or `LANG`); `--json` is always metric.
- `capsule places names --library ./photos` names the places your photos were taken, on this machine
  and without a network, and `capsule show` then prints the name. `--language zh-Hans` picks the
  language, for both commands. The built-in data knows countries and their regions. For cities,
  `capsule places fetch` downloads more data after asking, and `--region CA` adds a country in full
  detail. It asks public mirrors for those files, which tells them this machine's address and the
  countries you picked, and sends nothing of yours. `capsule places credits` lists the data's sources.
- `capsule search query "beach -#work after:2023 is:pick" --library ./photos` finds photos by what they are
  labelled, their caption, place, album, camera, date and rating. It runs on this machine and sends nothing.
  `in:`, `near:`, `camera:`, `rating:>=4` and `has:location` narrow it, `OR` joins alternatives, and
  `capsule search explain` prints how a query was read. A misspelt word finds the closest name and says so.
  Hidden photos and the trash are searched only with `--view hidden` or `--view trash`. The last 20
  searches are kept in the library's local catalog, which is not encrypted, until `capsule search clear`.
- `capsule repair capture-time` finds assets whose capture time disagrees with the original's
  EXIF and, with `--apply`, corrects them. It also recovers the time of photos whose camera wrote no
  time zone, which earlier versions dated by the import. A photo or a video that does not say when it was taken
  is dated by its file, or by the import where the file has no usable date either. This command lists those
  too, until you give them a date. `capsule edit location` and
  `capsule edit capture-time` correct one asset.
- `capsule repair video-info` finds videos that an earlier version imported without their codec, frame
  rate and duration, and with `--apply` records them. It needs the originals on this machine.
- `capsule metadata time shift -2h --from 2021-07-04 --to 2021-07-18` corrects a whole trip whose camera clock
  was wrong, and `capsule metadata time zone Asia/Tokyo` one whose time zone was. Choose the photos by
  `--asset`, `--album` or the dates on the photos, and look first with `--dry-run`. `capsule metadata time undo`
  gives them their earlier times back.

Every edit is a signed, append-only change: the earlier value stays in the asset's provenance
history. An edit made on one device against an older version than the server holds is refused, and stays on
that device until it is made again.

## Edit in another program

Do not open photos in the library folder with an editor. Send copies to a folder, edit there, and collect the
results:

1. `capsule edit-folder send /srv/edit --library ./photos --search is:pick` copies your picks there, under their
   own names, with their `.dop` and other sidecar files. `--album` and `--asset` choose photos too. To edit on
   another computer, such as a Mac, share that folder with it. It must be able to write there.
2. Edit the photos. Export the results into the same folder, or one inside it, and keep the start of the name:
   `IMG_1_DxO.jpg` goes back to `IMG_1.NEF`.
3. `capsule edit-folder collect /srv/edit --library ./photos` takes the results into the library. Each is
   stacked with its photo, and a changed `.dop` is kept as a new version. The files stay in the folder.

Your originals never change, and neither command writes over a file or deletes one. Run either again whenever you
like: a photo or a result that is there already is not taken twice. A second send also brings a `.dop` that the photo
got since, and names one that differs in the folder without touching it. A file that is still written is left for the
next collect. Read the report before you delete the folder: a file whose name matches no photo is named there and is
not in the library. Look first with `--dry-run`. Leave `capsule-edit.json` in the folder, because without it nothing
can be collected.

In the Linux app, `Edit in Another Program…` does the same for the photos you selected or for all that a filter
shows, such as your picks. `Check` is the `--dry-run` of a collect.

A star or a caption that you set in the other program stays in its own file. Capsule does not read it.

## Delete safely

Fix metadata such as geolocation before you delete, while the surrounding assets still give you
context. A photo with no location of its own is easy to place while its neighbours from the same
walk are in the library; once they are gone, so is that context.

- `capsule library list --library ./photos --near 48.8584,2.2945,5km` lists the timeline's photos
  taken within 5 km of a point, and `--bbox S,W,N,E` those taken in a box of degrees. Both read the
  library on this machine and ask no server.
- `capsule cull --library ./photos` flags assets as pick, neutral or reject and filters by flag. `pick`
  means reviewed and kept, `reject` means to the trash, and `neutral` is no flag: still to review.
- To flag many photos at once, give `--flag` and say which: `--album <id>`, `--search 'is:video'`,
  `--from 2024-06-01 --to 2024-06-30`, `--import-run <id>` (from `capsule imports list`), or `--asset <id>`
  for one photo with its whole stack. Only photos without a flag change, unless you add `--overwrite`.
  A photo you name with `--pick`, `--neutral` or `--reject` in the same command gets that flag instead.
  `--dry-run` shows what would change, and more than 200 photos need `--confirm-many`. If a run is cut
  off, run it again: it does what is left. `capsule search query is:neutral` finds what has no flag yet.
- `capsule cull --sweep` moves rejects to the trash, and with `--dry-run` lists them first. Trashed assets stay recoverable for the
  retention window before they are purged: `--retain-days`, or without it as long as their album
  keeps deleted photos.
- `capsule trash delete --asset <id>` moves an asset to the trash on the server as well as in the
  library. An asset already in the trash, for example after `capsule cull --sweep`, keeps the
  retention window it was trashed with: `--retain-days` applies only to a fresh delete, and
  `--json` reports the window sent as `retention_until`.
- The window starts when the server receives the delete, so a photo deleted offline still has all of
  it. In an album someone shared with you, another member's photo stays recoverable for at least as
  long as the album keeps deleted photos, whatever `--retain-days` says. The server also has its own
  minimum, normally 7 days, and frees the space of a photo you purged once that has passed.
- `capsule trash restore --asset <id>` brings an asset back. A restore after the retention window
  has closed is refused (`retention_elapsed` under `--json`) and not retried; the asset stays in
  the trash until it is purged.
- With no account signed in, `trash delete` and `trash restore` change the library alone, and say so
  (`local` under `--json`). If the library has an account, `capsule push` sends the change once you
  have signed in.
- `capsule trash list --library ./photos` shows what is in the trash, how much space each asset takes
  and until when it can be restored. It asks no server.
- `capsule trash empty --library ./photos` deletes everything in the trash for good, without waiting
  for the retention window. It names the number of assets and the space, and asks first; `--yes`
  answers for a script, and `--dry-run` only shows what would go. A library without a server keeps its
  trash until you do this. The space may stay in use: a snapshot of the file system still holds the
  files, and so does a source that was cloned at import. An original that is also in another album is
  kept there and not counted.
- The import record keeps the path and the SHA-256 of a photo you deleted for good, so `capsule imports find`
  still says that you had it. To remove that too, first collect every `run_id` that names the photo:
  - `capsule imports find <source path> --json` gives the runs that met the file at that path, those where it failed
    or was interrupted included.
  - `capsule imports paths <asset id> --json` gives the runs and paths recorded for that id. A photo put in another
    album has a new id there, and earlier records do not name it. So ask for the id it had before as well, which
    `imports find` shows as `asset_id`. Then use `imports find` on each further path this gives.

  Then delete `.library/imports/<run id>.jsonl` and `<run id>.report.txt` in the library for each of them, while Capsule is not running. This
  forgets where every photo of those imports came from, and changes no photo.

## Something is missing or renamed

If a file in the library's folder was renamed, moved, damaged or deleted, Capsule can often put it back. None
of this needs a server or an account. Do not delete or move anything in the library's folder before you have
done step 1: a file that looks like rubbish may be a photo.

1. See what is wrong. This changes nothing. It reads every photo, which is slow for a big library. Without
   `--content` it is much faster and finds what is missing or has another size, but not every damaged file.

   ```sh
   capsule library check --library ./photos --content
   ```

   A photo that was only renamed, or moved inside `media/`, is found by its content, and the check says
   where it is.
2. Put back what the library, or your server if you use one, still holds. Renamed and swapped photos get their own names again.

   ```sh
   capsule library check --library ./photos --content --repair
   ```

3. If photos are still lost and you may have them in another folder or on another disk, look there. They are
   found whatever they are called, and copied. That folder is only read.

   ```sh
   capsule library check --library ./photos --content --repair --from /mnt/old-disk
   ```

- Nothing is deleted or replaced. A damaged file is set aside first, and
  `capsule library quarantine --library ./photos` lists those.
- If a repair is cut off, run the same command again.
- If a whole folder of `media/` was renamed or moved, the check says where it is and where it belongs, and
  moves nothing. Move the folder back with everything in it, then check again. Until then you can see and
  export its photos, and Capsule refuses to change or delete them. If only some photos in a folder are in the
  wrong place, the check says so and names their files. Move only those.
- If the check says that a photo has two sets of files, it also says which has the longer history. Never move
  one onto the other. Move the one you do not want out of the library's folder, keep it, and check again.
- If a file or a folder cannot be read, the check says so and leaves it. Look at the disk and the permissions
  first. If the disk cannot read a photo any more, or the file is a link that leads nowhere, move that file
  out of the library's folder yourself. It then counts as lost, and step 3 brings it back from another copy.
- Files in `media/` that belong to no photo are listed and stay where they are.
- A photo marked `HIDDEN` is not shown in Capsule until its files are back. What is left of them is untouched.
- If the check says that the `index/` folder is missing, run `capsule library rebuild ./photos`.
- A photo whose `.provenance.cbor` file is lost stays hidden, and Capsule cannot make that file again. The
  check names it. Put it back from a backup of the library's folder. The same goes for a lost `.metadata.bin`
  file: that photo is still shown, but it cannot be backed up or sent to a server.

## Share

- `capsule share create --album <id>` or `--asset <id>` issues a view-only link; `--protect`
  adds a link passphrase and `--expires-at` an expiry. The link carries its key in the URL
  fragment, which never reaches the server. It opens the assets the album holds now: share the
  album again for ones you add later. Hidden photos of an album stay out, and the command says how
  many: `--include-hidden` shares them too, in that one link. A link made by
  an older Capsule may have them: revoke it if you do not want that.
- `capsule share revoke <id>` stops a link from opening.
- `capsule share open '<url>' --out ./from-alex` saves the files of a link somebody sent you. It
  needs no account, and it runs no code from their server, which opening the link in a browser
  does. It asks for the link passphrase if there is one. Files already in the folder are left
  alone, so running it again goes on after an interruption.

**Links made by an earlier build no longer open.** Revoke each one and issue a new link. An album
link of that time carried the album's own keys, which open everything added under them later, so
revoke those even if nobody uses them. The id to revoke is the 32 characters after `/s/` in the
link's URL. If you no longer have the URL, `capsule auth activity --limit 1000` shows the id in the
`share_link.created` entry of each link you issued in the last 90 days.

## Take files from others

- `capsule drop link create --library ./photos` issues a link through which anyone can send you
  files from a browser, without an account. The files are encrypted before they leave the browser
  and wait on your server. `--max-file-count`, `--max-total-bytes`, `--max-file-size`,
  `--expires-at` and `--single-use` limit the link, and `--protect` asks senders for a passphrase.
  Copy the URL when it is printed: it cannot be shown again.
- `capsule drop link list` lists your links and what each has taken, and
  `capsule drop link revoke <id>` closes one.
- `capsule drop list --library ./photos` lists what arrived. The sender chose the name and the
  type, so read them as a stranger's words.
- `capsule drop adopt --library ./photos <id>` adds a file to your library and pushes it. `--all`
  takes everything, and `--album <id>` puts it in an album, where every member can open it. If it
  is cut short, run it again.
- `capsule drop reject <id>` deletes a file for good.
- `capsule drop send <url> <file>...` sends files through a link somebody gave you, without a
  browser or an account. If the server makes it wait for more than 30 seconds, it says why and
  until when.

## Check who you share with

The server tells you which key belongs to whom. To make sure it does not lie, compare the safety number:

- `capsule contact show <user id> --library ./photos` shows the number that you and the other person have in
  common. They see the same one when they run it with your id. It works for people you share an album with.
- Have them read it to you, in person or on a call, and run
  `capsule contact verify <user id> "<number>" --library ./photos`. From then on this library refuses any
  other key of theirs until you compare again. Do it on each of your devices.

## Sync another machine

- `capsule sync --library <path>` brings a library up to date with your other devices. It verifies the
  signatures of every change, then takes in the photos you added, edited, deleted or restored elsewhere, and
  downloads the originals this library does not have. The first sync of a new machine downloads all of them.
  `--dry-run` shows what the server has and writes nothing.
- A photo that the other device has not finished uploading waits, and a later sync brings it in. When
  something could not be fetched, the sync says which photos and exits with 8. Run it again to go on.
- If you edited the same photo on both machines, both edits are kept. The sync says when to run
  `capsule push`, so that the other machine gets them too.
- `capsule list` shows what verified and says how many entries did not. Without `--library` nothing can be
  verified, so new entries wait for a sync that has it.
- `capsule sync forget <asset>` drops an entry that waits and that nothing can verify, such as one
  that claims to be from a version of Capsule that does not exist. What verified stays. Update
  Capsule and sync first: an entry from a real newer version is worth keeping. While one is held, the
  photo cannot be edited or purged here. Once you drop the last one it can, unless the library itself
  holds files of the photo from a newer version, and an edit you then make does not include what the
  dropped entry said.
- `capsule device add --library <path>` on a machine you use, and `capsule device join <code> --library <new path>` on
  the new one, make the new machine a device of your account. Sign in on both first. Both show the same twelve digits:
  compare them on the two screens before you confirm. Then `capsule sync --library <new path>` fills the new library.
- `capsule device list` shows your devices, and `capsule device remove <id>` removes one you gave away or that broke.
  It does not lock out somebody who took or copied a device: see `capsule auth rotate-keys` below.
- `capsule auth recover --library ./new` brings the account onto a new machine from the recovery secret, when you
  have no other device. Sign in first with `capsule auth login`. The new library has your keys and albums and no
  photos: `capsule sync --library ./new` brings them in. `capsule restore --library ./new --out DIR` writes only the
  originals to a folder, each named by its asset id.
- `capsule auth escrow --replace` sets a new recovery secret. With `--current-secret` it works at once.
  Without it the new secret works after 7 days, and the old one can stop it until then.
- `capsule auth recovery-kit --library ./photos --out FILE` writes a copy of your recovery backup for you to
  keep, and prints a short part to put on paper. Either brings your account back without the server, with
  your recovery secret: `capsule auth recover --library ./new --kit FILE`. The paper does not hold your album
  keys. Keep the kit and the secret in two places. Write a new kit when `capsule auth recovery` says so.
- `capsule auth recovery --library ./photos --check` asks for your recovery secret and tells you whether it
  still works. It does not send it anywhere. `capsule sync` says when it is time.
- `capsule auth recovery` shows how recovery stands and whether a change is waiting.
- `capsule auth recovery --library ./photos --restore` gives a server that lost your recovery backup, or the
  whole account, what this library has a copy of. If the account itself is gone, register again first with the
  same library. If the server went back to a backup from before you changed your recovery secret, yours may take
  effect only after 7 days, and the command says so. Until then only the earlier secret works there.
- `capsule auth rotate-keys --library ./photos` gives the account new keys after a device was stolen or
  copied. It needs your recovery secret and a recent sign-in. Every other device is removed: push what
  they hold first, and bring them back with `capsule auth recover`. Then run `capsule push`, which gives
  every album new keys, and make new upload links in the place of old ones.
- `capsule auth end-account --library ./photos` is for when a device was stolen and you no longer have your
  recovery secret. Nothing can be added to the account afterwards, by anybody, and nothing takes that back.
  You can still read, export, delete and restore what it holds, but a photo you changed and did not push
  before cannot be deleted or restored. If somebody deleted your photos, restore them within a week,
  then export. With no device left, `capsule auth recover` and your recovery secret still give you a
  library to export from. Register a new account, and tell the people you share
  with its id yourself.
