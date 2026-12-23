---
title: Import
description: How Capsule brings assets from external sources into a library
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:2f9e370c9f9129163b98c217727e7714de67c55cf07b377b6b897171f97a8e24
  basis: sha256:0629ccab64aad973eb6ebd194ce1bea0dcddcf8df70ace3873276bbdac494460
governs: none # a pointer to the pages that bind the import code
---

Import brings files from outside, a folder, a camera, another photo service, into one library on one device. The bytes then reach a server through [](/design/transfer/), and other devices learn of them through [](/design/sync/).

Read [](/design/import/pipeline/) first: it scans, plans and executes, and holds the rules every source follows. [](/design/import/camera-import/) is one such source. Moving a library between devices is not an import: that is [](/design/peering/), through the backup artifact ([](/design/backup-recovery/)).
