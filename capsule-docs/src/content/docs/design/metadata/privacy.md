---
title: Privacy on Export
description: Which metadata fields leave with a shared or exported asset, which are stripped or coarsened, and how a location is blurred
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:033bf9bfde3837b5045f30f26a470da0087773b2e4e5950eae94885c9f9d42ea
  basis: sha256:fb01c80f7b3fe257532cc8f49d9acfbdbf7f4eca50f917f6603dce7c23dfb0f9
governs:
  - capsule-core/src/sidecar/export.rs
  - capsule-core/src/sidecar/export/**
  - capsule-core/src/sharing/**
  - capsule-library/src/lifecycle/sharing.rs
---

A photo carries more than its picture. The coordinates of a kitchen, the serial number that ties two accounts to one
camera, the caption someone thought better of: none of it shows, and all of it travels unless something stops it. When
an asset leaves its owner's devices, this page says what goes with it.

## Threat

The reader here is the person the asset is given to outside its album, who may be anyone a link reaches, and whoever they
pass it on to. A member of the album is not one of them: members read what the owner wrote, on this server or another.
The server is not the adversary of this page: it cannot read metadata in any case. Nor can it enforce any of this, so
the whole duty falls on the client that issues the share.

Three limits first. **A shared original is sent as it is.** The strip covers the sidecar and not the file, so a photo
behind a link or in a plaintext export still carries the coordinates and the serial number its camera wrote into it. Only
an export as another format drops them ([](/design/export/#options)). And a location that has been coarsened still says roughly where.

## Design

The strict choice is the default, and each thing kept is a choice made for one export. The client strips a copy. It
drops what it does not understand, because a field it does not know could say anything, and it leaves the copy unsigned
when it changed something, because the owner's signature is over what the owner wrote.

```mermaid title="What the recipient of a share link receives"
flowchart LR
  side["Library sidecar,<br/>signed"]:::client -- "copy" --> strip["Strip, by the<br/>choices of this export"]:::client
  strip --> rec["Share record,<br/>sealed for the link"]:::client
  rec --> srv["Server: serves only<br/>the addresses it names"]:::server
  srv --> who["Holder of the link"]:::external
  side -. "unchanged" .-> side
```

What is stripped, and what one opt-in keeps. The list is closed, and a new sidecar field adds a row:

| Field                                                                                         | Default on export                                                                                     | Opt-in retains                                     | Built                                                                                |
| --------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- | -------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Camera serial number (the model stays)                                                        | Emptied                                                                                               | Full value                                         | Yes                                                                                  |
| Device identifiers: `device_id`, every register stamp's device, every add id's device         | Nil UUID; set elements re-issued under it, tombstones dropped                                         | Full value                                         | Yes                                                                                  |
| The signer: `signed_by_user`, `signed_by_device`                                              | Removed with the signature                                                                            | Full value                                         | Yes                                                                                  |
| Session id                                                                                    | Nil UUID                                                                                              | Full value                                         | Yes                                                                                  |
| Edit history: every register's `superseded` log                                               | Emptied; only each current value leaves                                                               | Retained                                           | Yes                                                                                  |
| GPS coordinates: `gps` and every `gps_user` value, superseded ones included                   | Snapped to a 1,000 m grid (:rule[G1])                                                                 | Full precision                                     | Yes                                                                                  |
| GPS capture metadata (`gps_capture` whole), which locates a capture more finely than the grid | Stripped                                                                                              | Retained, with full-precision coordinates          | Yes                                                                                  |
| Image regions and their labels, the only field that names a face                              | Stripped                                                                                              | Retained                                           | Yes                                                                                  |
| Original file name                                                                            | Stripped when sharing, the share preset included; else kept                                           | Retained                                           | Yes                                                                                  |
| Dates the file had at import (`source_times`), which say when it was edited or copied         | Stripped                                                                                              | Retained                                           | Yes                                                                                  |
| Edit recipe (`edits`)                                                                         | Dropped; an edited rendering leaves in its place                                                      | Retained, with the unedited original it applies to | Field not built ([#1291](https://github.com/Capsulsaurus/Capsule/issues/1291))       |
| Placeholder (`lqip`)                                                                          | Kept while no crop is set; under one, recomputed over the edited frame, or dropped where it cannot be | Retained as stored                                 | Kept; crops not built ([#1291](https://github.com/Capsulsaurus/Capsule/issues/1291)) |
| Sensitive-content flag (`sensitivity_ai`)                                                     | Stripped; the recipient's client may flag it again                                                    | Retained                                           | Field not built                                                                      |

## Rules

[](/design/metadata/#privacy-on-export) has the four that bind every path. These complete them.

:::rules[What leaves]{complete}

E1. Fields that identify no one leave unchanged: the capture time, what it was taken from and how its offset was found,
the camera model, the capture settings, the video facts and the media subtype. A time zone is far coarser than the grid of :rule[G1].
A photo that only its file dates leaves with that date, to the second, because every photo needs a place in time.

E2 (planned #1291). What was cropped out stays home. When a crop is set, a share carries the edited renditions and does
not name the original unless the user opts in for that share, because the original, a derivative of the unedited frame
and its placeholder each show what the crop removed.

E3. An opt-in is chosen for one export and is never stored.

E4. Stripping is the issuing client's duty, since the server holds no key. The server's half is containment: a share
serves only the content addresses its record names.

E5. A share link carries each covered asset's stripped sidecar inside its sealed record
([](/design/share-links/#the-share-metadata-record)).

E6. A plaintext export applies the same strip, through its presets ([](/design/export/#trust-boundary)).

E7. A member on another server gets what a member on this one gets: the owner's own sealed blob, with nothing stripped.
Inviting someone to an album is what gives them its metadata, and the server that holds their account changes nothing
about it. Their server cannot read the blob, as this one cannot.

:::

### Coarse location

Rounding degrees blurs a place by a different distance at every latitude. The grid is in metres, so a home near the pole
is hidden as well as one on the equator.

:::rules[The grid]{complete}

G1. A fix is snapped to a grid of `P` = 1,000 metres, uniform at every latitude, in the fix's own datum. A degree of
latitude is `M` = 111,195 metres, rounding is to the nearest with halves away from zero, and the cosine is the one of the
pure-Rust `libm`:

```text
lat_step = P / M
lat'     = clamp(round(lat / lat_step) * lat_step, -90, 90)
lon_step = P / (M * cos(lat'))
lon'     = 0                                  if lat' = ±90 or lon_step >= 360
           k * lon_step                       otherwise, k = round(lon / lon_step),
                                              one nearer 0 if |k * lon_step| > 180
```

G2. The longitude step uses the snapped latitude. `P` is stored and sent in metres, and only its display follows the
user's region ([](/design/i18n/#language-and-region)).

G3. The snap matches fixed vectors at the equator, 60°, 89.9°, both poles and the antimeridian. It moves no axis more
than 500 m at the snapped latitude, away from the poles and the antimeridian, and snapping twice changes nothing.

:::

## Failure handling

A sidecar that does not decode is not shared. A field the client does not know is dropped and not guessed at. Revoking a
link stops the server serving it, and takes back nothing already fetched.

## Validation

- Every row that exists: `capsule-core/src/sidecar/export/tests.rs::the_strict_copy_carries_no_row_of_the_privacy_table`, `each_identifier_is_kept_only_on_its_own_opt_in`, `both_the_imported_and_the_user_location_are_snapped_by_default` and `gps_capture_metadata_leaves_only_with_full_gps`.
- The grid: `capsule-core/src/sidecar/export/grid/tests.rs::a_fix_lands_on_its_fixed_vector`, `a_snap_stays_on_the_map_within_half_a_pitch_and_is_final`.
- The copy: `capsule-core/src/sidecar/export/tests.rs::the_library_sidecar_is_untouched_by_the_strip`, `unknown_keys_leave_under_no_opt_in`.
- Containment: `capsule-server/tests/share.rs::a_link_cannot_be_walked_into_a_blob_it_does_not_name`.

Nothing tests that a new sidecar field adds a row here.

## Gaps

- Edits and crops ([#1291](https://github.com/Capsulsaurus/Capsule/issues/1291)).
- Metadata inside a shared file ([#1776](https://github.com/Capsulsaurus/Capsule/issues/1776)).
- Precision stated to the user, and exclusion zones ([#991](https://github.com/Capsulsaurus/Capsule/issues/991)).
