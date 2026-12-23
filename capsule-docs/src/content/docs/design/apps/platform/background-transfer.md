---
title: Background Transfer
description: What transfers on each platform when the app is not in front, and how staged requests run where client code cannot
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:af4e1de091daf250a6ec8c5face5211d540672eff639aeb2e2d4436cf8cedeb6
governs:
  - capsule-sdk/src/upload.rs
  - capsule-sdk/src/net
  - capsule-sdk/src/staged.rs
---

A phone stops an app within seconds of leaving the screen, and a camera roll takes hours to upload. Some systems offer to carry the transfer on, at the price of handing over the request. This page says how to accept that offer without handing over anything that matters. **None of it is built.** Until it is, transfers run in the foreground ([](/design/clients/#platform-limitations)). The rules the stable contract already fixes are [](/design/transfer/auto-sync/#background-execution).

## Threat

A system daemon runs a queued request while the app's keys and logic are absent. What is queued therefore outlives every decision behind it, can be read by whoever reads the staging directory, and reports success in words the client cannot check. One system facility goes further and sends the photo itself, in the clear.

## Design

Where a window lets the core run (scheduled tasks on iOS, jobs on Android, an agent on macOS, the process itself on Linux and Windows), it takes the ordinary path: sessions, ranges and a `HEAD` to reconcile. Where it does not (an iOS background session while the app is suspended), the core prepares requests in advance:

```mermaid title="Staged background upload"
sequenceDiagram
    participant C as Core
    participant S as Staging
    participant O as OS daemon
    participant V as Server
    C->>V: POST session (access token)
    V-->>C: upload id, expiry, upload capability
    C->>S: seal and fsync range bodies
    C->>O: request specs
    O->>V: PATCH ranges (capability)
    C->>V: on wake, HEAD
    C->>S: delete committed ranges
    C->>O: refill or cancel
```

| Platform          | When it runs                                                      | Core runs |
| ----------------- | ----------------------------------------------------------------- | --------- |
| Linux, Windows    | The process, or the user's own service                            | Yes       |
| macOS             | A login agent the user approved, until sleep                      | Yes       |
| iOS, scheduled    | Short refresh and idle processing windows, at the system's choice | Yes       |
| iOS, user-started | A continued task with visible progress, begun in the foreground   | Yes       |
| iOS, suspended    | A background URL session, at the system's discretion              | **No**    |
| Android           | A user-initiated transfer job, or scheduled work under a quota    | Yes       |
| Web, tvOS         | Never                                                             | —         |

:::rules[Invariants]{complete planned="#1298"}

A1. A window is an optimisation. Losing one loses no data and no acknowledged byte.

A2. Plaintext, file keys and album keys never enter a system daemon, its request or its staging file.

A3. Native code never builds a request. The daemon's report is a hint and `HEAD` is the truth.

A4. No queued request depends on an access token.

:::

### Request Specification

:::rules[A request]{complete planned="#1298"}

B1. A specification is one `PATCH` of one range of one existing session, at the lane's canonical origin. It never creates a session.

B2. It carries the admission answer as the system's own network flags, because the core is not there to hold it.

B3. Its timeout is the session's remaining life less a margin, never the system's default, which is longer than a session lives.

B4. An upload route answers no redirect, because the daemon would follow it.

B5. The number of specifications handed over bounds what is in flight, lowest gap first.

:::

### Staging Directory

:::rules[Staging]{complete planned="#1298"}

S1. Staging lies in the private library root, excluded from system backup ([](/design/platform-integrations/#the-plaintext-boundary)), and is readable after the first unlock. It holds ciphertext and specifications, whose capability is a secret.

S2. A range is sealed again and its chunk tags checked ([](/design/cryptography/encryption/#encryption-workflow)), then written to a temporary file, synced and renamed, before it is handed over.

S3. Staging has a quota and stops at the disk floor. It never evicts an original or a cache entry to make room.

S4. A file is deleted when `HEAD` reports its range committed, when its session is gone, or when no specification names it at startup.

:::

### Upload Capability

:::rules[The credential]{complete planned="#1298"}

K1. A capability is issued on request with a session or by an authenticated refresh, and allows `PATCH` and `HEAD` on that one session. No other route accepts it. It is bound to the session's declared size and hash, because the last `PATCH` finalizes.

K2. It lives no longer than the session, and is bound to the account, device and token lineage. Revoking either revokes it.

K3. It is a database row holding a digest, so revocation takes effect at once and a leaked database holds no bearer secret.

:::

### PhotoKit Upload Extension

Apple's background resource upload pairs a photo with a request, and the system sends the photo. There is no hook to encrypt it, it speaks another resumption protocol, and the destination is fixed in the app's manifest, which a server chosen by the user cannot be.

:::rules[PhotoKit jobs]{complete}

P1. Capsule creates no PhotoKit upload job: it would send plaintext.

:::

## Failure handling

| Event                | What happens                                                               | Recovery                                                                        |
| -------------------- | -------------------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| Crash or system kill | The daemon continues, or the job is rescheduled                            | `HEAD` every session, drop committed ranges, refill                             |
| Reboot               | Queued work is assumed lost                                                | The same                                                                        |
| Force-quit           | Everything queued is cancelled                                             | On next launch                                                                  |
| Session expired      | The request gets `404`                                                     | New session; the same ciphertext is sealed again, refused if the source changed |
| Low power            | The plan holds bulk work ([](/design/networking-admission/#path-snapshot)) | Queued work is cancelled when the core next runs                                |

## Validation

Nothing is built, so nothing is tested. The tests owed are: a specification equal byte for byte to the generated client's `PATCH` apart from its authorization, a mock daemon whose reports never change the end state, the quota and the floor, and refusal of the capability on every other route and session.

## Gaps

Background transfer [#1298](https://github.com/Capsulsaurus/Capsule/issues/1298), with no issue of its own for the capability. Staging quota and in-flight cap are to be measured ([#1572](https://github.com/Capsulsaurus/Capsule/issues/1572)).
