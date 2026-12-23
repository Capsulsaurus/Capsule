---
title: Image Latency
description: The time budget from a visible cell to drawn pixels, the rungs that serve it, and what may be drawn before a blob is whole
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:a33ac955f20806fefd91dff2995141baefce721162ce2100349a6e53e76d9e5b
governs:
  - capsule-sdk/src/fetch/ladder.rs
  - capsule-sdk/src/ffi/ladder.rs
  - capsule-core/src/media
---

A photo app is judged by how quickly a photo appears. End-to-end encryption makes that harder: the server cannot resize, nothing can be drawn before it is verified, and verifying a whole file means having the whole file. This page says how to spend the time well. Nothing here is built except the decision of which rung to show ([](/design/transfer/download/#render-ladder)), whole-blob fetch, and a per-chunk decrypt that no production path calls.

## Threat

Drawing early means handing bytes to an image decoder, the most attacked code in a client, before everything about them is known. The decisive fact is what each check proves.

### May a Prefix Be Rendered?

| Check passed                    | Proves                                                        | Does not prove                                                                                            |
| ------------------------------- | ------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| The STREAM tag of a chunk       | Someone holding the file key sealed this chunk, at this index | That the signer did: a read-only member colluding with the server can seal other bytes under the same key |
| The content address             | These are the signed bytes                                    | Nothing more, but it is known only at the end                                                             |
| The signed chunk root (planned) | This chunk is the signed bytes at this index                  | Nothing more: with the signed length, every chunk verified is the whole file                              |

The contract is :rule[design/core/crypto/payloads#L1]: no chunk reaches a decoder on its STREAM tag alone, only once it verifies against the root the manifest signs ([#1693](https://github.com/Capsulsaurus/Capsule/issues/1693)). The display rule is :rule[design/transfer/download#V13].

## Budget

Goals, all **to measure**: p95, on the device a run names, with the rung held by the server.

| Stage                         | Grid thumbnail | Viewer preview, first pass | Viewer preview, full | Zoom        |
| ----------------------------- | -------------- | -------------------------- | -------------------- | ----------- |
| LQIP or held rung drawn       | 1 frame        | 1 frame                    | —                    | 1 frame     |
| First byte, if fetched        | RTT + 30 ms    | RTT + 30 ms                | —                    | RTT + 30 ms |
| Check and decrypt             | 1 ms           | 2 ms                       | 5 ms                 | 10 ms       |
| Decode                        | 8 ms           | 30 ms                      | 80 ms                | 150 ms      |
| **Held: total**               | **30 ms**      | **60 ms**                  | **120 ms**           | **200 ms**  |
| **Fetched, 50 ms RTT: total** | **120 ms**     | **180 ms**                 | **600 ms**           | to measure  |

## Ladder

| Rung          | Long edge (proposed) | Serves                              | Today             |
| ------------- | -------------------- | ----------------------------------- | ----------------- |
| LQIP          | —                    | First frame, anything under 200 px  | Built             |
| Thumbnail 320 | 320                  | Dense grids                         | 256 px            |
| Thumbnail 640 | 640                  | Large tiles                         | Absent            |
| Preview       | 3072                 | The open photo, the first zoom step | Source resolution |
| Original      | Source               | Zoom past the preview, export       | Built             |

Rungs follow from what is drawn: a phone's three-column grid at 3x needs about 532 px, a five-column one 316, a phone viewer 2622. Today's 256 px is below every grid assumed here. A rung that measurement does not show winning is dropped.

:::rules[Rungs]{complete planned="#1395"}

L1. A grid never fetches a preview to fill a cell.

L2. No thumbnail has a long edge under 200 px: the LQIP serves anything smaller without a fetch.

L3. A thumbnail is the smallest that passes a fixed quality floor, aims at one STREAM chunk, and is always fetched whole and address-checked before it is decoded.

:::

## Progressive Preview

A JXL preview can be encoded so that a decoder shows a coarse image from its first part and refines it ([libjxl](https://github.com/libjxl/libjxl/blob/main/lib/include/jxl/decode.h)). With a signed root over the chunks, every chunk that verifies can go to the decoder as it arrives, so no separate signed prefix is needed.

```mermaid title="Drawing verified chunks (planned)"
flowchart LR
    manifest["Verify the manifest<br/>and its chunk root"]:::client --> fetch["Fetch the<br/>next chunk"]:::server
    fetch --> check{"Chunk hash<br/>under the root?"}:::accent
    check -->|yes| draw["Decrypt, draw as<br/>provisional"]:::client
    check -->|no| whole["Stop decoding,<br/>fetch again"]:::store
    draw --> next["Last chunk: the file<br/>is complete"]:::client
```

:::rules[Progressive display]{complete planned="#1693"}

D1. A chunk of a preview reaches the decoder only after it verifies against the manifest's signed chunk root (:rule[design/core/crypto/payloads#L1]). After a chunk fails, the decoder gets nothing more and the blob is fetched again.

D2. An image drawn from part of a blob is provisional. It is displayed only, and never exported, shared, edited, indexed or counted as held until every chunk has verified (:rule[design/core/crypto/payloads#L6]).

D3. Partial input is decoded under the decoder sandbox ([](/design/clients/#sandboxed-decoder)).

:::

## Viewport Contract

Rust owns priority, cancellation and decode admission; native code reports facts and draws. Fetch order is [](/design/transfer/scheduler/).

:::rules[Viewport and decode]{complete planned="#1387"}

W1. A hint with a lower generation is ignored, and a frame for an old generation is dropped.

W2. Above a fling threshold only held rungs are drawn and new fetches wait.

W3. Cancelling a fetch keeps the verified partial. Cancelling a decode is cooperative: one that cannot be polled runs to its end and its result is cached, not drawn. A queued decode never starts.

W4. Decodes are bounded by cores and heat, one per address and size, with the visible first. A byte budget bounds undrawn frames.

:::

## Failure handling

A decoder without JXL gets the AVIF rung ([](/design/thumbnails/#thumbnail-and-preview-formats)). One that cannot flush shows the LQIP or thumbnail until the blob is whole.

## Validation

Nothing to test yet. It needs: a chunk altered by a key holder, with a valid tag, that never reaches the decoder; truncation at every chunk boundary; truncated JXL under a fuzzer; and simulated fling, settle and reverse traces.

## Gaps

Rung sizes and budgets are unmeasured: [#1395](https://github.com/Capsulsaurus/Capsule/issues/1395). Ranged decryption and the signed chunk root, which must land before the format freeze ([](/design/foundations/version-registry/#the-freeze)): [#1388](https://github.com/Capsulsaurus/Capsule/issues/1388), [#1693](https://github.com/Capsulsaurus/Capsule/issues/1693). Scheduler: [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387). Whether the decoder exposes flush and poll is open; without flush, progressive display gives nothing.
