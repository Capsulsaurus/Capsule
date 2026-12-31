---
title: Migrating from Google Photos
description: Export a Google Takeout archive and bring your originals into a local Capsule library
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:6e796e188344b6b6c4a8523b5c894d5d245a4c85ca96ad079e094b47dc239f5b
---

Move your library from Google Photos into a local Capsule library: export with Google Takeout,
import with the `capsule` CLI, and verify. No server is needed for that. The importer's contract is
[](/design/import/pipeline/#third-party-importers).

## Before you start

Treat this as copy-and-verify:

- **Delete nothing from Google until the copy is verified.**
- **Keep the Takeout archive** until you trust the result; it is your reference.
- **Run both for a while** before relying on Capsule alone.
- **Back up the Capsule library** itself.

You need free disk for the archives plus a library of roughly the same size, and the `capsule`
CLI. The archives are read as they are; you do not extract them.

## Step 1: Request your export from Google Takeout

1. Open [Google Takeout](https://takeout.google.com/), choose **Deselect all**, then select
   **Google Photos** only.
2. Choose `.zip`, not `.tgz`, and a per-file size. Large libraries are split into **multiple parts**.
3. Click **Create export** and wait for the emails (hours to days).

## Step 2: Download every part

Download **every** part into one folder of its own; a media file and its JSON sidecar can land in
different parts. A part that was cut short, or a gap in their numbers, stops the import before it
starts, so download that one again. Nothing can tell that the **last** part is missing: compare the
number of files with what Google's email says.

If you have already extracted the parts, name the extracted folders in step 3 instead. Do not
rename or reorganize anything in them: the importer relies on Google's layout.

## Step 3: Import your originals into a Capsule library

:::caution[Will you ever back this library up to a server?]
Do steps 1 to 4 of [](/guides/user-guide/#set-up) first if you can, and import into that library. You can also do steps 2
to 4 afterwards, with a new account: one that is already in use cannot take over a library that holds photos.
:::

Make the library first, if you have none, then import into it:

```sh
capsule library init ~/capsule-library --name "Photos"
capsule import ./takeout-parts --provider takeout --library ~/capsule-library
```

If the parts are in separate places, name **all of them in one command** so sidecars pair with
their media:

```sh
capsule import ./takeout-001.zip ./takeout-002.zip ./takeout-003.zip --provider takeout --library ~/capsule-library
```

The first import into a new library has you choose its passphrase and type it twice. Nobody can reset it, so
write it down first. Later commands ask for it once.

The import scans the export, then copies each file in once, and names it as it goes: imported, a duplicate, or
unreadable.

- Add `--dry-run` to see what would be imported without importing it, and `--exclude '*.mp4'` to leave files
  out. The report names each one. Do not leave out one of the numbered parts: the run stops, because a part
  can hold the captions and dates of photos in the others.
- Without `--provider takeout`, an import that finds an export stops before its first file and names its
  folders. `--as-files` imports the export as ordinary files all the same: the photos come in, but albums,
  favorites, captions and JSON-only times and locations do not.
- An export that lies among other files, as on an old drive, takes two runs. **Import the export first.** Of a
  photo that is in both, the library keeps what the first import says of it:

  ```sh
  capsule import /mnt/drive/old/Takeout --provider takeout --library ~/capsule-library
  capsule import /mnt/drive --exclude '/mnt/drive/old/Takeout/' --library ~/capsule-library
  ```

  The second run may use `--relocate` or `--folders-as-albums`, which an export cannot. A photo that the
  export brought already then stays where it is. The first run copies, so the library's disk needs room for all
  photos and videos of the export, and about a tenth more.
- If you extracted the parts, bring them together in one folder before you import. The record of a photo can be in
  another part than the photo, and nothing tells Capsule that a part is missing which it is not shown.
- A folder of the export without the ones around it, such as `Photos from 2019` alone, is named too, when most of its
  photos have a record.
- A few records that lie loose among other photos are named one by one. Move each with its photo into a new
  folder of their own, and run the import again. Make one for each folder they come from, so that no file writes over
  another of the same name.
- `--move` is refused for an archive, because a file cannot be deleted out of one. Do not use it on
  extracted folders either; copying keeps your fallback intact.
- Re-running is **idempotent**: existing assets are skipped by content hash. Re-run to resume an
  interrupted import.

## How Capsule reads a Takeout export

| From Takeout         | Becomes                                                                             |
| -------------------- | ----------------------------------------------------------------------------------- |
| Capture time and GPS | The file's own EXIF wins; the JSON fills gaps. Google's `(0, 0)` means no location. |
| No time in either    | The time in a video's container, else the date of the file, which import reports    |
| EXIF time, no offset | The offset of the time zone at the EXIF location; else kept as local time           |
| JSON title           | The original file name, even where the archive shortened or numbered it             |
| Description          | Caption                                                                             |
| Favorite             | 5-star rating (Capsule has no separate favorite flag)                               |
| Album                | A user tag with the album title; assets land in the library's default album         |
| Text in the photo    | Its own caption and star rating fill gaps; its keywords become user tags            |

The title of an album is in its `metadata.json`. Google translates that name (`Metadaten.json`). Capsule reads the
translated file only if it also says when the album was made and who may see it, as older exports do. Otherwise the
report names the file, and its photos come in without that tag.

A location taken from the JSON is recorded as **manual**, not EXIF, because it did not come from
the file's bytes.

The importer also handles Takeout's quirks, with deterministic results across runs:

- truncated sidecar names;
- `photo(1).jpg` and `photo.jpg(1).json` duplicates, kept as distinct assets;
- `-edited` copies, including localized suffixes, stacked with their original;
- sidecars split across parts, paired by folder so that two `IMG_0001.jpg` never swap captions.

## What the importer cannot guarantee

These are the known limits of an importer built against the Takeout layout above. They do not fail
the import, which is why the verification below is not optional.

- **Only the fields in the table are read.** Every other field in a sidecar (people tags, for
  example) is not imported.
- **A sidecar can fail to pair or parse.** The report names each one, as a metadata sidecar with
  no file to pair or as unreadable (`--json` calls them `sidecar_without_pair` and `failed`). The
  photo still imports, but without that JSON's caption, favorite or fallback time and location. If the
  disk could not read the JSON, the photo is not imported and is named too, and so is every copy of it
  without a JSON. Run the same command again to take them. If that JSON never reads, leave it out with `--exclude`, and the photo imports without it. A run
  with a file it could not read imports the rest and exits 8.
  Pairing looks only in the photo's own folder of the export, and tries the exact name, then the
  JSON's recorded title, then a shared name prefix of at least 16 characters that the title agrees
  with, so a renamed file or a shorter truncated name can leave its sidecar unpaired.
- **A sidecar that fits two photos is not used.** It is reported, and so is one of a photo that may
  be of another export. This can happen when you import several exports at once from parts that were
  renamed. Give each part the name it was downloaded with (`takeout-20260101T000000Z-001.zip`).
- **Import the exports of different people separately.** Folders and renamed parts do not say whose
  export they are. When two people's exports hold no two different files under the same folder and
  name, Capsule reads them as one export. A photo whose own sidecar is missing can then get the
  caption, time or place of the other person's photo, and no report names it.
- **A part that is there twice is imported once.** A part you downloaded twice, or a ZIP beside its
  extracted folder, brings each photo again. The second copy is reported as a duplicate, with the
  file it is a copy of. Copies that differ in any byte are both imported.
- **A photo in several albums is imported once.** Takeout puts a copy of it in each album's folder.
  The one that is imported gets the tags of all its albums, and the report names it for the others.
- **Edited copies are recognized by a fixed set of localized suffixes** (`-edited`, `-bearbeitet`,
  `-modifié` and a few others). An edited copy in a language outside that set imports as its own
  asset instead of stacking with its original.
- **Google's export is the ceiling.** Capsule imports what Takeout put in the archive; it cannot
  detect an item Google left out. Compare against Google's own item count.
- **A format Capsule cannot decode still imports.** The original is stored byte for byte; only its
  thumbnail or preview may be missing. HEIC photos need a decoder of your system
  ([](/guides/troubleshooting/#heic-photos-have-no-pictures)).
- **Google can change Takeout's layout.** A change in how it names or arranges files can degrade
  pairing without an error. Run the checklist below on every migration, not just the first.

## Verify everything end to end

**Counts.** Re-run the same import; a complete import reports `Nothing to import`. Compare against
Google's item count, expecting fewer assets in Capsule because edited copies are stacked.

**Spot hashes.** Capsule imports bytes unchanged, so a source file's SHA-256 is the asset's hash.
Extract one part into an empty folder, hash a sample of its originals and keep the list:

```sh
unzip -q takeout-parts/takeout-001.zip -d sample
find sample -type f \( -iname '*.jpg' -o -iname '*.heic' \) -print0 \
  | head -z -n 20 | xargs -0 shasum -a 256
```

The `-print0` form matters because the `Google Photos` directory name contains a space.

**Metadata.** Pick a few photos that are in albums, favorited or captioned in Google. Read each
back by hash prefix (eight or more hex characters):

```sh
capsule show --library ~/capsule-library 3b2f9c1e
```

Check that the caption matches, a favorite reads `5/5`, each album is a user tag, and a
JSON-sourced location says `manual`. A field you may still set prints `(not set)`, and one the file never
recorded `(not recorded)`. `capsule match <file>`
shows what Capsule reads from a source file.

## After you've verified

Once counts, hashes and samples check out and you have used both side by side, you can wind down
Google Photos. Keep the Takeout archive, so that you can import again, and a copy of the whole library folder, which holds
the only keys to it ([](/guides/user-guide/#what-to-copy-elsewhere)).
