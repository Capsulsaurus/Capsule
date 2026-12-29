---
title: Import — Camera Import
description: Receiving photos from a camera over PTP/IP, with integrity checks the protocol does not have
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:f821f80e297e936b55458eb9ea9fba5402d4053ee06ed41f4478b8228a93a9d2
  basis: sha256:e249084e7b7cfc88dbb64dfa65a126267f0824d70741d276540107472fe4eb6e
governs:
  - capsule-library/src/import/camera
  - ptpip-rs/src
  - capsule-cli/src/camera_discovery.rs
  - capsule-cli/src/camera_import.rs
  - capsule-cli/src/camera_pairing.rs
---

A camera on the network offers its card over PTP/IP (ISO 15740). Importing from it directly saves the card reader, but the protocol has no checksum, a session can end at any time, and the photos on the card may be the only copies. This page is how a camera becomes an ordinary import source.

## Threat

PTP/IP runs over plain TCP and **is neither encrypted nor authenticated**. Anyone on that network can read the transfer or alter it, and can pose as the camera. The checks below catch corruption and confusion between objects. They do not catch an attacker on the network who sends well-formed bytes. Use a network you trust.

A camera also chooses file names and object handles, and neither is trusted.

## The Camera Is a Source Adapter

The adapter first copies every object to a staging root on the device, then hands that root to [](/design/import/pipeline/#scan--extract) as a card reader's files would be. Grouping, planning, execution and upload are unchanged. Vendor extensions stay inside the protocol crate: one is chosen from the camera's `DeviceInfo` and runs once after the session opens. Sony's is the only one, and any other camera gets standard PTP.

```mermaid title="Receiving one object"
flowchart TB
    have{"Same object<br/>already staged?"} -->|yes| next["Next object"]:::client
    have -->|no| part{"Partial file whose<br/>prefix still hashes?"}
    part -->|yes| cont["Continue from<br/>the checkpoint"]:::client
    part -->|no| start["Receive from<br/>the first byte"]:::client
    cont --> check{"Size as declared, and<br/>read-back equals receipt?"}
    start --> check
    check -->|yes| staged["Staged"]:::accent
    check -->|no| fail["Fail this object"]:::store
```

:::rules[Contract]{complete}

C1. Enumeration is deterministic: by storage id, then object handle, then capture date.

C2. Re-import is prevented by the import's content hash (:rule[design/import/pipeline#P2]). The adapter keeps no record of what it has seen.

C3. Every object is hashed as it arrives, its staged bytes are read back and must hash to the same digest, and a byte count other than the camera declared fails the object. The staged file that matched is the one planned and signed, so corruption fails before signing.

C4. A transfer resumes per object, where the camera supports partial transfer. A partial file continues only for the same handle, folder, name, size and capture date, since handles hold for one session only, and only from a prefix that was synced to disk and still hashes to its recorded digest.

C5. An object already staged is not fetched again. "Already staged" means that the identity recorded beside the file matches, so a different object that reuses a name, as after a reformat, is received beside it and overwrites nothing.

C6. Staged objects keep the camera's names, in one directory per camera folder. A name that is invalid on any supported platform is repaired. Objects still arriving are outside the scanned tree.

C7. An object the camera refuses, a record that cannot be read and a storage that will not list are reported, and the run continues. A lost connection or a failing local disk ends the run and keeps what was staged.

C8. The adapter never changes the camera's storage. Deletion after import, if it is ever added, must pass the gate in [](/design/transfer/durability/#verify-before-destroy).

:::

## Pairing and the Session

:::rules[Pairing]{complete}

P1. A client presents one initiator GUID and name to every camera, created on first use and kept in client-local config, never in a library. Cameras remember the GUID, so it survives runs and renames.

P2. The GUID is a random UUIDv4, since every camera the client meets sees it.

P3. An unreadable identity file is an error and is never silently replaced.

P4. The event channel has its own reader for as long as the session is open. Every keep-alive probe is answered, so a camera does not drop a client in a long transfer, and every event is logged. A failing event channel ends only its reader.

P5. Each camera has its own staging root under the library, named from its manufacturer, model and serial number, so a run resumes only that camera's objects. Staged objects stay after the import, so the next run fetches only new ones.

:::

## Discovery

A camera that offers PTP/IP advertises `_ptp._tcp` over mDNS. A person can also give an address, and the port defaults to 15740.

:::rules[Discovery]{complete}

D1. A client browses for a bounded window and never waits open-ended. An empty window is an answer and not a failure.

D2. Each answering instance is offered once, with its host, one address and its port: an IPv4 address if it has one, else a routable IPv6 address. One that withdraws inside the window, or has no other address than a link-local IPv6 one, is not offered, since the address must be one a person can pass back.

D3. The list is ordered by instance name, then address.

D4. An import given no address takes the one camera found. With none or several it refuses and names what answered. It never guesses.

:::

## The CLI Flow

`capsule camera discover`, `capsule camera import` and `capsule camera identity` are the reference client, and their options are in the CLI reference ([](/reference/cli/)).

:::rules[Commands]{complete}

F1. `discover` lists each camera's name, host, address and port, within a window the user may set up to 60 seconds.

F2. `import` receives into the staging root, reports everything the camera would not hand over, then runs the same import path as `capsule import`. When anything stayed on the camera the run ends as a partial one, so a script never takes it for a full copy.

F3. `identity` shows the pairing identity, creating it on first use, and can rename it.

F4. Each has a `--json` form that prints one document. That of `import` holds the camera, the discovery answer it was chosen from, the identity presented, every failure, the import report and the event tally.

:::

## Validation

- Integrity: `capsule-library/src/import/camera/tests.rs::staged_bytes_that_do_not_rehash_to_the_receipt_fail_the_object`, `capsule-library/src/import/camera/tests.rs::a_short_transfer_fails_the_object_and_leaves_nothing_staged`, `capsule-library/src/import/camera/tests.rs::a_partial_prefix_corrupted_since_its_checkpoint_restarts_the_object`.
- The command: `capsule-cli/tests/camera_import.rs::an_object_the_camera_refuses_makes_the_import_a_partial_one`, `capsule-cli/tests/camera_import.rs::a_camera_that_is_lost_or_absent_is_unreachable`.
- Identity and loss: `capsule-library/src/import/camera/tests.rs::a_new_object_under_a_staged_name_is_received_beside_the_old_one`, `capsule-library/src/import/camera/tests.rs::a_refused_object_is_a_failure_and_the_run_continues`, `capsule-library/src/import/camera/staging/tests.rs::hostile_names_fall_back_to_the_handle`.
- Session and discovery: `ptpip-rs/src/session/tests.rs::probe_during_a_transaction_is_answered`, `capsule-cli/src/camera_discovery/tests.rs::an_import_never_guesses_between_cameras`, `capsule-cli/src/camera_pairing/tests.rs::a_corrupt_file_is_an_error_never_a_fresh_identity`.
- End to end against a scripted camera: `capsule-cli/tests/camera_import.rs::a_camera_is_imported_under_a_stable_identity_and_a_second_run_fetches_nothing`.
- Not tested: a physical camera in automation.

## Gaps

None.
