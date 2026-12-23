---
title: Local Gallery
description: What every native app does with no server, and what protects its photos on the device
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8d70bc944da3619dd3728d96d2eb3cbf712d26f561a5122f9d62a8d822565fa2
  basis: sha256:d6936fa6c54d773c9dd21511984703920837d4213f59b559042eb433e76d59a9
governs:
  - capsule-library/src/library/auth_gate.rs
  - capsule-library/src/library
  - capsule-library/src/lifecycle/open.rs
---

A photo library that stops working when a server does is not the user's. Every native app is a **complete local gallery first** and a synced client second. The layout is [](/design/filesystem/client/) and the app behaviour [](/design/clients/); this page owns the requirements.

## Threat

The library on the device is plaintext, protected by the operating system alone ([](/design/filesystem/client/#threat)). **A rooted or jailbroken device, an unencrypted desktop disk, or another process running as the user defeats that protection.** The gate on Hidden and Recently Deleted stops a person holding an unlocked phone. It is not a cryptographic boundary: the same files are on disk.

## Functional Requirements

:::rules[Works without a server]{complete}

FR1. Browsing, viewing locally held assets and organizing need no connectivity and have no server dependency.

FR2 (planned #1381, #1382). Never signing in is a valid mode, with import, organizing, search and export. Import and organizing work today.

FR3. Import is local ([](/design/import/pipeline/)). Streaming import is the one exception, because it releases originals on a server's custody.

FR4. An unavailable remote representation degrades along the fetch ladder ([](/design/transfer/download/#fallback-ladder)). No offline condition removes an asset, an album or an index entry.

FR5. A damaged index rebuilds from local sidecars with no network ([](/design/filesystem/maintenance/#repair)).

FR6 (planned #1446). An asset's info page is complete with only its thumbnail on the device and no network: every row comes from the sidecar and the catalog ([](/design/clients/#asset-info-page)).

FR7 (planned #1458). Going offline or onto a metered path never blocks a local action. Work the path holds waits visibly and resumes by itself, and only work the user started can raise a prompt ([](/design/networking/#admission-and-priority)).

:::

## Security Requirements

```mermaid title="Opening a gated view"
flowchart LR
    open["Open Hidden or<br/>Recently Deleted"]:::client --> grant{"Fresh grant for<br/>this view?"}:::accent
    grant -->|yes| show["Show"]:::client
    grant -->|no| auth["Biometric, else<br/>credential"]:::store
    auth -->|passes| show
    auth -->|fails| locked["Stay locked"]:::store
```

:::rules[On the device]{complete}

SR1. Recently Deleted and Hidden need fresh local authentication, biometric or else the credential, with a short grace window per view. Locking revokes every grant.

SR2. At rest, mobile relies on the app sandbox and file-based encryption, and desktop on user permissions and full-disk encryption only.

SR3. Decoded previews, caches and temporary files stay inside the app's private library root ([](/design/filesystem/client/#mobile-clients)), and an export, once built ([#1382](https://github.com/Capsulsaurus/Capsule/issues/1382)), applies the privacy strip ([](/design/metadata/#privacy-on-export)).

:::

## Non-Functional Requirements

:::rules[Offline speed]{complete}

NFR1. Gallery read paths attempt no network I/O. They live in a crate whose dependency graph has no network client, which a test asserts.

NFR2 (planned #1613). An end-to-end case runs import, browse, search, organize and export in airplane mode on a library that never enrolled.

NFR3 (planned #1613). An offline cold start takes the online code path, with no blocking connectivity probe.

NFR4 (planned #1487). Every input responds within one frame and a local edit applies within 100 ms ([](/design/clients/#responsiveness)).

:::

## Validation

- Gate: `capsule-library/src/library/auth_gate/tests.rs::grants_are_per_view_independent`, `capsule-library/src/library/auth_gate/tests.rs::gated_hidden_query_refuses_without_grant_and_serves_with_one`, `capsule-library/src/library/auth_gate/tests.rs::lock_revokes_every_grant`.
- Rebuild: `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_is_idempotent`.
- Placement and network: `capsule-library/tests/local_gallery_security.rs::every_paths_module_output_stays_under_the_library_root`, `capsule-library/tests/local_gallery_security.rs::capsule_library_has_no_network_dependency_by_construction`.
- Not tested: the offline requirements end to end.

## Gaps

Search [#1381](https://github.com/Capsulsaurus/Capsule/issues/1381), export [#1382](https://github.com/Capsulsaurus/Capsule/issues/1382), info projection [#1446](https://github.com/Capsulsaurus/Capsule/issues/1446), admission [#1458](https://github.com/Capsulsaurus/Capsule/issues/1458), responsiveness [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
