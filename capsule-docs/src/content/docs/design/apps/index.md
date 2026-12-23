---
title: Clients
description: What every client does, and what each platform changes
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:76ebc175e327f6aa4c082a7351607440bdda8da67f6250431a26a9dcc267ede9
governs: none # the pages below govern the code
---

A client is where Capsule is open: it holds the keys, decrypts the photos and decides what to believe. The CLI is the reference client; the native apps' test jobs are disabled in CI. The apps share its logic through the SDK and are meant to differ only where a platform forces it. They wait for the core, and most of what the pages below ask of them is marked planned.

<!-- map:start -->

## Client Standards

| Page                                      | Owns                                        |
| ----------------------------------------- | ------------------------------------------- |
| [](/design/clients/)                      | Client validation duties; Sandboxed decoder |
| [](/design/apps/shared/ui-inventory/)     | UI elements                                 |
| [](/design/apps/shared/inspection-tools/) | Image inspection tools                      |
| [](/design/apps/shared/client-floor/)     | Client OS floors                            |
| [](/development/visual-language/)         | Brand and docs-site presentation            |

## Platforms

| Page                                           | Owns                |
| ---------------------------------------------- | ------------------- |
| [](/design/platform-integrations/)             | OS integrations     |
| [](/design/apps/platform/background-transfer/) | Background transfer |
| [](/design/apps/platform/push-relay/)          | Push relay          |

<!-- map:end -->
