---
title: UI Inventory
description: Every UI element a complete Capsule client has, what backs it, which platforms carry it and how a client claims parity
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:cb7ee68695377afb0f85b82a7ed281e7c6d7123a4a386d0f209f516e62423b0b
governs:
  - capsule-docs/src/lib/ui-inventory.mjs
  - capsule-docs/src/lib/ui-inventory-table.mjs
  - capsule-cli/cli-surface.json
  - capsule-sdk/bindings-surface.json
---

A client that silently lacks a function looks complete. One that draws it over mock data looks finished. This inventory is the list of functions a complete client offers, so that parity is counted and not felt. It fixes what exists, not how it looks, and the apps it describes wait for the core.

## Risk

A key ceremony, a custody receipt or a quarantine that exists in the core and on no screen protects nobody. The inventory makes such a gap a row.

## Design

The data is `capsule-docs/src/lib/ui-inventory.mjs`, and the tables below are generated from it.

| Field       | Meaning                                                                                                                                                    |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `backedBy`  | The Rust path that owns the logic, or `planned`. A path shows that the module exists, not that the row is complete                                         |
| `platforms` | The target per platform: full, subset or none. Never a claim that it ships                                                                                 |
| `milestone` | The first release that must carry it: `mvp` (CLI and core), `macos`, `v1` (iOS, then Android) or `later`. The order is [](/design/clients/#platform-tiers) |
| `status`    | `built`: a client performs it end to end with no mock behind it. `partial`: some of it runs. `planned`: no more than supporting code                       |

:::rules[Rows]{complete}

R1. An id is stable and never reused. Accessibility ids and parity reports use it.

R2. A function that is removed loses its row. A row is not kept for history.

R3. A change that adds a function a user can reach adds a row or names the one it serves, in the same pull request. It is reached from the CLI first, except the Linux app's cull screen (:rule[design/clients#G2]).

:::

:::rules[Claiming parity]{complete planned="#1617"}

P1. A client claims parity for a milestone, with a report naming every row due and the test that drives it. A row over mock data is absent from the report, and a row whose logic is written again outside Rust fails.

P2. A `full` row passes [](/design/clients/#platform-parity), and a `subset` row names what it carries. Lowering a row needs the platform's reason in the pull request.

P3. The CLI carries a row as a `--json` subcommand where it is a function. There, `subset` means data without drawing.

P4. The web never carries library writes, device keys or an offline mode ([](/design/clients/#web-client)). tvOS never carries import, editing, deletion or keys, and views and shares only. It has no target in the tree.

:::

## Elements

**Platforms** lists CLI, macOS, iOS, Android, web and tvOS in that order: `F` full, `S` subset, `-` none. The Linux app has no column: so far it serves `library-picker`, `timeline-grid`, `asset-page`, `asset-pager`, `zoom-pan`, `album-detail`, `search-field` and `search-results`, it shows a short form of `info-panel`, and it opens a video in the system's player in place of `video-player`. For `cull-pass`, the CLI's `F` is the `capsule cull` command and not a screen. A status comes from reading the code, not from running it.

<!-- inventory:start -->

192 rows: 35 built, 99 partial, 58 planned.

### Library and timeline

| Element                      | Id                     | Kind   | Backed by                        | Purpose                                               | Platforms | Milestone | Status  |
| ---------------------------- | ---------------------- | ------ | -------------------------------- | ----------------------------------------------------- | --------- | --------- | ------- |
| Timeline grid                | `timeline-grid`        | panel  | `capsule-core-ffi::catalog`      | Browse dated sections by effective capture time       | `FFFFSS`  | mvp       | built   |
| Timeline scrubber            | `timeline-scrubber`    | widget | planned                          | Jump to a date without loading the rows between       | `-FFF-S`  | macos     | planned |
| Years, months and all switch | `timeline-focus`       | widget | `capsule-core-ffi::catalog`      | Change timeline granularity                           | `-FFF--`  | macos     | built   |
| Grid density zoom            | `grid-density`         | widget | `capsule-core-ffi::catalog`      | Change tile size and keep the anchor asset in view    | `-FFF--`  | macos     | built   |
| Placeholder tile             | `lqip-tile`            | widget | `capsule-core::lqip`             | Show LQIP or dominant colour before a thumbnail       | `-FFFSS`  | macos     | partial |
| Tile exception badge         | `tile-exception-badge` | widget | `capsule-sdk::sync`              | Mark quarantined, unreadable or device-only assets    | `SFFF--`  | macos     | partial |
| Tile media badge             | `tile-media-badge`     | widget | `capsule-core-ffi::catalog`      | Mark video, Live Photo, RAW and stack                 | `SFFFSS`  | mvp       | partial |
| Sort and filter menu         | `sort-filter-menu`     | widget | `capsule-core-ffi::catalog`      | Order and narrow the timeline, by availability too    | `SFFF--`  | macos     | partial |
| Multi-selection              | `selection-mode`       | flow   | `capsule-core-ffi::catalog`      | Select by pointer, drag, range or keyboard, then act  | `SFFFS-`  | macos     | partial |
| Library chooser              | `library-picker`       | page   | `capsule-library::library::open` | Open or create a library and show its facts           | `FF----`  | mvp       | built   |
| Media-type views             | `media-type-views`     | page   | planned                          | List videos, screenshots, RAW, Live Photos and bursts | `SFFF-S`  | v1        | planned |
| Multiple windows             | `multi-window`         | widget | planned                          | Open the library or an asset in its own window        | `-FSS--`  | macos     | planned |

### Viewer

| Element                 | Id                  | Kind   | Backed by                              | Purpose                                                             | Platforms | Milestone | Status  |
| ----------------------- | ------------------- | ------ | -------------------------------------- | ------------------------------------------------------------------- | --------- | --------- | ------- |
| Single-asset viewer     | `asset-page`        | page   | `capsule-sdk::fetch::ladder`           | Show the best held rung, name it and its download, upgrade in place | `SFFFSS`  | mvp       | partial |
| Next and previous       | `asset-pager`       | widget | `capsule-core-ffi::catalog`            | Move through the source list, with or without chrome                | `FFFFSS`  | mvp       | partial |
| Zoom and pan            | `zoom-pan`          | widget | `capsule-sdk::fetch::ladder`           | Magnify about a point; fit, fill and 1:1                            | `-FFFS-`  | macos     | partial |
| Video player            | `video-player`      | panel  | planned                                | Play, pause, mute and loop                                          | `-FFFSS`  | macos     | partial |
| Video scrubber          | `video-scrubber`    | widget | planned                                | Seek by rendition segment and step frames                           | `-FFFSS`  | v1        | planned |
| Live Photo playback     | `live-photo`        | widget | `capsule-core::domain::stack_type`     | Play the paired motion clip                                         | `-FFFSS`  | macos     | partial |
| HDR and SDR switch      | `hdr-toggle`        | button | planned                                | Compare the HDR rendering with the base                             | `-FFF--`  | later     | planned |
| Slideshow               | `slideshow`         | flow   | planned                                | Advance through a list on a timer                                   | `-FFF-F`  | later     | planned |
| External display output | `cast`              | flow   | planned                                | Send the shown rung to another screen as an explicit export         | `--FF--`  | later     | planned |
| Unreadable asset state  | `undecodable-state` | panel  | `capsule-core::media`                  | Say why an asset or version cannot be shown fully, keep it          | `FFFFSS`  | mvp       | partial |
| Stack browser           | `stack-browser`     | panel  | `capsule-library::lifecycle::organize` | List stacks, step through one and choose its primary                | `SFFF--`  | macos     | partial |

### Inspection

| Element                  | Id                 | Kind   | Backed by | Purpose                                                      | Platforms | Milestone | Status  |
| ------------------------ | ------------------ | ------ | --------- | ------------------------------------------------------------ | --------- | --------- | ------- |
| RGB and luma histogram   | `histogram`        | widget | planned   | Show tonal distribution                                      | `SFFFS-`  | macos     | planned |
| Clipping overlay         | `clipping`         | widget | planned   | Mark crushed and blown samples                               | `-FFFS-`  | macos     | planned |
| Zebra stripes            | `zebra`            | widget | planned   | Stripe the regions brighter than a chosen level              | `-FFFS-`  | macos     | planned |
| Focus peaking and map    | `focus-map`        | widget | planned   | Show local sharpness                                         | `-FFF--`  | macos     | planned |
| Loupe                    | `loupe`            | widget | planned   | Magnify at 1:1 or more and read the sample under the pointer | `-FFFS-`  | macos     | planned |
| AF point overlay         | `af-points`        | widget | planned   | Show recorded focus areas                                    | `SFFF--`  | macos     | planned |
| False-colour exposure    | `false-colour`     | widget | planned   | Band luminance by level                                      | `-FFF--`  | macos     | planned |
| Waveform and vectorscope | `waveform`         | panel  | planned   | Show luma by column and chroma by angle                      | `-FSS--`  | later     | planned |
| Gamut warning            | `gamut-warning`    | widget | planned   | Mark colours outside the target gamut                        | `-FFF--`  | macos     | planned |
| Channel view             | `channel-view`     | widget | planned   | Show one channel as grey                                     | `-FFF--`  | macos     | planned |
| Synced compare           | `compare`          | panel  | planned   | Zoom and pan two to four assets together                     | `-FFF--`  | macos     | planned |
| Metadata overlay         | `metadata-overlay` | widget | planned   | Draw chosen info rows over the image                         | `SFFFS-`  | macos     | planned |

### Info and metadata

| Element              | Id                  | Kind   | Backed by                              | Purpose                                                     | Platforms | Milestone | Status  |
| -------------------- | ------------------- | ------ | -------------------------------------- | ----------------------------------------------------------- | --------- | --------- | ------- |
| Asset info page      | `info-panel`        | panel  | planned                                | Render the one core projection, file facts and map included | `FFFFSS`  | mvp       | partial |
| Caption editor       | `caption-edit`      | widget | `capsule-library::lifecycle::metadata` | Write the caption                                           | `FFFF--`  | macos     | partial |
| Capture-time editor  | `capture-time-edit` | flow   | `capsule-library::lifecycle::metadata` | Correct time and zone, or review re-read times              | `FFFF--`  | mvp       | built   |
| Location editor      | `location-edit`     | flow   | `capsule-library::lifecycle::metadata` | Correct or clear a fix                                      | `FFFF--`  | mvp       | built   |
| Label editor         | `label-edit`        | panel  | `capsule-sdk::ffi::workspace`          | Add and remove labels                                       | `FFFF--`  | mvp       | built   |
| Region editor        | `region-edit`       | panel  | `capsule-sdk::ffi::workspace`          | Draw and label circles and rectangles                       | `FFFF--`  | mvp       | built   |
| Concurrent-edit view | `conflict-view`     | panel  | `capsule-core::metadata::crdt`         | Show superseded values and restore one                      | `FFFF--`  | v1        | planned |

### Editing

| Element                | Id                  | Kind   | Backed by | Purpose                                                  | Platforms | Milestone | Status  |
| ---------------------- | ------------------- | ------ | --------- | -------------------------------------------------------- | --------- | --------- | ------- |
| Crop                   | `edit-crop`         | flow   | planned   | Write a crop; show the original when a recipe is unknown | `SFFF--`  | v1        | planned |
| Rotate and mirror      | `edit-rotate`       | button | planned   | Write orientation or clear the recipe                    | `FFFF--`  | v1        | planned |
| Before and after       | `edit-before-after` | button | planned   | Hold to show the unedited original                       | `-FFF--`  | v1        | planned |
| Open in another editor | `edit-external`     | flow   | planned   | Export, then import the result as a new asset            | `SFSS--`  | later     | planned |

### Albums

| Element                 | Id                   | Kind  | Backed by                             | Purpose                                              | Platforms | Milestone | Status  |
| ----------------------- | -------------------- | ----- | ------------------------------------- | ---------------------------------------------------- | --------- | --------- | ------- |
| Albums hub              | `album-list`         | page  | `capsule-sdk::ffi::workspace`         | List albums by recency with covers                   | `FFFFSS`  | mvp       | partial |
| Album page              | `album-detail`       | page  | `capsule-core-ffi::catalog`           | Show one album                                       | `FFFFSS`  | mvp       | partial |
| Create and rename album | `album-create`       | flow  | `capsule-sdk::ffi::workspace`         | Create or rename a container album                   | `FFFF--`  | macos     | partial |
| Albums of a photo       | `asset-albums`       | panel | `capsule-library::lifecycle::entries` | Show every album a photo is in; put it in another    | `FFFF--`  | v1        | partial |
| Move to album           | `album-move`         | flow  | `capsule-library::lifecycle::entries` | Move a photo between albums with a signed departure  | `FFFF--`  | v1        | partial |
| Album members           | `album-members`      | page  | `capsule-library::lifecycle::album`   | List members and roles; leave                        | `FFFF--`  | v1        | partial |
| Album policy            | `album-policy`       | page  | planned                               | Show retention, roles, protocol pin; rotate keys     | `FFFF--`  | v1        | partial |
| Smart-album builder     | `smart-album-editor` | flow  | `capsule-core::sidecar::smart_album`  | Compose a predicate and show its assets              | `SFFF--`  | v1        | partial |
| Album comments          | `album-comments`     | panel | planned                               | Read and write comments; list other members' changes | `SFFF--`  | later     | planned |

### Organization

| Element                      | Id                | Kind   | Backed by                                | Purpose                                                     | Platforms | Milestone | Status  |
| ---------------------------- | ----------------- | ------ | ---------------------------------------- | ----------------------------------------------------------- | --------- | --------- | ------- |
| Favourite and rating         | `favourite`       | widget | planned                                  | Set 0 to 5 stars and list the top rated                     | `FFFF--`  | macos     | partial |
| Hide and hidden view         | `hidden-view`     | page   | `capsule-library::library::auth_gate`    | Hide, unhide and show hidden assets behind fresh local auth | `SFFF--`  | macos     | partial |
| Recently deleted and restore | `trash-view`      | page   | `capsule-sdk::ffi::workspace`            | Show trash and its deadlines behind local auth; restore     | `FFFF--`  | mvp       | partial |
| Move to trash                | `trash-move`      | button | `capsule-sdk::ffi::workspace`            | Sign a delete carrying its retention window                 | `FFFF--`  | mvp       | built   |
| Delete permanently           | `trash-purge`     | flow   | `capsule-sdk::ffi::workspace`            | Confirm, purge and deliver                                  | `SFFF--`  | macos     | built   |
| Stack and unstack            | `stack-create`    | flow   | `capsule-library::lifecycle::organize`   | Group assets by hand                                        | `FFFF--`  | macos     | partial |
| Labels index                 | `labels-index`    | page   | planned                                  | List labels with counts; rename and merge                   | `FFFF--`  | macos     | planned |
| Bulk metadata editor         | `bulk-metadata`   | flow   | planned                                  | Preview, then shift, copy or edit fields on many assets     | `FFFF--`  | v1        | planned |
| Culling pass                 | `cull-pass`       | page   | `capsule-sdk::ffi::culling`              | Flag and filter assets and stacks from the keyboard         | `FFFF--`  | mvp       | built   |
| Reject sweep                 | `cull-sweep`      | flow   | `capsule-sdk::ffi::culling`              | Preview and trash every reject                              | `FFFF--`  | mvp       | built   |
| Duplicate review             | `duplicates`      | page   | planned                                  | Review near-duplicates and choose what stays                | `SFFF--`  | v1        | planned |
| Copies of one file           | `file-duplicates` | page   | `capsule-library::lifecycle::duplicates` | Keep one copy of a photo, in every album it was in          | `FFFF--`  | v1        | partial |
| Undo and redo                | `undo`            | button | planned                                  | Reverse the last local edit as a new signed edit            | `SFFF--`  | macos     | planned |
| Keyboard shortcut list       | `keyboard-map`    | panel  | `capsule-cli::tui::keymap`               | Show every binding on this screen                           | `FFFF--`  | mvp       | built   |

### Search

| Element                 | Id                | Kind   | Backed by                           | Purpose                                                   | Platforms | Milestone | Status  |
| ----------------------- | ----------------- | ------ | ----------------------------------- | --------------------------------------------------------- | --------- | --------- | ------- |
| Search field            | `search-field`    | widget | planned                             | Enter the grammar as text or chips, with suggestions      | `FFFF--`  | macos     | partial |
| Results page            | `search-results`  | page   | planned                             | Show hits, match class and any limit that cut them        | `FFFF--`  | macos     | partial |
| Recent searches         | `search-recent`   | panel  | planned                             | Re-run or clear local history                             | `SFFF--`  | macos     | planned |
| Explain query           | `search-explain`  | panel  | planned                             | Show canonical text, AST and predicate                    | `FSSS--`  | macos     | planned |
| Save as smart album     | `search-save`     | button | planned                             | Copy the lowered predicate                                | `FFFF--`  | v1        | planned |
| Semantic ranking switch | `search-semantic` | widget | `capsule-core::ml::semantic_search` | Rank by text or one asset's embedding and mark those hits | `FFFF--`  | later     | partial |
| Recognised-text search  | `search-text`     | panel  | planned                             | Match and highlight text in an image                      | `SFFF--`  | later     | planned |

### People, places and memories

| Element                   | Id              | Kind | Backed by | Purpose                                                                 | Platforms | Milestone | Status  |
| ------------------------- | --------------- | ---- | --------- | ----------------------------------------------------------------------- | --------- | --------- | ------- |
| People                    | `people-grid`   | page | planned   | List people and one person's assets                                     | `SFFF-S`  | later     | partial |
| Correct people            | `person-edit`   | flow | planned   | Name, merge, split or share a person                                    | `FFFF--`  | later     | planned |
| Face review queue         | `person-review` | page | planned   | Confirm or reject uncertain faces                                       | `SFFF--`  | later     | planned |
| Places map and place page | `places-map`    | page | planned   | Draw core clusters and place assets; mark approximate, allow no basemap | `-FFF--`  | v1        | partial |
| Memories                  | `memories`      | page | planned   | Show memories and trips; take feedback                                  | `SFFF-S`  | later     | partial |

### Import and capture

| Element                    | Id                | Kind   | Backed by                            | Purpose                                                  | Platforms | Milestone | Status  |
| -------------------------- | ----------------- | ------ | ------------------------------------ | -------------------------------------------------------- | --------- | --------- | ------- |
| Source chooser             | `import-source`   | page   | `capsule-library::import::scanner`   | Pick folder, camera, archive or system photos            | `FFFF--`  | mvp       | partial |
| Scan progress              | `import-scan`     | page   | `capsule-library::import::scanner`   | Show found, duplicate and unreadable files               | `FFFF--`  | mvp       | partial |
| Plan review                | `import-plan`     | page   | `capsule-library::import::planner`   | Confirm albums, duplicates, space and policy             | `FFFF--`  | mvp       | partial |
| Import progress            | `import-run`      | page   | `capsule-library::import::executor`  | Show each asset, allow cancel and end in a report        | `FFFF--`  | mvp       | built   |
| Move source after custody  | `import-move`     | widget | `capsule-library::import::streaming` | Release a source only past the gate                      | `FFSS--`  | mvp       | built   |
| Streaming import offer     | `import-stream`   | panel  | `capsule-library::import::streaming` | Import more than local space holds                       | `FFFF--`  | macos     | partial |
| Archive migration          | `import-takeout`  | flow   | `capsule-library::import::importers` | Import a Takeout archive and its metadata                | `FF----`  | mvp       | built   |
| Import history             | `import-history`  | page   | `capsule-library::import`            | List runs, their assets and reports                      | `SFFF--`  | macos     | partial |
| Camera discovery           | `camera-discover` | page   | `capsule-cli::camera_discovery`      | Find PTP/IP cameras and manage the pairing identity      | `FFSS--`  | mvp       | built   |
| Tethered import            | `camera-import`   | flow   | `capsule-cli::camera_import`         | Receive, verify and import a card                        | `FFSS--`  | mvp       | built   |
| System photo picker import | `system-picker`   | flow   | `capsule-sdk::ffi::workspace`        | Receive selected files without library permission        | `-FFF--`  | macos     | partial |
| Drag and drop import       | `drag-drop`       | flow   | planned                              | Import dropped files through the plan                    | `-FSS--`  | macos     | planned |
| Back up new captures       | `capture-backup`  | flow   | planned                              | Import new OS photos from chosen albums; drain a backlog | `--FF--`  | v1        | planned |
| Receive shared files       | `share-in`        | flow   | planned                              | Stage files from another app                             | `-SFF--`  | v1        | planned |
| Source-to-album mapping    | `scope-map`       | page   | `capsule-core::import::scope`        | Edit which source lands in which album                   | `SFFF--`  | macos     | partial |

### Transfer and custody

| Element                  | Id                  | Kind   | Backed by                                  | Purpose                                                                | Platforms | Milestone | Status  |
| ------------------------ | ------------------- | ------ | ------------------------------------------ | ---------------------------------------------------------------------- | --------- | --------- | ------- |
| Transfer board           | `transfer-board`    | page   | `capsule-sdk::events`                      | List transfers; pause, resume and prioritise                           | `FFFF--`  | mvp       | partial |
| Live range view          | `range-map`         | widget | `capsule-sdk::events`                      | Draw sent, acknowledged, retried and verified ranges with retry causes | `FFFFS-`  | mvp       | built   |
| Resume state             | `resume-state`      | widget | `capsule-sdk::events`                      | Name the server offset and the bytes not resent                        | `FFFFS-`  | mvp       | partial |
| Throughput and time left | `throughput`        | widget | `capsule-sdk::events`                      | Show measured rate and ranged time and byte estimates                  | `FFFFS-`  | macos     | partial |
| Connection class         | `connection-class`  | widget | `capsule-sdk::net::path`                   | Show class, cost, power, heat and why work waits                       | `FFFF--`  | mvp       | partial |
| Metered prompt           | `metered-prompt`    | flow   | planned                                    | Ask once with item count and bytes                                     | `FFFF--`  | macos     | planned |
| Network policy           | `network-policy`    | page   | planned                                    | Edit allow, ask and deny by class                                      | `FFFF--`  | macos     | planned |
| Force sync               | `force-sync`        | button | `capsule-sdk::staged`                      | Consent to bulk work on this path                                      | `FFFF--`  | macos     | partial |
| Staged-tier progress     | `tier-progress`     | widget | `capsule-sdk::staged`                      | Show index, preview and original tiers apart                           | `FFFF--`  | mvp       | partial |
| Transport detail         | `transport-detail`  | panel  | `capsule-sdk::net::h3`                     | Show HTTP version, fallback, windows, stalls and the reduced plan      | `FFFF--`  | v1        | planned |
| Offline queue            | `offline-queue`     | page   | `capsule-sdk::upload::queue`               | List sealed work waiting for a path                                    | `FFFF--`  | macos     | partial |
| Push to server           | `push-flow`         | flow   | `capsule-sdk::push`                        | Upload and verify custody for a selection                              | `FFFF--`  | mvp       | built   |
| Sync status              | `sync-status`       | page   | `capsule-sdk::sync`                        | Show cursor and backlog; choose what this device keeps                 | `FFFFS-`  | mvp       | partial |
| Custody receipt          | `custody-receipt`   | page   | `capsule-library::library::receipts`       | Show signed custody, or the receipt no longer honoured                 | `FFFF--`  | macos     | partial |
| Custody summary          | `custody-summary`   | widget | `capsule-library::library::receipts`       | Count sealed, pending and in-custody assets                            | `FFFF--`  | mvp       | partial |
| Verify storage           | `verify-storage`    | flow   | `capsule-sdk::verify`                      | Ask for a durable verdict, deep or signed                              | `FFFF--`  | mvp       | built   |
| Verify before release    | `release-gate`      | flow   | `capsule-library::library::storage_verify` | Show each gate check before freeing a local copy                       | `FFFF--`  | mvp       | partial |
| Hand off uploads         | `delegate-send`     | flow   | `capsule-sdk::peering::delegation`         | Seal bundles for a courier device                                      | `FFFF--`  | mvp       | partial |
| Accept hand-off          | `delegate-accept`   | flow   | `capsule-sdk::peering::delegation`         | Verify, hold and upload another device's bundle                        | `FFFF--`  | mvp       | partial |
| Hand-off status          | `delegate-status`   | page   | `capsule-sdk::peering::delegation`         | Show awaiting, overdue, released and refused hand-offs                 | `FFFF--`  | mvp       | partial |
| Restore originals        | `restore-originals` | flow   | `capsule-sdk::fetch`                       | Download and verify by library, album or asset                         | `FFFF--`  | mvp       | built   |
| Keep offline             | `keep-offline`      | button | planned                                    | Pin chosen originals on this device                                    | `SFFF--`  | v1        | planned |
| Server rebuild recovery  | `reannounce`        | flow   | `capsule-sdk::sync::reannounce`            | Give signed manifests back to a rebuilt server                         | `FFFF--`  | mvp       | built   |

### Identity, devices and recovery

| Element                          | Id                 | Kind | Backed by                             | Purpose                                                 | Platforms | Milestone | Status  |
| -------------------------------- | ------------------ | ---- | ------------------------------------- | ------------------------------------------------------- | --------- | --------- | ------- |
| Server connection                | `server-connect`   | page | `capsule-sdk::net::negotiation`       | Discover sign-in methods and protocol window            | `FFFFSS`  | mvp       | built   |
| Sign in and out                  | `sign-in`          | flow | `capsule-sdk::auth`                   | Sign in by password or identity provider; sign out      | `FFFFFS`  | mvp       | built   |
| Create account                   | `register`         | flow | `capsule-sdk::auth`                   | Register and enrol the first device                     | `FFFF--`  | mvp       | built   |
| Second factor                    | `second-factor`    | flow | `capsule-sdk::auth`                   | Answer a TOTP challenge                                 | `FFFFFS`  | mvp       | built   |
| Enrol second factor or passkey   | `factor-enrol`     | flow | planned                               | Set up TOTP or a passkey                                | `FFFFF-`  | v1        | partial |
| Local unlock                     | `app-lock`         | page | `capsule-library::library::auth_gate` | Require fresh local auth for protected views            | `SFFF--`  | macos     | partial |
| Devices, sessions and revocation | `device-list`      | page | `capsule-sdk::directory`              | List devices and sessions; revoke with proof            | `FFFF--`  | macos     | partial |
| Add device                       | `device-add`       | flow | `capsule-core::enrollment`            | Run the cross-device ceremony and match the safety code | `FFFF--`  | v1        | partial |
| Key inspector                    | `key-inspector`    | page | `capsule-sdk::directory`              | Show public identity, device keys and directory state   | `FFFF--`  | v1        | planned |
| Security activity                | `activity-log`     | page | `capsule-cli::remote`                 | List sign-ins and key events                            | `FFFFF-`  | mvp       | built   |
| Recovery setup                   | `recovery-setup`   | flow | `capsule-library::lifecycle::backup`  | Escrow the sealed master key; show the secret once      | `FFFF--`  | mvp       | partial |
| Recovery check                   | `recovery-check`   | flow | `capsule-sdk::recovery::cadence`      | Verify on schedule without storing the secret           | `FFFF--`  | v1        | partial |
| Recover account                  | `recovery-restore` | flow | `capsule-sdk::recovery`               | Recover keys and albums on a new device                 | `FFFF--`  | mvp       | built   |
| Recovery shares and contacts     | `recovery-shares`  | flow | `capsule-core::backup`                | Split, hold and combine shares; manage trusted contacts | `FFFF--`  | v1        | partial |
| Rotate identity                  | `identity-rotate`  | flow | planned                               | Start, watch or veto an identity rotation               | `FFFF--`  | v1        | planned |
| Encrypted backup                 | `backup-export`    | flow | `capsule-library::lifecycle::backup`  | Write and verify a backup artifact                      | `FFFF--`  | v1        | partial |

### Sharing, guests and moderation

| Element                      | Id              | Kind   | Backed by                         | Purpose                                              | Platforms | Milestone | Status  |
| ---------------------------- | --------------- | ------ | --------------------------------- | ---------------------------------------------------- | --------- | --------- | ------- |
| Create share link            | `share-create`  | flow   | `capsule-sdk::share`              | Scope, expiry and passphrase for a view-only link    | `FFFF--`  | mvp       | built   |
| Share links and revocation   | `share-list`    | page   | planned                           | List links and stop one opening                      | `FFFF--`  | v1        | partial |
| Shared-link viewer           | `share-view`    | page   | `capsule-wasm::ShareMetadataView` | Open a link, unlocking a passphrase locally          | `SFFFFF`  | v1        | partial |
| System share sheet           | `share-out`     | flow   | `capsule-core::sidecar::export`   | Share or copy a stripped rendering through the OS    | `-FFFS-`  | macos     | partial |
| Export privacy review        | `privacy-strip` | panel  | `capsule-core::sidecar::export`   | List what is removed and opt in per export           | `FFFF--`  | macos     | partial |
| Create upload link           | `drop-link`     | flow   | planned                           | Set guest caps, expiry and album                     | `FFFF--`  | v1        | partial |
| Guest upload                 | `drop-upload`   | page   | `capsule-wasm::seal_drop_wasm`    | Seal and send files without an account               | `----F-`  | v1        | partial |
| Drop inbox                   | `drop-inbox`    | page   | planned                           | List drops, sensitive ones blurred; adopt or discard | `SFFF--`  | v1        | partial |
| Invite member                | `member-invite` | flow   | planned                           | Add a person to an album with a role                 | `FFFF--`  | v1        | planned |
| Redeem invitation            | `link-redeem`   | flow   | planned                           | Open an incoming link and show its effect first      | `SFFFS-`  | v1        | partial |
| Report, decisions and appeal | `report`        | flow   | planned                           | Report, read decisions and appeal                    | `SFFFS-`  | v1        | partial |
| Block user or server         | `block`         | button | planned                           | Stop contact from a party                            | `FFFF--`  | v1        | partial |

### Federation and peers

| Element                | Id                  | Kind | Backed by                            | Purpose                                          | Platforms | Milestone | Status  |
| ---------------------- | ------------------- | ---- | ------------------------------------ | ------------------------------------------------ | --------- | --------- | ------- |
| Federated albums       | `federation-list`   | page | `capsule-sdk::federation`            | List subscriptions, freshness and pulled assets  | `FFFF--`  | mvp       | partial |
| Follow federated album | `federation-follow` | flow | `capsule-sdk::federation`            | Subscribe, showing what the peer learns, or stop | `FFFF--`  | v1        | partial |
| Server identity        | `federation-peer`   | page | planned                              | Show pinned keys, rotation and soft failures     | `FFFF--`  | later     | planned |
| Aggregated album       | `aggregate-album`   | page | `capsule-library::lifecycle::groups` | Show constituents from several servers as one    | `SFFF--`  | later     | partial |
| Nearby devices         | `peer-list`         | page | `capsule-sdk::peering::discovery`    | Find this account's devices on the LAN           | `SFFF--`  | macos     | partial |
| Send to a device       | `peer-send`         | flow | `capsule-sdk::peering`               | Offer assets over the peer channel               | `FFFF--`  | mvp       | built   |
| Receive from a device  | `peer-receive`      | flow | `capsule-sdk::peering`               | Accept and verify assets over the peer channel   | `FFFF--`  | mvp       | built   |

### Encryption, provenance and failures

| Element            | Id                 | Kind   | Backed by                            | Purpose                                                      | Platforms | Milestone | Status  |
| ------------------ | ------------------ | ------ | ------------------------------------ | ------------------------------------------------------------ | --------- | --------- | ------- |
| Seal state         | `seal-state`       | widget | `capsule-core::crypto::encryption`   | Show sealed, pending or plaintext-source state               | `SFFF--`  | macos     | partial |
| Provenance history | `provenance-chain` | page   | `capsule-core::crypto::provenance`   | List each signed record and its signer                       | `FFFF--`  | mvp       | built   |
| Manifest inspector | `manifest-inspect` | page   | `capsule-sdk::ffi::workspace`        | Show signature, suite, epoch, hashes and derivative origin   | `FFFF--`  | macos     | planned |
| Verify asset       | `verify-asset`     | button | `capsule-core::crypto::verify_asset` | Run the one verification and name any failure                | `FFFF--`  | macos     | partial |
| Quarantine         | `quarantine-list`  | page   | planned                              | List failures of verification with evidence and safe actions | `SFFF--`  | macos     | partial |
| Update required    | `upgrade-required` | page   | `capsule-sdk::net::negotiation`      | Refuse writes and name the required version                  | `FFFFFS`  | mvp       | partial |
| Error detail       | `error-detail`     | panel  | `capsule-core-ffi::error`            | Show localized text, stable code and retryability            | `FFFFFF`  | mvp       | partial |
| Library recovery   | `library-corrupt`  | flow   | `capsule-library::library::rebuild`  | Rebuild the index and re-verify held originals               | `FFFF--`  | mvp       | partial |

### AI

| Element        | Id              | Kind   | Backed by                              | Purpose                                                 | Platforms | Milestone | Status  |
| -------------- | --------------- | ------ | -------------------------------------- | ------------------------------------------------------- | --------- | --------- | ------- |
| AI opt-in      | `ai-enable`     | page   | planned                                | Turn each feature on with its cost first                | `SFFF--`  | later     | partial |
| Model page     | `ai-model`      | page   | `capsule-core::ml`                     | Show lineage, licence, size, readiness; fetch or remove | `SFFF--`  | later     | partial |
| Index progress | `ai-index`      | widget | `capsule-core::ml`                     | Show coverage, generation, pause and regeneration       | `SFFF--`  | later     | planned |
| AI provenance  | `ai-provenance` | panel  | `capsule-core::ml`                     | Name the model behind each output                       | `FFFF--`  | later     | planned |
| Review AI tags | `ai-tags`       | panel  | `capsule-library::lifecycle::metadata` | Promote or dismiss a tag                                | `SFFF--`  | later     | planned |
| Sensitive blur | `ai-sensitive`  | widget | planned                                | Blur, reveal and dismiss the flag                       | `-FFF--`  | later     | planned |

### Storage and quota

| Element           | Id              | Kind   | Backed by                                  | Purpose                                             | Platforms | Milestone | Status  |
| ----------------- | --------------- | ------ | ------------------------------------------ | --------------------------------------------------- | --------- | --------- | ------- |
| Quota status      | `quota`         | page   | planned                                    | Show use by category, state and threshold           | `FFFFS-`  | v1        | partial |
| Device storage    | `storage-local` | page   | `capsule-library::library::cache`          | Show pinned, releasable and cached bytes            | `FFFF--`  | macos     | partial |
| Free up space     | `storage-free`  | flow   | `capsule-library::library::storage_verify` | Plan, verify and release local originals            | `FFFF--`  | v1        | partial |
| Cache budget      | `cache-budget`  | widget | `capsule-sdk::cache_budget`                | Show and change the budget; evict rebuildable files | `FFFF--`  | mvp       | built   |
| Low-space warning | `low-space`     | panel  | `capsule-library::library::space`          | Stop a run before the disk fills                    | `FFFF--`  | mvp       | partial |

### Export

| Element             | Id            | Kind | Backed by | Purpose                                            | Platforms | Milestone | Status  |
| ------------------- | ------------- | ---- | --------- | -------------------------------------------------- | --------- | --------- | ------- |
| Export plan         | `export-plan` | flow | planned   | Choose originals or renderings, names and sidecars | `FFFF--`  | v1        | partial |
| Export progress     | `export-run`  | page | planned   | Write, resume and check an export                  | `FFFF--`  | v1        | planned |
| Print and wallpaper | `os-output`   | flow | planned   | Hand a stripped rendering to print or wallpaper    | `-FFF--`  | later     | planned |

### Settings and system

| Element                           | Id                       | Kind   | Backed by                                | Purpose                                              | Platforms | Milestone | Status  |
| --------------------------------- | ------------------------ | ------ | ---------------------------------------- | ---------------------------------------------------- | --------- | --------- | ------- |
| Settings                          | `settings-root`          | page   | planned                                  | List every settings section                          | `SFFFSS`  | macos     | partial |
| Language and region               | `settings-language`      | page   | `capsule-i18n`                           | Choose language and regional format apart            | `-FFFFS`  | macos     | built   |
| Appearance                        | `settings-appearance`    | page   | planned                                  | Choose theme                                         | `SFFFF-`  | macos     | partial |
| Notifications and local alerts    | `settings-notifications` | page   | `capsule-core::notify`                   | Choose alert classes; show and pre-arm deadlines     | `SFFF--`  | v1        | partial |
| Maintenance                       | `maintenance`            | page   | planned                                  | Run or schedule library tasks                        | `SFFF--`  | v1        | partial |
| Developer live metrics            | `live-metrics`           | page   | `capsule-sdk::diagnostics`               | Show the snapshot and share a local text report      | `FFFF--`  | macos     | partial |
| About                             | `about`                  | page   | `capsule-core::client_build`             | Show build, schema, protocol, suite and licences     | `FFFFFF`  | mvp       | partial |
| Deep links                        | `deep-links`             | flow   | planned                                  | Open a valid capsule route                           | `-FFF--`  | macos     | partial |
| Menu and command map              | `menu-bar`               | widget | planned                                  | Expose every command by menu and keyboard            | `SFS---`  | macos     | partial |
| System shortcuts and intents      | `shortcuts`              | flow   | planned                                  | Run content-free and opted-in actions                | `-FFF--`  | v1        | planned |
| System search index               | `system-search`          | widget | planned                                  | Index chosen fields only after opt-in                | `-FF---`  | later     | planned |
| Status widget                     | `status-widget`          | widget | planned                                  | Show counts and no library content                   | `-FFF--`  | v1        | planned |
| Photo widget                      | `photo-widget`           | widget | planned                                  | Show a chosen photo after opt-in                     | `-FFF--`  | later     | planned |
| Open from and pick for other apps | `file-intents`           | flow   | planned                                  | View another app's file; serve chosen stripped files | `-FFF--`  | later     | planned |
| Accessibility actions             | `accessibility`          | widget | planned                                  | Expose every gesture as a named action               | `SFFFSS`  | macos     | partial |
| First run                         | `onboarding`             | flow   | `capsule-library::lifecycle::enrollment` | Create, import, sign in or recover; explain custody  | `SFFF--`  | macos     | partial |

<!-- inventory:end -->

## Validation

`capsule-docs/src/lib/ui-inventory.test.mjs` checks that ids are unique, that every value is in its set, and that the tables equal the data. Nothing checks that a `backedBy` path resolves, that every exported function and subcommand has a row, or a parity report.

## Gaps

Whether the surface check covers FFI exports alone or subcommands too is open ([#1576](https://github.com/Capsulsaurus/Capsule/issues/1576)).
