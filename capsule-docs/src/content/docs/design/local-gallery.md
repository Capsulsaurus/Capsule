---
title: Local Gallery
description: What every native app does with no server, and what protects its photos on the device
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8d70bc944da3619dd3728d96d2eb3cbf712d26f561a5122f9d62a8d822565fa2
  basis: sha256:f754d08aaca5ec245dd4e02b919b1ba91eedac15e4a4aa0658b092d9bd4ac121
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

FR2. Never signing in is a valid mode, with import, organizing, search and export. Search and export work in the CLI only.

FR3. Import is local ([](/design/import/pipeline/)). Streaming import is the one exception, because it releases originals on a server's custody.

FR4. An unavailable remote representation degrades along the fetch ladder ([](/design/transfer/download/#fallback-ladder)). No offline condition removes an asset, an album or an index entry.

FR5. A damaged index rebuilds from local sidecars with no network ([](/design/filesystem/maintenance/#repair)).

FR6. An asset's info page is complete with only its thumbnail on the device and no network: every row comes from the sidecar and the catalog ([](/design/clients/#asset-info-page)).

FR7. Going offline or onto a metered path never blocks a local action. Work the path holds waits visibly and resumes by itself, and only work the user started can raise a prompt ([](/design/networking/#admission-and-priority)).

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

SR3. Decoded previews, caches and temporary files stay inside the app's private library root ([](/design/filesystem/client/#mobile-clients)), and an export applies the privacy strip ([](/design/metadata/#privacy-on-export)).

SR4. The key of a remembered library (:rule[design/cryptography/keys#M1]) is no such authentication. There a command that would show Hidden or Recently Deleted, mark hidden photos as shown again, write them out, or share them asks for the passphrase, and refuses with the reason where nobody can be asked. A backup has them too, in a file that only the recovery secret opens, and asks for that secret instead. Every other command runs without a question and shows none of these photos. A list of albums or stacks leaves their ids out there and says how many, and so does the browser of the text interface. Its forms for a restore and for a link to a hidden photo refuse until the passphrase is typed. Others may still print an id, the time it was taken or the name of its imported file, as a dry run and the record of an import do. The id of a hidden photo opens nothing without the passphrase. Taking a photo out of the trash by its id shows nothing, so it does not ask. One that was hidden comes back hidden. One that was not can then be seen without the passphrase, by anyone at the unlocked computer, since some commands print its id: that gap is accepted, so that taking a photo back stays easy. The system's own check may take the place of the passphrase ([#2118](https://github.com/Capsulsaurus/Capsule/issues/2118)).

SR5 (planned #2121). The Linux app shows neither view, and gets none without this check.

:::

## Non-Functional Requirements

:::rules[Offline speed]{complete}

NFR1. Gallery read paths attempt no network I/O. They live in a crate whose dependency graph has no network client, which a test asserts.

NFR2. An end-to-end case runs import, browse, search, organize and export in airplane mode on a library that never enrolled.

NFR3. An offline cold start takes the online code path, with no blocking connectivity probe.

NFR4 (planned #1487). Every input responds within one frame and a local edit applies within 100 ms ([](/design/clients/#responsiveness)).

:::

## Validation

- Gate: `capsule-library/src/library/auth_gate/tests.rs::grants_are_per_view_independent`, `capsule-library/src/library/auth_gate/tests.rs::gated_hidden_query_refuses_without_grant_and_serves_with_one`, `capsule-library/src/library/auth_gate/tests.rs::lock_revokes_every_grant`.
- Remembered library, :rule[SR4]: `capsule-cli/src/unlock/tests.rs::the_gate_asks_for_the_passphrase_once_and_takes_no_other`, `capsule-cli/src/tui/library/catalogue/tests.rs::hidden_and_trashed_ids_can_be_left_out_of_albums_and_stacks`, `capsule-cli/src/tui/ports/tests.rs::a_remembered_library_opens_in_the_browser_without_the_gated_photos`, `capsule-cli/src/tui/ports/tests.rs::a_remembered_library_gives_out_no_hidden_photo_without_its_passphrase`, `capsule-library/src/lifecycle/organize/tests.rs::a_hidden_photo_comes_back_from_the_trash_hidden`, `capsule-library/src/lifecycle/sharing/tests.rs::a_link_tells_beforehand_that_it_gives_out_a_hidden_photo`.
- Rebuild: `capsule-library/src/library/rebuild/tests.rs::signed_rebuild_is_idempotent`.
- Placement and network: `capsule-library/tests/local_gallery_security.rs::every_paths_module_output_stays_under_the_library_root`, `capsule-library/tests/local_gallery_security.rs::capsule_library_has_no_network_dependency_by_construction`.
- Airplane mode, import to export, on a library that never enrolled: `capsule-cli/tests/places_offline.rs::a_library_that_never_enrolled_is_whole_in_airplane_mode`. A cold start with a session: `capsule-cli/tests/places_offline.rs::a_signed_in_cold_start_opens_no_connection`. Both run the command line under a kernel filter that kills it when it asks for an internet socket, on Linux only. No app has such a test.

## Gaps

Export in the apps [#1810](https://github.com/Capsulsaurus/Capsule/issues/1810), responsiveness [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
