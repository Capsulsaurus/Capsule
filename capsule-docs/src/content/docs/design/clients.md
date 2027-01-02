---
title: Clients
description: What every client must check, where untrusted bytes are decoded, what the platforms share, and the limits a reader must know first
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:fd2d55034f19cde79a3a4500960e671f03e84b3d4a1e0f667d2a4d65eb2340ba
  basis: sha256:12438c89775ab6650582e91e9c8c8e1205f9924efdf92ad89d45847c60e7c422
governs:
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-library/src/lifecycle/sync_apply.rs
  - capsule-sdk/src/net
  - capsule-sdk/src/diagnostics.rs
  - capsule-sdk/src/diagnostics
  - capsule-cli/src/show.rs
  - capsule-cli/src/info.rs
  - capsule-core/src/sidecar/info.rs
  - capsule-cli/src/tui
  - capsule-desktop
  - capsule-web/src
  - capsule-swift
  - capsule-android
  - xtask/src/bench_apps.rs
  - mise-tasks/bench-apps
---

End-to-end encryption moves the work that matters onto the client. The server cannot read a photo, so the client alone decides whether a record is genuine, and it alone opens files that other people made. Four limits come before everything else on this page.

- **In v1 every byte of remote origin is decoded in the client's own process.** A flaw in an image decoder is a flaw in the program that holds the keys ([](#sandboxed-decoder)).
- **The web client is code the server serves.** Its guarantees hold only while that server is honest ([](#web-client)).
- **Local originals and the index are plaintext**, guarded by the operating system alone ([](/design/filesystem/client/), [](/design/platform-integrations/#the-plaintext-boundary)).
- **The native apps are not finished.** The Apple app runs mostly on mock data ([#1391](https://github.com/Capsulsaurus/Capsule/issues/1391)) and the Android app keeps template screens ([#1330](https://github.com/Capsulsaurus/Capsule/issues/1330)). The Linux app creates, opens and unlocks a library, imports folders into it, links it to a new account on a server, shows and culls its photos, and sends them to an edit folder and collects the results ([](/design/export/#edit-folder)). The command line is the client these rules are tested on.

## Threat

A hostile server, peer, album member or stranger with a drop link controls the bytes a client receives. A client that checks less than the others is the one they attack, and a client that checks differently corrupts data for all of them ([](/design/threat-model/#client-class-taxonomy)). So the checks are written once, in Rust, and an app only renders their result.

```mermaid title="Remote bytes in a client"
flowchart LR
    net["Server or peer"]:::external --> verify["Verify in the core"]:::client
    verify -->|accept| open["Decrypt"]:::client
    verify -->|hold| pending["Kept, not applied"]:::store
    verify -->|refuse| quarantine["Quarantine, visible"]:::danger
    open --> decode["Decode<br/>(in process in v1)"]:::danger
    decode -->|pixels| draw["Native UI draws"]:::accent
    decode -->|failure| keep["Unreadable here, kept"]:::store
```

## Client Validation Duties

The full list is [](/design/threat-model/validation/#client-side-validation-invariants), and what a correct client never does is [](/design/threat-model/schema-rules/#forbidden-client-behaviors). The rules here are why those lists can be short.

:::rules[Checking received state]{complete}

A1. A client applies no state it cannot validate. Every received manifest, on every path, goes through the core's one `verify_asset` ([](/design/cryptography/write-authorization/)), and a failure is quarantined and shown: never dropped, never accepted.

A2. A remote head resolves to applied, held or quarantined. There is no fourth outcome in which it is ignored.

A3. A client sends `X-Capsule-Protocol` on every write. After a `426` it stops writing to that server and never retries under an older date ([](/design/versioning/)).

A4 (planned #913). A client runs the recovery check on its schedule ([](/design/backup-recovery/#recovery-verification-cadence)), and never stores the recovery passphrase or anything that could pass the check without it.

:::

::source{file="capsule-library/src/lifecycle/sync_apply.rs" symbol="SyncApplyOutcome"}

### Reading State From a Newer Client

Two devices of one person are rarely updated on the same day. An older client reads what it can and refuses to write what it cannot represent ([](/design/principles/#postels-law-asymmetric)).

:::rules[Newer state]{complete}

E1. A structure above the client's maximum version is kept byte for byte and never applied. The asset keeps the last state this client did apply. Nothing here replaces or removes files a newer version wrote: not a backup or a peer's copy, which is refused and named, not a feed entry, not a repair, and not a purge. The Swift app does not keep a newer entry of the feed yet ([#1793](https://github.com/Capsulsaurus/Capsule/issues/1793)).

E2. The asset is shown, with a notice that a newer version made it. It is not hidden and not reported as damaged. One this client cannot read is listed by its id. The native apps do not show it yet ([#1793](https://github.com/Capsulsaurus/Capsule/issues/1793)).

E3. Unknown keys inside a known schema survive every rewrite at every depth.

E4. Editing or purging an asset the client cannot fully represent is refused behind the same notice. That includes the earlier state of an asset whose newer one the sync feed served: an edit of it would fork the asset. An expired delete waits too (:rule[design/organization/deletion#E5]).

:::

## Sandboxed Decoder

Decoding is the largest attack surface a client has, and encryption puts it there: no server can check a file it cannot read. Image formats are complex, and the codecs an operating system supplies are not all memory-safe. The contract below is fixed, and **no platform implements it**. Until one does, what limits a hostile file is the core's bounds on frame size and header work, a caught panic, and the memory safety of the core's codecs. None of that covers the operating system's codecs, which the Apple app uses and the core's optional AVIF decoder hands frames to. The Linux programs read a HEIC with such a codec in a process of its own (:rule[design/thumbnails#B6]). That is a part of the contract and not the whole: a crash costs one photo, only pixels come back, and the process can still reach the disk and the network. It gets no file from a guest.

:::rules[Isolation]{complete planned="#1614"}

D1. Bytes of remote origin are decoded in a separate process or a WASM sandbox with no filesystem write, no network and no memory shared with the host: an XPC service on Apple platforms, an isolated process on Android, a subprocess without privileges on desktop, a worker in the browser.

D2. Only a pixel buffer or an error code comes back.

D3. A crash of the sandbox is logged, reported as a decode failure, and followed by a fresh sandbox.

D4. Everything is sandboxed by default. A user may exempt bytes of local origin.

D5. A drop from a stranger is remote like any other ([](/design/web-upload/)). Until the sandbox exists it is decoded only by the core's memory-safe codecs, never by the operating system's.

D6. After a few failed attempts the asset is shown as unreadable on this device and kept ([](/design/filesystem/maintenance/#repair)).

:::

## Web Client

A browser holds neither hardware-bound device keys nor write-tier keys, so the web client can never author anything. And whoever serves the page can replace it, so no amount of client-side encryption protects a visitor from the server they opened.

:::rules[The browser]{complete}

W1. The web client is permanently read-only: viewing an account's library, share links ([](/design/share-links/)) and guest upload links ([](/design/web-upload/)). It never writes library state or enrolls a device, and shows no control that would. A signed-in visitor sees counts and albums but no photo yet, because the browser holds no key to open one.

W2. Every promise made to a visitor, that a link's fragment, a passphrase or a drop's plaintext never reaches the server, is stated with this bound: it holds only while the server serves honest code.

W3. A guest drop is sealed to its recipient and signed by nobody, so it needs no write authority.

W4. Signing in by password or by the identity provider ends in the same session and the same second factor. The provider's flow is bound to the tab that started it by an S256 challenge whose secret stays in that tab's `sessionStorage`.

W5. The web client ships with its server and may assume that exact version. A native client stays lenient across versions, which is why the protocol only adds ([](/design/versioning/)).

W6. There is no web app manifest, service worker, offline mode or install prompt. A cached page would outlive its server's version and the fix that version carried.

:::

## Design Priorities

Clients are native: SwiftUI on Apple platforms, Jetpack Compose on Android, GTK 4 with libadwaita on Linux (:adr[0058]), with no cross-platform UI framework between Rust and the screen (:adr[0013]). Verification, cryptography, import, transfer and the library layout live in Rust and reach the Apple and Android apps through one set of bindings (:adr[0005]). The Linux app is written in Rust and calls them directly.

### Platform Tiers

A tier is an order of work, not a rank. Nothing after the second tier starts before the core has been through the [](/development/cycle/). The Linux app does not wait for it: it opens a library on the local disk, needs no server and uploads nothing to one, and changes a library only through the code the CLI uses.

| Tier           | Platforms             | Meaning                                                                      |
| -------------- | --------------------- | ---------------------------------------------------------------------------- |
| 1              | CLI and TUI           | The reference client: every feature lands here first, except the cull screen |
| 2              | Linux                 | The first app: import and cull a local library ([](#the-linux-app))          |
| 3              | macOS                 | The first Apple app                                                          |
| 4              | iOS, iPadOS           | iPadOS is the large-screen adaptation                                        |
| 5              | Android phone, tablet | The tablet is the large-screen adaptation                                    |
| Limited subset | Web, tvOS             | Viewing and sharing only                                                     |
| Deferred       | Windows               | Not started                                                                  |

### The Linux App

Culling is looking at pictures one after another, and a terminal draws them badly or not at all. So the cull screen is in an app, and the TUI has none. The app does not become a second reference client: whatever it does to a library, a script can do too.

:::rules[The Linux app]{complete}

G1. The app is `capsule-desktop`, written in Rust on GTK 4 and libadwaita. It is the one program that links them, under the terms of :rule[design/licensing#L5].

G2. Every flow of the app is also a `--json` command of the CLI, and lands there first. The cull screen alone is the app's: the pass from picture to picture, by key. What that screen writes, a flag, a rating or a sweep, is a CLI command like the rest. Opening a video from it (:rule[G4]) is part of looking, changes nothing of the library, and has no command.

G3. The app draws pixels that the core decoded. It gives GTK no encoded photo and does not use GTK's media player, because either would open the file with whatever codecs the system has. A HEIC is decoded in a process of its own (:rule[design/thumbnails#B6]), which returns pixels. A photo that cannot be decoded is shown as unreadable with the reason, and can be selected like any other. Where nothing on the computer reads a HEIC, the app says what it found and leads to the page on how to get a decoder. It makes the pictures that a library lacks by itself (:rule[design/thumbnails#M4]).

G4. A video opens in the system's default player, which gets the path of a copy and never that of the original. A program that runs as the user can change every file of theirs that it is told of, so a read-only mode would protect nothing. The app links no video decoder. A file from a stranger's drop is not opened this way (:rule[D5]).

G5. Escape goes back one level from everywhere, and a button with a text does the same: from one photo to the grid, from the rejects or a search to the list before with its filter, photo and selection, and from several selected photos to one. So something on every page has the keyboard, also where a photo has no picture.

G6. A button that does something to photos or to the library shows its name in words. A bare icon is left for what an arrow, a plus or a minus says by itself, and has a tooltip.

G7. Beside a photo or video the app shows its details, a short form of the info page (:rule[I1]) from the same projection: what is known, and for a group of which nothing is known, that nothing was recorded. `capsule show` has every row.

G8. A photo that only its file or the import dates (:rule[design/metadata#A11]) is under an unknown date, at the end of the grid and of the months. Its details say which date there is and where that is from.

G9. One program at a time has a library open (:rule[design/filesystem/client#L7]). The app offers to close it on the page of the photos, in the menu and by key, and closing the window does it too. A program that is refused says which one has the library, and how to close it in the app.

G10. Where a library has no account, the app says beside the photos that they are only on this computer. Of a linked library it says nothing yet, because it does not know what the server has (planned #2108).

G11. A stored picture waits for nothing but its own reading. The app asks the library for all cells of the screen at once, decodes what is stored on threads of its own, and decodes originals on a few others, so a photo without a thumbnail holds up no other. The grid reads as many cells ahead as it shows, the way that the user scrolls.

G12. A photo opens whole, and so does the next one. A mouse wheel zooms, as do a pinch, Ctrl with two fingers on a touchpad, and buttons and keys in steps that stop at the photo's own pixels. What is under the pointer or between the fingers stays there. A drag or two fingers move a photo that is larger than the window, and a swipe to the side leaves one that is whole for the next. The largest zoom has eight pixels of the screen for one of the photo. The app reads a sharper picture when a zoom needs it, and the original for more than the stored preview has. Until that is read, or if it cannot be, the best picture there is stays. The keys that cull work at any zoom.

G13. The pictures that were read are kept up to 512 MiB, and the one unused for longest goes first. An original of 33 megapixels or more would push nearly all of them out, so the last two of those have a budget of their own: a quarter of the memory that the computer has to spare, which may be room for one or none. They are kept while one photo is shown alone, and let go when the user goes back to the grid. One is read at a time, at any size of picture, and room is made before that: one stays at most, and none if the computer has less to spare than the reading may take. The next photo waits for none of this, because it comes from its stored preview; only a zoom may wait for another large original that is still being read.

:::

The copy is made in the library's staging folder, so that it is on the same filesystem as the original. Btrfs, and XFS unless it was formatted without shared blocks, then make it at once, whatever its size, and it takes no space until one of the two changes. On ext4 it takes as long as reading and writing the whole video, and as much free space again: minutes for a file of tens of gigabytes. The app says that it is opening the video, and going on to another photo stops it. One copy is kept at a time. It goes when the next video is opened or the library is closed, or, after a crash, when the library is opened again. Closing the library first stops a copy that is being made, and waits until it is gone. A player that still plays it keeps it until it ends.

Photos are looked through and culled while an import runs (:rule[design/import/pipeline#E7]). What it brings in is added to the list on the screen when the user asks for it, so that nothing moves under them. A library without photos shows them as they come.

### What Clients Share

:::rules[Sharing]{complete}

S1 (planned #1391). Logic that decides anything is in Rust. A client that reimplements it diverges, and the two then disagree about the same photo. The Swift import still hashes with its own code.

S2. iPadOS and macOS share views and differ in the shell alone. Apple platforms share one route enum and one router, with the shell chosen by size class.

S3. A difference between two clients is justified by the platform (screen, input, convention), never by which was written first, and the reason is recorded on the feature's issue.

:::

### Design Language

:::rules[Appearance]{complete}

L1. Screens and their nesting are shared, and the material is the platform's: HIG and SF Symbols on Apple, Material on Android, GNOME's HIG and libadwaita on Linux. None imitates another.

L2. A bespoke component exists only for a concept the platform has no control for, such as seal state, a verification verdict, quarantine or a key ceremony.

L3. Strings are keyed by surface and not by client, and layout follows the text direction and tolerates expansion ([](/design/i18n/#layout)). The one brand token a native client takes is its accent ([](/development/visual-language/)).

:::

### Platform Parity

The two phones are checked against each other, in the order of [](#platform-tiers).

:::rules[Parity]{complete}

Y1. A plan that schedules a feature on one phone files the other phone's work with it.

Y2 (planned #1617). A feature is at parity when its logic is in the core, its screens match the shared skeleton, it uses the same string keys and handles the same error codes, its offline and empty states match ([](/design/local-gallery/)), its transfers are admitted by class, its platform integrations have a counterpart, its accessibility labels, text scaling and right-to-left layout are covered, and it is tested at the same layers.

:::

### Responsiveness

Waiting on a network that may not be there makes an offline library feel like a website, and a screen blocked by hashing looks like a crash. These are requirements on structure. No speed is claimed, because none has been measured ([](/development/performance/)).

:::rules[Response to input]{complete}

J1 (planned #1487). Every input changes something visible in the next frame.

J2. The TUI answers every press that sends an action in the next frame, before its port replies.

J3 (planned #1487). A local edit shows within 100 ms. The network write follows, and a refused write rolls back visibly with its reason.

J4 (planned #1391). Nothing a user presses waits on the network. Work that needs the server starts with visible progress and can be left.

J5 (planned #1487). Decoding, hashing, cryptography and queries run off the UI thread.

:::

## Platform Limitations

Background upload and scheduled sync come after v1. In v1 transfers run while the app is in the foreground ([](/design/transfer/auto-sync/#background-execution)). Alerts are local and armed ahead of time, and no server wakes a client ([](/design/notifications/)).

## Client Standards

Each standard has a core half, exported once, and a native half that only draws. What a client logs, and where, is on [](/design/apps/shared/client-logs/).

:::rules[Native shell]{complete}

N1 (planned #1799). The shell reports the system's path, power and thermal state to the session ([](/design/networking-admission/#path-snapshot)).

N2 (planned #1392). Native code sends no request of its own. A system transfer daemon may run only request specifications the core built ([](/design/networking/#one-http-stack)). The Apple app still contains a telemetry uploader.

N3. No client states the protocol date. It comes from the core ([](/design/versioning/#protocol-version-source)).

:::

### Asset Info Page

Four clients that each read EXIF show four answers about one photo, and only one of them was signed.

:::rules[One projection]{complete}

I1. The core computes one projection from the sidecar and the catalog, and a client that shows an info page renders it. No client parses EXIF or the sidecar itself. The Apple app does not render it yet (planned #1801), nor Android (planned #1332).

I2. It has sections in a fixed order: caption, capture, camera, location, organization, library. Where a correction overrides an imported value, both are shown.

I3. No row is hidden for being empty. A field the user may set reads _not set_, and one the source never recorded reads _not recorded_.

I6. It names the album the asset is in, and every other album the same photo is in ([](/design/organization/#several-albums)). A client shows this to the library's user alone, never in what it shares.

I4. Values are typed (instants, rationals, coordinates). `--json` prints them as they are. Each platform formats them for the user's region ([](/design/i18n/#language-and-region)).

I5. The page is complete offline with no original on the device, so its camera rows come from fields recorded at import ([](/design/metadata/#capture-settings), [](/design/metadata/#video-info), [](/design/metadata/#original-file-name)).

:::

### Map Renderer Port

A map provider learns what it is asked to draw. The port keeps that to the tiles in view ([](/design/places/#renderers-and-basemap-privacy)).

:::rules[Maps]{complete planned="#988"}

K1. The core answers a viewport with clusters and pins, and the renderer draws them. It never receives the library's coordinates in bulk. A tap is resolved by the core.

K2. A viewport is reported as Web Mercator bounds, a zoom on the 256 px tile basis and the screen scale, so no renderer's convention reaches the core.

K3. The renderer declares its basemap's datum on attaching and whenever it changes. The core positions points in that datum and flags a point whose conversion is inexact, which the renderer draws as approximate.

K4. Apple uses MapKit, Android the Google Maps SDK in v1 and MapLibre later, and the web a renderer fed by `capsule-wasm`. A renderer is replaced without touching the core.

:::

### Metered Prompt

:::rules[Asking to spend data]{complete planned="#1799"}

Q1. An `ApprovalRequired` event is shown as the platform's standard dialog ([](/design/networking/#admission-and-priority)), naming the work, its estimated size, and the data saver if it is on.

Q2. The answers are: this batch, always on this kind of network, and not now.

Q3. There is one prompt per user action. Prompts never stack and never come from the background, and held work shows as waiting.

Q4. A settings page lists every class with its policy on metered and constrained paths, so an answer can be undone.

:::

### Developer Live Metrics

:::rules[Live metrics]{complete}

M1. The SDK has one diagnostics snapshot: the path, the work admission is holding and why, the protocol window of each server that answered, and what was transferred. The TUI shows it on a page its home screen does not name, and `capsule diagnostics --json` prints it.

M2. The page pulls nothing while closed, and sends nothing ever. It names servers and counts, never an asset or a blob. A user may share a text export of it.

M3 (planned #1832). Every app has the same hidden page, with what only native code can measure beside it.

:::

## Test and Performance Tooling

A harness that measures each app against a recorded baseline on a physical device exists, and no baseline has been recorded. It is run by hand, through `mise run bench-apps`.

:::rules[The benchmark]{complete}

B1. A result recorded on another device, platform or library size is refused and not compared. Emulators and simulators never stand in for a device.

B2. A measure that regresses past its baseline, or stops being reported, fails the run. How the platform's own photo app does is printed beside it and gates nothing.

:::

## Validation

- Verification: `capsule-core/src/crypto/verify_asset/tests.rs::reject_forged_chain_stale_prior`, `capsule-core/src/crypto/verify_asset/tests.rs::reject_reader_signed_no_write_capability`, `capsule-library/src/lifecycle/sync_apply/tests.rs::tampered_entries_quarantine_with_named_reasons`.
- Newer state: :rule[E1]: `capsule-library/src/lifecycle/newer/tests.rs::an_older_backup_or_peer_copy_never_replaces_what_a_newer_version_wrote`, `capsule-library/src/lifecycle/newer/tests.rs::a_feed_record_is_not_adopted_over_what_a_newer_version_wrote`, `capsule-library/src/lifecycle/newer/tests.rs::no_writer_of_an_assets_files_replaces_what_a_newer_version_wrote`, `capsule-cli/src/remote/tests.rs::a_resync_keeps_what_is_held_from_a_newer_version`, `capsule-cli/src/syncstore/tests.rs::what_a_newer_version_made_is_let_go_only_by_what_follows_it`. :rule[E2] and :rule[E4]: `capsule-library/src/lifecycle/newer/tests.rs::a_readable_asset_of_a_later_protocol_is_shown_and_not_edited`, `capsule-library/src/lifecycle/newer/tests.rs::an_unreadable_asset_of_a_newer_version_is_named_and_not_damage`, `capsule-cli/src/remote/tests.rs::an_entry_of_a_later_protocol_is_kept_and_the_rest_of_the_page_applies`, `capsule-cli/src/tui/library/catalogue/tests.rs::an_asset_of_a_newer_version_is_listed_with_the_notice_and_not_edited`. Also `capsule-library/src/lifecycle/sync_apply/tests.rs::a_manifest_of_a_newer_schema_is_held_not_applied`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::unknown_fields_are_preserved_and_signed`, `capsule-sdk/src/albums/tests.rs::album_writes_under_a_latched_floor_never_leave`.
- Newer state: `capsule-library/src/lifecycle/sync_apply/tests.rs::a_manifest_of_a_newer_schema_is_held_not_applied`, `capsule-core/src/sidecar/sidecar_v1/tests.rs::unknown_fields_are_preserved_and_signed`, `capsule-sdk/src/albums/tests.rs::album_writes_under_a_latched_floor_never_leave`.
- Info page: `capsule-core/src/sidecar/info/tests.rs::every_asset_has_every_row_in_one_order`, `capsule-core/src/sidecar/info/tests.rs::an_empty_row_says_whose_silence_it_is`, `capsule-cli/tests/show_and_repair.rs::show_is_complete_without_the_original`.
- Decoding: `capsule-core/src/media/tests.rs::an_oversized_header_is_refused_before_decoding`, `capsule-core/src/media/tests.rs::a_panicking_decoder_is_caught_at_the_boundary`, and the `media_decode` fuzz target.
- Response: `capsule-cli/src/tui/driver/tests.rs::every_press_that_sends_an_action_changes_the_next_frame`.
- The Linux app: `mise run deny-check` refuses the GTK bindings to every other crate (:rule[G1]). Making and opening a library: `capsule-desktop/src/library/tests.rs::a_library_is_made_let_go_and_unlocked`, `capsule-desktop/src/library/tests.rs::a_library_that_lost_its_account_file_is_not_given_a_new_one`, and through the window `capsule-desktop/tests/smoke.rs::a_library_is_made_closed_and_opened_again`, `capsule-desktop/tests/smoke.rs::a_library_that_does_not_open_is_told_why`. That each of its flows is a command too (:rule[G2]) is held by review: this one is `capsule library init`, then any command that asks for the passphrase. Looking through a library writes nothing but the pictures it lacks (:rule[design/thumbnails#M4]): `capsule search` finds the same photos, and `capsule show` tells of one. Pixels from the core alone, and the reason where there are none (:rule[G3]): `capsule-desktop/src/pictures/tests.rs::a_photo_is_read_at_each_size_and_one_that_cannot_be_says_why`, and through the window `capsule-desktop/tests/smoke.rs::photos_are_gone_through_by_album_by_month_and_as_a_search_finds_them`, `capsule-desktop/tests/smoke.rs::one_photo_is_shown_stepped_from_and_zoomed_by_key_and_button`. A player that writes into what it is given, and leaves the original as it was (:rule[G4]): `capsule-desktop/src/play/tests.rs::what_a_player_does_to_its_copy_never_reaches_the_original`, and with a program that is opened `capsule-desktop/tests/smoke.rs::a_video_opens_in_a_player_that_cannot_change_the_original`. No player, and a stranger's video: `capsule-desktop/tests/smoke.rs::a_video_that_cannot_be_opened_is_told_why`, `capsule-desktop/src/play/tests.rs::a_strangers_video_is_never_lent_and_ones_own_is_from_any_album`. A player that does not start: `capsule-desktop/tests/smoke.rs::a_player_that_does_not_start_is_told_and_its_copy_goes`. The way back (:rule[G5]): `capsule-desktop/tests/smoke.rs::a_photo_a_video_and_a_damaged_file_have_the_keys_and_lead_back`, `capsule-desktop/tests/smoke.rs::escape_leaves_the_rejects_for_the_photos_as_they_were`, `capsule-desktop/tests/smoke.rs::escape_leaves_a_search_for_the_list_it_was_made_in`. Buttons with a text (:rule[G6]): `capsule-desktop/tests/smoke.rs::every_verb_has_a_button_with_its_name_on_both_pages`. Details (:rule[G7]): `capsule-desktop/src/details/tests.rs::a_photo_of_a_camera_is_told_as_photographers_write_it`, `capsule-desktop/tests/smoke.rs::the_details_are_beside_a_photo_and_a_video_until_they_are_hidden`, `capsule-desktop/tests/accessibility.rs::the_details_of_a_photo_are_told_by_name`. Dates (:rule[G8]): `capsule-desktop/src/browse/tests.rs::photos_without_a_date_are_at_the_end_of_every_list`, `capsule-desktop/src/details/tests.rs::where_a_date_is_from_is_told_until_the_user_gives_another`. Closing (:rule[G9]): `capsule-desktop/tests/smoke.rs::the_menu_and_a_key_close_the_library_from_every_page`, `capsule-desktop/src/window/gallery/tests.rs::a_window_that_is_closed_while_its_library_closes_waits_for_the_last_flag`, `capsule-library/src/library/lock/tests.rs::a_refusal_names_the_program_and_says_how_to_close_the_library`. Only here (:rule[G10]): `capsule-desktop/tests/smoke.rs::a_library_is_linked_to_a_server_after_the_window_was_closed_half_way`. Closing during a copy: `capsule-desktop/src/play/tests.rs::letting_go_waits_until_a_copy_that_is_being_made_is_gone`. Importing folders is `capsule import`, and what the app shows before it is `capsule import --dry-run` ([](/design/import/pipeline/#validation)). The list on the screen: `capsule-desktop/src/browse/tests.rs::photos_that_were_imported_join_the_list_around_the_current_one`. Linking a library to an account ([](/design/authentication/#linking-in-steps)) is `capsule auth register`, then `capsule auth escrow`. Stored pictures first (:rule[G11]): `capsule-desktop/src/pictures/tests.rs::an_original_that_takes_long_holds_up_no_stored_picture`, `capsule-desktop/src/pictures/tests.rs::the_library_is_asked_for_all_cells_at_once_and_for_a_window_s_picture_alone`, `capsule-desktop/src/browse/tests.rs::past_the_cells_of_the_screen_are_as_many_the_nearest_first`. The zoom (:rule[G12]): `capsule-desktop/src/zoom/tests.rs::a_zoom_keeps_the_point_under_the_pointer`, `capsule-desktop/src/zoom/tests.rs::the_steps_stop_at_the_photos_own_pixels_and_at_both_ends`, `capsule-desktop/src/window/gallery/tests.rs::a_wheel_zooms_around_the_pointer_and_reads_the_originals_pixels`, `capsule-desktop/src/window/gallery/tests.rs::a_pinch_zooms_to_any_size_and_back_to_the_whole_photo`, `capsule-desktop/src/window/gallery/tests.rs::a_pinch_has_the_finger_that_began_to_drag`, `capsule-desktop/src/window/gallery/tests.rs::a_drag_moves_a_zoomed_photo_and_no_further_than_its_edge`, `capsule-desktop/src/window/gallery/tests.rs::a_photo_with_a_smaller_picture_takes_the_place_of_the_one_before_it`, `capsule-desktop/src/window/gallery/tests.rs::a_swipe_goes_to_the_other_photos_while_one_is_whole`, `capsule-desktop/src/window/gallery/tests.rs::a_zoomed_photo_is_culled_by_key_and_the_next_one_is_whole`, `capsule-desktop/tests/smoke.rs::a_photo_without_its_original_and_a_small_one_are_drawn_at_the_size_they_have`. The tests send the signals of the gestures, and not the events of a device. The large originals (:rule[G13]): `capsule-desktop/src/pictures/tests.rs::the_last_two_large_originals_are_kept_and_push_no_other_picture_out`, `capsule-desktop/src/pictures/tests.rs::large_originals_are_let_go_with_the_single_view`, `capsule-desktop/src/pictures/tests.rs::room_is_made_before_the_next_large_original_is_read`, `capsule-desktop/src/pictures/tests.rs::one_large_original_is_read_at_a_time_and_holds_up_no_other_picture`, `capsule-desktop/src/pictures/tests.rs::an_original_of_no_stated_size_is_read_like_a_small_one_and_kept_like_a_large_one`, `capsule-desktop/src/window/gallery/tests.rs::going_back_to_the_grid_lets_the_large_originals_go`.
- Live metrics: `capsule-sdk/src/diagnostics/tests.rs::a_metered_path_names_what_waits`, `capsule-sdk/src/diagnostics/tests.rs::a_tally_counts_and_names_nothing`, `capsule-cli/src/tui/runtime/tests.rs::the_developer_page_reads_only_while_it_is_open`, `capsule-cli/tests/with_server/main.rs::diagnostics_show_the_window_of_a_server_that_was_asked`.
- Benchmark: `xtask/src/bench_apps/tests.rs::another_device_platform_or_library_size_is_refused`, `xtask/src/bench_apps/tests.rs::a_baselined_metric_that_disappears_fails_the_gate`.
- Not tested: any sandbox, that every receiving path reaches `verify_asset`, and the native apps against these rules.

## Gaps

Info page in the apps [#1801](https://github.com/Capsulsaurus/Capsule/issues/1801) and [#1332](https://github.com/Capsulsaurus/Capsule/issues/1332), that photos are only on this computer, once a library is linked [#2108](https://github.com/Capsulsaurus/Capsule/issues/2108), the apps' developer page [#1832](https://github.com/Capsulsaurus/Capsule/issues/1832), the other client metrics [#1833](https://github.com/Capsulsaurus/Capsule/issues/1833), maps [#988](https://github.com/Capsulsaurus/Capsule/issues/988), metered prompt and path reports [#1799](https://github.com/Capsulsaurus/Capsule/issues/1799), baselines [#1487](https://github.com/Capsulsaurus/Capsule/issues/1487).
