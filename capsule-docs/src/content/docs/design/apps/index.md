---
title: Clients
description: What every client does, and what each platform changes
audit:
  commit: 2345aa14a0b5798633254bd26ec0f8b5a15a20b7
  date: 2026-12-23
  digest: sha256:52ae5dc142b19c850198cd0a996b71641e5c8fcd75255ac9d7892de145bf4637
governs: none # the pages below govern the code
---

A client is where Capsule is open: it holds the keys, decrypts the photos and decides what to believe. The CLI is the reference client; the native apps' test jobs are disabled in CI. The apps share its logic through the SDK and are meant to differ only where a platform forces it. They wait for the core, except the Linux app ([](/design/clients/#the-linux-app)), and most of what the pages below ask of them is marked planned.

<!-- map:start -->

## Client Standards

| Page                                      | Owns                                        |
| ----------------------------------------- | ------------------------------------------- |
| [](/design/clients/)                      | Client validation duties; Sandboxed decoder |
| [](/design/apps/shared/ui-inventory/)     | UI elements                                 |
| [](/design/apps/shared/inspection-tools/) | Image inspection tools                      |
| [](/design/apps/shared/client-floor/)     | Client OS floors                            |
| [](/design/apps/shared/client-logs/)      | Client logs                                 |
| [](/development/visual-language/)         | Brand and docs-site presentation            |

## Platforms

| Page                                           | Owns                |
| ---------------------------------------------- | ------------------- |
| [](/design/platform-integrations/)             | OS integrations     |
| [](/design/apps/platform/background-transfer/) | Background transfer |
| [](/design/apps/platform/push-relay/)          | Push relay          |

<!-- map:end -->
