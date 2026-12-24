---
title: Inspection Tools
description: How every client measures the same pixels, what a measurement may claim, and what it must say it does not know
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8aab48b5668f5c45facdbf8b3cb5f4aa0e8a63078fc0728a3bc4c6f90f96e2bf
governs:
  - capsule-core/src/media
  - capsule-wasm/src/frame.rs
  - capsule-web/src/lib/frame.ts
  - capsule-web/src/lib/frame.worker.ts
---

A photographer deletes a frame because the histogram says it is blown or the loupe says it is soft. If two clients measure differently, or one measures a preview and does not say so, a photo is lost to a rendering detail. So every tool measures the same pixels with the same Rust code, and says what it measured. **The frame is built, and no tool is.**

## Risk

A measurement can mislead in three ways: by reading the screen instead of the photo, by reading a preview instead of the original, and by judging a RAW file by one rendering of it. The rules below are about what a result may claim. Exact formulas, thresholds and table constants belong with the code and its golden vectors, and are fixed when it is written.

## Design

```mermaid title="From a photo to a measurement"
flowchart LR
    orig["Original, or<br/>best held rung"]:::store --> frame["Frame: 16-bit RGB,<br/>named target"]:::client
    frame --> tool["Tool in the core"]:::client
    tool --> result["Counts, masks, tiles,<br/>marked full or preview"]:::accent
    result --> draw["Client draws"]:::external
```

The core decodes a still to the frame, and the browser gets the same one from the same code, compiled to a WebAssembly module of its own that only a worker loads. No page starts that worker yet, and it is not the sandbox of :rule[design/clients#D1]: nothing takes the network from it ([#1614](https://github.com/Capsulsaurus/Capsule/issues/1614)).

The tools are a histogram, clipping, zebra, focus peaking, a focus map, a loupe, AF points, false colour, comparison, a gamut warning, a channel view and a metadata overlay, with waveform and vectorscope after v1. The CLI gives the numbers with `--json`. Web and tvOS have few or none.

:::rules[The frame]{complete}

F1 (planned #1815). A tool measures the original when it is held, otherwise the best held rung. It never measures the LQIP, the thumbnail, the display buffer or anything scaled to the screen.

F2 (planned #1815). A result that did not come from the original is marked _preview_. Focus tools and the loupe refuse a preview and offer to fetch the original, which is admitted like any other ([](/design/networking/#admission-and-priority)).

F3. The target is sRGB, 16 bits a channel. An unknown source profile is treated as sRGB and marked. Today that is every file but a RAW, which is rendered into sRGB, because the decoder applies no profile.

F4 (planned #1815). Arithmetic is integer or fixed point after conversion, so the same frame and parameters give the same bytes on every target.

F5 (planned #1815). An HDR result names its rendition. Its clipping is the code's maximum, never the screen's peak, and it is the same on an SDR screen.

F6 (planned #1815). Display P3 can be chosen as the target.

F7. A frame passes the bounds of every other decode ([](/design/thumbnails/#decode-and-encode-limits)), and a refusal has a name and never a partial frame.

:::

:::rules[What a result may claim]{complete planned="#1815"}

C1. A RAW result says that it describes a rendering and not sensor data. Clipping in it does not prove that sensor data is lost.

C2. The focus map compares regions of one frame. It is never a quality score, and frames are never ranked by it.

C3. Peaking marks the sharpest edges of the frame, from the 95th percentile by default.

C4. A pending result is shown as pending and never as zero. Work runs off the main thread and stops when the asset changes.

C5. No mask relies on colour alone, nothing flashes, every plot has a text equivalent, and every gesture has a named action and a key.

:::

## Validation

- The frame keeps the depth of the file: `capsule-core/src/media/tests.rs::a_frame_keeps_the_depth_the_file_holds`. A RAW frame is a rendering: `capsule-core/src/media/tests.rs::a_raw_frame_is_a_rendering_into_srgb`.
- The browser decodes the same samples, names each refusal and goes on: `capsule-web/src/lib/frame.test.ts`. No browser has run it, only Bun.

No tool is built, so none is tested. The tests owed are golden vectors with exact expected bytes per tool, the same vectors on every target, and refusal of a preview by the tools that need an original.

## Gaps

The tools, Display P3 and HDR [#1815](https://github.com/Capsulsaurus/Capsule/issues/1815). HDR false-colour bands, AF areas and budgets are open ([#1575](https://github.com/Capsulsaurus/Capsule/issues/1575)).
