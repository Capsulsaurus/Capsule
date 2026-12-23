---
title: SDK
description: The network path and the interface the native apps call
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:06220aff4b61117c24735ebd9153e6a1f6a4d7e13d86704e7f09a0d35de36c80
governs: none # the pages below govern the code
---

`capsule-sdk` wraps the generated REST client in Capsule’s workflows, and is the interface the native apps call. What every client can rely on is stated in [](/design/sdk/network-path/). Direct sync between a user's own devices is [](/design/peering/).

<!-- map:start -->

## Network Path

| Page                          | Owns           |
| ----------------------------- | -------------- |
| [](/design/sdk/network-path/) | SDK guarantees |

## Peering

| Page                            | Owns                        |
| ------------------------------- | --------------------------- |
| [](/design/peering/)            | LAN discovery; Peer channel |
| [](/design/peering-delegation/) | Upload delegation           |

<!-- map:end -->
