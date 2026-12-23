---
title: Transfers on bad networks
description: How an upload survives lost answers, dropped connections and slow links by asking the server what it holds instead of remembering.
date: 2026-11-29
authors: justin
tags:
  - engineering
  - transfer
audit: none
# Unpublished: Starlight excludes `draft: true` pages from production builds.
draft: true
---

A client that loses its connection does not know whether its last bytes arrived. Capsule's transfer
protocol never asks it to guess. The server keeps a set of committed ranges, the client reads it, and
whatever the client remembers about its own sends carries no weight.

<!-- excerpt -->

## What was wrong with the first protocol

The first upload protocol was a sequential append. A chunk had to start at exactly the byte count the
server had received, and one chunk was in flight per session. Reviewing it before it was ratified found
four ways it would misbehave on a bad link, listed in
:adr[0014]:

- The request that completed a file waited for the server to hash the whole file again, which a
  reverse proxy can time out.
- A chunk had a total time limit. A slow but steady chunk was cut, and the client answered by halving
  its chunks towards 4 KiB.
- A lost acknowledgement followed by a resized re-send failed the file.
- Nothing said which HTTP versions mattered, or how far a server could steer a client.

There was also a ceiling. With one chunk in flight, one connection carries at most one chunk per round
trip, whatever its bandwidth. On a 600 ms path that is the limit that counts.

## Ranges on a grid

A blob is now a 4 KiB grid, fixed when its session is created. A write names the range it carries, and
ranges may arrive in any order ([](/design/transfer/upload/#chunk-rules-and-strictness)). Before writing
a byte, the server compares the range with what is committed and what is being written:

- a range that touches neither is written, flushed to disk, recorded and then acknowledged;
- a range wholly inside the committed set is a duplicate, answered with the current state, and nothing
  is written;
- a partial overlap is refused with the committed set, so the client can plan again.

A repeat of a range still being written waits a bounded time for the first attempt to settle.

No write can touch a committed byte. A lost answer, a resize and a duplicate request all end in the same
place.

There is no reordering feature in the protocol. Order is the client's schedule, and an ordinary
sequential upload is the same schedule with a window of one.

Two bounds keep the freedom cheap. A session has at most 16 ranges in flight and a committed set of at
most 64 fragments. A client that always fills its lowest gap first stays inside the second bound without
having to think about it.

## The server's answer is the only truth

Resuming starts with a question. The client reads the committed set and plans from that
([](/design/transfer/upload/#idempotency-and-resumption)). Any position it remembers is only a cache. If
its queue is lost, the queue is rebuilt from the local index and the server's list of open sessions
([](/design/transfer/#invariants)).

This works in the other direction too. A server that loses a record of a committed range in a crash says
so on the next read, and the range is sent again. Each such loss is charged to the transfer's recovery
budget, and progress does not refill that budget, so a server that keeps forgetting ends in a visible
failure rather than a loop.

Finalization is asked about in the same way. The request that completes a file is answered at once.
Hashing and committing run detached, and the client polls for the outcome
([](/design/transfer/upload/#finalization-and-integrity)).

## Cut on silence, not on time

A slow link is not a broken one. The server cuts a chunk that stalls or falls below a minimum rate, and
never one that has merely taken a long time ([](/design/networking-adverse/#adverse-network-posture)). The client
sizes each chunk to finish within a target duration at the speed it measures, and shorter when the link
is behaving badly ([](/design/transfer/upload/#adaptive-chunk-sizing)). A lost request then costs at most
one chunk.

Retries have two limits: one per transfer and one shared by everything queued for that server. A server
that fails every request costs a bounded number of retries however many files are waiting.

## Ordinary HTTP

Every operation is a plain request and response and means the same over HTTP/1.1, HTTP/2 and HTTP/3
([](/design/networking/#http-transport)). HTTP/3 is raced against TCP when connecting, and a network
where UDP does not work is remembered for a while. Nothing depends on a connection surviving.

That rule excluded a good deal. The review considered a long-lived control stream, server-driven
priorities, writes in TLS early data and a server that decides using the phone's network hints. Each
cannot do what was wanted, adds a way to fail, or has no fallback on older HTTP. The last is the easiest
to see: a round trip to ask what to do about a bad network fails when the network does.

The server can advise a chunk size and window sizes. The client clamps that advice to bounds compiled
into it, and advice can only lower a window ([](/design/networking-adverse/#server-advice)).

## Downloads

A download is a sequence of bounded ranges. It is written to a partial file, resumed from the partial's
length, and renamed into place only after its content address verifies
([](/design/transfer/download/#resumption-and-verification)). Because the address is the content, two
ranges of one address can never come from two versions of an object.

## Built, and not built

**In the code:** grid admission with duplicates and fragment bounds, detached finalization, the stall and
rate cut, relative session expiry, server advice, the client's lowest-gap scheduler, per-server queues
with a shared byte budget, the path snapshot and its transfer plan, and downloads that resume across a
restart. HTTP/3 is compiled in only under a feature that is off by default; a default build uses
HTTP/1.1.

**Designed, not built:** one scheduler for every transfer in both directions, and the per-request policy
that decides what may leave on a metered link. The native apps do not yet report their network path to
the core, so that policy has nothing to act on there. Downloads still buffer each window, which is
bounded, where the design streams it. The contract page tracks these ([](/design/networking/)).

## What has been tested, and what has not

The upload state machine runs against generated fault schedules: dropped connections, lost answers, lost
records, lost sessions, server errors and the client dying mid-request. A run is 96 cases by default,
under a fixed, printed seed. The client's window is drawn from one to four ranges, and every successful
run has to end with the server holding exactly the client's bytes
([upload_fault_schedules.rs](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-sdk/tests/upload_fault_schedules.rs)).

That is a test of correctness over a local socket. It says nothing about speed. These are **to run**:

- goodput against round trip and loss, for windows of one and of several, on a shaped link;
- bytes sent twice per byte stored, under each fault;
- time to resume after a network change and after a process restart;
- HTTP/1.1 against HTTP/3 on the same lossy path, with UDP allowed and blocked;
- the cost of one flush per chunk, which stays in the protocol until a measurement shows that it limits
  a real upload ([](/design/transfer/upload/#staging)).
