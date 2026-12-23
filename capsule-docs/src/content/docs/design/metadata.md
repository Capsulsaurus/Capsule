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

Three limits are open today. Unknown keys nested inside a known value do not survive a re-sign
([#1503](https://github.com/Capsulsaurus/Capsule/issues/1503)). Registers order writes by device clocks
(:rule[design/threat-model/risks#R12]). And no reader compares a sidecar's chain link with the manifest that seals it
(:rule[P3]).

This page owns the rules. The shapes are the Rust types: every table between `schema` markers is generated from them and
from their doc comments, so a shape is edited there and regenerated with `mise run metadata-schema`. A label in
parentheses inside those tables names a rule of this page. Other pages name fields and never declare them again.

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

<!-- schema:start SidecarV1 -->

**Schema**

| Field | Type  | Written | Description                                                                              |
| ----- | ----- | ------- | ---------------------------------------------------------------------------------------- |
| `0`   | `u16` | always  | `sidecar_schema`: integer **key 0**, readable before parsing the rest (V1). Currently 1. |

**Identity and import**

| Field                    | Type                           | Written      | Description                                                                      |
| ------------------------ | ------------------------------ | ------------ | -------------------------------------------------------------------------------- |
| `crypto_suite_id`        | `u16`                          | always       | The asset's cryptographic suite; matches its manifest.                           |
| `uuid`                   | `UUIDv7`                       | always       | Asset id, minted once at import.                                                 |
| `hash`                   | `bytes[32]`                    | always       | Canonical plaintext digest; algorithm and length are fixed by `crypto_suite_id`. |
| `capture_timestamp`      | `RFC3339`                      | always       | Capture time **as imported** (A1). A user's correction never overwrites it.      |
| `capture_timestamp_user` | `Lww<RFC3339>` ([](#lww))      | once written | The user's capture-time correction (A2). Absent until first written.             |
| `import_timestamp`       | `RFC3339`                      | always       | Import time.                                                                     |
| `content_type`           | `String`                       | always       | Canonical media type, from a closed set (E1, E2).                                |
| `dimensions`             | `Dimensions` ([](#dimensions)) | optional     | Pixel dimensions. Absent when unknown.                                           |

**Display placeholder**

| Field  | Type               | Written  | Description                                         |
| ------ | ------------------ | -------- | --------------------------------------------------- |
| `lqip` | `Lqip` ([](#lqip)) | optional | Display placeholder ([](/design/thumbnails/#lqip)). |

**Collaborative metadata**

| Field       | Type                         | Written | Description                                                                                 |
| ----------- | ---------------------------- | ------- | ------------------------------------------------------------------------------------------- |
| `tags_user` | `OrSet<String>` ([](#orset)) | always  | User tags: the asset's labels (S1).                                                         |
| `tags_ai`   | `OrSet<AiTag>` ([](#aitag))  | always  | AI tags, a separate set that can never overwrite a user tag (W1).                           |
| `caption`   | `Lww<String>` ([](#lww))     | always  | Caption, at most 4096 bytes. Displaced values stay in the register's `superseded` log (L6). |
| `rating`    | `Lww<u8>` ([](#lww))         | always  | Rating.                                                                                     |

**Organization**

| Field              | Type                                                  | Written      | Description                                                                                                                                             |
| ------------------ | ----------------------------------------------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `stack_membership` | `Lww<Option<StackMembership>>` ([](#stackmembership)) | once written | Stack this asset belongs to; leaving is a stamped `None` (L5). Absent until first written.                                                              |
| `regions`          | `Map<UUIDv7, Lww<Option<Region>>>` ([](#region))      | once written | Labelled image regions by region id. Deleting one is a stamped `None`, and is final. Merged as a semilattice, not as plain LWW (F1). Absent when empty. |
| `cull`             | `Lww<CullFlag>` ([](#cullflag))                       | once written | Culling flag. Absent means never flagged (`neutral`).                                                                                                   |
| `hidden`           | `Lww<bool>` ([](#lww))                                | once written | Whether the asset is hidden from default views. Absent means visible.                                                                                   |

**Identifiers**

| Field        | Type                       | Written  | Description                                                                  |
| ------------ | -------------------------- | -------- | ---------------------------------------------------------------------------- |
| `camera_id`  | `CameraId` ([](#cameraid)) | optional | Camera body (EXIF `Model` and `BodySerialNumber`). Serial emptied on export. |
| `device_id`  | `UUIDv4`                   | always   | Importing device. Nil on export.                                             |
| `session_id` | `UUIDv7`                   | always   | Authenticated import session. Nil on export.                                 |

**Geolocation**

| Field         | Type                           | Written      | Description                                                                                                                                                                              |
| ------------- | ------------------------------ | ------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `gps`         | `Gps` ([](#gps))               | optional     | Location **as imported** (A1). A user's edit never overwrites it. Coarsened on export.                                                                                                   |
| `gps_capture` | `GpsCapture` ([](#gpscapture)) | optional     | What the original recorded about the `gps` fix beyond its position (A7). Absent when it recorded nothing. Stripped on export.                                                            |
| `gps_user`    | `Lww<Option<Gps>>` ([](#gps))  | once written | The user's location edit, always `manual`. A stamped `None` means "no location" and hides the imported fix without erasing it (A2, A3). Absent until first written. Coarsened on export. |

**Provenance**

| Field                   | Type        | Written  | Description                                                                           |
| ----------------------- | ----------- | -------- | ------------------------------------------------------------------------------------- |
| `provenance_chain_hash` | `bytes[32]` | optional | The **prior** provenance chain head (P1, P2). Absent exactly on the initial `create`. |

**Signature**

| Field       | Type                                     | Written  | Description                                                                                |
| ----------- | ---------------------------------------- | -------- | ------------------------------------------------------------------------------------------ |
| `signature` | `HybridSignature` ([](#hybridsignature)) | optional | Covers every other byte, unknown keys included (V3). Absent only on an unsigned copy (X4). |

**Planned**: not implemented. Today a reader keeps each of these keys verbatim as an unknown key.

| Field               | Type                                          | Written      | Description                                                                                                 |
| ------------------- | --------------------------------------------- | ------------ | ----------------------------------------------------------------------------------------------------------- |
| `media_subtype`     | `MediaSubtype` ([](#mediasubtype))            | optional     | The kind of capture, as imported (E3). Absent for an ordinary capture.                                      |
| `original_filename` | `String`                                      | optional     | The name the original had when it entered the library (N1–N5). Absent when unknown.                         |
| `capture_settings`  | `CaptureSettings` ([](#capturesettings))      | optional     | The lens and the exposure (K1–K6). Absent when the original records none.                                   |
| `video`             | `VideoInfo` ([](#videoinfo))                  | optional     | What a video's container says about its main video track (I1–I4).                                           |
| `edits`             | `Lww<Option<EditRecipe>>` ([](#editrecipe))   | once written | The recipe a client applies when it renders (R1–R5). Reset is a stamped `None`. Absent until first written. |
| `sensitivity_ai`    | `Lww<Option<Sensitivity>>` ([](#sensitivity)) | once written | The sensitive-content flag (S3). Written by the AI only; a user can dismiss it. Absent until first written. |

<!-- schema:end -->

:::rules[Schema]{complete}

S1. `tags_user` holds the asset's user labels and `regions` its labelled image regions. [](/design/organization/#labels)
specifies both, with the stack and album label records.

S2 (planned #1503). `regions`, `media_subtype`, `original_filename`, `capture_settings`, `video`, `edits` and
`sensitivity_ai` are additive keys, added without a schema bump: an older reader keeps each verbatim. Unknown keys are
preserved verbatim at every depth, inside a known value as at the top level, re-signed with it, and never acted on.

S3 (planned #1621). `sensitivity_ai` holds the sensitive-content flag ([](/design/ai/#sensitive-content)). The AI writes
it. A user can only dismiss it, writing `flagged: false` under the same model id and version. It merges as a register
(:rule[L2]).

:::

### Value Types

<!-- schema:start Dimensions, Lqip, CameraId, StackMembership, Region, RegionShape, Gps, GpsCapture, Altitude, GpsAccuracy, Bearing, HybridSignature, Sensitivity -->

#### Dimensions

Pixel dimensions.

| Field    | Type  | Written | Description       |
| -------- | ----- | ------- | ----------------- |
| `width`  | `u32` | always  | Width in pixels.  |
| `height` | `u32` | always  | Height in pixels. |

#### Lqip

Low-quality image placeholder, computed from the image.

| Field            | Type      | Written | Description           |
| ---------------- | --------- | ------- | --------------------- |
| `chromahash`     | `bytes`   | always  | Chromahash bytes.     |
| `format_version` | `u16`     | always  | LQIP format version.  |
| `dominant_color` | `[u8; 3]` | always  | Dominant color (RGB). |

#### CameraId

The camera body.

| Field    | Type     | Written | Description                                                     |
| -------- | -------- | ------- | --------------------------------------------------------------- |
| `model`  | `String` | always  | Camera model.                                                   |
| `serial` | `String` | always  | Per-device serial number, empty when the original records none. |

#### StackMembership

Stack grouping for this asset. Metadata only; it never touches asset bytes.

| Field          | Type                         | Written | Description                                                |
| -------------- | ---------------------------- | ------- | ---------------------------------------------------------- |
| `stack_id`     | `UUIDv7`                     | always  | The stack id.                                              |
| `stack_type`   | `StackType` ([](#stacktype)) | always  | What the stack groups.                                     |
| `role`         | `StackRole` ([](#stackrole)) | always  | This asset's role in the stack.                            |
| `member_index` | `Option<u32>`                | always  | Ordering within the stack (burst sequence, chapter index). |

#### Region

One labelled region of an image.

| Field    | Type                             | Written | Description          |
| -------- | -------------------------------- | ------- | -------------------- |
| `shape`  | `RegionShape` ([](#regionshape)) | always  | The outline.         |
| `labels` | `OrSet<String>` ([](#orset))     | always  | The region's labels. |

#### RegionShape

A region's outline, in coordinates normalized to `[0, 1]` over the display orientation.

One of, under its name as the only key:

| Key      | Fields                                 | Description                                                                                                                                                                                                                   |
| -------- | -------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `circle` | `cx: f32`, `cy: f32`, `r: f32`         | A circle centred at `(cx, cy)` (fractions of width / height) with radius `r`, a fraction of the image's shorter side, `min(width, height)`, so it is round on any aspect ratio and `r = 0.5` centred is the inscribed circle. |
| `rect`   | `h: f32`, `w: f32`, `x: f32`, `y: f32` | A rectangle with top-left `(x, y)`, width `w` and height `h`.                                                                                                                                                                 |

#### Gps

A position, stored **verbatim in the datum the source supplied**, never converted at rest (E5).

| Field    | Type                         | Written  | Description                                                      |
| -------- | ---------------------------- | -------- | ---------------------------------------------------------------- |
| `lat`    | `f64`                        | always   | Latitude, in `datum`.                                            |
| `lon`    | `f64`                        | always   | Longitude, in `datum`.                                           |
| `source` | `GpsSource` ([](#gpssource)) | always   | Provenance of the fix.                                           |
| `datum`  | `GpsDatum` ([](#gpsdatum))   | optional | The datum `lat` and `lon` are in. Absent means `wgs84` (E5, E6). |

#### GpsCapture

What the original recorded about its GPS fix beyond the position (A7).

| Field             | Type                                   | Written  | Description                                                                                                        |
| ----------------- | -------------------------------------- | -------- | ------------------------------------------------------------------------------------------------------------------ |
| `alt`             | `Altitude` ([](#altitude))             | optional | Altitude of the fix.                                                                                               |
| `accuracy`        | `GpsAccuracy` ([](#gpsaccuracy))       | optional | Horizontal accuracy of the fix.                                                                                    |
| `gps_time`        | `RFC3339`                              | optional | The GPS receiver's own UTC time of the fix. Independent of the camera clock, which `capture_timestamp` comes from. |
| `direction`       | `Bearing` ([](#bearing))               | optional | The direction the camera faced.                                                                                    |
| `datum_ambiguity` | `DatumAmbiguity` ([](#datumambiguity)) | optional | Why the stored datum may be wrong, so a client can mark the pin approximate (J6).                                  |

#### Altitude

An altitude in metres, with the surface it is measured from.

| Field       | Type                                     | Written | Description                                                        |
| ----------- | ---------------------------------------- | ------- | ------------------------------------------------------------------ |
| `m`         | `f64`                                    | always  | Metres above (positive) or below (negative) the reference surface. |
| `reference` | `HeightReference` ([](#heightreference)) | always  | The surface `m` is measured from.                                  |

#### GpsAccuracy

A horizontal accuracy in metres, with what the number means.

| Field  | Type                               | Written | Description                       |
| ------ | ---------------------------------- | ------- | --------------------------------- |
| `m`    | `f64`                              | always  | The horizontal radius, in metres. |
| `kind` | `AccuracyKind` ([](#accuracykind)) | always  | The statistical meaning of `m`.   |

#### Bearing

A direction in degrees clockwise from north, `[0, 360)`.

| Field       | Type                                   | Written  | Description                                                             |
| ----------- | -------------------------------------- | -------- | ----------------------------------------------------------------------- |
| `deg`       | `f64`                                  | always   | Degrees clockwise from north.                                           |
| `reference` | `NorthReference` ([](#northreference)) | optional | Which north `deg` is measured from; absent when the source did not say. |

#### HybridSignature

A hybrid signature over the canonical map without its `signature` key.

| Field | Type    | Written | Description                                                        |
| ----- | ------- | ------- | ------------------------------------------------------------------ |
| `ed`  | `bytes` | always  | The classical half: Ed25519 (64 bytes), or DER-encoded ECDSA-P256. |
| `ml`  | `bytes` | always  | The ML-DSA-65 half.                                                |

#### Sensitivity

**Planned.** The sensitive-content flag ([](/design/ai/#sensitive-content)).

| Field           | Type     | Written | Description                                                               |
| --------------- | -------- | ------- | ------------------------------------------------------------------------- |
| `flagged`       | `bool`   | always  | Whether the model flagged the asset, or `false` once a user dismissed it. |
| `model_id`      | `String` | always  | The model that flagged it.                                                |
| `model_version` | `String` | always  | The model's version.                                                      |

<!-- schema:end -->

### CRDT Types

The shape of each merged value on the wire, over its value type `T`. [](#collaborative-metadata) says how each merges.

<!-- schema:start Lww, Stamped, OrSet, AddId, AiTag -->

#### Lww

An LWW register that also retains displaced values, newest-superseded first.

| Field        | Type                                | Written | Description                                      |
| ------------ | ----------------------------------- | ------- | ------------------------------------------------ |
| `current`    | `Option<Stamped<T>>` ([](#stamped)) | always  | The current authoritative value, if any.         |
| `superseded` | `Vec<Stamped<T>>` ([](#stamped))    | always  | Displaced values, most recent first, at most 16. |

#### Stamped

A timestamped, device-attributed value.

| Field   | Type      | Written | Description                                     |
| ------- | --------- | ------- | ----------------------------------------------- |
| `value` | `T`       | always  | The value.                                      |
| `ts`    | `RFC3339` | always  | When the writer says it wrote. Audit-only (L4). |
| `by`    | `UUIDv4`  | always  | The writing device. Audit-only (L4).            |

#### OrSet

An observed-remove set of `T`.

| Field     | Type                         | Written | Description                       |
| --------- | ---------------------------- | ------- | --------------------------------- |
| `adds`    | `Map<AddId, T>` ([](#addid)) | always  | Observed adds: add id to element. |
| `removes` | `Vec<AddId>` ([](#addid))    | always  | Tombstoned add ids.               |

#### AddId

A per-device, per-(asset, OR-set) monotonic add identifier.

| Field     | Type     | Written | Description                                              |
| --------- | -------- | ------- | -------------------------------------------------------- |
| `device`  | `UUIDv4` | always  | The issuing device.                                      |
| `counter` | `u64`    | always  | Monotonic counter, unique per `(device, asset, OR-set)`. |

#### AiTag

An AI-suggested tag (kept in a structurally separate OR-set from user tags).

| Field           | Type     | Written | Description                 |
| --------------- | -------- | ------- | --------------------------- |
| `tag`           | `String` | always  | The tag text.               |
| `model_id`      | `String` | always  | The model that produced it. |
| `model_version` | `String` | always  | The model version.          |

<!-- schema:end -->

### Original File Name

`original_filename` is the name the original had when it entered the library. Export's `original` naming scheme and the
info page use it. Nothing writes it yet.

:::rules[Original file name]{complete planned="#1447"}

N1. Where it comes from:

| Origin              | Name                                                          |
| ------------------- | ------------------------------------------------------------- |
| Desktop             | The imported file's name                                      |
| Apple platforms     | The original filename Photos records for the asset's resource |
| Android             | The MediaStore display name                                   |
| An exporter archive | The name the exporter's record gives                          |

N2. It is a base name, never a path.

N3. It is NFC-normalized, has control characters and both `/` and `\` removed, and is truncated on a character boundary
to 255 bytes, keeping the extension. An empty result is absent.

N4. It is as imported and never edited. A user names an asset with its caption.

N5. It is stripped by default when sharing, through a link or to a federated peer ([](/design/metadata/privacy/)). A
plaintext export for oneself keeps it, because its file names come from it.

:::

### Capture Settings

`capture_settings` records the lens and the exposure; `camera_id` records the body. Import does not fill either yet.

<!-- schema:start CaptureSettings -->

#### CaptureSettings

**Planned.** The lens and the exposure, from the original's EXIF. Every rational is kept as stored (K3) and every string cleaned and bounded (K4).

| Field               | Type       | Written  | Description                                                  |
| ------------------- | ---------- | -------- | ------------------------------------------------------------ |
| `camera_make`       | `String`   | optional | EXIF `Make`.                                                 |
| `lens_make`         | `String`   | optional | EXIF `LensMake`.                                             |
| `lens_model`        | `String`   | optional | EXIF `LensModel`.                                            |
| `focal_length`      | `[u32; 2]` | optional | EXIF `FocalLength`: millimetres, the rational as stored.     |
| `focal_length_35mm` | `u32`      | optional | EXIF `FocalLengthIn35mmFilm`.                                |
| `f_number`          | `[u32; 2]` | optional | EXIF `FNumber`: the rational as stored.                      |
| `exposure_time`     | `[u32; 2]` | optional | EXIF `ExposureTime`: seconds, the rational as stored.        |
| `iso`               | `u32`      | optional | EXIF `PhotographicSensitivity`.                              |
| `exposure_bias`     | `[i32; 2]` | optional | EXIF `ExposureBiasValue`: EV, the signed rational as stored. |
| `flash_fired`       | `bool`     | optional | EXIF `Flash`, bit 0.                                         |

<!-- schema:end -->

:::rules[Capture settings]{complete planned="#1447"}

K1. These values are in the sidecar, because it is the only record that reaches every device without the original, and
derivatives carry no EXIF.

K2. They are as imported, with no user register. Re-deriving them from the original is a `metadata-update` that rewrites
only `capture_settings` and `camera_id`.

K3. An EXIF rational is kept verbatim as the `[numerator, denominator]` pair the file holds. A zero denominator makes the
field absent.

K4. Each string is NFC-normalized, loses its NUL padding and control characters, is trimmed, and is truncated on a
character boundary to 128 bytes. An empty result is absent.

K5. The lens serial number is not stored.

K6. Camera and lens are search axes ([](/design/search/#indexed-axes)), and `camera`, `lens`, `capture_settings.iso` and
`capture_settings.focal_length_35mm` are smart-album terms.

:::

### Video Info

`video` records what a container says about its main video track, for the info page.

<!-- schema:start VideoInfo -->

#### VideoInfo

**Planned.** What a video's container says about its main video track.

| Field         | Type       | Written  | Description                                                                                          |
| ------------- | ---------- | -------- | ---------------------------------------------------------------------------------------------------- |
| `codec`       | `String`   | optional | The container's codec identifier: an ISO BMFF sample entry (`hvc1`) or a Matroska CodecID (`V_VP9`). |
| `frame_rate`  | `[u32; 2]` | optional | Frames per second, the rational as the container records it (30000/1001).                            |
| `duration_ms` | `u64`      | optional | The presentation duration in milliseconds, rounded down.                                             |

<!-- schema:end -->

:::rules[Video info]{complete planned="#1447"}

I1. Import fills it for every `video/*` `content_type` and never for a still.

I2. It is as imported. Re-deriving it from the original is a `metadata-update` that rewrites only `video`.

I3. The frame rate is kept as the pair the container records. A zero in either term makes the field absent. A
variable-rate track records its nominal rate, else none.

I4. `codec` is the identifier verbatim, with control characters removed and truncated to 32 bytes. An empty result is
absent.

:::

### As-Imported and User Values

Capture time and location are the two facts a camera gets wrong most often, and the two a user most wants to fix. Each
has two fields, so a correction never costs the evidence it corrects.

:::rules[Two fields per fact]{complete}

A1. `capture_timestamp` and `gps` hold what the original said when it entered the library: its own EXIF, else the
exporter record folded with it. A user edit never overwrites them.

A2. `capture_timestamp_user` and `gps_user` are registers holding the user's correction. Both are absent from the wire
until first written, so an uncorrected sidecar encodes as it would without them.

A3. A `gps_user` value always has `source = manual`. A stamped `None` means "no location": it hides the imported fix
without erasing it.

A4. The effective value is the user's register if ever written, else the as-imported field. The timeline, search and
every client view use it.

A5. The `media/{YYYY}/{YYYY-MM}` shard is fixed at import from `capture_timestamp`. A correction does not move the
bundle.

A6. Re-deriving the as-imported capture time from the original rewrites `capture_timestamp` only, and never touches the
user's register.

A7 (planned #1503). `gps_capture` is what the original recorded about the fix in `gps` beyond its position: altitude,
horizontal accuracy, the receiver's time, direction, and the datum-ambiguity signal (:rule[J6]). It is written once at import,
only beside a fix from the original's own tags, and a user's location edit never touches it. It is a top-level key
because an older reader keeps an unknown top-level key. A key it does not know inside `gps_capture` is kept too, as
:rule[S2] says. Today one is refused: nothing is lost, but the asset is skipped by a rebuild and quarantined by sync until
the reader is upgraded.

:::

### Batch Time Corrections

A camera set to the wrong zone gets every photo of a trip wrong, so a batch corrects a selection at once.

:::rules[Batch corrections]{complete planned="#1293"}

B1. _Shift_ adds a signed duration to each asset's effective capture time. _Set zone_ keeps each local wall-clock time
and gives it a new offset or IANA zone.

B2. Both write `capture_timestamp_user` per asset and never touch `capture_timestamp`.

B3. The batch is previewed before and after per asset, and staged and committed atomically
([](/design/threat-model/validation/#atomicity-invariants)). Undo is one more batch that writes the prior effective
values back.

:::

### Edit Recipe

`edits` holds a recipe the client applies when it renders.

<!-- schema:start EditRecipe, CropRect -->

#### EditRecipe

**Planned.** A recipe the client applies when it renders. Unknown keys are preserved.

| Field                  | Type                       | Written  | Description                                                                    |
| ---------------------- | -------------------------- | -------- | ------------------------------------------------------------------------------ |
| `recipe_version`       | `u16`                      | always   | **Field 0.** Currently 1.                                                      |
| `crop`                 | `CropRect` ([](#croprect)) | optional | The crop, in `[0, 1]` of the original's display-oriented frame.                |
| `rotate_quarter_turns` | `u8`                       | always   | Clockwise quarter turns, 0 to 3, applied after the original's own orientation. |
| `mirror`               | `bool`                     | always   | Mirrored horizontally, applied last.                                           |

#### CropRect

**Planned.** A rectangle in normalized coordinates.

| Field | Type  | Written | Description |
| ----- | ----- | ------- | ----------- |
| `x`   | `f32` | always  | Left edge.  |
| `y`   | `f32` | always  | Top edge.   |
| `w`   | `f32` | always  | Width.      |
| `h`   | `f32` | always  | Height.     |

<!-- schema:end -->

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

<!-- schema:start content_type, CullFlag, StackType, StackRole, GpsSource, GpsDatum, HeightReference, AccuracyKind, NorthReference, DatumAmbiguity, MediaSubtype -->

| `content_type` | Values                                                                                                                                          |
| -------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| images         | `image/jpeg`, `image/png`, `image/webp`, `image/gif`, `image/tiff`, `image/heic`, `image/avif`, `image/jxl`, `image/x-portable-anymap`          |
| RAW            | `image/x-adobe-dng`, `image/x-sony-arw`, `image/x-canon-cr2`, `image/x-canon-cr3`, `image/x-canon-crw`, `image/x-nikon-nef`, `image/x-fuji-raf` |
| video          | `video/mp4`, `video/quicktime`, `video/x-matroska`, `video/webm`                                                                                |

#### CullFlag

Trinary culling flag ([](/design/organization/#culling)).

| Value     | Meaning                                                          |
| --------- | ---------------------------------------------------------------- |
| `pick`    | Marked as a keeper.                                              |
| `neutral` | Not yet culled either way (default).                             |
| `reject`  | Marked for rejection (filtered out, candidate for batch delete). |

#### StackType

What a stack groups ([](/design/organization/#stack-types)).

| Value             | Meaning                                        |
| ----------------- | ---------------------------------------------- |
| `raw_jpeg`        | A RAW file and the JPEG shot with it.          |
| `burst`           | A burst of frames.                             |
| `live_photo`      | A still and its motion clip.                   |
| `portrait`        | A portrait and its depth or source frames.     |
| `smart_selection` | A set grouped by smart selection.              |
| `hdr_bracket`     | An exposure bracket.                           |
| `focus_stack`     | A focus bracket.                               |
| `pixel_shift`     | A pixel-shift sequence.                        |
| `panorama`        | The frames of a panorama.                      |
| `proxy`           | An original and its proxy.                     |
| `chaptered`       | A recording split into chapters.               |
| `dual_audio`      | A recording and its separately recorded audio. |
| `custom`          | A grouping the user made.                      |

#### StackRole

Role of an asset within a stack.

| Value     | Meaning                                    |
| --------- | ------------------------------------------ |
| `primary` | The stack's representative ("best photo"). |
| `member`  | An ordinary member.                        |
| `proxy`   | A proxy/optimized variant.                 |

#### GpsSource

The source of a GPS fix.

| Value     | Meaning                                                                   |
| --------- | ------------------------------------------------------------------------- |
| `exif`    | From the file's EXIF.                                                     |
| `manual`  | User-entered.                                                             |
| `derived` | Computed from other evidence, such as a GPS track or a nearby asset (E4). |

#### GpsDatum

The coordinate datum a stored GPS fix is expressed in.

| Value   | Meaning                                                                                                                                                         |
| ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `wgs84` | The near-universal camera datum, and the wire-absent default.                                                                                                   |
| `gcj02` | China's legally mandated obfuscated datum — user-entered coordinates from Chinese maps arrive in it. Also the target datum a BD-09 input is folded to on entry. |

#### HeightReference

The surface an altitude is measured from.

| Value       | Meaning                                                                          |
| ----------- | -------------------------------------------------------------------------------- |
| `msl`       | Mean sea level (orthometric): EXIF `GPSAltitudeRef` 0 and 1.                     |
| `ellipsoid` | The reference ellipsoid (ellipsoidal height): Exif 3.0 `GPSAltitudeRef` 2 and 3. |

#### AccuracyKind

The statistical meaning of a horizontal accuracy.

| Value         | Meaning                                                                    |
| ------------- | -------------------------------------------------------------------------- |
| `bound`       | A stated bound the true position lies within: EXIF `GPSHPositioningError`. |
| `one-sigma`   | One standard deviation.                                                    |
| `cep50`       | The radius holding half the fixes.                                         |
| `unspecified` | A radius whose level the source did not state.                             |

#### NorthReference

The north a direction is measured from.

| Value      | Meaning           |
| ---------- | ----------------- |
| `true`     | Geographic north. |
| `magnetic` | Magnetic north.   |

#### DatumAmbiguity

Why a fix's stored datum may not be the one it was taken in.

| Value            | Meaning                                                                                                                                                                       |
| ---------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `possibly-gcj02` | The file named no datum and the fix lies inside China, where a Chinese-market device may have written GCJ-02: the fix is stored as WGS-84, but may be offset by up to ~700 m. |

#### MediaSubtype

**Planned.** The kind of capture, where it is not an ordinary one.

| Value              | Meaning             |
| ------------------ | ------------------- |
| `screenshot`       | A screenshot.       |
| `screen_recording` | A screen recording. |

<!-- schema:end -->

:::rules[Values]{complete}

E1. These value sets and `content_type` are closed ([](/design/threat-model/schema-rules/)). Adding a value requires a
new, later-dated protocol version.

E2. `content_type` has exactly one canonical MIME value per format, never an alias such as `image/jpg`. The RAW row is
the set that search and smart albums call `raw`.

E3 (planned #1447). Import sets `media_subtype` from the platform's own flag where there is one, else from a source scope
of kind `screenshots`, else from the file's own screenshot marker. It is never inferred from the pixels. Absent means an
ordinary capture.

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

D5 (planned #1484). Conformance is a blocking gate against known-answer vectors shared by every language that encodes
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

P3 (planned #1607). Every reader compares the two before it applies a sidecar, and quarantines a divergence. A writer that
sets the field is not enough. No reader does this yet (:rule[design/threat-model/risks#R13]).

:::

The sealing order:

1. Fix the prior head `H` (none on `create`).
2. Author and sign the sidecar with `provenance_chain_hash = H`.
3. Seal it into the metadata blob ([](/design/cryptography/encryption/#metadata-blob-wire-format)) and compute its content hash.
4. Build and sign the manifest with `prior_provenance_hash = H` and that `metadata_blob_hash`, and append it as the new head.

### Add-id Binding

How an OR-set's add ids are issued and never repeated is [](/design/metadata/merge/#add-ids).

## Identifiers

:::rules[Identifiers]{complete}

U1. The sidecar `uuid`, the manifest `file_id`, the provenance and server `asset_id` and the `blob_id` in a metadata
key's salt are one UUIDv7, minted once at import and never re-minted. Validators assert that they are equal.

:::

| Identifier              | Form                                                         | Meaning                                                    |
| ----------------------- | ------------------------------------------------------------ | ---------------------------------------------------------- |
| `camera_id`             | Device model plus a per-device identifier such as the serial | Camera body                                                |
| `device_id`             | UUIDv4, so it leaks no creation order                        | Generated on the importing device                          |
| `session_id`            | UUIDv7                                                       | Authenticated import session ([](/design/authentication/)) |
| `stack_id`, `import_id` | UUIDv7                                                       |                                                            |

## Privacy on Export

What leaves with an asset, field by field, is [](/design/metadata/privacy/). Four rules bind every path that lets one
leave:

:::rules[Crossing a boundary]{complete}

X1 (planned #1608, #1382). When an asset crosses a trust boundary (a share link, a plaintext export or an external backup handed off, or a
federated peer outside the owner's home server), the fields the privacy table lists are stripped unless the user opts in
for that one export. A share link does this today. A federated pull does not, and plaintext export is not built.

X2. Stripping applies to the copy that leaves. The library's sidecar is untouched, and syncing the same user's devices
is not a crossing.

X3. Keys the exporting reader does not know are dropped, whatever the user opts in to.

X4. A copy with anything stripped is unsigned.

:::

## Collaborative Metadata

User-editable fields can be edited on two devices at once and offline, so they are CRDTs. [](/design/metadata/merge/)
makes the argument and says where it does not hold yet.

:::rules[How each field merges]{complete}

L1. Tags are OR-sets, and each add has an id of its own ([](/design/metadata/merge/#add-ids)).

L2 (planned #1534). Every field typed `Lww` ([](#lww)) is a last-writer-wins register, and the last write is the one
furthest along the asset's signed history ([](/design/metadata/merge/#register-order)). Today it is the one with the
later `ts`, and the larger device id on a tie.

L3 (planned #1534). A writer extends an asset's chain only at its head, and a write made against an old head is merged and
re-signed on the new one before it is accepted. The server refuses the stale write; no client re-signs it yet.

L4 (planned #1534). A register's `ts` and `by` record who wrote it and when they said they did, and are audit-only: no merge
compares them. Today the merge does.

L5. `stack_membership` admits a stamped `None`, so joining, moving and leaving are each one register write.

:::

### Surfacing Concurrent Edits

:::rules[Displaced captions]{complete}

L6. The losing value of a concurrent caption edit is kept in the `superseded` log of the `caption` register with its
author and time (16 at most, the earliest to arrive evicted), so a client can offer it back. A client never strips that log
(:rule[design/threat-model/schema-rules#F5]).

:::

### How Operations Travel

A metadata write travels as a whole re-sealed sidecar under a signed `metadata-update`. Sending the operation instead is
designed and not built: [](/design/metadata/merge/#operations).

### The Library-Settings Document

Settings that belong to the owner and not to an asset (smart albums, import scopes, people) live in one synced document,
which is not built. Its envelope, key and merge are [](/design/metadata/settings/). Its shape:

<!-- schema:start LibrarySettingsV1 -->

#### LibrarySettingsV1

**Planned.** The per-owner library-settings document, deferred until after v1. Unknown keys are preserved.

| Field                     | Type                                                                                                       | Written | Description                                                                                                              |
| ------------------------- | ---------------------------------------------------------------------------------------------------------- | ------- | ------------------------------------------------------------------------------------------------------------------------ |
| `settings_schema`         | `u16`                                                                                                      | always  | **Field 0.** Currently 1.                                                                                                |
| `smart_albums`            | `Map<UUIDv7, Lww<Option<SmartAlbumDefinition>>>` ([](/design/organization/#smart-album-definition-schema)) | always  | Smart albums by id.                                                                                                      |
| `scope_overrides`         | `Map<scope_id, Lww<Option<AlbumId>>>` ([](/design/organization/#container-albums))                         | always  | Destination album by scope id.                                                                                           |
| `source_kind_defaults`    | `Map<SourceKind, Lww<Option<AlbumId>>>` ([](/design/organization/#container-albums))                       | always  | Destination album by source kind.                                                                                        |
| `aggregated_album_covers` | `Map<group_id, Lww<Option<AssetId>>>` ([](#identifiers))                                                   | always  | This viewer's cover for each aggregated album, by group id. Absent or `None` falls back to the newest constituent asset. |
| `people`                  | `PeopleSection` ([](/design/people/#corrections))                                                          | always  | People corrections.                                                                                                      |
| `memories`                | `Map<memory_id, Lww<Option<MemoryState>>>` ([](/design/memories/#synced-state))                            | always  | Memory state by memory id.                                                                                               |

<!-- schema:end -->

### Grouping Convergence (Requirement)

:::rules[Grouping]{complete}

F1 (planned #1534). Every grouping operation, manual or AI, is idempotent and independent of order. A region map merges as
a semilattice: a delete is final, and live writes keep the later shape and the union of labels. The other structures,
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
- Two fields: `capsule-core/src/sidecar/sidecar_v1/tests.rs::user_capture_and_location_round_trip_beside_the_imported_values`, `a_location_edit_leaves_the_capture_metadata_untouched`.
- Locations: `capsule-core/src/sidecar/sidecar_v1/tests.rs::bd09_input_is_folded_to_gcj02_within_bound_and_deterministically`, `capsule-core/src/exif/gps/tests.rs::an_ambiguous_ref_is_not_guessed`, `xiaomi_inside_china_without_a_datum_is_flagged`, `a_tokyo_fix_with_altitude_is_shifted_and_keeps_its_altitude`.
- Equivalence: `capsule-core/src/crypto/verify_asset/tests.rs::metadata_binding_one_byte_sidecar_mutation_quarantines`.
- Chain link: `capsule-core/src/sidecar/sidecar_v1/tests.rs::create_sidecar_provenance_chain_hash_is_wire_absent`.
- The tables: `capsule-core/src/sidecar/schema/tests.rs::every_listed_enum_value_is_one_the_type_reads` and the `metadata-schema-check` gate.

`an_unknown_key_at_any_depth_is_refused` in `capsule-core/src/sidecar/gps_capture/tests.rs` pins today's refusal and
changes with :rule[A7]. Nothing tests a round trip between readers of two schemas, because there is one.

## Gaps

- A capture with a local time and no offset cannot be stored faithfully, and import falls back to its own clock. The sidecar needs a floating form before the freeze ([#1285](https://github.com/Capsulsaurus/Capsule/issues/1285)).
- Nested unknown keys, `gps_capture` included, and the rating register's log ([#1503](https://github.com/Capsulsaurus/Capsule/issues/1503)).
- Edits ([#1291](https://github.com/Capsulsaurus/Capsule/issues/1291)) and batch corrections ([#1293](https://github.com/Capsulsaurus/Capsule/issues/1293)) are not implemented.
- Import fills neither `capture_settings` nor `camera_id`, nor the name, subtype and video facts ([#1447](https://github.com/Capsulsaurus/Capsule/issues/1447)).
- The caption's 4096-byte bound is documented and not enforced (:rule[design/threat-model/schema-rules#E5]).
