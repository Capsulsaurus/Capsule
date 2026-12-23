---
title: SDK
description: The network path and the interface the native apps call
audit:
  commit: 2345aa14a0b5798633254bd26ec0f8b5a15a20b7
  date: 2026-12-23
  digest: sha256:e8cf3de68514fc02493e9d2d08feaa605f76cdb4a07e0fd0b8541a6f31347cec
governs: none # the pages below govern the code
---

`capsule-sdk` wraps the generated REST client in Capsule’s workflows. The command line links it, and the native apps call it through generated Swift and Kotlin bindings, for the network and for the workspace that seals and verifies. The Apple app also reads its local catalog through a second set of bindings, `capsule-core-ffi`, which is no network path. What every client can rely on is stated in [](/design/sdk/network-path/). Direct sync between a user's own devices is [](/design/peering/).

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
