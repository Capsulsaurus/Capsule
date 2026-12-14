---
title: Thumbnails, previews and JXL
description: Why a thumbnail and a preview are different things, why JXL is only provisionally the primary format, and what would change that.
date: 2026-11-29
authors: justin
tags:
  - engineering
  - media
audit: none
# Unpublished: Starlight excludes `draft: true` pages from production builds.
draft: true
---

The server cannot resize a photo it cannot read. Every smaller version is made on a device, sealed and
uploaded, and it is stored and paid for. That makes the number of sizes and formats a decision worth
arguing about, and a few of ours are still open.

<!-- excerpt -->

## Four rungs, two of them often confused

A client shows the best representation it has and upgrades it in place
([](/design/transfer/download/#render-ladder)).

| Rung      | What it is                              | Where it comes from                      |
| --------- | --------------------------------------- | ---------------------------------------- |
| LQIP      | A 32-byte placeholder                   | A field of the encrypted metadata        |
| Thumbnail | A small image for a cell among others   | Its own sealed blob                      |
| Preview   | A screen-sized image for the open photo | Its own sealed blob, fetched when opened |
| Original  | The captured file                       | Its own sealed blob, fetched on demand   |

We decided to keep the two middle rungs strictly apart. A grid never fetches a preview to fill a cell,
and a preview is never called a thumbnail. No thumbnail has a long edge under 200 pixels, because the
LQIP serves anything smaller without a fetch ([](/design/protocol/transfer/image-latency/#ladder)).
Commit `aa3730af` records the decision. The page that holds it is still tentative.

## The placeholder travels with the metadata

The LQIP is a Chromahash of exactly 32 bytes inside the encrypted metadata
([](/design/thumbnails/#lqip)). It arrives when metadata syncs, before any image is requested, and the
server never sees it. One implementation in the Rust core serves import, the native apps and the browser.

An earlier version stood in with ThumbHash until Chromahash was ready.
[ADR-0003](https://github.com/Capsulsaurus/Capsule/blob/master/adr/0003-lqip-is-chromahash-and-thumbhash-is-retired.md)
retired it outright instead of keeping both, because the length of the bytes alone cannot say which
encoding produced them. A reader that does not recognise the format version paints the asset's dominant
colour.

## JXL, provisionally

The format table makes JXL the master for still derivatives, delivers AVIF beside it, and keeps WebP as
the last resort. There is no JPEG delivery tier ([](/design/thumbnails/#thumbnail-and-preview-formats)).
The table is a closed set, and a receiver rejects any other value.

The page also says that JXL as the primary is provisional. It waits on two facts: which decoders are
really present, and quality per byte. They are to come from the [image-delivery-format
demo](https://github.com/justin13888/image-delivery-format-demo). If they do not support JXL, the primary
reverts to AVIF. No result is recorded in this repository yet.

The encoder is the practical problem. Decoding JXL is in every build. The only encoder for it is libjxl,
which is native code, so it sits behind a feature that only the command-line client enables. Today the
builds produce this ([](/design/thumbnails/#gaps)):

| Build                        | Thumbnail    | Preview      |
| ---------------------------- | ------------ | ------------ |
| CLI                          | JXL and AVIF | JXL and AVIF |
| Mobile apps and cross builds | AVIF         | none         |

WebP is not enabled anywhere, and no build makes video derivatives. An output that a build cannot make is
recorded as deferred and counted in the import summary while the others ship. The original is stored
either way. A file in a format no codec understands is still imported, encrypted and restorable byte for
byte.

## Sizes, worked out from what is drawn

The thumbnail today is 256 pixels on its long edge, and the preview keeps its source's resolution. The
tentative latency page computes what surfaces actually draw: cell size in points, times the display
scale, times the aspect ratio for a cropped cell. By that arithmetic 256 is below every grid it
considers. It proposes thumbnails of 320 and 640 and a preview of 3072
([](/design/protocol/transfer/image-latency/#ladder)).

Those surfaces are assumptions and are marked so. The proposal also commits to dropping a rung that does
not win its measurement. A second thumbnail has to earn its bytes, because every asset pays for it.

## Drawing a preview before all of it has arrived

Progressive JXL can be drawn from a prefix. The obvious implementation is to decode bytes as they arrive,
and the proposal rejects it.

A chunk's authentication tag proves that a holder of the file key sealed that chunk at that position. It
does not prove that the device which signed the manifest did. Only the content address proves that, and
it is known only at the end. What is built today fetches the whole blob and checks its address first.

The proposal adds up to four signed cuts to a derivative's manifest, each an offset and the SHA-256 of
everything before it. A prefix reaches the decoder only after it matches a signed cut. Until the whole
blob verifies, the picture is display only. It cannot be exported, shared, edited or indexed
([](/design/protocol/transfer/image-latency/#progressive-preview)). We decided to reserve the field
before the format freeze and to draw nothing progressively without it. None of it is built, and it also
depends on the codec layer being able to flush a partial image.

Thumbnails need no cuts. The aim is for one to fit in a single encryption chunk, fetched whole and
checked before decoding.

## Better encoders do not rewrite your library

Encoders improve, and derivatives can be regenerated, so it is tempting to do that in the background. We
decided against it. Nothing derived that is stored, signed or uploaded is re-optimised without an
explicit decision by the user, and there is no standing opt-in
([](/design/core/media/derivative-versions/#policy)). An app update does not start a run. A decision
names its outputs and its scope and shows its cost beforehand. Each image is replaced whole or not at
all. A candidate more than 1.25 times the size, or scoring worse against the source beyond its tolerance,
is discarded.

Repair is different. A missing or damaged derivative is restored without asking. The policy is a
tentative contract, and the commands for it do not exist.

## Not for originals

JXL can also re-encode originals. v1 never replaces one, under any setting
([](/design/core/media/jxl-archival-research/#safety-rule)). There is a draft research plan for learning
whether that could ever be safe. A positive result would permit a design proposal and nothing more.

## To run

Nothing below has been measured.

- **Format.** Bytes at equal quality for JXL, AVIF and WebP at thumbnail and preview sizes, per kind of
  source.
- **Decode.** Time and peak memory per format and rung, on the devices we have, each named.
- **Decoder coverage.** Which platforms can decode each format, and which of those can flush a partial
  JXL.
- **Rungs.** For 256, 320 and 640: bytes per asset, sharpness in the cell, and fetches per scroll.
- **Quality floor.** The perceptual metric and threshold that decide a thumbnail's smallest acceptable
  size. Neither is chosen.
- **Progressive.** Time to first useful picture with and without cuts, on a shaped link.
- **Latency.** Every row of the budget, which is a goal today
  ([](/design/protocol/transfer/image-latency/#budget)).
- **Archival.** Byte-exactness and saving of reversible JPEG transcoding, then a viewer study, under
  thresholds fixed beforehand ([](/design/core/media/jxl-archival-research/#acceptance)).
