---
title: Asset Organization
description: Albums, the default album, stacks, labels, culling and hiding, all of it signed metadata that never touches the bytes
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c4d0c3786424432a0cae18eeb4b71b1f8aac0797565d9ec91d3b4a88eedb4062
  basis: sha256:ed20201c30adce0317a379654eb41edf3d65881a01142af6f4b64b97d989ff86
governs:
  - capsule-library/src/lifecycle/organize.rs
  - capsule-library/src/lifecycle/album.rs
  - capsule-library/src/lifecycle/attachments.rs
  - capsule-library/src/lifecycle/entries.rs
  - capsule-library/src/lifecycle/default_album.rs
  - capsule-library/src/db/album_order.rs
  - capsule-core/src/import/default_album.rs
  - capsule-core/src/import/scope.rs
  - capsule-core/src/domain/stack_type.rs
  - capsule-core/src/culling.rs
  - capsule-app/src
  - capsule-core/src/sidecar/label.rs
  - capsule-core/src/sidecar/region.rs
  - capsule-core/src/sidecar/entry.rs
  - capsule-core/src/sidecar/album_doc.rs
  - capsule-core/src/sidecar/stack_doc.rs
---

People sort photos all the time: into albums, into stacks, by label, by rating. Those edits arrive from several devices at once, and some of them, such as the name on a face, are more private than the photo. This page says how an edit is recorded so that devices agree and nothing is lost. Deleting has its own page, [](/design/organization/deletion/).

## Risk

An organizing edit must not be able to damage a photo, so stacks, labels, culling and hiding are metadata only. Two devices editing offline must end in the same state, so every such field is a register or a set that merges ([](/design/metadata/merge/)). The server must learn none of it, so all of it is inside the sealed metadata.

Two limits. Hiding is a view and not a lock: a hidden asset is on disk and in its album like any other. And only an album is an access boundary: a label, a stack or a smart album protects nothing.

## Albums

An asset belongs to exactly one **container album**, which holds its keys, and a photo in several albums is an asset in each ([](#several-albums)). Every other grouping is a **view**, computed on the client, which owns nothing.

### Container Albums

Keys and membership are on [](/design/cryptography/album-keys/) and [](/design/cryptography/mls/), and the server's view of an album on [](/design/filesystem/server/). A remote user also needs a federation capability ([](/design/federation/#federation-capabilities)), and someone without an account uses a share link ([](/design/share-links/)).

:::rules[Container albums]{open="keys, roles and membership are on the album keys and MLS pages"}

A1. A container album is the sharing and access-control boundary, and is founded as one MLS group. An album recovered from its escrow has none until it is given one ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)).

A2 (planned #1787). A role is read, write or admin, and is held as keys delivered over MLS. A change of role is a commit and starts a new epoch.

A3 (planned #1787). An invitation adds all of the invitee's verified devices, and the history they receive follows the album's `history_policy` ([](/design/cryptography/mls/#history-delivery-for-new-joiners)). A removal starts a new epoch.

A4. A move takes write access to both albums and is two signed records: a `create` of the photo's entry in the target ([](#several-albums)), then a **departure** from the source, a `delete` that names the entry by its link (:rule[A8]), which tells nobody where the photo went unless they hold both. The original passes on its key and is not sent again. The entry comes first, so a move cut off half way leaves the photo in both albums, and asking again finishes it. Two devices that move one photo to different albums leave it in both of those. When the target has the photo from elsewhere, imported there or added from a third album, that entry is not changed: the source is deleted like any photo, and the trash shows it with all that was written on it. The move reports that apart from one that changed nothing, and names each field in which the source says something that entry does not. A failure of the index stops no move, because the signed files say where the photo is.

A6. A departure keeps the source's window like any delete, so its bytes stay on the server while the entry in the target is on its way. The trash does not show it while the photo has another entry, except when it holds an edit whose way on is not on this device yet (:rule[A7]).

A7. No edit stays behind on a departed asset. Whatever is written on it after its entry in the target was made goes to that entry, whichever device wrote it and in whatever order the two arrive. Every device that holds both and may write the target does this in the same write as the change that brought it about, and all of them arrive at the same metadata. A device without the entry does nothing until it has it. Only what the source has and the entry never had is taken, and only what the entry took from the source is removed with it. A field nobody changed on the entry follows the source. One that was changed there stays, and the source's value goes to its log of displaced writes ([](/design/metadata/merge/#register-order)); of two ratings, which have no log, the higher stands, and is the entry's own from then on, so a later lower one of the source does not take it down. The higher also stands when one device takes a rating while another writes one or takes a different one. Only a device that had taken everything the other did settled its rating knowing the other's, and that one stands even when it is lower. A stack is one album's and is not taken.

A8. An entry records what it was made from, so that "added there" and "removed here" can be told apart. `copied_from` holds the **link**, a UUIDv5 of the entry's id under the source's, and the hashes of the source's values that the entry has had. A label, a region or a region's label is on the entry under an id derived from its id on the source, so its tombstone tells that it was removed and not that it never came. The hashes and the derived ids are made with the source's own id, so a member who has only the entry cannot try out values or devices against them. Nothing here names the source, its album or the device that wrote there, and an export leaves `copied_from` out.

A5. An album's policy is fixed at creation and changes only through an upgrade ceremony ([](/design/versioning/#album-upgrade-ceremony)).

:::

### Several Albums

One photo belongs in the trip and in the family album. Storing it twice would cost the space twice, and one record for both would show each album's members the other. So each album has an **entry**, an asset of its own, and all entries share one stored original (:adr[0056]).

:::rules[Several albums]{complete}

E1. Each entry has its own id, signed history, key, metadata and derivatives. An edit, a hide or a delete changes the entry it was made on.

E2. Adding a photo to an album takes write access to both albums and the original on the device. The new entry's `create` names the original as it is sealed, wraps its file key for the album, and starts with a copy of the caption, labels, rating, regions, culling, hiding and corrections, and with nothing of what they displaced. It is in no stack. An album has a photo once.

E3. The server takes the original of a `create` from an asset of the same owner in another album, when the caller may write to that album too. Nothing is sent or charged for it. Otherwise it answers as if it held nothing, and the bytes are uploaded.

E4. Nothing an entry signs or seals names another album. What a member can see is that the original was sealed under the key of another one, and at which epoch. Only a member of both can tell that it is the same photo.

E5. Assets with one plaintext digest are entries of one photo, however they came to be. A client lists the photo once wherever it is not listing one album, and its info page names the other albums it is in.

E6. Deleting an entry leaves the others. The bytes go with the last one ([](/design/filesystem/server/#deletion-and-garbage-collection)).

:::

### The Default Album

An import must always have somewhere to land, so every owner has one nameless and otherwise ordinary album from first enrollment on.

::source{file="capsule-core/src/import/default_album.rs" symbol="ResolutionRule"}

:::rules[Choosing where an import lands]{complete}

D1. Every owner has a default album from first-device enrollment onward ([](/design/device-enrollment/#first-device-enrollment)).

D2. Its id is derived once, at account creation, and then stored sealed with the identity key, and never derived again (:rule[design/cryptography/keys#K7]). A device that derived it from a later master key would name a different, empty album.

D3. The current default is a pointer on the server's owner record, and is the stored id until the owner sets it. It is no secret and grants nothing, since a write still needs the album's write capability (invariant 6). The album it names cannot be deleted. A sync brings it to a device, which keeps the last one it read and passes over an album it does not hold.

D4. The first of these that is present wins: the user's pick, the owner's pointer, the default album. The answer is always a container album, is a pure function of its inputs, and names the rule that chose it. An import that maps folders asks it only for the files that are in none (:rule[design/import/pipeline#F1]).

D5 (planned #1454). A row for this source, then a row for this kind of source, come between the pick and the pointer. Both are registers in the library-settings document.

D6 (planned #1454). A source with no row asks once, and the answer becomes its row. An automated import never invents a destination.

:::

#### Scope Grammar (Local Source → Album Mapping)

A **scope** is the identity of an import source: the platform, the kind of source, and a locator chosen to survive a reinstall.

::source{file="capsule-core/src/import/scope.rs" symbol="Scope"}

:::rules[Scopes]{complete}

K1. `scope_id` is the SHA-256 of a domain-separated canonical CBOR array of the three parts, so devices of one platform derive the same id and no locator can be crafted to collide with another.

K2 (planned #1298). The locator is, on iOS, the smart album's subtype name, or a user collection's `localIdentifier`, which is per device and so matches across devices only through a row; on Android the relative path and never `BUCKET_ID`; on desktop the path with symlinks resolved; and on removable media the volume UUID with the relative path. The core takes a locator as given, and no adapter produces one yet.

:::

### Album Order and Recency

:::rules[Album order]{complete}

O1 (planned #1391, #1341). Every native client lists container albums in one order, computed in the library and never by the app. The library computes it today; the apps do not read it yet.

O2. An album ranks by the latest effective capture time ([](/design/metadata/#as-imported-and-user-values)) among its assets that are neither hidden nor trashed. With none, it ranks by its creation time, and with no readable creation time, last. Ties break by ascending `album_id`.

O3. An album another owner shared ranks like the user's own. Views that system albums provide are listed apart.

O4 (planned #1454). Smart and aggregated albums rank by their members.

O5. Recency is a query over the local index and is never stored or synced. Capture times are sealed, so the server cannot compute it. A client without keys, such as the web client, keeps the order of the sync feed.

O6. No viewing history is synced or sent. Anything a "recently viewed" list needs stays on the device.

:::

### System & Smart Albums (Views)

System albums are All, every visible asset, and Trash ([](#recycling)). A smart album is a saved predicate, not built yet ([](/design/organization/smart-albums/)). The aggregated album of a federated group is a view as well ([](/design/federation/albums/)).

:::rules[Views]{complete}

W1. A view is computed on the client from the local index. It is no MLS group, holds no key, owns no asset and is no sharing boundary.

:::

#### Smart-Album Definition Schema

The grammar, its fields and the rules that make two devices agree on membership are on [](/design/organization/smart-albums/#the-predicate). Only its label term is evaluated today.

## Asset Stacking

A stack groups files that are one photograph to the user: a RAW with its JPEG, a burst, a Live Photo. Grouping is best effort, so a wrong guess must cost nothing.

:::rules[Stacks]{complete}

S1. A stack edit writes the `stack_membership` register of each member and signs one `metadata-update` per asset. Leaving is a stamped `None`. It never deletes, rewrites or merges bytes: the best photo is the member whose role is primary.

S2. Every member of a stack is in the same container album, whose key seals the stack's record. A join that would split a stack is refused.

S3. Moving a member to another album removes it from the stack.

S4. An edit of several members is staged and committed as one ([](/design/filesystem/maintenance/#atomic-writes-and-crash-recovery)).

S5. Import detects a RAW with the JPEG of the same name. A file of another program is attached to its photo ([](#attached-files)) and is in no stack. Every type can be stacked by hand.

S6 (planned #1299). Import also detects a motion photo, by its embedded clip, and an edited copy ([](/design/import/pipeline/#scan--extract)). Today only the Google Takeout importer stacks an edited copy, as a custom stack. A Live Photo kept as two files is already detected, as :rule[design/import/pipeline#S7] says.

S7. A stack shows one member. That is the primary. When the primary is in the trash, deleted for good or in another album, it is the first of the other members outside the trash, in the order of :rule[design/import/pipeline#S2]. The primary takes its place again when it is restored. If two registers say primary, the same order decides. Which member is shown is worked out from the registers and the trash, and is written in no record, so every device shows the same one.

:::

### Stack Membership Schema

::source{file="capsule-core/src/sidecar/sidecar_v1.rs" symbol="StackMembership"}

### Stack Types

::source{file="capsule-core/src/domain/stack_type.rs" symbol="StackType"}

:::rules[Types]{complete}

T1. The set is closed, and a new type needs a later-dated `protocol_version`.

T2 (planned #1299). An edited copy, an original with the edited file another app saved beside it, becomes a type.

:::

## Attached Files

Editors and cameras write files beside a photo: `.xmp`, `.dop`, `.pp3`, a voice memo. Their settings are work the user cannot make again, and they mean nothing without the photo. Capsule keeps each as it is and does not read it.

:::rules[Attached files]{complete}

F1. A sidecar is any file whose extension is not that of a picture or a video. It is a signed asset of its own, with its bytes and its name, and its `attached_to` register names the photo. The two are in one container album.

F2. Import attaches `name.ext.suffix` to `name.ext`, and `name.suffix` to the photo `name` of the same folder. The longer form wins. Where several photos have the name, it goes to the RAW, then to a still, then to a video. Case is ignored, but a name in the same case comes first. Where none of these fits, `name.ext.N.suffix` with a number `N` goes to `name.ext` (:rule[F6]). A sidecar can come in a later run than its photo or in an earlier one: an import that finds the two side by side attaches it, when the library holds it under the name it has there.

F3. An attached file is in no timeline, album, search, cull queue or duplicate review while the library has its photo, in the trash or not. One with no photo is shown for itself, so nothing is out of reach.

F4. A photo can have many. Files of one name on one photo are versions: the newest import is current and the older ones are kept.

F5. The files go where the photo goes: to the trash and back, into another album, to the photo kept of two duplicates, and into a backup. A restore leaves in the trash what was put there before the photo. The trash lists each file. A purge takes only what it names. The device that trashes or restores a photo signs that for each of its files, and one that hears of it signs nothing. A file that cannot be written then stays where it is, and the photo goes without it. The run names the file and is partial. Restoring the photo again, or any later write of it on that device, brings the file back, and one that stayed out of the trash follows in the same way. A photo that goes into another album has a copy of the file there, also when another device moved it, from its next write on this one. So has one that stays where it is, when the file's time in the trash is over. The photo is then marked as having got that copy (`copied_files`, :rule[design/metadata#L8]), and no other is made, also after the user deleted the copy and it was purged. Until the photo has the file, neither the file nor any entry the photo has departed from since expires on this device before the photo does, whether the photo is in the trash or not. A file the user moved alone stays, and expires at its own date.

F6. An export of an original writes the current version of each file beside it, under a name that attaches it again. That is its own name wherever it can be, and the XMP that Capsule writes takes another (:rule[design/export#S2]). It is `name.ext.N.suffix` where a file that does not give way has the names of :rule[F2], such as the JSON Capsule writes or a file that an earlier send left in an edit folder. A photo exported in another format leaves without them, because they were written for the original.

F7. The register's value is an open record, so what a later version reads out of a file can be added to it. Nothing is read today.

F8. Another program can write a file under an asset's id in the library, with an extension of its own. The original is the file whose bytes the signed sidecar names, and such a file is never opened for it. A file with other bytes under a name the original can have, with the extension of its recorded file name or one of its media type (`jpg` or `jpeg` for a JPEG), is a damaged original, which a check of the library reports.

:::

## Near-Duplicate Review

Re-saves and resized copies can be found from the synced embeddings. Nothing here is built ([#1289](https://github.com/Capsulsaurus/Capsule/issues/1289)).

:::rules[Review]{complete planned="#1289"}

N1. Assets within the model's near-duplicate distance form a group. Grouping is a pure function of the embeddings, the model and its version, and never groups members of one stack with each other.

N2. The suggested keeper is the largest original, then the one with the most user fields, then the earliest import. The user may choose another.

N3. The group becomes a stack with the keeper as primary, or the others go to trash under the ordinary window. The review never purges.

N4. Before anything is trashed, one atomic batch merges into the keeper: the union of labels and tags, the highest rating, the other distinct captions appended to its caption's superseded log, `gps_user` when every effective location agrees within 10 m, hidden if any was, and a pick if any was. The keeper's album, caption and `capture_timestamp_user` do not change.

:::

## Labels

A user attaches free-form labels to an asset, a region of an image, a stack or an album. Asset and region labels are in the asset's sidecar. A stack's and an album's are each in a signed record of their own, sealed under the album's current key, so album members can read them and nobody else. On the device these records are plaintext, as sidecars are ([](/design/filesystem/client/#threat)).

::source{file="capsule-core/src/sidecar/region.rs" symbol="RegionShape"}

:::rules[Labels]{complete}

L1. A label is a Unicode string, NFC-normalized and trimmed, 1 to 256 bytes, with its case kept. It has no hierarchy and no type.

L2. At every level labels are an OR-set with add-id binding ([](/design/metadata/merge/)), and every change is signed.

L3. User labels and AI tags are separate sets. A suggestion becomes a label only when the user promotes it.

L4. A region is a circle or a rectangle that lies wholly inside the image, in `[0, 1]` coordinates over its display orientation. A circle's radius is a fraction of the shorter side, so it stays round at every aspect ratio and size.

L5. A region has a UUIDv7 (on an entry, one copied from another entry has the UUIDv5 of :rule[A8], so that every device derives it alike) and its own label set. Its deletion is final: the tombstone absorbs every concurrent or later edit, and the id is not reused. Two live writes keep the later shape and both label sets.

L6. The stack and album records follow the sidecar's rules: version first, unknown keys kept under the signature, and only fields that merge. The album record also carries the album's name, a register under the label rule, at creation and at every rename. How long the album keeps deleted photos is in it from creation and never changes (:rule[design/organization/deletion#T2]); where two copies differ, the longer time holds.

L7. A backup carries each album and stack record sealed under its album key, so a restored library recovers names and labels.

L8. Leaving the library, regions are removed unless the user opts in for that one export, since they can name people. Other labels follow the rule for captions ([](/design/metadata/privacy/)).

L9. A label term matches at any level attached to the asset: its own, its live regions', its current stack's and its album's. A deleted region never matches, nor does a stack the asset has left.

:::

## Culling

Culling is a pass over new photos that marks what to keep. The mark is `pick`, `neutral` or `reject`, in the sidecar, and is independent of the star rating. `pick` means reviewed and kept. `reject` means to the trash. `neutral` is no flag: the photo is still to review.

A whole album or a run of videos is marked in one command, and that can take in more photos than anyone looks at. So such a mark never replaces a decision made before, unless the user asks for it.

::source{file="capsule-core/src/culling.rs" symbol="GroupCullState"}

:::rules[Culling]{complete}

U1. The flag is a register on the asset, `neutral` when absent, and merges like any other. An import can start its assets with one (:rule[design/import/pipeline#F5]). Flagging never touches bytes and is reversible.

U2. A stack has no flag. Its state is derived from its members, and flagging a collapsed stack flags each member.

U3. The only destructive step moves the rejects to trash, under the ordinary retention window.

U4. One flag can be given to a selection: photos by id, albums, a search, a range of days, or what an import run added. Each photo is flagged with its stack. By default only photos without a flag change, and the user can ask to replace the flags of the others. A hidden or trashed photo is not selected, except that a hidden one can be given by its id. A search that was not read as written flags nothing, because it may find other photos than were meant.

U5. What a flag or a sweep would change can be listed first, and a change of more than 200 photos waits until the user confirms the number.

U6. Flags for many photos, and the sweep, are written in bounded batches, each as one, and a stack is never split between two. A run that is cut off leaves whole batches. A flag that is already set is not written again, so the same run again does only what is left.

U7. A pass from picture to picture shows a decision at once, and the decisions are written in the order they were given, away from the thread that draws. One is shown as saved only once it is on disk, so a crash or a kill loses none that was shown as saved. A write that fails puts back what is stored, unless a later decision was given meanwhile.

U8. Undo takes back the newest decision of the pass and returns to its photo, for a range to the first that has not gone to the trash since. Every photo the decision changed gets its earlier flag, or its earlier stars, again, the members of its stack that were not in view too, except one that was changed since.

U9. A pass goes on while an import runs in the same app. The import lets it write between two files (:rule[design/import/pipeline#E7]).

U10. A decision of the pass is one flag, or a number of stars from none to five, for the photo in view or for a range at once. Neither changes the other. A flag for a collapsed stack reaches each member (:rule[U2]), and stars reach its cover alone, because they choose the one photo to edit or post.

:::

The Rust clients share one implementation of the pass and of the writes behind it, `capsule-app`, so the rules hold for each of them. The Swift app and the Android app have their own.

### Culling UI

The Apple surface has the keys and the accessibility actions, but its accessibility audit still makes exclusions, and not every client has been checked against these rules. On Linux the surface is the app's grid and its page of one photo ([](/design/clients/#the-linux-app)); the TUI has none, and `capsule cull` sets the same flags from a script.

Nothing in the Linux app asks for a review. A photo without a flag looks like any other, and the same keys work wherever photos are shown, so there is no mode to enter. GTK gives a widget no accessibility actions beside its own, so there each verdict is a button with a name that acts on the photo in view, and each flag has a sign of its own, a tick or a cross.

:::rules[The culling surface]{complete planned="#393, #1341"}

V1. With a hardware keyboard the whole pass works without a pointer: one key each for pick, neutral, reject, next, previous, expanding and collapsing a stack, and the reject sweep. A verdict advances to the next asset, and the bindings are discoverable in the platform's usual way.

V2. Each verdict is an accessibility action on the focused asset, never only a gesture. The flag and the position in the pass are announced, and a flag is never shown by colour alone.

V3. The surface passes the platform's automated accessibility audit with no exclusions before it ships. GTK has no such audit. There, tests assert the role, the name and the state of every control on the surface through GTK's own accessibility assertions, with no exclusions, before a release carries the app.

V4. In the Linux app a sweep starts from the list of the rejects, where each photo stands alone, also one of a stack, so that what goes to the trash has been in view. It asks with their number before any goes. The list a pass goes through can be limited by flag, stars and type, within an album, a month or a search, and a photo stays in it when its flag changes, until a list is chosen again.

:::

## Hidden Assets

:::rules[Hiding]{complete}

H1. A hidden asset, a sidecar register that is visible when absent, is left out of every default view and appears only in the Hidden view, behind fresh local authentication (:rule[design/local-gallery#SR1]).

H2. Hiding is neither deletion nor access control: the asset keeps its album and keeps syncing.

H3. Hiding, trashing or restoring a collapsed stack applies to every file in it, written as one: a failure or a crash leaves all of them as they were. What would change can be listed first, and a change of more than 200 files waits until the user confirms the number. The command-line client does this (`capsule stack`). A stack member whose time in the trash is over is left out, and does not keep the others from coming back.

H3.1 (planned #1836). The apps do the same.

H4. Each file's change is a signed record of its own and reaches other devices one by one, so for a moment another device has only part of a stack marked hidden. Nothing is signed for what another device did: if one that knows no :rule[H5] trashes or moves the only marked file, the others are shown here again. When a hidden asset arrives in a stack that is here, the index takes the others for hidden at the next open.

H5. A stack is hidden as a whole. A file counts as hidden when any file of its stack that is not in the trash is marked so, and every view, export and share link asks for that. A file that joins a hidden stack, such as a RAW imported after its JPEG was hidden, is marked in the same write, and a hidden photo that is stacked with others hides them. Until its stack is known, a new file is shown. When a file leaves a hidden stack, or goes to the trash or to another album, every file of the stack is marked in the same write, so the mark is not lost with it. A hidden file that is restored hides its stack again. A file that cannot be edited here gets no mark and counts as hidden while another of its stack is.

:::

## Recycling

Delete moves an asset to trash and destroys nothing ([](/design/organization/deletion/)).

### Deletion State Machine

Live, trashed and purged, and the one signed record behind each move: [](/design/organization/deletion/#states).

### Retention Window

The signed window, counted from the server's receipt of the delete, which no server setting can shorten: [](/design/organization/deletion/#retention).

## Validation

- Default album and scopes: `capsule-core/src/import/default_album/tests.rs::explicit_pick_wins`, `capsule-core/src/import/default_album/tests.rs::unbound_context_is_refused`, `capsule-core/src/import/scope/tests.rs::separator_in_locator_cannot_forge_another_scope`.
- Attached files: :rule[F1], :rule[F2] and :rule[F3]: `capsule-core/src/import/group/tests.rs`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_is_attached_to_the_photo_it_is_named_after_and_not_shown`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_that_comes_in_another_run_than_its_photo_is_attached`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_is_attached_to_a_photo_of_its_album_only`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_whose_photo_is_gone_is_shown`. :rule[F4]: `capsule-library/src/lifecycle/attachments/tests.rs::a_newer_version_is_current_and_the_older_is_kept`. :rule[F5]: `capsule-library/src/lifecycle/attachments/tests.rs::files_follow_their_photo_to_the_trash_and_back`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_in_the_trash_is_named_and_comes_back_later`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_in_the_trash_goes_into_another_album`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_in_the_trash_is_missed_where_another_device_moved_the_photo`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_that_cannot_be_copied_is_named_where_its_photo_went`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_in_the_trash_outlasts_every_sweep_after_three_moves`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_whose_time_is_over_waits_for_its_photo`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_in_the_trash_waits_for_a_photo_that_is_there_too`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_that_was_deleted_alone_does_not_wait_for_its_photo`, `capsule-library/src/lifecycle/attachments/tests.rs::a_copy_that_was_deleted_is_not_made_again`, `capsule-library/src/lifecycle/attachments/tests.rs::a_copy_in_the_same_album_that_was_deleted_is_not_made_again`, `capsule-library/src/lifecycle/attachments/tests.rs::a_copy_without_a_mark_is_marked_by_the_next_write`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_in_the_trash_goes_to_the_photo_that_is_kept`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_left_out_of_the_trash_is_named_and_follows_later`, `capsule-library/src/lifecycle/attachments/tests.rs::a_write_of_a_photo_moves_no_file_the_user_moved`, `capsule-cli/src/remote/tests.rs::a_trash_run_names_a_file_that_stays_and_takes_it_along_later`, `capsule-library/src/lifecycle/attachments/tests.rs::files_go_with_their_photo_to_another_album`, `capsule-library/src/lifecycle/attachments/tests.rs::the_kept_duplicate_takes_the_files_of_the_other`, `capsule-library/src/lifecycle/attachments/tests.rs::a_device_that_hears_of_a_delete_signs_none_for_the_files`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_added_to_an_album_by_itself_is_added_once`, `capsule-library/src/lifecycle/attachments/tests.rs::a_backup_a_reopen_and_a_rebuild_keep_the_files`. :rule[F6]: `capsule-library/src/lifecycle/attachments/tests.rs::an_export_writes_the_files_beside_their_photo_and_an_import_takes_them_back`, `capsule-library/src/lifecycle/attachments/tests.rs::an_exported_xmp_is_attached_again_beside_capsules_own`, `capsule-library/src/lifecycle/attachments/tests.rs::a_file_of_a_hidden_photo_does_not_leave`. :rule[F7]: `capsule-core/src/sidecar/sidecar_v1/tests.rs::an_attachment_keeps_what_a_later_version_says_of_the_file`. :rule[F8]: `capsule-library/src/lifecycle/attachments/tests.rs::a_stray_file_is_never_opened_as_the_original`, `capsule-library/src/lifecycle/attachments/tests.rs::a_stray_file_alone_is_not_the_original`, `capsule-library/src/lifecycle/open/tests.rs::a_damaged_original_whose_title_has_another_extension_is_reported`.
- Several albums: :rule[E1], :rule[E2] and :rule[E4]: `capsule-library/src/lifecycle/entries/tests.rs::a_photo_in_a_second_album_is_the_same_stored_original`, `capsule-library/src/lifecycle/entries/tests.rs::metadata_starts_the_same_and_is_edited_apart`. :rule[E3]: `capsule-server/tests/upload.rs::a_photo_in_a_second_album_takes_the_original_the_server_holds`, `capsule-server/tests/upload.rs::an_original_of_an_album_the_uploader_cannot_write_is_not_taken`, `capsule-e2e/tests/case_24_photo_in_two_albums.rs::e2e_case_24_a_photo_in_a_second_album_is_not_sent_again`. :rule[E5]: `capsule-cli/tests/json_contract.rs::album_add_json_puts_a_photo_in_a_second_album_once`. :rule[E6]: `capsule-library/src/lifecycle/entries/tests.rs::purging_one_entry_leaves_the_others`.
- What a stack shows: :rule[S7]: `capsule-library/src/stacks/tests.rs::a_stack_shows_its_first_member_outside_the_trash`, `capsule-library/src/stacks/tests.rs::a_sweep_and_an_emptied_trash_leave_nobody_behind`, `capsule-library/src/stacks/tests.rs::a_member_that_leaves_hides_nobody`, `capsule-library/src/stacks/tests.rs::a_restore_beside_a_newer_primary_shows_one`, `capsule-library/src/stacks/tests.rs::an_open_puts_right_what_an_earlier_build_showed`.
- Moves: :rule[A4], :rule[A6] and :rule[S3]: `capsule-library/src/lifecycle/entries/tests.rs::a_move_leaves_a_signed_departure_that_names_no_album`, `capsule-library/src/lifecycle/entries/tests.rs::an_entry_whose_row_is_refused_is_in_its_album_all_the_same`, `capsule-library/src/lifecycle/entries/tests.rs::a_departed_asset_is_shown_in_the_trash_only_when_it_is_the_last_entry`, `capsule-library/src/lifecycle/entries/carry/tests.rs::an_entry_made_from_a_third_album_keeps_all_it_says`, `capsule-library/src/lifecycle/entries/carry/tests.rs::a_move_to_an_entry_from_elsewhere_names_what_that_one_does_not_say`, `capsule-cli/tests/json_contract.rs::album_move_json_says_that_a_photo_went_to_the_trash_and_what_with_it`, `capsule-library/src/lifecycle/entries/tests.rs::a_move_from_an_album_this_device_cannot_write_to_changes_nothing`. :rule[A7]: `capsule-library/src/lifecycle/entries/carry/tests.rs::an_edit_between_the_steps_of_a_move_goes_with_the_photo`, `capsule-library/src/lifecycle/entries/carry/tests.rs::a_cut_at_every_write_leaves_the_edit_with_the_photo`, `capsule-library/src/lifecycle/entries/carry/tests.rs::an_edit_accepted_before_the_departure_goes_with_the_photo`, `capsule-library/src/lifecycle/entries/carry/tests.rs::an_edit_made_before_hearing_of_the_departure_goes_with_the_photo`, `capsule-library/src/lifecycle/entries/carry/tests.rs::a_departure_made_again_and_its_edit_land_together`, `capsule-library/src/lifecycle/entries/carry/tests.rs::an_unrelated_edit_elsewhere_brings_back_nothing_removed_from_the_entry`, `capsule-library/src/lifecycle/entries/carry/tests.rs::what_is_added_again_after_a_removal_is_taken_again`, `capsule-core/src/sidecar/entry/tests.rs::a_later_rating_of_the_source_never_takes_the_entrys_own_down`, `capsule-core/src/sidecar/entry/tests.rs::a_rating_taken_apart_from_the_entrys_own_does_not_replace_it`, `capsule-core/src/sidecar/entry/tests.rs::a_raised_rating_does_not_replace_a_higher_one_written_apart`, `capsule-core/src/sidecar/entry/tests.rs::of_two_raised_ratings_the_one_that_knew_the_other_stands`, `capsule-library/src/lifecycle/entries/carry/tests/model.rs::a_rating_never_falls_below_the_latest_that_was_given_on_the_entry`, and over random histories of three devices and three albums `capsule-library/src/lifecycle/entries/carry/tests/model.rs::a_moved_photo_keeps_every_edit_and_takes_back_no_removal`. :rule[A8]: `capsule-core/src/sidecar/entry/tests.rs::an_entry_tells_nothing_of_the_album_it_came_from`, `capsule-core/src/sidecar/entry/tests.rs::what_an_entry_records_cannot_be_guessed_at`, `capsule-core/src/sidecar/entry/tests.rs::a_taken_value_never_ends_on_top_of_the_entrys_own`.
- The owner's default: :rule[D3]: `capsule-server/src/album/conformance.rs::a_default_album_is_one_of_the_owners`, `capsule-library/src/lifecycle/default_album/tests.rs::the_owners_album_is_kept_and_yields_to_a_pick_and_to_one_not_held`.
- Whole stacks: :rule[H3]: `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_member_stands_for_its_whole_stack`, `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_whole_stack_goes_or_none_of_it_does`, `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_member_past_its_time_does_not_block_the_stack`, `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_change_over_the_cap_waits_for_confirmation`, `capsule-cli/tests/json_contract.rs::stack_json_changes_every_member_and_shows_it_first`.
- Order: `capsule-library/src/db/album_order/tests.rs::an_album_ranks_by_its_latest_capture`, `capsule-library/src/db/album_order/tests.rs::ties_break_by_ascending_album_id`.
- Labels and regions: `capsule-library/src/lifecycle/organize/tests.rs::stack_labels_live_in_the_record_and_members_share_one_album`, `capsule-library/src/lifecycle/rebase/tests.rs::two_devices_edit_apart_and_converge`, `capsule-core/src/sidecar/region/tests.rs::a_delete_absorbs_a_deeper_edit`, `capsule-core/src/sidecar/smart_album/tests.rs::ignores_a_stack_the_asset_does_not_belong_to`.
- Culling many photos: :rule[U4]: `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_selection_flags_whole_stacks_and_keeps_other_flags`, `capsule-library/src/lifecycle/organize/bulk/tests.rs::every_selection_takes_in_what_it_names_and_nothing_hidden_or_trashed`, `capsule-cli/tests/json_contract.rs::cull_json_marks_what_each_selector_chooses`, `capsule-cli/tests/json_contract.rs::cull_json_refuses_a_selection_that_is_not_what_was_meant`. :rule[U5]: `capsule-cli/tests/json_contract.rs::cull_json_marks_whole_stacks_and_shows_it_first`, `capsule-cli/tests/cull_round_trip.rs::a_killed_run_leaves_whole_batches_and_the_same_command_finishes`. :rule[U6]: that last test, `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_cut_leaves_whole_batches_and_the_same_run_again_finishes`, `capsule-library/src/lifecycle/organize/bulk/tests.rs::a_stack_is_never_split_between_batches`.
- The pass: :rule[U7]: `capsule-app/tests/kill.rs::every_flag_said_to_be_saved_survives_a_kill`, `capsule-app/src/session/tests.rs::verdicts_are_written_in_order_and_stay`, `capsule-app/src/session/tests.rs::a_flag_that_failed_at_the_index_is_told_and_can_be_undone`, `capsule-app/src/pass/tests.rs::a_failed_write_puts_back_what_is_stored_and_no_unwritten_verdict`, `capsule-desktop/src/window/gallery/tests.rs::a_flag_that_failed_is_taken_back_and_not_called_saved`, `capsule-desktop/src/window/gallery/tests.rs::a_flag_that_fails_while_the_library_closes_is_told_on_the_first_page`. :rule[U8]: `capsule-app/src/session/tests.rs::a_stack_is_written_whole_and_undone_whole`, `capsule-app/src/session/tests.rs::an_undo_leaves_a_flag_that_was_changed_since`, `capsule-app/src/pass/tests.rs::undo_puts_the_flag_back_and_returns_to_the_photo`, `capsule-app/src/pass/tests.rs::undoing_a_range_whose_first_photo_was_swept_leads_to_one_that_is_left`. :rule[U9]: `capsule-app/src/session/tests.rs::a_pass_goes_on_while_an_import_runs`, `capsule-app/tests/kill.rs::so_does_every_flag_saved_while_an_import_runs`. :rule[U10]: `capsule-app/src/pass/tests.rs::stars_and_a_flag_stand_beside_each_other_and_are_undone_apart`, `capsule-app/src/pass/tests.rs::stars_on_a_collapsed_stack_are_its_covers`, `capsule-app/src/pass/tests.rs::a_range_is_flagged_as_one_decision_with_its_stacks_whole`, `capsule-app/src/session/tests.rs::a_range_is_written_and_undone_as_one`.
- The culling surface, on Linux: :rule[V1]: `capsule-desktop/src/keys/tests.rs::every_verb_has_one_key_of_its_own`, `capsule-desktop/tests/smoke.rs::photos_are_culled_by_key_in_the_grid_and_one_at_a_time`. :rule[V2]: `capsule-desktop/tests/smoke.rs::every_verb_has_a_button_with_its_name_on_both_pages`, `capsule-desktop/tests/accessibility.rs::every_control_of_one_photo_is_told_and_where_the_user_came_to_is_announced`. :rule[V3]: `capsule-desktop/tests/accessibility.rs::a_stack_that_is_opened_or_closed_on_its_page_is_counted_in_the_name`, `capsule-desktop/tests/accessibility.rs::every_control_of_the_grid_and_its_bar_has_a_role_a_name_and_a_state`, `capsule-desktop/tests/accessibility.rs::every_choice_of_stars_and_of_the_filter_is_told_with_what_is_chosen`, `capsule-desktop/tests/accessibility.rs::the_question_before_a_sweep_and_the_word_after_it_are_told`, `capsule-desktop/tests/accessibility.rs::the_question_before_many_photos_change_is_told`, `capsule-desktop/tests/accessibility.rs::the_list_of_the_keys_names_each_with_its_key`. :rule[V4]: `capsule-desktop/src/browse/tests.rs::a_filter_leaves_what_it_names_and_a_stack_whole`, `capsule-desktop/src/browse/tests.rs::the_rejects_are_listed_one_by_one_and_leave_every_list_when_swept`, `capsule-desktop/tests/smoke.rs::a_range_is_rejected_at_once_and_the_rejects_are_looked_through_before_they_go`.
- Culling and hiding: `capsule-library/src/lifecycle/organize/tests.rs::cull_flag_filter_sweep_loop_round_trips`, `capsule-library/src/lifecycle/organize/tests.rs::hidden_written_through_the_api_leaves_default_views_and_survives_rebuild`. :rule[H5]: `capsule-library/src/import/executor/tests.rs::a_file_that_joins_a_hidden_photo_is_hidden_with_it`, `capsule-library/src/lifecycle/organize/tests.rs::a_stack_of_which_one_file_is_marked_counts_as_hidden`, `capsule-library/src/lifecycle/organize/tests.rs::a_stack_stays_hidden_without_the_file_that_was_marked`, `capsule-library/src/lifecycle/organize/tests.rs::a_restore_and_a_hidden_stack_go_together`, `capsule-library/src/lifecycle/organize/tests.rs::an_open_sets_the_hidden_rows_of_a_stack_right`, `capsule-library/src/export/tests.rs::a_file_of_a_hidden_stack_stays_too`.
- Not tested: an interruption between the members of a stack edit. Near-duplicate review has no code. Its tests must show the merge applied before any trash, and no purge.

## Gaps

album members over MLS [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787), library settings [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454), motion photos and edited copies [#1299](https://github.com/Capsulsaurus/Capsule/issues/1299), whole-stack verbs in the apps [#1836](https://github.com/Capsulsaurus/Capsule/issues/1836), culling audit [#393](https://github.com/Capsulsaurus/Capsule/issues/393).
