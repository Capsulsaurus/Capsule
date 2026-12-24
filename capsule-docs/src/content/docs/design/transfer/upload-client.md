---
title: Upload Client
description: How a client recovers an interrupted upload, guards its source, sizes chunks, stages tiers and queues work across servers
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:153977e1870551185a314c79b11a0693ad8e21b188be34de6144084131ed0b8a
  basis: sha256:873302533c33179151a45c2a9c828fba53f092c413cc80646eb08e4812bc6966
governs:
  - capsule-sdk/src/upload.rs
  - capsule-sdk/src/upload
  - capsule-sdk/src/staged.rs
  - capsule-sdk/src/push.rs
  - capsule-core/src/import/upload.rs
  - capsule-library/src/lifecycle/reseal.rs
  - capsule-library/src/lifecycle/upload.rs
---

The server's half of an upload is strict and passive. Everything adaptive is the client's: what to send next, when to wait, when to give up, and what never to send at all. This page is that half; the protocol it drives is [](/design/transfer/upload/).

## Threat

The dangerous failure here is cryptographic. An original is encrypted as it is read, under a nonce prefix fixed when the bundle was built. If the file changes and a range already sent is read and sealed again, two different plaintexts exist under one nonce and the encryption of that range is broken. So the client must never re-send a range unless it knows the source is unchanged, even when that means failing an upload that would have worked.

The other failures are ordinary: a server that never stops failing, or answers that never come back. Every wait is therefore charged to a budget.

## Design

```mermaid title="One upload transfer"
flowchart TB
    state["Read the committed set<br/>(create or HEAD)"]:::server --> gap["Plan the lowest gap"]:::client
    gap --> same{"Source unchanged?"}:::accent
    same -->|no| stop["source_changed:<br/>send nothing more"]:::store
    same -->|yes| send["Seal and send ranges"]:::client
    send -->|accepted| done{"All committed?"}
    send -->|refused or lost| wait["Wait, charge the budget"]:::client --> state
    done -->|no| gap
    done -->|yes| poll["Poll HEAD for the outcome"]:::server
```

## Idempotency and Resumption

The client re-plans from the committed set it reads, never from its own record of what it sent.

| Code                                                                     | Action                                                                                                                    |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| `error.upload.range_conflict`                                            | Re-plan from the committed set it carries, or `HEAD`, after its `Retry-After`                                             |
| `error.upload.too_fragmented`                                            | Let ranges in flight finish, wait, re-plan from the lowest gap                                                            |
| `error.upload.too_many_in_flight`                                        | Wait, then narrow the session's window                                                                                    |
| `error.upload.content_hash_mismatch`                                     | Source changed: fail the blob and cancel. Affirmed unchanged: re-create once. Not affirmable: fail and send nothing again |
| a lost answer                                                            | Read `HEAD` before sending anything                                                                                       |
| `error.upload.session_not_found`, or `404` on `HEAD`                     | Re-create the session, restart the blob                                                                                   |
| `error.upload.checksum_mismatch`                                         | Re-send the same chunk                                                                                                    |
| `error.upload.chunk_timeout`                                             | Re-send the same offset with a shorter range                                                                              |
| `error.upload.duplicate_blob`                                            | Resolve as a merge                                                                                                        |
| `error.upload.replace_incomplete`                                        | Upload the rest of the bundle, retry the manifest                                                                         |
| `error.upload.stale_revival`                                             | Re-read the asset and rebase                                                                                              |
| `error.upload.nonce_reused`                                              | Fail the blob; seal the original again under a fresh prefix                                                               |
| `error.protocol.version_unsupported`                                     | Stop; prompt to update                                                                                                    |
| `error.quota.exceeded`, `error.quota.suspended`                          | Pause; show the remediable state                                                                                          |
| `error.upload.rate_limited`, `unavailable`, `storage_full`               | Back off, then resume from `HEAD`                                                                                         |
| `error.upload.storage_failed`                                            | Back off, re-create the session, restart the blob (:rule[R7])                                                             |
| `error.upload.storage_inconsistent`, and any other `5xx`, `408` or `425` | Back off, then resume from `HEAD`                                                                                         |
| other `4xx`                                                              | Fail the blob; never retry unchanged                                                                                      |

:::rules[Recovery]{complete}

R1. Every non-success answer is classified before anything is retried ([](/design/networking-adverse/#retry-policy-classes)). A code with a row above takes that row's action whatever its status; any other is classified by its status. A finalization that failed with a code that asks for a wait is waited out, then the session is re-created.

R2. Every wait charges the transfer's recovery cap and its lane's shared retry budget, so a server that never stops failing ends the transfer with its last status and code.

R3. With several ranges in flight, an action that waits, reads `HEAD` or re-creates the session is taken once every one has returned, and ranges refused together share one wait.

R4. Answers only grow what the client believes is committed, until a `HEAD` restates it. A session that never reported completion is read from `HEAD` before it is called complete, so a range the server lost is sent again.

R5. Each `HEAD` reporting less than was acknowledged costs one recovery from a budget that progress does not refill.

R6. A chunk answered with a `5xx` may have been kept, so its wait resumes from `HEAD`, never from the client's own offset.

R7. `error.upload.storage_failed` backs off, then re-creates the session and restarts the blob, charging the recovery budget.

R8 (planned #1481). A courier answered `error.upload.handoff_closed` stops, and keeps its copy until it fetches custody of every member itself ([](/design/peering/#delegation)).

:::

### Source Guards

:::rules[Source guards]{complete}

G1. The source's identity (size, modification time, file id, recorded when the bundle was built) is checked before each window is read and again after an original's window is sealed. A change ends the blob as `error.upload.source_changed` and cancels its session.

G2. An original's read also re-derives every whole STREAM chunk it touches and compares each tag with the one its bundle recorded. A mismatch ends the blob before any of that read is sent.

G3. A range overlapping bytes already read is read again only when the check just before it affirms the source is unchanged. A source that cannot affirm it ends the blob.

:::

### Re-Sealing a Refused Create

An asset imported offline can be sealed under an epoch its album has since left. The server refuses it permanently ([](/design/transfer/upload/#stale-epoch-create)), and the client must not strand the photo.

:::rules[Re-seal]{complete}

E1. The client re-seals the create at the album's current epoch and pushes it again, once. A second refusal fails the push.

E2. Only a lone, unpublished, key-derived `create` is re-sealed: the refusal is of its provenance blob, its chain holds no later record, and the library holds no receipt for it.

E3. Everything sealed under the old epoch is sealed again with fresh nonces, derivatives as fresh chains. No prefix or nonce the asset has spent is drawn again, and nothing sealed under the old epoch stays reachable.

E4. The new genesis keeps the file id and verifies before anything is written. The device that re-seals signs both the record and the sidecar, whichever device made the create, because a reader refuses a sidecar signed by anyone but its record's signer (:rule[design/metadata#P4]).

E5. A push first takes the epochs another device opened from the album's escrow (:rule[design/cryptography/album-keys#R6]), so a device that was behind can re-seal in the same run. While the newer key has not come, the asset is reported as failed, its original stays local and untouched, and each later push tries it again.

:::

## Adaptive Chunk Sizing

:::rules[Chunk size]{complete}

A1. The client starts from the advised size clamped to its own bounds, sizes a chunk to finish within a target duration at the goodput it measures (shorter on an adverse link), and keeps every size on the 4 KiB grid.

A2. After `error.upload.chunk_timeout` it does not grow again until a run of successes shows the link recovered.

A3. It fills the lowest gap first, so within its window it never meets the fragment bound.

:::

## Upload Tiering (Staged Uploads)

On a metered plan what matters most is that the _index_ of what exists leaves the device. The per-device policy orders sessions: `full` opens all of a bundle at once, and `staged` opens them in tiers.

| Tier              | Roles                           | Opens when                  |
| ----------------- | ------------------------------- | --------------------------- |
| **T0 — index**    | provenance and metadata         | the index tier is admitted  |
| **T1 — preview**  | derivatives and their manifests | bulk transfers are admitted |
| **T2 — original** | original                        | bulk transfers are admitted |

:::rules[Staged uploads]{complete}

U1. Staged sessions open strictly in tier order, and the open tiers are always a prefix of the ladder. T0 is exactly what makes an asset visible.

U2. A staged asset keeps its local original until T2 has custody ([](/design/transfer/durability/#verify-before-destroy)).

U3. Staged and streaming import are mutually exclusive per import; the planner rejects both together ([](/design/import/pipeline/#import-upload-streaming-mode)).

U4 (planned #1698). Deleting an asset whose upload has not finished cancels every open session listed for it and opens no pending tier, before its `delete` is sent ([](/design/organization/#deletion-state-machine)). A session already finalizing is not a failure: the `delete` supersedes the create it completes. Only the CLI cancels them.

U5. Resume re-derives what is left from server truth, never from client state. The blobs the server holds come from the feed, or for the assets of one push from its storage verdict. A session still open is found by creating it again: the server answers the live session for the same blob, and `HEAD` answers the ranges it has.

:::

## Queueing Across Servers

A device keeps one **lane** per server it is signed in to. An album has exactly one home server, which takes every write to it, so an asset is queued only there.

:::rules[Lanes]{complete}

W1. Each lane has its own sessions, backoff, protocol window and `Retry-After` deadline, so an outage at one server never delays another's work.

W2. A lane holds at most W sessions, each with at most P ranges in flight. Both are capped by compiled bounds, lowered and never raised by the server's advice, and W never exceeds the account's session cap.

W3. P above one applies only to a source that re-verifies every range it derives. Any other is sent one range at a time.

W4 (planned #1387). Every range in flight reserves its length against one device-wide byte budget, however many servers. A blob's size reserves nothing. Today the budget is per push run, and the FFI upload reserves none.

W5. Lanes are served round-robin, and a lane serves its lowest tier first and never skips its own head, so one server's originals cannot starve another's index tier.

W6. A lane that holds budget for the stall bound (2 minutes) while no byte moves on it has its reservations revoked: its work returns to the front of its queue and it waits one more bound. Sending a failed range again does not restart the bound unless a byte of it moves, and a lane that only waits, for the budget, a `Retry-After` or a finalization, is not stalled.

W7. A lane's queue is rebuilt from the local index and its own server's truth, never from another's. Losing it loses no work.

W8 (planned #1387). Every lane's requests are admitted by the one transfer scheduler, so a visible thumbnail is never queued behind an original's upload ([](/design/transfer/scheduler/)).

W9. A hand-off to a courier is not a lane: the courier uploads the bundle from its own queue ([](/design/peering/#delegation)).

:::

## Validation

- Recovery: `capsule-sdk/src/upload/tests.rs::every_upload_answer_waits_recovers_or_ends_the_transfer`, `capsule-sdk/src/upload/tests.rs::a_server_that_keeps_losing_ranges_exhausts_the_recovery_budget`.
- Guards: `capsule-sdk/src/upload/tests.rs::a_lost_answer_of_a_source_changed_since_is_never_re_sent`, `capsule-sdk/src/upload/tests.rs::a_library_original_edited_mid_upload_is_never_re_sent`.
- Re-seal: `capsule-library/src/lifecycle/reseal/tests.rs::a_resealed_create_verifies_at_the_new_epoch_with_fresh_nonces`, `capsule-library/src/lifecycle/reseal/tests.rs::a_create_from_another_device_is_resealed_under_this_ones_name`, `capsule-core/src/crypto/encryption/rekey/tests.rs::a_spent_prefix_is_drawn_again_and_never_used`.
- A device behind on epochs: `capsule-library/src/lifecycle/newer_epochs/tests.rs::a_device_behind_takes_the_new_epoch_and_seals_its_photo_again`, and against a server `capsule-e2e/tests/case_06_backup_restore.rs`.
- Staging: `capsule-sdk/src/staged/tests.rs::staged_plan_is_always_a_ladder_prefix`, `capsule-sdk/src/staged/tests.rs::staged_release_gate_refuses_until_t2_is_durable`.
- Queue: `capsule-sdk/src/upload/queue/tests.rs::lanes_are_served_round_robin`, `capsule-sdk/src/upload/queue/tests.rs::the_byte_budget_bounds_every_range_in_flight_across_lanes`, `capsule-sdk/src/push/tests.rs::a_lane_whose_retries_send_nothing_is_revoked`.
- Not tested: several lanes pushing to several real servers.

## Gaps

Hand-offs [#1481](https://github.com/Capsulsaurus/Capsule/issues/1481), scheduler [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387).
