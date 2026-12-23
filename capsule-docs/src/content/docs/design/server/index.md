---
title: Server
description: "The key-free server: storage, access, moderation and its runtime"
audit:
  commit: 2345aa14a0b5798633254bd26ec0f8b5a15a20b7
  date: 2026-12-23
  digest: sha256:af6c1fb25485a21aa2122d86e795416e5ae6cbf33b2482b07f47c88d676e0bad
governs:
  - capsule-server/src
---

`capsule-server` stores ciphertext and a key-free index, and serves them over REST. It never holds a key, so it can never look at a photo to decide anything about it: it checks hashes, signatures and who may do what.

Read [](/design/filesystem/server/) first for how bytes reach the disk and leave it, then [](/design/filesystem/ledger/) for how the index survives losing its database, and [](/design/transfer/durability/) for what a client may rely on. The threats it is designed against are [](/design/threat-model/).

<!-- map:start -->

## Server Storage

| Page                                       | Owns                                        |
| ------------------------------------------ | ------------------------------------------- |
| [](/design/filesystem/server/)             | Server filesystem                           |
| [](/design/filesystem/ledger/)             | Owner ledger; Index rebuild                 |
| [](/design/filesystem/operations/)         | Required services; Server clock; Migrations |
| [](/design/quota/)                         | Quota accounting and enforcement            |
| [](/design/server/storage/failure-matrix/) | Failure classes                             |

## Server Access

| Page                       | Owns                                                          |
| -------------------------- | ------------------------------------------------------------- |
| [](/design/authorization/) | Lifecycle action set; Freshness gates; Server-side membership |
| [](/design/rate-limits/)   | Rate limits                                                   |
| [](/design/activity-log/)  | Account activity log                                          |

## Moderation

| Page                    | Owns                              |
| ----------------------- | --------------------------------- |
| [](/design/moderation/) | Moderation; Reporting; Blocklists |

## Server Runtime

| Page                                | Owns             |
| ----------------------------------- | ---------------- |
| [](/design/server/runtime/metrics/) | Metric catalogue |

<!-- map:end -->
