---
title: Metadata
description: The CBOR sidecar schema v1, its encoding and binding rules, and identifiers
audit: none
governs:
  - capsule-core/src/sidecar/**
  - capsule-core/src/cbor/**
  - capsule-core/src/exif/**
  - capsule-core/src/domain/**
  - capsule-core/metadata-schema.json
  - capsule-library/src/lifecycle/metadata.rs
  - capsule-library/src/sidecar_io.rs
---

A photo without its metadata is half lost: when it was taken, where, by which camera, what its owner called it, which
album it is in. Capsule keeps all of that in one signed CBOR document beside the original, the sidecar, rather than in a
database. A library can then be rebuilt from its files, and a device that holds the files holds everything.

The sidecar is the canonical record for every asset. On the device it is plaintext, like the original it describes
([](/design/filesystem/client/)). The server holds it only sealed.

## Risk

Four things go wrong with metadata. An older client drops a field it does not know and signs the rest. Two devices
encode the same values differently, and signatures break on one of them. Two people edit at once, and one edit vanishes.
And a share carries more than its sender meant, such as the coordinates of a home. The rules below answer the first two
here; [](/design/metadata/merge/) answers the third and [](/design/metadata/privacy/) the fourth.

The code is the source of truth for every shape. The sidecar's fields are Rust types, and
[](/reference/metadata/) is generated from those types and their doc comments, so a field is changed there and never on
a page. This page owns what no type can say: the rules the fields obey. Other pages name fields and never declare them
again.

```mermaid title="From a file to a sealed, signed sidecar"
flowchart LR
  orig["Original"]:::client -- "extracted facts" --> side["Sidecar:<br/>canonical CBOR"]:::client
  edit["User edits"]:::client -- "registers and sets" --> side
  side -- "signed" --> blob["Sealed metadata blob"]:::client
  blob -- "hash" --> man["Signed manifest"]:::client
  man --> srv["Server:<br/>manifest and ciphertext"]:::server
  blob --> srv
```

## Sidecar Schema v1

Every field is in [](/reference/metadata/#sidecar).

:::rules[Schema]{complete}

S1. `tags_user` holds the asset's user labels and `regions` its labelled image regions. [](/design/organization/#labels)
specifies both, with the stack and album label records.

S2. `regions`, `media_subtype`, `original_filename`, `source_times`, `capture_settings`, `video`, `edits` and
`sensitivity_ai` are additive keys, added without a schema bump: an older reader keeps each verbatim. Unknown keys are
preserved verbatim at every depth, inside a known value as at the top level, re-signed with it, and never acted on. A write that replaces a value whole
carries the unknown keys of the one it replaces, since its author never saw them. An add id and a signature are compared
whole, so an unknown key in one refuses the sidecar and nothing is dropped.

S3 (planned #1621). `sensitivity_ai` holds the sensitive-content flag ([](/design/ai/#sensitive-content)). The AI writes
it. A user can only dismiss it, writing `flagged: false` under the same model id and version. It merges as a register
(:rule[L2]).

:::

### Value Types

The compound values, such as a location or a labelled region, are in [](/reference/metadata/#value-types).

### CRDT Types

The shape of each merged value on the wire, over its value type `T`. [](#collaborative-metadata) says how each merges.

Their fields are in [](/reference/metadata/#crdt-types).

### Original File Name

`original_filename` is the name the original had when it entered the library. Export's `original` naming scheme and the
info page use it.

:::rules[Original file name]{complete}

N1. Where it comes from:

| Origin              | Name                                                          |
| ------------------- | ------------------------------------------------------------- |
| Desktop             | The imported file's name                                      |
| Apple platforms     | The original filename Photos records for the asset's resource |
| Android             | The MediaStore display name                                   |
| An exporter archive | The name the exporter's record gives the primary file         |
| A guest's drop      | The name the guest's browser gave                             |

N2. It is a base name, never a path.

N3. It is NFC-normalized, has control characters and both `/` and `\` removed, spaces around it trimmed and each
byte that is not UTF-8 replaced by U+FFFD, and is truncated on a character boundary to 255 bytes, keeping the extension.
An empty result is absent. This is by design: the name is shown and written on other systems, where such characters can
hide an ending or leave a folder. The import record keeps the exact path (:rule[design/import/pipeline#J1]).

N4. It is as imported and never edited. A user names an asset with its caption.

N5. It is stripped by default when sharing through a link ([](/design/metadata/privacy/)). A
plaintext export for oneself keeps it, because its file names come from it.

:::

### Source Times

A file's own dates are often the only trace of when a scan or a stripped photo was made, and they are gone once the
library has its own copy. So import writes them down as it finds them, and dates a photo by them when nothing better does
(:rule[A11]).

Their fields: [](/reference/metadata/#sourcetimes).

:::rules[Source times]{complete}

M1. `source_times` holds when the source file was modified and, where the platform tells, when it was created. Both are
written once at import, at the precision read, and never edited.

M2. They are facts about the file, not the time a photo was taken: a copy, a download or an edit sets them too. Only
import takes one for `capture_timestamp`, where nothing says when the photo was taken, and `capture_source` then says so.
It takes the earlier of the two, to the second, because the photo is as old as its file at least. Of
identical files in one run, it takes the dates of the earliest, and records those. A copy that a later run finds changes
nothing. No reader falls back on them.

M3. A time that cannot be true is absent. That is one before 1826, the year of the oldest photograph, one more than a day
after the import clock, and one within a day of the zero of a clock (the start of 1904, 1970 or 1980), which is what file
systems and archives give for a time they do not have. Without either time, the key is absent.

M4. A file in an archive has the times its archive gives, and never the archive's own. A ZIP entry's extended timestamp is
in UTC. Without one, its DOS time is what a clock showed whose offset nobody recorded, so it is written without an offset,
as in :rule[A8].

M5. A photo received from a camera, bytes a client hands over without a file, and a guest's drop have none, because the
date of the copy staged for them says nothing of the original.

:::

They are stripped from a share ([](/design/metadata/privacy/)). A backup holds the whole sidecar, and them with it.

### Capture Settings

`capture_settings` records the lens and the exposure; `camera_id` records the body. Import reads both from a still's EXIF.

A RAW format may keep its EXIF in a place of its own. That of a CR3 is in Canon's metadata box, and that of a RAF in the
JPEG preview inside it, whose size is not taken for the photo's. A CRW is older than EXIF in RAW files: its own records
give the make, the model and what the camera's clock showed, and import treats these as EXIF. It reads no lens, exposure
or position from a CRW.

Its fields: [](/reference/metadata/#capturesettings).

:::rules[Capture settings]{complete}

K1. These values are in the sidecar, because it is the only record that reaches every device without the original, and
derivatives carry no EXIF.

K2. They are as imported, with no user register.

K3. An EXIF rational is kept verbatim as the `[numerator, denominator]` pair the file holds. A zero denominator makes the
field absent.

K4. Each string is NFC-normalized, loses its NUL padding and control characters, is trimmed, and is truncated on a
character boundary to 128 bytes. An empty result is absent.

K5. The lens serial number is not stored.

K6. Camera and lens are search axes ([](/design/search/#indexed-axes)), and `camera`, `lens`, `capture_settings.iso` and
`capture_settings.focal_length_35mm` are smart-album terms.

K7 (planned #1778). Re-deriving them from the original is a `metadata-update` that rewrites only `capture_settings` and
`camera_id`. An asset imported before import read them has neither.

:::

### Embedded Text

Lightroom, digiKam and other programs write captions, keywords and ratings into the photo itself. Import takes them, so
years of sorting are not lost with a change of program.

:::rules[Embedded text]{complete}

T1. Import reads a still's caption, keywords and rating:

| In the file                                                                                | In the sidecar | Kept as                                                            |
| ------------------------------------------------------------------------------------------ | -------------- | ------------------------------------------------------------------ |
| XMP `dc:description`, its `x-default` text or else its first; else EXIF `ImageDescription` | `caption`      | Trimmed, and cut at the bound of :rule[L7]                         |
| XMP `dc:subject`                                                                           | `tags_user`    | A label each, by the label rule ([](/design/organization/#labels)) |
| XMP `xmp:Rating`                                                                           | `rating`       | 0 to 5, whole                                                      |

T2. They are first values and no more: the user edits them like any other. An exporter's record of the same photo comes
first for the caption and the rating, because the user typed it there later. Labels of both are kept.

T3. The XMP packet is read from a JPEG, a TIFF, and the RAW formats that are a TIFF inside. It is refused whole when it is
over 1 MiB, more than 64 elements deep, or has an element with more than 1,024 attributes, since the file is untrusted.

T4. What is in these fields and is not taken is named in the report of the import, and the original keeps it: the end of a
long caption, a caption that is not UTF-8, a keyword over the bound of a label, and a rating outside 0 to 5 (some programs
write -1 for a reject). A packet that is refused or is in another format, such as a PNG or a HEIC, is named too. The report
counts it apart, because nobody has read whether it holds any of these fields.

T5. Everything else is not read, and no report names it: IPTC fields, the EXIF rating and the Windows title and keyword tags,
keyword hierarchies, `dc:title`, extended XMP, and `.xmp` files beside a photo.

:::

Some cameras write their own name as the `ImageDescription`, and it becomes the caption like any other. These values leave
with a share as the ones a user types do ([](/design/metadata/privacy/)).

### Video Info

`video` records what a container says about its main video track, for the info page. Rawshift reads the container: MP4,
QuickTime, Matroska, WebM or AVI. No frame is decoded.

Its fields: [](/reference/metadata/#videoinfo).

:::rules[Video info]{complete}

I1. Import fills it for every `video/*` `content_type` and never for a still. The main track is the first video track. A
container that does not read, or whose index is over 256 MiB, leaves the key absent and is imported all the same. A
guest's drop has none either, because its container is a stranger's.

I2. It is as imported, with no user register. An asset imported before import read it has none.

I2.1. Re-deriving it from the original is a `metadata-update` that rewrites only `video`. `capsule repair video-info` does
so for a video that has none and whose original is on the device, but not for a guest's drop.

I3. The frame rate is a numerator and a denominator, in lowest terms. MP4 and QuickTime state how long each frame lasts,
and it is their average, so also for a variable rate. The other containers state one rate, and it is that one; a Matroska
file with a variable rate often states none, and an AVI that states none counts as 25. A zero in either term makes the
field absent.

I4. `codec` is the identifier verbatim, with control characters removed and truncated to 32 bytes. An empty result is
absent.

I5. `duration_ms` is how long the whole file plays, or the video track where the file states only that. Zero is absent.

:::

### As-Imported and User Values

Capture time and location are the two facts a camera gets wrong most often, and the two a user most wants to fix. Each
has two fields, so a correction never costs the evidence it corrects.

:::rules[Two fields per fact]{complete}

A1. `capture_timestamp` and `gps` hold what the original said when it entered the library: its own EXIF, else the
exporter record folded with it. Where neither has a time, `capture_timestamp` holds what stands in for it (:rule[A11]).
A user edit never overwrites them.

A2. `capture_timestamp_user` and `gps_user` are registers holding the user's correction. Both are absent from the wire
until first written, so an uncorrected sidecar encodes as it would without them.

A3. A `gps_user` value always has `source = manual`. A stamped `None` means "no location": it hides the imported fix
without erasing it.

A4. The effective value is the user's register if ever written, else the as-imported field. The timeline, search and
every client view use it.

A5. The `media/{YYYY}/{YYYY-MM}` shard is fixed at import from `capture_timestamp`. A correction does not move the
bundle.

A6. Re-deriving the as-imported capture time from the original rewrites `capture_timestamp`, `capture_tz` and
`capture_source` only, and never touches the user's register.

A7. `gps_capture` is what the original recorded about the fix in `gps` beyond its position: altitude,
horizontal accuracy, the receiver's time, direction, and the datum-ambiguity signal (:rule[J6]). It is written once at import,
only beside a fix from the original's own tags, and a user's location edit never touches it. It is a top-level key
because an older reader keeps an unknown top-level key, and a key it does not know inside `gps_capture` as :rule[S2]
says.

A8. A capture time whose offset nobody recorded is written without one, as `2024-07-15T10:30:00`: what the camera's clock
showed. No reader gives it an offset. Where assets are ordered by time it takes the place its reading would have in UTC,
and a client that prints it says that the offset is unknown.

A9. `capture_tz.source` says where the offset came from: the original records it (`offset_exif`), the time zone at the
original's own fix had it at that time (`gps_lookup`), or nobody knows it (`floating`). A looked-up zone is named, with
the version of the boundary data. The key is absent when `capture_timestamp` is not the original's own, but an exporter's,
its file's or the import clock's, and when it is a container's in UTC, which says nothing of the clock where the video was
recorded.

A10. On the night the clocks change, a zone shows one hour twice and skips another. A time in either stays floating, with
the zone recorded, because choosing one of the two moments would be a guess inside a signed record.

A11. `capture_source` says what `capture_timestamp` was taken from: the original's own metadata or that of the photo it is
an edit of (`embedded`), an exporter's record (`exporter`), the creation time in the container of a video (`container`),
the date of the file (`filesystem`), or the clock at the import (`import_clock`). The local time that Apple writes in a
video is `embedded`. The last two say nothing of when the photo was taken. The asset info page shows the source
([](/design/clients/#asset-info-page)), and such a time is never written as a user's correction. The key is absent where
nobody recorded the source.

:::

Most cameras write the time their clock shows and no offset. Taking that for UTC moves the photo by up to fourteen hours,
and taking the import clock instead loses the time altogether.

### Batch Time Corrections

A camera set to the wrong zone gets every photo of a trip wrong, so a batch corrects a selection at once.

:::rules[Batch corrections]{complete}

B1. _Shift_ adds a signed duration to each asset's effective capture time. _Set zone_ keeps each local wall-clock time
and gives it a new offset or IANA zone. A time recorded in UTC alone (`Z`) says nothing of the wall clock, so it keeps
its moment and is written in the zone.

B2. Both write `capture_timestamp_user` per asset and never touch `capture_timestamp`.

B3. The batch is previewed before and after per asset, and staged and committed atomically
([](/design/threat-model/validation/#atomicity-invariants)). Undo is one more batch that writes the prior effective
values back, from the record of the batch in `.library/time-batches/`. An asset dated anew since is left alone and
named. Undo without a batch named takes the latest that still has something to undo.

:::

### Edit Recipe

`edits` holds a recipe the client applies when it renders.

Its fields: [](/reference/metadata/#editrecipe).

:::rules[Edit recipe]{complete planned="#1291"}

R1. An edit never rewrites the original: its hash, blob and manifest do not change, so an edit needs no `replace` and a
restore is still byte-exact.

R2. A recipe change re-renders the thumbnail and preview tiers on the client as a `derivative-replace`, and their
provenance names the recipe's hash ([](/design/cryptography/provenance/#derivative-provenance)).

R3. Reset is a stamped `None`.

R4. A reader that does not know `recipe_version` keeps the register verbatim, renders the unedited original and says so.
It never applies part of a recipe.

R5. Export offers the edited rendering or the original ([](/design/export/)).

:::

### Schema Versioning Rules

:::rules[Versioning]{complete}

V1. `sidecar_schema` is CBOR key 0 under deterministic key order, so a reader knows the schema before it parses the rest.

V2. A client whose known maximum is below `sidecar_schema` keeps the sidecar's bytes verbatim and never applies or writes
it.

V3. The signature covers unknown keys, so stripping them is detectable.

V4. An album's pinned protocol version constrains which sidecar schemas may be written into it
([](/design/versioning/#album-protocol-version-pinning)).

:::

### Closed Enum Value Sets

The sets and their values are in [](/reference/metadata/#closed-value-sets).

:::rules[Values]{complete}

E1. These value sets and `content_type` are closed ([](/design/threat-model/schema-rules/)). Adding a value requires a
new, later-dated protocol version.

E2. `content_type` has exactly one canonical MIME value per format, never an alias such as `image/jpg`. The RAW row is
the set that search and smart albums call `raw`.

E3. Import sets `media_subtype` from the file's own screenshot marker, the EXIF comment a phone writes. It is never
inferred from the pixels. Absent means an ordinary capture.

E3.1 (planned #1779). The platform's own flag comes first where there is one, then a source scope of kind `screenshots`.

E4 (planned #990). A `derived` fix is computed from other evidence, such as a GPS track or a neighbouring asset. It is
written only by an explicit user action, and never over an `exif` or `manual` fix.

E5. A position is stored verbatim in the datum supplied and never converted at rest, since GCJ-02 to WGS-84 has no exact
inverse. BD-09 is never stored: it is folded to GCJ-02 at the input edge by an error-bounded inverse, and refused where
the fold cannot be certified inside 1 m. A classic datum an original names (`GPSMapDatum` `TOKYO`) is shifted to WGS-84
at the input edge, never stored under a datum it is not in.

E6. `datum` is absent from the wire when `wgs84`, so sidecars written before it exist stay byte-identical. `gps` merges as
one atomic value.

:::

### Canonical CBOR Encoding

The signed manifest commits to these bytes, so two implementations that encode one document differently have a broken
signature and nothing to show for it.

:::rules[Encoding]{complete}

D1. The sidecar, and the metadata blob whose plaintext it is, serialize byte-identically in every implementation, by the
deterministic encoding of RFC 8949 §4.2: definite lengths only, and shortest-form integers.

D2. Bignums (tags 2 and 3) are in preferred form: a magnitude that fits in 64 bits is the plain integer, and the byte
string has no leading zeros. A negative bignum below -2^127 is refused.

D3. Map keys are sorted by the bytewise order of their encoded form, without duplicates. Unknown keys are re-sorted among
the known ones, so a round trip is byte-stable.

D4. Floats take the shortest form that round-trips exactly, with the canonical quiet NaN. Signed structures prefer
integers or strings.

D5. Conformance is a blocking gate against known-answer vectors shared by every language that encodes
one, made by an independent encoder.

:::

### Local and Server Metadata Equivalence

A device that has the plaintext and a device that only has the server must not hold two versions of the truth.

:::rules[One document]{complete}

Q1. The plaintext of the server's metadata blob is this signed sidecar, the same bytes the client stores beside the
original.

Q2. The signed manifest commits to `metadata_blob_hash` on every `create`, `replace` and `metadata-update`.

Q3. A client that decrypts the blob finds it byte-identical to its stored sidecar, with the committed hash, and never
persists one that does not round-trip to it (:rule[design/threat-model/validation#C6]). The server enforces the hash
(invariant 25).

:::

### Provenance Binding and Sealing Order

A sidecar and its manifest each name a hash, so one of them must be written first. The sidecar is, and it names the
chain as it was before this write.

:::rules[Chain link]{complete}

P1. `provenance_chain_hash` references the prior chain head, never the write that seals this sidecar.

P2. A sidecar's `provenance_chain_hash` equals the sealing manifest's `prior_provenance_hash`, and both are absent on
`create`.

P3. Every reader compares the two before it applies a sidecar, and refuses a divergence, because a writer that sets the
field is not enough. The sealing manifest is the newest one that binds a metadata blob: a trash or a restore of the asset
seals nothing. A sidecar from a peer is quarantined. One on the device's own disk is not applied, the integrity check
reports it, and repair rebuilds it from its sealed blob.

P4. The sidecar names the account and the device that signed it, and they are the ones its manifest names as creator. A
reader quarantines a sidecar that names another, or that the named device did not sign: one write makes both.

:::

The sealing order:

1. Fix the prior head `H` (none on `create`).
2. Author the sidecar and sign it with the device key, with `provenance_chain_hash = H`.
3. Seal it into the metadata blob ([](/design/cryptography/encryption/#metadata-blob-wire-format)) and compute its content hash.
4. Build and sign the manifest with `prior_provenance_hash = H` and that `metadata_blob_hash`, and append it as the new head.

### Add-id Binding

How an OR-set's add ids are issued and never repeated is [](/design/metadata/merge/#add-ids).

## Identifiers

:::rules[Identifiers]{complete}

U1. The sidecar `uuid`, the manifest `file_id`, the provenance and server `asset_id` and the `blob_id` in a metadata
key's salt are one UUIDv7, minted once at import and never re-minted. Validators assert that they are equal.

:::

| Identifier              | Form                                                         | Meaning                                                        |
| ----------------------- | ------------------------------------------------------------ | -------------------------------------------------------------- |
| `camera_id`             | Device model plus a per-device identifier such as the serial | Camera body                                                    |
| `device_id`             | UUIDv4, so it leaks no creation order                        | Generated on the importing device                              |
| `signed_by_user`        | UUIDv7                                                       | Account of the device that last signed the sidecar (:rule[P4]) |
| `signed_by_device`      | UUIDv4                                                       | The device that last signed the sidecar (:rule[P4])            |
| `session_id`            | UUIDv7                                                       | Authenticated import session ([](/design/authentication/))     |
| `stack_id`, `import_id` | UUIDv7                                                       |                                                                |

## Privacy on Export

What leaves with an asset, field by field, is [](/design/metadata/privacy/). Four rules bind every path that lets one
leave:

:::rules[Crossing a boundary]{complete}

X1. When an asset crosses a trust boundary (a share link or a plaintext export), the fields the privacy table lists are
stripped from its sidecar unless the user opts in for that one export. A member of the album is inside the boundary on
whatever server (:rule[design/metadata/privacy#E7]), and so is the encrypted backup artifact, which only the owner's
secret opens.

X2. Stripping applies to the copy that leaves. The library's sidecar is untouched, and syncing the same user's devices
is not a crossing.

X3. Keys the exporting reader does not know are dropped at every depth, whatever the user opts in to.

X4. A copy with anything stripped is unsigned.

:::

## Collaborative Metadata

User-editable fields can be edited on two devices at once and offline, so they are CRDTs. [](/design/metadata/merge/)
makes the argument and says where it does not hold yet.

:::rules[How each field merges]{complete}

L1. Tags are OR-sets, and each add has an id of its own ([](/design/metadata/merge/#add-ids)).

L2. Every field typed `Lww` ([](/reference/metadata/#lww)) is a last-writer-wins register, and the last write is the one
furthest along the asset's signed history ([](/design/metadata/merge/#register-order)).

L3. A writer extends an asset's chain only at its head, and a write made against an old head is merged and
re-signed on the new one before it is accepted. The server refuses the stale write, and the
device that made it signs it again.

L4. A register's `ts` and `by` record who wrote it and when they said they did, and are audit-only: no merge
compares them for order. `by` only breaks a tie of depth.

L7. A caption is at most 4,096 bytes. A longer edit is refused whole, because a cut would lose words somebody typed. An
imported description is cut at a character boundary, because the export or the original still holds it.

L5. `stack_membership` admits a stamped `None`, so joining, moving and leaving are each one register write. `attached_to` does the same for a file attached to a photo ([](/design/organization/#attached-files)).

L8. `copied_files` only grows, and two versions of it merge as a union. It holds one id for each attached file that the photo was given a copy of (:rule[design/organization#F5]), and the id names the file only to a device that holds the file too.

:::

### Surfacing Concurrent Edits

:::rules[Displaced captions]{complete}

L6. The losing value of a concurrent caption edit is kept in the `superseded` log of the `caption` register with its
author and time (the 16 highest by the register order), so a client can offer it back. A client never strips that log
(:rule[design/threat-model/schema-rules#F5]).

:::

### How an Edit Travels

A metadata write travels as a whole re-sealed sidecar under a signed `metadata-update`. Why it is not the operation
alone is in [](/design/metadata/merge/#how-an-edit-travels).

### The Library-Settings Document

Settings that belong to the owner and not to an asset (smart albums, import scopes, people) live in one synced document,
which is not built. Its envelope, key and merge are [](/design/metadata/settings/). Its shape is
[](/reference/metadata/#librarysettingsv1).

### Grouping Convergence (Requirement)

:::rules[Grouping]{complete}

F1. Every grouping operation, manual or AI, is idempotent and independent of order. A region map merges as
a semilattice: a delete is final, and live writes keep the higher shape and the union of labels. The other structures,
and which of them hold today, are in [](/design/metadata/merge/#grouping).

:::

## Tag Provenance and Namespacing

:::rules[Two namespaces]{complete}

W1. User and AI tags are structurally separate OR-sets (`tags_user`, `tags_ai`), so an AI tag can never overwrite what a
user meant. How one is promoted or dismissed is [](/design/metadata/merge/#ai-tags).

:::

## Geolocation

A position is meaningless without its datum, and the usual mistake is to convert it, lose precision, and forget that it
was done. So positions are stored as given (:rule[E5]) and converted only to be shown.

:::rules[Locations]{complete}

J1. The stored datum is WGS-84 by default, or GCJ-02 for coordinates from Chinese maps.

J2. Converting a datum for search, clustering or display is deterministic and happens on the client, with GCJ-02 to
WGS-84 marked approximate ([](/design/places/#datum-and-basemaps)).

J3. Place names are derived from the location and never stored in the sidecar ([](/design/places/#place-names)).

J4. A user's location edit lands in `gps_user`. It may be entered in WGS-84 or GCJ-02, stored verbatim, or in BD-09,
which is folded to GCJ-02.

J5. The original's GPS tags are handed as raw values to `geocoordinates`, which owns the conversion and every range
check. An absent or invalid hemisphere tag is no position, never a guessed sign, and a partial date and time gives no
time. An invalid auxiliary tag (altitude, accuracy, time, direction) is dropped alone and never costs a valid position.
Capsule does no coordinate arithmetic of its own.

J6. An original that names no datum is stored as WGS-84. When its fix lies inside China, where a device may have written
GCJ-02, `gps_capture.datum_ambiguity` is `possibly-gcj02`, so a client marks the pin approximate. It qualifies the
as-imported fix only, never a pin the user set.

:::

## Failure Modes

| Failure                                | Detected or contained by                    | Recovery                      |
| -------------------------------------- | ------------------------------------------- | ----------------------------- |
| Two encoders disagree                  | The signature and the blob hash             | Byte-identical re-encode      |
| An old client strips unknown fields    | The signature covers them                   | Quarantine                    |
| A sidecar newer than the client        | Key 0                                       | Kept verbatim until an update |
| A sidecar that does not match its hash | :rule[design/threat-model/validation#C6]    | Quarantine                    |
| A sidecar that does not decode on disk | The index rebuild, which warns and skips it | The file is left in place     |

## Validation

- Encoding: `capsule-core/src/cbor/tests.rs::map_keys_sorted_by_encoded_bytes`, `capsule-core/src/cbor/tests.rs::canonicalize_refuses_a_negative_bignum_below_i128`, `capsule-core/tests/codec_properties.rs::canonical_encoding_is_a_fixed_point`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::a_fully_populated_sidecar_matches_its_golden_bytes`.
- Versioning: `capsule-core/src/sidecar/sidecar_v1/tests.rs::schema_is_field_zero_canonically_first`, `refuses_a_schema_newer_than_known` and `unknown_fields_are_preserved_and_signed` in the same file.
- Additive keys: `capsule-core/src/sidecar/sidecar_v1/tests.rs::wgs84_datum_is_wire_absent_and_byte_identical`, `absent_gps_capture_is_wire_absent_and_byte_stable`, `an_old_client_preserves_gps_capture_as_an_unknown_key_through_a_re_sign` and `a_planned_key_is_unknown_and_survives_a_re_sign`.
- Nested unknown keys: `unknown_keys_at_every_depth_survive_an_edit_and_a_re_sign`, `a_whole_value_write_keeps_the_unknown_keys_of_the_value_it_replaces` and `an_unknown_key_in_an_add_id_or_a_signature_refuses_the_sidecar` in the same file, and `capsule-core/src/sidecar/export/tests.rs::unknown_keys_inside_known_values_leave_under_no_opt_in`.
- Two fields: `capsule-core/src/sidecar/sidecar_v1/tests.rs::user_capture_and_location_round_trip_beside_the_imported_values`, `a_location_edit_leaves_the_capture_metadata_untouched`.
- Capture times: `capsule-core/src/exif/timezone/tests.rs::the_offset_the_camera_wrote_makes_an_instant_and_is_kept`, `the_zone_at_the_fix_gives_the_offset_it_had_that_day`, `a_time_the_zone_showed_twice_or_never_stays_floating` and `a_time_with_neither_stays_what_the_clock_showed`; `capsule-library/src/import/enrichment/archive_tests.rs::a_capture_time_without_an_offset_is_kept_as_the_clock_showed_it`; `capsule-cli/src/repair/tests.rs::a_floating_time_an_earlier_import_lost_is_recovered`. :rule[A11]: `capsule-library/src/lifecycle/import/tests.rs::a_capture_time_comes_from_the_first_that_has_one`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::the_source_of_a_capture_time_is_additive`, `capsule-library/src/lifecycle/duplicates/tests.rs::a_stand_in_date_is_never_written_as_a_correction`, `capsule-cli/tests/import_round_trip.rs::a_photo_dated_by_its_file_says_so_and_is_found_later`.
- Capture facts: `capsule-core/src/exif/camera/tests.rs::the_body_the_lens_and_the_exposure_are_read_as_stored`, `a_value_the_original_does_not_know_is_absent` and `only_the_comment_a_phone_writes_marks_a_screenshot`; `capsule-core/src/sidecar/capture_facts/tests.rs::a_file_name_keeps_its_extension_and_no_separator`; `capsule-library/src/lifecycle/import/stream_tests.rs::an_import_records_the_camera_and_the_file_name`.
- Video facts: :rule[I1]: `capsule-library/src/lifecycle/import/stream_tests.rs::an_import_records_the_facts_of_a_video_and_of_nothing_else`, `capsule-core/src/media/video/tests.rs::a_damaged_file_is_read_without_a_panic`, `capsule-core/src/media/video/tests.rs::no_facts_come_from_an_index_that_was_cut_off`. :rule[I2]: `capsule-cli/tests/import_round_trip.rs::the_facts_of_a_video_are_shown_and_outlive_an_edit_and_a_rebuild`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::an_old_client_preserves_video_as_an_unknown_key_through_a_re_sign`. :rule[I2.1]: `capsule-library/src/lifecycle/metadata/tests.rs::recording_the_imported_video_changes_only_that_key_and_keeps_its_unknown_ones`, `capsule-cli/src/repair/video/tests.rs::a_video_without_facts_gets_what_an_import_records_and_nothing_else_changes`, `capsule-cli/src/repair/video/tests.rs::a_video_that_cannot_or_must_not_be_read_is_left_alone`. :rule[I3]: `capsule-core/src/media/video/tests.rs::each_container_gives_the_facts_of_its_video_track`, `capsule-core/src/media/video/tests.rs::what_the_container_does_not_say_is_absent`, `capsule-core/src/sidecar/capture_facts/tests.rs::a_rate_with_a_zero_and_no_duration_are_absent`. :rule[I4]: `capsule-core/src/sidecar/capture_facts/tests.rs::a_codec_is_verbatim_bounded_and_never_empty`. :rule[I5]: `capsule-core/src/media/video/tests.rs::what_the_container_does_not_say_is_absent`. The files are generated; no test reads one that a camera wrote.
- RAW containers: `capsule-core/src/exif/raw/tests.rs::a_cr3_gives_the_fields_of_its_three_records`, `a_raf_gives_the_fields_of_its_preview_but_not_the_size_of_it`, `a_crw_gives_the_time_its_clock_showed_and_its_camera` and `a_damaged_file_is_read_without_a_panic`; `capsule-cli/tests/import_raw_dates.rs::canon_and_fuji_raw_files_land_in_the_month_they_were_taken`. The files are generated; no test reads one that a camera wrote.
- Source times: :rule[M1]: `capsule-library/src/lifecycle/import/tests.rs::a_photo_without_a_time_of_its_own_is_dated_by_its_file`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::an_old_client_preserves_source_times_as_an_unknown_key_through_a_re_sign`, `capsule-cli/tests/import_round_trip.rs::the_dates_of_a_file_are_shown_and_outlive_an_edit_and_a_rebuild`, `capsule-library/src/lifecycle/backup/tests.rs::a_restored_photo_keeps_its_metadata_and_its_folder`. :rule[M2]: `capsule-core/src/sidecar/sidecar_v1/tests.rs::source_times_never_date_the_asset`, `capsule-core/src/sidecar/capture_facts/tests.rs::the_date_of_a_file_is_the_earlier_of_its_two`, `capsule-library/src/import/executor/tests.rs::identical_files_are_dated_by_the_earliest_of_them`, `capsule-library/src/import/executor/tests.rs::a_video_dated_by_its_container_keeps_the_times_of_its_own_file`, `capsule-library/src/import/executor/tests.rs::a_copy_with_an_earlier_date_in_a_later_run_changes_no_signed_date`. :rule[M3]: `capsule-core/src/sidecar/capture_facts/tests.rs::a_source_time_that_cannot_be_true_is_none`. :rule[M4]: `capsule-library/src/import/archive/tests.rs::an_entry_has_the_times_its_archive_gives`, `capsule-library/src/lifecycle/import/tests.rs::an_archive_member_records_the_time_its_archive_gives`. :rule[M5]: `capsule-library/src/lifecycle/import/tests.rs::a_date_that_says_nothing_of_the_file_is_not_recorded`, `capsule-library/src/lifecycle/drops/tests.rs::an_adopted_drop_survives_reopen_and_takes_edits`, `capsule-library/src/import/streaming/tests.rs::a_streamed_staged_copy_records_no_dates`, `capsule-cli/tests/camera_import.rs::a_camera_is_imported_under_a_stable_identity_and_a_second_run_fetches_nothing`.
- Embedded text: :rule[T1]: `capsule-core/src/exif/embedded/tests.rs::each_field_is_read_from_a_jpeg_that_has_no_exif`, `capsule-core/src/exif/embedded/tests.rs::the_exif_description_stands_in_for_a_missing_one`, `capsule-library/src/lifecycle/import/tests.rs::the_text_embedded_in_a_file_becomes_its_caption_tags_and_rating`. :rule[T2]: `capsule-library/src/lifecycle/import/tests.rs::an_exporters_caption_and_rating_come_before_the_embedded_ones`. :rule[T3]: `capsule-core/src/exif/embedded/tests.rs::a_hostile_packet_is_left_out_and_named`, `capsule-core/src/exif/embedded/tests.rs::a_tiff_gives_the_packet_in_its_own_tag`. :rule[T4]: `capsule-core/src/exif/embedded/tests.rs::a_rating_outside_the_scale_is_left_out_and_named`, `capsule-core/src/exif/embedded/tests.rs::what_is_too_long_is_cut_or_left_out_and_named`, `capsule-core/src/exif/embedded/tests.rs::a_packet_in_another_format_is_named`, `capsule-cli/src/import_report/tests.rs::the_report_names_the_embedded_text_that_was_not_taken`, `capsule-cli/src/import_report/tests.rs::a_packet_that_was_not_read_is_counted_apart`, `capsule-cli/src/import_stream/tests.rs::the_report_names_what_was_not_taken`. :rule[T5]: `capsule-core/src/exif/embedded/tests.rs::fields_outside_the_mapping_are_neither_taken_nor_named`.
- Locations: `capsule-core/src/sidecar/sidecar_v1/tests.rs::bd09_input_is_folded_to_gcj02_within_bound_and_deterministically`, `capsule-core/src/exif/gps/tests.rs::an_ambiguous_ref_is_not_guessed`, `xiaomi_inside_china_without_a_datum_is_flagged`, `a_tokyo_fix_with_altitude_is_shifted_and_keeps_its_altitude`.
- Equivalence: `capsule-core/src/crypto/verify_asset/tests.rs::metadata_binding_one_byte_sidecar_mutation_quarantines`.
- Chain link: `capsule-core/src/sidecar/sidecar_v1/tests.rs::create_sidecar_provenance_chain_hash_is_wire_absent`, `capsule-library/src/lifecycle/integrity/tests.rs::an_older_sidecar_put_back_is_refused_and_rebuilt`.
- The signer is the manifest's creator: `capsule-library/src/lifecycle/sync_apply/tests.rs::a_sidecar_not_written_with_its_record_is_quarantined`.
- The marks of copied files: :rule[L8]: `capsule-core/src/sidecar/rebase/tests.rs::the_marks_of_copied_files_are_joined`, `capsule-core/src/sidecar/entry/tests.rs::an_entry_tells_nothing_of_the_album_it_came_from`.
- The caption's bound: `capsule-library/src/lifecycle/metadata/tests.rs::a_caption_over_the_limit_is_refused_and_appends_nothing`.
- Batches: `capsule-core/src/domain/capture_time/tests.rs::a_zone_keeps_the_wall_clock`, `capsule-library/src/lifecycle/time_batch/tests.rs::a_batch_is_all_or_nothing`, `capsule-library/src/lifecycle/time_batch/tests.rs::a_batch_is_undone_as_one`.
- The generated reference: `capsule-core/src/sidecar/schema/tests.rs::every_listed_enum_value_is_one_the_type_reads` and the `metadata-schema-check` gate.

Nothing tests a round trip between readers of two schemas, because there is one.

## Gaps

- Edits ([#1291](https://github.com/Capsulsaurus/Capsule/issues/1291)) are not implemented.
- The platform's screenshot flag ([#1779](https://github.com/Capsulsaurus/Capsule/issues/1779)), and the camera facts an earlier import did not record ([#1778](https://github.com/Capsulsaurus/Capsule/issues/1778)).
