---
title: Thumbnails and Previews
description: Why every file is kept whatever can decode it, which derivatives are made, how hostile files are bounded, and the placeholder
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:529bc3ac669cbba4e8d5e18a80f0525bcc0b0bd3e717393e8d35ebc0628330f2
  basis: sha256:eff68499e86fedca548ac4f475befd51d9a5e7783f2c34ed78494d893a4f5e8f
governs:
  - capsule-core/src/content_type.rs
  - capsule-core/src/media
  - capsule-core/src/lqip
  - capsule-core/src/derivative_format.rs
  - capsule-library/src/lifecycle/derivatives.rs
---

A grid of ten thousand photos cannot download ten thousand originals, and a server that holds only ciphertext cannot make small versions of them. So the importing device makes them, seals them and signs them. That puts third-party image decoders, fed files from anywhere, on the device that holds the keys.

## Threat

A crafted file can make a decoder allocate without limit, recurse without end or panic. A malicious server or peer can substitute another picture for a thumbnail, or offer a format that reaches a decoder nobody chose. A derivative can leak what the original carried, such as a GPS position.

**Limits.** The bounds below cover what a file states and what is decoded, in the same process. `catch_unwind` stops a panic. It stops neither an allocation the bounds miss nor memory corruption in native code: libjxl, and a hardware AV1 driver, run unsandboxed. The HEVC decoders of the system run in a process of their own, which can still read and write files (:rule[B6]). Process isolation is [](/design/clients/#sandboxed-decoder)'s subject.

## Media Is Rawshift's

Decoding, RAW development and resizing come from Rawshift, so that codec work has one home. Capsule keeps a thin adapter: the pixel budget, the panic boundary, the tier table, the stripping of metadata and the signatures. A missing format is fixed upstream. Until that move ends, Capsule still carries its own format sniffing, EXIF parsing, IFD walk and resize ([#702](https://github.com/Capsulsaurus/Capsule/issues/702)). Rawshift does not encode. Capsule calls the encoders of gamut, the codec library under Rawshift, for its derivatives and for the renditions of an export. All are at the commit Rawshift decodes with.

:::rules[What media support decides]{complete}

M1. Every file is kept, whatever can be decoded. An original that no codec in the build handles, video included, is imported, encrypted, uploaded, verified and restored byte for byte. Only its derivatives are absent.

M2. A derivative never replaces an original. In v1 no setting, server policy, quota state or import option may delete or replace an original's bytes with a re-encoding, however close it looks. A later proposal needs its own decision record, threat model and the user's consent per selection.

M3. A missing derivative is never silent. An absent codec is a typed refusal. A tier whose encoder refuses the photo is recorded as deferred and counted in the import summary, and the asset's other tier still ships.

M4. A missing derivative is made when the user asks for it: `capsule library previews` makes every one this build can encode and the library does not have, whether an import left it for later or an earlier build had no codec. It replaces nothing that is whole, an outdated one included. An import writes a picture and the record of derivatives under a temporary name and does not flush them, which would cost several seeks for each photo. So a power cut can leave one empty, short or of zeros. A picture that is not the one its manifest signed counts as missing and is made again. As long as the photo has not left the library, its whole tier is made anew then, and the new manifests replace the old ones, so that a server is given each picture once. A tier with a format this build cannot encode is continued instead. A photo counts as sent from the moment its first upload or hand-off is prepared, because the manifests go up long before a receipt comes back, and also when the feed lists it or the hand-off ledger names it. From then on the chain goes on, because receivers refuse a second one. So the pictures an upload carries and their record are flushed before anything is sent. If the record of a photo that counts as sent is lost all the same, nothing is signed for it: the command counts it with this reason, and the apps show the original. A later push can make a tier with a first manifest and send it, once it has read the feed and the feed lists the photo without a manifest of that tier. A thumbnail is made then only if the feed lists no preview either, because a record that names a thumbnail counts as whole. A photo that was never sent gets all its pictures again. If the command cannot read the feed as last synced or the hand-off ledger, it counts every photo as sent, still adds a preview wherever the record names a thumbnail, and ends with a warning that names what it could not read. A library that is on no server sent nothing, so it gets all its pictures even then. A photo whose record of derivatives is there but cannot be read from the disk is left as it is and reported. A record that is damaged counts as lost (:rule[M7]). It works on all cores within the memory of :rule[design/import/pipeline#E8], can be stopped or killed at any time, and goes on from there. It reads only an original on this device whose bytes match the signed hash, leaves out the trash, and leaves the photos of another device to that device, whose chain a second one would fork. What it cannot make is counted by its reason. A photo of which the encoder refuses a tier or a format keeps the others and is reported with what was refused, and the command ends as a partial failure. The desktop app does the same by itself once a library is open, because a photo without a stored picture is decoded from its original each time it is shown. It too reads first what was sent, and writes to its log what it could not read. Because it does this at each start, it tells a whole picture by its size and does not read it: one of zeros with the right size is left to the command, and the photo is shown from its original until then. It takes half of the cores and half of the memory, and the photos on the screen come first. It says beside the photos how far it is and offers to stop, and what is asked of the library meanwhile is done before the next photo. It gives way to an import and to a run of an edit folder, and goes on after them.

M5. Derivatives carry no EXIF, XMP or GPS.

M6. An import makes both tiers at once, because a later run would read every original again, and the disk is the slow part of a large library. A user who is short of time or room can leave the previews to :rule[M4] (`capsule import --no-previews`). The app then makes them when it opens the library, unless it is stopped there. An import that frees the space as it goes always makes them, because its originals leave the device. A preview that cannot be made or written costs the photo nothing: the import goes on, and :rule[M4] makes it later. A preview still missing when a photo is first uploaded is made then, and so is a thumbnail that is missing or cut short (:rule[M4]), so a server is given both tiers. If an earlier upload was cut off, only a tier that the record does not name is added. With an empty record nothing is added until the feed was read, even if the earlier upload carried no picture, because the record may have been lost (:rule[M4]). If it cannot be made, the photo is uploaded without it. Until then the desktop app and the terminal show the original in its place.

M7. A later version can add a tier, a size, a codec or an encoder without a new library version. The record of a photo's derivatives is read entry by entry. An entry of a tier or a manifest schema that this version does not know stays in it byte for byte through every change of the others, is not sent, and does not keep the tiers this version knows from being shown and made. A tier with an entry of a newer schema, or made by a kind of code this version does not know, is left to the version that wrote it. An entry of a codec that this version cannot write is kept, and the tier is continued beside it (:rule[M4]). The size and the encoder's version are in the signed manifest and not in a file name. An entry that no version wrote is damage. The record then counts as lost, because what it still names may not be all that was sent: a photo that never left the library gets its pictures again, and for one that counts as sent nothing is signed.

M8. The record of a photo's derivatives only grows. A new entry goes after all that are there, each of which keeps its bytes, and the file is replaced as a whole, so that a power cut leaves the old one or the new one. An entry goes in these cases and no other:

- A picture of a tier is gone or is not the one that was signed, and the photo never left the library: the entries of that tier are replaced by new ones (:rule[M4]). The entries of the other tiers stay. An `original` marker that :rule[F4] counts as missing is such an entry.
- The record is damaged, and the photo never left the library: what this version knows is made again, and whole entries of a newer version stay (:rule[M7]). The record of a photo that may have been sent stays as it is, unless the feed shows that a tier was never sent.
- A photo that was never sent is sealed again under a newer key of its album: the old record goes, and new pictures are made and signed, because the old entries name keys that are not to be used any more ([](/design/cryptography/encryption/)).
- The photo is purged.

The record of a new photo is not flushed by its import (:rule[M4]), so a power cut in the first moments can leave none of it. Nothing was sent then.

:::

## Thumbnail and Preview Formats

There are two tiers. A **thumbnail** has a 256 px long edge, for grids. A **preview** is for one asset, with a 3072 px long edge, the size the ladder proposes ([](/design/protocol/transfer/image-latency/#ladder)). An encoder's time grows with the pixels, and it is paid for every photo, so no build makes a larger one. Zooming further reads the original.

Both are a baseline JPEG at quality 80, upright, with nothing in the file but the picture. It has no colour profile, so every viewer takes it as sRGB. A photo in a wider space, such as Display P3 or Adobe RGB, is converted (:rule[F6]). Its numbers taken as sRGB would look dull. A JPEG is made in a fraction of a second on one core, and every device shows it without a decoder of its own (:adr[0059]). The format is provisional. The ladder's research settles it, and the sizes and qualities with it ([#1395](https://github.com/Capsulsaurus/Capsule/issues/1395)).

A JPEG can be repacked as a JPEG XL without loss, which gives back the same bytes and takes about a fifth less room for a preview. That is left for later. The server holds only ciphertext, so it can never do this. The device has to, before it seals the picture.

::source{file="capsule-core/src/derivative_format.rs" symbol="DerivativeFormat"}

::source{file="capsule-core/src/media/derivative.rs" symbol="DerivativeTier"}

:::rules[Formats]{open="the rung ladder, which is being measured"}

F1. The format set is closed. A still tier is a JPEG, a JPEG XL, an AVIF or a WebP. The server and every receiver refuse a `thumbnail` or `preview` manifest whose `format` is outside it, before fetching its blob.

F2. Every build makes each still tier once, as JPEG, and stores and uploads no other format. Two formats of one tier would double what an import computes and a server holds. The other formats of :rule[F1] are read wherever a library or a server has them, so that a later change of format needs no new version of the library.

F3. A JPEG, PNG, WebP or GIF no larger than a tier's long edge is not re-encoded. The tier's local manifest carries `format = "original"`, which differs from a missing derivative. A source in any other format gets the tier at its own size, because not every client shows it: a HEIC needs a decoder of the system, a RAW has to be developed, a guest's AVIF is kept from some decoders (:rule[B5]), and browsers differ on JPEG XL, TIFF and Netpbm.

F4. The `original` marker is local: it is never sent, no chain link names it, and a receiver refuses it. A receiver reads from the sidecar's `dimensions` and `content_type` whether the original satisfies the tier by :rule[F3], and does not regenerate it then. Where the feed lists a picture of the tier, that one is used whatever the sidecar says, so a receiver from before the formats were told apart shows it too. An earlier sender listed none for a small HEIC, and the tier is then missing, not satisfied. A marker stored before this rule stays where it is: a device keeps the one in its library, a server keeps and serves the one it admitted, and what reads it from there leaves it out. An earlier build also wrote the marker for the formats that :rule[F3] now leaves out. On those it counts as a missing tier, which :rule[M4] and :rule[M6] make. If the photo counts as sent, that waits until the feed lists the photo without the tier, because a server may have admitted the marker as the start of the chain.

F5. The set holds the video formats too, before any build writes one, so that no reader has to learn them later ([](/design/threat-model/schema-rules/#closed-enums)): `video/mp4` is a whole preview, `application/vnd.capsule.segments` a segment index and `video/iso.segment` one segment. They are formats of a `preview`; a video's `thumbnail` is a still. A segment is named by its index, so its blob may declare that format and a manifest that names it is refused.

F6. A derivative is in sRGB. A photo whose colour profile is a matrix with three tone curves is converted by it, and one without a profile that names its space in another way as that space: Display P3 by its code points, or Adobe RGB by the EXIF marks of a camera. A colour that sRGB cannot show becomes the nearest value of each channel. With any other profile or name, a damaged one or one for HDR, the numbers are kept and taken as sRGB, so a profile never costs a photo its picture.

:::

### Decode and Encode Limits

The RAW reader allocates what a file states, so the file's structure is walked and bounded before the reader sees it.

::source{file="capsule-core/src/media/tiff_bounds.rs" symbol="MAX_IFD_POINTERS"}

::source{file="capsule-core/src/media/tiff_bounds.rs" symbol="MAX_BLACK_LEVEL_REPEAT"}

::source{file="capsule-core/src/media/decode.rs" symbol="MAX_DNG_SAMPLES_PER_PIXEL"}

::source{file="capsule-core/src/media/detect.rs" symbol="MAX_DECODE_PIXELS"}

::source{file="capsule-core/src/media/detect.rs" symbol="MAX_RAW_PIXELS"}

::source{file="capsule-library/src/decoder.rs" symbol="LARGE_PIXELS"}

:::rules[Bounds]{complete}

B1. Every decode, probe and encode runs behind the pixel budget and the panic boundary. The budget is checked on the header before decoding and on the frame after it.

B2. Before a RAW file is opened, the walk bounds nesting to 16 levels, each value to the file's length, and the pointers it follows. All stated directories and values together, and all strips and tiles together, reach at most twice the file's length.

B3. A file whose first directory states `DNGVersion` gets the DNG bounds whatever its extension: black-level pattern, bad-pixel lists, samples per pixel, stated image and tile sizes, each lossless-JPEG chunk's own header, and the pixels of every image the reader decodes, taken together.

B4. A compressed chunk of a DNG inflates to no more than the strip or tile it fills, so a small file cannot unpack into a large allocation.

B5. A file in a readable format that uses a variant upstream has no decoder for is deferred like a missing codec, never reported as broken. AVIF is decoded in software. A build may offer it to the host's hardware decoder first, as the CLI does. Such a build leaves a guest's AVIF undecoded, so it is stored without a thumbnail, because no decoder outside the program may read a guest's file and upstream cannot leave the hardware out for one file. That holds for as long as the file is a guest's: when it is adopted, when it is added or moved to another album, when it is sealed again, when a client would show the original for want of a thumbnail, and when an export would convert it (:rule[design/export#A3]). The signed chain tells: a guest's key is wrapped and names no epoch it was sealed at (:rule[design/cryptography/provenance#M6]). The user's own photo in a second album has a wrapped key that names one, and gets its thumbnail there.

B7. A RAW file that is not a TIFF (CR3, CRW and RAF) has no directories for the walk of :rule[B2]. Its reader copies no more than a small multiple of the file's length before the image is decoded, and the sensor size, the image area and the place of the sensor data it states are held to the budget and to the file before anything is allocated for the image.

B6. Capsule links no HEVC decoder. On Linux, the CLI and the app read a HEIC with one of the user's own system (:rule[design/licensing#L6]): the graphics card's through VAAPI, or else FFmpeg's. It runs in another process of the same program, one for each photo, which gets the file and returns pixels. The pixels are held to the budget and to the size stated for them. That process has 30 seconds for each 64 megapixels of the photo, a limit on its memory, and no core dump. A crash or a hang costs that photo its picture and nothing else: an import keeps the original, names the file and goes on, and a later run does not stop at it either. Where the graphics card's driver is what crashed, FFmpeg reads the photo, and the driver is not used again until the program ends. After 16 photos in a row without an answer no more are tried. Every other program, and a system without such a decoder, defers a HEIC like a missing codec. A guest's HEIC is never given to it (:rule[B5]). `CAPSULE_HEIC=off` turns it off, `CAPSULE_FFMPEG_DIR` names a folder with an FFmpeg of the user's own, and `capsule decoders` says what was found.

B8. A program on a computer decodes one picture of more than 64 megapixels at a time, whichever of its parts ask, and the others wait. A RAW has no such turn, and a smaller budget. A picture over the budget is kept like any other, and an import and `capsule library previews` say how many megapixels it has and how many are read.

B9. An import, `capsule library previews`, `capsule inspect --decode`, the preview of the terminal and the Linux app say in plain words why a picture was not read, and the log has the decoder's own message. A picture that does not decode may be damaged or of a kind that Capsule does not read yet, and both are named. A decoder outside the program that gives no answer (:rule[B6]) is told apart, because that says nothing about the file. So is a picture that was read and of which no smaller one could be made. `capsule decoders` examines the decoders, so it shows their own message.

:::

### Formats Read

Every build reads the same formats, all in Rust. There are two exceptions: an AVIF from a guest (:rule[B5]), and HEIC, which two programs read where the system has a decoder (:rule[B6]). **Preview** says whether a thumbnail and a preview are made. A format without one is still stored whole (:rule[M1]). A test runs a generated file of each through the decoder and holds this table to the result.

| Format       | Media type                | Preview | Limits                                                  |
| ------------ | ------------------------- | ------- | ------------------------------------------------------- |
| JPEG         | `image/jpeg`              | Yes     |                                                         |
| PNG          | `image/png`               | Yes     | Transparency is flattened                               |
| WebP         | `image/webp`              | Yes     | Transparency is flattened                               |
| JPEG XL      | `image/jxl`               | Yes     |                                                         |
| TIFF         | `image/tiff`              | Yes     |                                                         |
| GIF          | `image/gif`               | Yes     | The first frame                                         |
| Netpbm       | `image/x-portable-anymap` | Yes     | Binary files only                                       |
| AVIF         | `image/avif`              | Yes     | Film grain and intra block copy need a hardware decoder |
| HEIC         | `image/heic`              | No      | On Linux with a decoder of the system (:rule[B6])       |
| Sony ARW     | `image/x-sony-arw`        | Yes     |                                                         |
| Adobe DNG    | `image/x-adobe-dng`       | Yes     |                                                         |
| Canon CR2    | `image/x-canon-cr2`       | Yes     | Colours are off, sRAW and mRAW deferred                 |
| Canon CR3    | `image/x-canon-cr3`       | Yes     | Colours are off, RAW burst deferred                     |
| Canon CRW    | `image/x-canon-crw`       | Yes     | Colours are off, PowerShot G1 and Pro90 IS deferred     |
| Nikon NEF    | `image/x-nikon-nef`       | Yes     | Colours are off, high efficiency deferred               |
| Fujifilm RAF | `image/x-fuji-raf`        | Yes     | Colours are off, compressed Bayer files deferred        |

Colours are off where upstream does not read the camera's white balance from the file, or has no colour matrix for the camera. It has none for any camera that writes CRW, though it reads the white balance of many of those files. A few older cameras also state no black level or no image area ([rawshift#191](https://github.com/visualcommons/rawshift/issues/191)). Such a preview shows what the photo is, not how it looks. The PowerShot G1 and Pro90 IS have filters in cyan, yellow, magenta and green, which upstream does not develop. A raw dump of the CHDK firmware add-on shares the extension `.crw` and is deferred too.

### Video Previews

Capsule reads the metadata of a video with `rawshift-video` ([](/design/import/pipeline/#scan--extract)), but makes nothing from its frames yet. A video is stored, signed and verified like any file, and reports that no codec was available (:rule[M1], :rule[M3]).

:::rules[Video]{planned="#907" complete}

V1. Video derivatives use the stills' signed manifest path. The first frame becomes an ordinary decoded image, so its thumbnail, budget and placeholder are the stills'.

V2. The preview is H.264 baseline, at most 1080p and 30 frames a second, CRF 23, with AAC audio. The codecs are those of :rule[design/licensing#T1].

:::

### Seekable Video Renditions

A rendition lets a player seek while fetching only what it shows. The client cuts a fragmented MP4 at keyframes into segments of about four seconds and seals each as its own blob, with a sealed **segment index** that lists every segment's start, duration and address. The server learns the number and sizes of segments, which reveal the length and rough bitrate.

:::rules[Renditions]{planned="#1300" complete}

R1. The index is the entry point, named by a `preview`-role manifest. The player fetches the index and the segments around the playhead; a seek fetches the target's segment and the next, never the original.

R2. The uploading device, or a later one with the album's write tier, makes it under :rule[V2]: at import for recent short clips, otherwise on first play or request.

R3. It is a derivative: counted in quota, droppable and rebuildable, and it never replaces the original.

:::

### Embedded Previews

A RAW file usually carries a JPEG rendered by the camera, whichever its format designates. Showing it costs no development of the RAW. Upstream does not yet find the one that a CR2 or a NEF from a camera carries, and does not look for the one in a CR3 or a CRW, so for those four there is none.

:::rules[Embedded previews]{complete}

E1. It is read on the device that holds the original. It is never uploaded, signed or listed as a tier, and it passes the same bounds as any input. One that is absent or does not decode leaves the rung to the next source.

E2. It fills the thumbnail rung when its long edge reaches the tier's, and the preview rung when it covers the surface in device pixels. An encoded tier replaces it, and import still makes the encoded tiers ([](/design/transfer/download/#render-ladder)).

:::

## LQIP

The placeholder is a Chromahash with a `dominant_color` fallback, in the sealed metadata ([](/reference/metadata/#lqip)). It arrives with sync, before any thumbnail, and the server never sees it.

It is made from the whole decoded photo, which Chromahash averages down as it reads it. So making one takes a fixed amount of memory beside the photo itself, however large that is.

:::rules[Placeholder]{complete}

L1. It is always exactly 32 bytes, at Chromahash's default tier, decoded at the painted size.

L2. A format version other than the one this build writes, older or newer, or bytes that do not decode, render as the solid `dominant_color`.

L3. A changed encoding takes a new format version. The field is signed, and length alone cannot tell two encodings apart.

L4. One implementation, independent of the media feature, serves import, the apps and the browser, so a placeholder does not depend on which client imported the photo.

:::

## Derivative Provenance

A derivative can be regenerated, but it is not unowned: its manifest is signed and chained, so nobody can swap a thumbnail silently ([](/design/cryptography/provenance/#derivative-provenance)).

## Failure handling

:::rules[Bad derivatives]{complete}

D1. A derivative whose manifest fails verification is quarantined and surfaced, never applied. The one it would displace is kept.

D2. A blob that does not match its manifest or does not open is discarded, and the view falls back ([](/design/transfer/download/#fallback-ladder)).

D3 (planned #1813). A derivative sealed bad at its source is replaced by a new `derivative-replace` link: fetched first, and generated from the original only where no valid copy exists.

:::

## Validation

- One JPEG for each tier: :rule[F2]: `capsule-core/src/media/tests.rs::the_thumbnail_tier_is_one_jpeg`, `capsule-core/src/media/tests.rs::a_derivative_is_a_plain_baseline_jpeg`, `capsule-core/src/media/tests.rs::a_format_that_is_only_read_is_not_made`, `capsule-core/src/media/tests.rs::each_derivative_is_its_golden`, `capsule-core/src/media/tests.rs::a_preview_looks_like_its_photo`.
- Colours: :rule[F6]: `capsule-core/src/media/srgb/tests.rs::a_wide_photo_is_shown_in_the_colours_a_reference_gives`, `capsule-core/src/media/srgb/tests.rs::a_derivative_of_a_wide_photo_is_in_srgb`, `capsule-core/src/media/srgb/tests.rs::a_profile_that_is_srgb_or_not_understood_leaves_the_numbers`, `capsule-core/src/media/srgb/tests.rs::a_damaged_profile_never_panics`, `capsule-core/src/media/srgb/tests.rs::a_camera_file_marked_as_adobe_rgb_is_converted_without_a_profile`, `capsule-core/src/media/srgb/tests.rs::a_file_that_names_display_p3_by_code_points_is_converted`.
- Formats: `capsule-core/src/media/tests.rs::the_closed_format_set_round_trips_and_admits_nothing_else`, `capsule-sdk/src/fetch/tests.rs::unrecognised_still_format_is_rejected_before_fetching`, `capsule-core/src/media/tests.rs::a_source_within_the_cap_signs_the_original_sentinel`, `capsule-library/src/lifecycle/upload/tests.rs::the_original_sentinel_is_never_shipped`, `capsule-sdk/src/fetch/tests.rs::an_original_within_the_cap_satisfies_the_thumbnail_without_a_fetch`, `a_received_original_marker_is_refused_before_fetching`, `capsule-core/src/derivative_format/tests.rs::a_video_format_is_a_previews_and_a_segment_has_no_manifest`, and the preview's cap in either build, `capsule-core/src/media/tests.rs::every_build_makes_a_preview`, `capsule-library/src/lifecycle/derivatives/tests.rs::a_large_still_persists_a_preview_held_to_the_cap`.
- Small originals: :rule[F3]: `capsule-core/src/derivative_format/tests.rs::a_small_original_not_every_client_shows_is_no_tier`, `capsule-core/src/media/tests.rs::a_small_still_not_every_client_shows_gets_its_own_tiers`. :rule[F4]: `capsule-sdk/src/fetch/tests.rs::a_small_original_not_every_client_shows_satisfies_no_tier`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_marker_on_a_photo_not_every_client_shows_counts_as_missing`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_marker_that_may_have_been_sent_waits_for_the_feed`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_marker_on_a_small_jpeg_stands`.
- Every file kept: `capsule-library/src/lifecycle/derivatives/tests.rs::an_undecodable_original_still_imports_with_the_reason_recorded`, `capsule-library/src/lifecycle/derivatives/tests.rs::a_codec_panic_is_caught_and_the_import_still_commits`.
- Made by the import: :rule[M6]: `capsule-library/src/import/executor/tests.rs::an_import_makes_the_previews_unless_told_to_leave_them`, `capsule-library/src/import/executor/tests.rs::a_photo_whose_pictures_cannot_be_written_is_imported`. With the process killed at every step, every step failing, a full disk, and a run that is cancelled, for a copy and for a relocation: `capsule-library/src/import/relocate/tests/previews.rs::a_preview_is_written_after_the_chain_of_its_photo`, `capsule-library/src/import/relocate/tests/previews.rs::a_kill_at_any_step_of_an_import_with_previews_loses_nothing`, `capsule-library/src/import/relocate/tests/previews.rs::a_failure_at_any_step_of_an_import_with_previews_loses_nothing`, `capsule-library/src/import/relocate/tests/previews.rs::a_cancelled_import_leaves_no_photo_without_its_preview`.
- Made later: :rule[M4]: `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_photo_imported_without_a_codec_gains_both_tiers`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::an_import_leaves_the_preview_and_a_run_adds_it`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_stopped_run_goes_on_where_it_ended`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::what_a_power_cut_left_of_a_derivative_is_made_again`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_tier_made_again_before_an_upload_starts_anew`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_tier_with_a_format_that_cannot_be_encoded_is_not_made_anew`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::an_upload_cut_before_its_receipt_begins_no_second_chain`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_photo_known_to_be_sent_begins_no_second_chain`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::nothing_is_signed_after_a_lost_record_until_the_feed_lists_none`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::no_thumbnail_is_begun_beside_a_lost_preview`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_library_that_was_never_uploaded_gets_every_picture_back`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_tier_the_feed_does_not_list_is_begun_as_the_first`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_bundle_flushes_the_pictures_it_carries_and_their_record`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::what_cannot_be_made_is_said_and_stops_nothing`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_refused_variant_is_reported_and_the_others_are_kept`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_record_that_cannot_be_read_and_the_entry_of_a_newer_version_stay`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_bundle_that_turns_unreadable_during_a_run_is_left_as_it_is`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_photo_of_another_device_is_left_to_it`, `capsule-cli/tests/import_round_trip.rs::the_previews_command_makes_what_an_import_left`, `capsule-cli/tests/import_round_trip.rs::previews_are_made_when_what_was_sent_cannot_be_read`, `capsule-library/src/lifecycle/own_directory/tests.rs::a_library_is_on_no_server_until_anything_says_that_it_may_be`, `capsule-library/src/lifecycle/own_directory/tests.rs::a_directory_that_was_not_taken_may_be_of_an_account`, `capsule-library/src/lifecycle/own_directory/tests.rs::an_escrow_is_a_sign_of_an_account`. :rule[M6]: `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_first_upload_carries_the_preview`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_first_upload_makes_a_torn_thumbnail_again`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_photo_within_the_preview_has_all_it_needs_at_import`. By the app: `capsule-library/src/lifecycle/derivatives/missing/tests.rs::photos_that_are_waited_for_come_first`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::the_library_is_lent_out_while_a_photo_is_waited_for`, `capsule-app/src/session/tests.rs::the_making_of_pictures_gives_way_to_an_import`, `capsule-desktop/tests/previews.rs::missing_previews_are_made_while_photos_are_culled_and_can_be_stopped`, `capsule-desktop/tests/previews.rs::a_computer_without_a_decoder_is_told_what_it_lacks`.
- Later tiers and damage: :rule[M7]: `capsule-library/src/lifecycle/derivatives/record/tests.rs::an_entry_of_a_newer_version_stays_byte_for_byte`, `a_later_encoder_is_read_and_a_later_kind_of_one_is_kept`, `damage_is_told_from_a_newer_version`, `a_record_is_a_canonical_array`, `capsule-library/src/library/derivative_root/tests.rs::a_derivative_of_any_tier_and_format_is_told_by_its_name`, `capsule-library/src/lifecycle/derivatives/root_tests.rs::a_damaged_record_of_a_sent_photo_begins_no_second_chain`. :rule[M8]: `capsule-library/src/lifecycle/derivatives/root_tests.rs::adding_derivatives_only_adds_to_the_record`, `storing_derivatives_keeps_what_a_record_has`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::what_a_power_cut_left_of_a_derivative_is_made_again`.
- Bounds: `capsule-core/src/media/tests.rs::an_oversized_header_is_refused_before_decoding`, `capsule-core/src/media/tests.rs::a_child_pointer_loop_is_refused_as_too_deep`, `capsule-core/src/media/tests.rs::a_dng_named_arw_is_held_to_the_dng_bounds`, `capsule-core/src/media/tests.rs::a_dng_is_held_to_the_budget_across_every_image_it_decodes`, `capsule-core/src/media/tests.rs::the_budget_reaches_the_avif_and_tiff_decoders`. :rule[B4]: `capsule-core/src/media/tests.rs::a_deflate_bomb_stops_at_the_size_of_its_strip`. :rule[B7]: `capsule-core/src/media/tests.rs::a_canon_raw_is_held_to_the_budget_and_its_file`, `capsule-core/src/media/tests.rs::a_damaged_canon_raw_never_panics`. :rule[B5]: `capsule-core/src/media/tests.rs::a_canon_raw_without_a_decoder_defers`, `capsule-core/src/media/tests.rs::only_a_gap_upstream_names_defers`, `capsule-core/src/media/tests.rs::an_unsupported_raw_variant_defers`, `capsule-core/src/media/tests.rs::only_heic_and_avif_need_the_platforms_decoder`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_guests_avif_reaches_no_platform_decoder`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::an_avif_of_ones_own_in_a_second_album_is_told_from_a_guests`, `capsule-library/src/lifecycle/drops/tests.rs::an_adopted_avif_reaches_no_platform_decoder`, `capsule-library/src/lifecycle/entries/tests.rs::a_guests_avif_reaches_no_platform_decoder_in_another_album`, `capsule-library/src/lifecycle/reseal/tests.rs::a_resealed_avif_of_a_guest_reaches_no_platform_decoder`, `capsule-app/src/preview/tests.rs::a_guests_avif_is_not_shown_by_the_platforms_decoder`, `capsule-cli/src/tui/ports/tests.rs::local_previews_leave_a_guests_avif_undecoded`, `capsule-library/src/lifecycle/drops/tests.rs::an_exported_avif_of_a_guest_reaches_no_platform_decoder`.
- Large pictures: :rule[B8]: `capsule-library/src/decoder/tests.rs::a_large_picture_has_a_turn_and_others_do_not`, `capsule-core/src/media/tests.rs::a_photo_of_200_megapixels_is_within_the_budget_of_a_64_bit_desktop`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_picture_over_the_limit_is_said_to_be_too_large`, `capsule-cli/src/import_report/tests.rs::the_report_says_why_a_picture_was_not_read`. The time of :rule[B6] for a large photo: `capsule-library/src/decoder/helper/tests.rs::the_time_for_a_photo_grows_with_its_pixels`. Run by hand, with generated photos: `capsule-core/tests/large_photos.rs`.
- Plain words: :rule[B9]: `capsule-core/src/media/error/tests.rs::a_reason_is_told_without_the_decoders_message`, `capsule-library/src/lifecycle/derivatives/missing/tests.rs::a_picture_that_does_not_decode_is_told_in_plain_words`, `capsule-library/tests/heic_helper.rs::a_photo_that_crashes_the_decoder_is_imported_and_stops_no_run`, `capsule-app/src/preview/tests.rs::bytes_that_are_no_image_say_why`, and through the program, `capsule-cli/tests/json_contract.rs::library_previews_json_reports_what_was_made`.
- Formats read: `capsule-core/src/media/tests.rs::the_published_format_table_is_what_this_build_does`. :rule[B6]: the same, for the programs without a decoder. A crash, a hang and a lie of the process: `capsule-library/src/decoder/helper/tests.rs::a_crash_costs_the_one_photo`, `a_photo_that_is_never_finished_is_given_up`, `a_photo_the_graphics_card_crashes_at_is_read_without_it`, `an_answer_that_lies_is_refused`, `a_decoder_that_never_answers_is_asked_no_more`. In an import: `capsule-library/tests/heic_helper.rs::a_photo_that_crashes_the_decoder_is_imported_and_stops_no_run`. Pixels from outside: `capsule-core/src/media/decode/heic/tests.rs::pixels_that_do_not_fit_their_size_are_refused`. With a real decoder, by hand: `capsule-cli/tests/heic.rs::a_phones_photo_gets_its_pictures`.
- Metadata: `capsule-core/src/media/tests.rs::a_thumbnail_carries_no_exif_and_no_gps`.
- Placeholder: :rule[L1]: `capsule-core/src/lqip/tests.rs::encode_is_exactly_thirty_two_bytes`, `capsule-core/src/lqip/tests.rs::decode_capped_honours_the_bound`. :rule[L2]: `capsule-core/src/lqip/tests.rs::render_falls_back_on_an_unrecognized_version`, `capsule-core/src/lqip/tests.rs::render_falls_back_on_a_payload_of_version_1`, `capsule-core/src/lqip/tests.rs::render_falls_back_on_an_undecodable_payload`. :rule[L3]: `capsule-core/src/lqip/tests.rs::encode_matches_the_pinned_vector`, `capsule-core/src/lqip/tests.rs::decode_matches_the_pinned_pixels`. Its memory: `capsule-library/src/lifecycle/derivatives/tests.rs::a_placeholder_takes_a_fixed_amount_of_memory`.
- Quarantine: `capsule-sdk/src/fetch/tests.rs::a_poisoned_replace_is_quarantined_and_the_existing_derivative_preserved`.
- Embedded previews: `capsule-sdk/src/fetch/ladder/tests.rs::an_encoded_tier_replaces_the_embedded_preview_on_its_rung`.
- Not tested: any video path, and a HEIC on a graphics card.

## Gaps

Rawshift adoption [#702](https://github.com/Capsulsaurus/Capsule/issues/702), video derivatives [#907](https://github.com/Capsulsaurus/Capsule/issues/907), renditions [#1300](https://github.com/Capsulsaurus/Capsule/issues/1300), the rung ladder [#1395](https://github.com/Capsulsaurus/Capsule/issues/1395), replacement and repair [#1813](https://github.com/Capsulsaurus/Capsule/issues/1813).
