---
title: Transfer Scheduler
description: One ordering for every transfer a client makes, so what the user is looking at loads first (unbuilt)
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:4a43c63fcae7ab15bf19facec10b039c66f6f6717b42e6a6cb42fa051b616ad6
governs: none # Nothing is built; #1387 tracks it
---

Today each lane and each fetch orders itself. A backup of ten thousand originals and the thumbnail under the user's thumb compete for one link, and a request whose photo has scrolled away still finishes. The scheduler is the one place that decides what goes next. None of it exists yet.

## Risk

Two failures: a visible photo waits behind bulk work, and work nobody wants any more consumes the link, the battery and the disk. A naive fix creates a third, a backup that never finishes because something is always more urgent, so the order below is strict but leaves one slot for the lowest class.

It is not a security boundary. Whether bytes may be sent at all on the current path is the admission layer's decision ([](/design/networking/#admission-and-priority)).

## Design

| Class                | What                                                            | Typical source                                                                    |
| -------------------- | --------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| `visible`            | A representation a surface is showing now                       | Grid cells and the open asset                                                     |
| `near_view`          | A representation just outside the viewport, in scroll direction | Viewport lookahead                                                                |
| `requested_original` | An original the user asked for                                  | Full-fidelity view, export, share                                                 |
| `prefetch`           | A predicted need                                                | The likely next preview                                                           |
| `sync`               | Keeping devices converged                                       | Feed metadata, eager-scope fetches, index- and preview-tier uploads               |
| `backup`             | Moving custody to the server                                    | Original uploads, backup artifacts, delegated hand-offs, re-optimised derivatives |

The classes are closed and listed highest first.

```mermaid title="From a viewport hint to a request"
flowchart LR
    hint["Viewport hint"]:::client --> plan["Scheduler: order,<br/>deduplicate, cancel"]:::accent
    queue["Upload lanes"]:::client --> plan
    feed["Eager scope"]:::client --> plan
    plan --> admit{"Admission: may this<br/>class send here?"}:::store
    admit -->|yes| wire["Request"]:::server
    admit -->|held| plan
```

:::rules[Ordering]{complete planned="#1387"}

S1. One scheduler per client process, in Rust and shared through the FFI, orders every blob transfer in both directions and stamps each request with its class.

S2. The class orders work and never decides admission, and no scheduling lives in the HTTP backend ([](/design/networking/#one-http-stack)).

S3. When a slot frees, the highest class with waiting work takes it. The lowest class the path permits keeps one slot whenever it has work, so backup is slowed and never starved.

S4. A representation wanted by two classes is one transfer at the higher class; a later request joins the transfer already admitted.

S5. The local cache is checked by content hash when work is queued and again when it is dispatched, so nothing on disk is fetched.

S6. A hint names the surface, the assets visible in display order, the lookahead and a generation, and replaces the older hint for its surface. Assets that leave the visible set drop a class; those that leave the lookahead are dequeued.

S7. When a surface loses focus, its `visible` and `near_view` work is dropped if unstarted and cancelled at once if in flight. A later hint resumes from the persisted partial.

S8. A new path generation pauses or cancels work of any class ([](/design/networking-admission/#path-snapshot)). Held work stays queued in order and is not re-ranked.

S9. Below the client's free-space floor a cache sweep runs first and only `visible` work continues.

S10. Queue depth, admissions, cancellations and the time from queueing to first byte, per class, are typed progress events.

S11. The scheduler holds no durable state. Every queue it orders is rebuilt from the local index and server truth, so dropping it loses no work.

:::

## Validation

Nothing to test yet. With [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387): admissions follow the class order with every class waiting and the lowest still gets its slot; one address wanted twice is one transfer; a newer hint re-ranks and dequeues; a focus loss cancels in-flight work and a later hint resumes it; a full disk pauses a class and evicts only reclaimable cache.

## Gaps

The whole page: [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387). Path-change cancellation also needs [#1458](https://github.com/Capsulsaurus/Capsule/issues/1458).
