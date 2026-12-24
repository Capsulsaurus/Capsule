---
title: Platform Integrations
description: Where decrypted content stops and the operating system begins, why system backup is a leak today, and which integrations each app offers
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:0d8916548ae0bff99a00cbe6908fbabddbf1f8e04147607dff8d2ad79ff07dd7
  basis: sha256:120920ff9aa0d581df37f29519ff71cc4075d5ed02c42adc2db26d2c68beab58
governs:
  - capsule-android/src/main/AndroidManifest.xml
  - capsule-android/src/main/kotlin/com/justin13888/capsule/workspace/WorkspaceGraph.kt
  - capsule-swift/Project.swift
  - capsule-swift/Modules/CapsuleNavigation
  - capsule-swift/Modules/ManagedStore/Sources/ManagedLibraryLayout.swift
  - capsule-swift/Modules/AssetKit
---

The library is end-to-end encrypted between devices, and on a device it is open to be used. Everything the operating system offers there, from search and widgets to assistants and backup, asks for a copy of that open content. This page says what may cross, and starts with what can cross today by mistake.

**System backup is not excluded on Apple platforms** ([#1380](https://github.com/Capsulsaurus/Capsule/issues/1380)). Nothing marks the library root as excluded, and it lies in Application Support, which an iCloud device backup includes. Plaintext originals and the index would reach Apple's servers.
On Android nothing the app stores is backed up or carried to a new device: the manifest excludes every place a file can be, and the library and its sealed unlock secret are also in the app's no-backup directory, which the platform leaves out by itself.

## Threat

Once a system service holds content, Capsule's encryption no longer protects it: not from the platform's cloud, not from another app with access, not from whoever unlocks the phone. A backup is the worst case, because it copies everything and nobody sees it happen. An integration can also leak slowly, by answering queries. An entity list offered to an assistant tells it what albums are called.

## The Plaintext Boundary

```mermaid title="What crosses to the operating system"
flowchart LR
    subgraph app["Capsule's own processes"]
        lib["Library and keys"]:::client
        strip["Privacy strip, logged"]:::accent
    end
    other["Another app"]:::external -->|files in| lib
    lib --> strip
    strip -->|user exports, or opted in| os["OS services"]:::external
    lib -.->|never| backup["System backup"]:::danger
```

:::rules[The boundary]{complete}

B1. Pixels, captions, place names, album titles, people and labels are decrypted only inside Capsule's own processes. Every service of the operating system is outside: search index, widget renderer, assistant, media provider, launcher.

B2 (planned #1810). Crossing is an export. It happens when the user asks (a share sheet, an action that returns files) or has opted in, applies the privacy strip ([](/design/metadata/#privacy-on-export)) and is logged. The Apple share sheet exists, and it re-encodes the image itself without the core's strip.

B3 (planned #1617). An integration that hands over library content, entity names included, sits behind a setting per library that is off by default. Turning it off deletes what was handed over before the setting reports off, and every entity query then returns nothing.

B4 (planned #1617). Receiving files from another app needs no opt-in, as long as they land in the default album and no album name is shown.

B5 (planned #1380). On Apple platforms the library root is excluded from device backup.

B6. On Android the manifest declares both rule files, `fullBackupContent` for API 26 to 30 and `dataExtractionRules` for 31 and later, the latter for cloud backup, device transfer and the transfer to an iPhone alike, each excluding every domain. `allowBackup="false"` alone is not enough: from API 31 it does not stop a transfer between devices.

B7. Recovery is Capsule's own ([](/design/backup-recovery/)) and never relies on a system backup.

:::

## Design

An integration is a thin adapter. It resolves to a screen the app already has, or to a call the app already makes, so it has no logic of its own to get wrong and is tested through the same ports. Today the Apple app registers the `capsule://` scheme and shares through the system sheet, and the Android app declares one launcher activity and its alert receivers. Everything else below is unbuilt and belongs to the apps, which wait for the core.

:::rules[Adapters]{complete}

G1. An integration adds no logic. It resolves to an existing route or an existing core call.

G2 (planned #1554). A core call behind an integration is reachable as a `--json` subcommand first.

:::

### Layout

The two phones share a skeleton ([](/design/clients/#what-clients-share)). The platform's own photo app is the convention a user already knows, so a departure from it needs a reason that is one of Capsule's capabilities: provenance, sharing state, federation, culling, custody or offline state.

:::rules[Layout]{complete planned="#1391, #1341"}

L1. A phone has three tabs, Library, Collections and Search. Settings is reached from an account button, and on iPad and Mac is a sidebar row and the settings scene.

L2. A departure from the platform's layout names the capability that needs it. Normal custody state stays invisible, and a tile carries a badge only for an exception.

:::

### Actions and Shortcuts

Shortcuts, App Intents and Android's launcher shortcuts let a user automate the library. An action that returns an asset is an export to whatever runs next.

:::rules[Actions]{open="the list of actions is fixed with the apps"}

I1 (planned #1617). An action that lists or returns an entity needs the opt-in of :rule[B3]. One that only opens the app, or only receives files into the default album, does not.

I2 (planned #1617). An asset entity carries its id, capture date, media type and album id. Its title is the date and never the caption, and its file is produced only when a later action asks for it.

I3 (planned #1617). Shortcuts offered without an opt-in are static and carry no content. A platform may train on their phrases.

I4 (planned #1617). No action removes an asset from its album. An album is the cryptographic sharing boundary and an asset is in exactly one, so removing it would move it into another boundary unseen. Adding a photo to another album and moving it there are each an explicit, signed action ([](/design/organization/#albums)).

I5 (planned #1617). Deleting through an action asks for confirmation and moves to Recently Deleted.

:::

### System Search

:::rules[Spotlight and its counterparts]{complete planned="#1617"}

S1. Indexing is off by default, opted into per field, and after v1. A thumbnail is never indexed.

S2. The index is a named one with a data-protection class, never the platform's default index, which is unprotected.

:::

### Widgets

A widget's rendered view is archived and drawn by the system, on the lock screen too.

:::rules[Widgets]{complete planned="#1617"}

W1. The v1 widget shows counts (sealed, pending, in custody) and the last sync time. It shows no pixels, names or places.

W2. A photo widget comes later, is opted into, and is redacted while the device is locked. It needs album keys in a second process, so [](/design/cryptography/keys/) decides that before it ships.

:::

### Receiving Files

:::rules[Share targets]{complete planned="#1617"}

X1. The extension or activity copies what it is given into a private staging inbox, by streaming and without decoding, and ends. It holds no key and opens no library.

X2. The app imports the inbox through the ordinary pipeline ([](/design/import/pipeline/)). Delivering a batch twice imports nothing new.

X3. Opening a file from another app shows it without adding it to the library.

:::

### Backup on Capture

The system's photo library is a source and never the store.

:::rules[Capture]{complete planned="#1298"}

C1. In v1 capture catches up in the foreground: on each foreground the app imports what the system's change history lists since its last position. Scheduled and background capture come later ([](/design/transfer/auto-sync/#background-execution)).

C2. Capture needs full access to the photo library and says so. Limited access cannot see new photos, and an asset the app cannot see is never treated as deleted. Importing by hand uses the system picker and needs no permission.

C3. The user includes or excludes device albums, and an exclusion wins.

C4. A hash cache keyed by the platform's identifier spares a reinstall from reading everything again. An entry is written only after the import that hashed it commits.

C5. Sealing is scheduled to end before a background window does. For a large backlog the app offers a foreground mode that keeps the device awake.

C6. Moving the device's own copy to the system trash when an asset is trashed elsewhere is opted into, and a restore puts it back.

C7. When scheduled work has not run, the app says so and links the device's setting. It asks for no battery exemption it does not need.

:::

### Serving Other Apps

:::rules[Capsule as a source]{complete planned="#1617"}

M1. Offering Capsule as a picker for other apps is an export per pick, streamed through a pipe and never through a plaintext temporary file.

M2. Capsule is not an Android cloud media provider. The system would hold the library's metadata permanently and receive plaintext descriptors, outside any moment at which the user exports. Eligibility is also the device maker's to give.

:::

## Validation

- Routing: `capsule-swift/App/Tests/RouteDestinationTests.swift` (every reachable route presents a screen) and `capsule-swift/Modules/CapsuleNavigation/Tests/DeepLinkTests.swift`.
- Section table: `capsule-swift/Modules/CapsuleNavigation/Tests/SidebarCatalogTests.swift`.
- The Apple tests run by hand: the app jobs are disabled in CI.
- Android backup rules: `BackupRulesTest` reads the manifest, both rule files and the library's directory from the sources. That the platform obeys them is its documented behaviour and was not tried on a device.
- Not tested: exclusion from system backup on Apple platforms, and everything unbuilt above.

## Gaps

Apple backup exclusion [#1380](https://github.com/Capsulsaurus/Capsule/issues/1380), export and its strip [#1810](https://github.com/Capsulsaurus/Capsule/issues/1810), Apple app on real data [#1391](https://github.com/Capsulsaurus/Capsule/issues/1391), Android layout [#1330](https://github.com/Capsulsaurus/Capsule/issues/1330) and [#1341](https://github.com/Capsulsaurus/Capsule/issues/1341), capture [#1298](https://github.com/Capsulsaurus/Capsule/issues/1298).
