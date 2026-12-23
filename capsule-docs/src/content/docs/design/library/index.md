---
title: Library
description: "A client’s local state: the catalog, the files on disk, import and recovery"
audit:
  commit: 2345aa14a0b5798633254bd26ec0f8b5a15a20b7
  date: 2026-12-23
  digest: sha256:5bf7fea71fa1a1e4f6c6286ec28d870d8e979346e12df30d41a037be888382fb
governs:
  - capsule-library/src
  - ptpip-rs/src
---

`capsule-library` holds a client’s local state over the core: the catalog, the library on disk, import, export and organization. `ptpip-rs` reads cameras.

The library is where Capsule meets the user’s own disk, and the photos on it are plaintext by design. Read [](/design/filesystem/client/) first for that layout and what protects it, then [](/design/filesystem/maintenance/) for how it survives a crash, and [](/design/backup-recovery/) for the ways back from a loss.

<!-- map:start -->

## Local Storage

| Page                                | Owns                                               |
| ----------------------------------- | -------------------------------------------------- |
| [](/design/filesystem/)             | Overview                                           |
| [](/design/filesystem/client/)      | Client filesystem; Local index                     |
| [](/design/filesystem/maintenance/) | Library self-maintenance; Atomic-write granularity |
| [](/design/local-gallery/)          | Offline-first requirements                         |

## Import & Export

| Page                              | Owns                             |
| --------------------------------- | -------------------------------- |
| [](/design/import/)               | Overview                         |
| [](/design/import/pipeline/)      | Import pipeline                  |
| [](/design/import/camera-import/) | Tethered camera import           |
| [](/design/export/)               | Plaintext export; Archive format |

## Organization & Recovery

| Page                                   | Owns                                     |
| -------------------------------------- | ---------------------------------------- |
| [](/design/backup-recovery/)           | Backup container; Escrow; Recovery paths |
| [](/design/organization/)              | Stacking                                 |
| [](/design/organization/deletion/)     | Trash retention                          |
| [](/design/organization/smart-albums/) | Smart-album predicate                    |
| [](/design/search/)                    | Search grammar; Search index             |
| [](/design/places/)                    | Places; Map clustering; Place names      |
| [](/design/people/)                    | Face clustering; People corrections      |
| [](/design/memories/)                  | Memory generators; Memory state          |

<!-- map:end -->
