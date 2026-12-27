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
| `error.upload.nonce_reused`                                              | Fail the blob; never seal it again (:rule[R9])                                                                            |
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

R8. A courier answered `error.upload.handoff_closed` stops, and keeps its copy until it fetches custody of every member itself ([](/design/peering/#delegation)).

R9. An original refused with `error.upload.nonce_reused` fails, and the client does not seal it again. Nothing is lost: the server keeps the version it had, and the refused one stays on the device that made it. A writer draws again over every prefix its asset has used (:rule[design/cryptography/encryption#Q2]), so this answer means a broken random source or a faulty client, and sealing again with either could repeat it. The person keeps the device's copy and reports the fault, because each later push gets the same answer.

R10. No wait for a server is silent, because a transfer that waits five minutes for a full disk looks like one that hangs. Each wait an answer asks for is published as it begins, with the status, the code and its length, a custody check's as well. The command line and the terminal UI name the server, the reason and the time it ends. Time that several transfers wait together is told once, and shorter pauses are told once they add up to five seconds.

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

- :rule[R1]: each status and code has its class, and a finalization that failed for now is waited out and its session made again. `capsule-sdk/src/upload/tests.rs::every_upload_answer_waits_recovers_or_ends_the_transfer`, `capsule-sdk/src/upload/tests.rs::a_finalization_that_failed_for_now_is_tried_again`.
- :rule[R2]: a server that always fails ends the transfer with its status and code, and the lane's next transfer has no retry left. `capsule-sdk/src/upload/tests.rs::a_server_that_always_errs_exhausts_the_budget`, `capsule-sdk/src/upload/tests.rs::transfers_to_one_server_share_its_lane_retry_budget`.
- :rule[R3]: nothing is sent until the ranges in flight are back, and four refused together cost one retry and one `HEAD`. `capsule-sdk/src/upload/tests.rs::too_fragmented_lets_the_ranges_in_flight_finish_then_replans`, `capsule-sdk/src/upload/tests.rs::ranges_refused_together_share_one_wait`.
- :rule[R4]: a range the server lost is sent again before the upload is called complete. `capsule-sdk/src/upload/tests.rs::a_range_the_server_lost_is_sent_again_before_completion`, `capsule-sdk/src/upload/tests.rs::a_waiting_completion_polls_head_until_the_session_completes`.
- :rule[R5]: a server that forgets what it took ends the transfer, whatever progress lies between. `capsule-sdk/src/upload/tests.rs::a_head_below_what_the_server_acknowledged_exhausts_the_recovery_budget`, `capsule-sdk/src/upload/tests.rs::a_server_that_keeps_losing_ranges_exhausts_the_recovery_budget`.
- :rule[R6]: a chunk answered `500` goes on from what `HEAD` says. `capsule-sdk/src/upload/tests.rs::a_server_error_on_any_upload_request_is_waited_out`.
- :rule[R7]: a session lost to the server's storage is made again and the blob sent whole, and a server that keeps failing ends the transfer. `capsule-sdk/src/upload/tests.rs::a_session_lost_to_a_storage_failure_is_recreated_and_sent_again`, `capsule-sdk/src/upload/tests.rs::a_server_that_keeps_failing_to_store_ends_the_transfer`.
- :rule[R8]: a courier whose hand-off is closed sends nothing more and keeps its copy. `capsule-sdk/src/peering/delegation/tests.rs::an_upload_the_server_closed_is_told_from_one_it_refused`, `capsule-e2e/tests/case_15_upload_delegation.rs::e2e_case_15_handing_off_again_withdraws_the_first_hand_off`.
- :rule[R9]: a refused nonce is sent once, fails with its code and is offered to nobody for sealing again. `capsule-sdk/src/push/tests.rs::a_refused_nonce_fails_the_blob_and_is_not_sealed_again`, `capsule-server/tests/replace.rs::a_replace_that_reuses_a_nonce_prefix_is_refused`.
- :rule[R10]: a create, a chunk, a `HEAD`, a finalization and a custody check that wait are each published once, and a push tells the person once which server, why and until when. `capsule-sdk/src/upload/tests.rs::every_wait_for_the_server_is_published_once`, `capsule-sdk/src/upload/tests.rs::a_wait_ranges_share_is_published_at_its_full_length`, `capsule-sdk/src/upload/tests.rs::the_wait_a_refused_range_names_is_published`, `capsule-sdk/src/push/tests.rs::custody_a_busy_server_puts_off_is_confirmed_in_the_same_run`, `capsule-cli/src/remote/tests.rs::a_push_a_full_server_holds_up_says_so_and_goes_on`, `capsule-cli/src/server_wait/tests.rs::transfers_that_wait_together_give_one_line`, `capsule-cli/src/server_wait/tests.rs::short_waits_are_told_once_they_add_up`, `capsule-cli/src/tui/ports/tests.rs::the_relay_tells_of_a_wait_for_the_server_and_of_its_end`.
- :rule[G1]: a file that changes between windows or under a window ends the blob and cancels its session. `capsule-sdk/src/upload/tests.rs::a_source_that_changes_before_a_window_is_read_stops_and_cancels_the_session`, `capsule-sdk/src/push/tests.rs::a_push_whose_original_changes_mid_upload_ends_as_a_source_change`.
- :rule[G2]: a chunk whose tag is not the recorded one refuses its read. `capsule-sdk/src/push/tests.rs::an_originals_changed_chunk_refuses_its_read_as_a_source_change`.
- :rule[G3]: a range is sent again from an unchanged source, and never from one that changed or cannot say. `capsule-sdk/src/upload/tests.rs::a_lost_answer_re_sends_from_a_source_that_affirms_it_is_unchanged`, `capsule-sdk/src/upload/tests.rs::a_lost_answer_of_a_source_changed_since_is_never_re_sent`, `capsule-sdk/src/upload/tests.rs::a_lost_answer_of_a_source_that_cannot_affirm_its_identity_is_never_re_sent`, `capsule-sdk/src/upload/tests.rs::a_library_original_edited_mid_upload_is_never_re_sent`.
- :rule[E1]: a refused create is sealed again and sent once more, and a second refusal fails it. `capsule-cli/src/remote/tests.rs::a_refused_create_is_resealed_and_pushed_through_the_lane_again`, `capsule-e2e/tests/case_27_push_custody.rs::e2e_case_27_a_create_refused_for_a_stale_epoch_is_resealed_and_verified`.
- :rule[E2]: a later record, a receipt, and a refusal of any other blob each rule the re-seal out. `capsule-library/src/lifecycle/reseal/tests.rs::an_asset_with_more_than_its_create_is_refused`, `capsule-library/src/lifecycle/reseal/tests.rs::an_asset_with_a_custody_receipt_is_refused`, `capsule-sdk/src/push/tests.rs::a_refusal_after_the_provenance_rung_is_a_plain_upload_failure`.
- :rule[E3]: the original, the metadata and the derivatives all have new nonces, a spent prefix is drawn again, and the bundle has nothing of the old epoch. `capsule-library/src/lifecycle/reseal/tests.rs::a_resealed_create_verifies_at_the_new_epoch_with_fresh_nonces`, `capsule-library/src/lifecycle/reseal/tests.rs::derivatives_are_regenerated_at_the_new_epoch_without_reusing_a_prefix`, `capsule-core/src/crypto/encryption/rekey/tests.rs::a_spent_prefix_is_drawn_again_and_never_used`.
- :rule[E4]: the asset keeps its id and verifies, and the device that seals again signs both record and sidecar. `capsule-library/src/lifecycle/reseal/tests.rs::a_resealed_create_verifies_at_the_new_epoch_with_fresh_nonces`, `capsule-library/src/lifecycle/reseal/tests.rs::a_create_from_another_device_is_resealed_under_this_ones_name`.
- :rule[E5]: a device behind takes the new epoch and sends its photo in the same push, and without the key it writes nothing. `capsule-library/src/lifecycle/newer_epochs/tests.rs::a_device_behind_takes_the_new_epoch_and_seals_its_photo_again`, `capsule-e2e/tests/case_06_backup_restore.rs::e2e_case_6_a_recovered_device_restores_every_album_byte_for_byte`, `capsule-library/src/lifecycle/reseal/tests.rs::without_a_newer_epoch_the_reseal_is_refused_and_writes_nothing`, `capsule-cli/src/remote/tests.rs::a_create_with_no_newer_epoch_stays_an_upload_refusal`.
- :rule[A1]: a chunk is sized to the target duration, shorter on an adverse link, clamped and on the grid. `capsule-sdk/src/upload/tests.rs::a_slow_link_is_sized_to_the_target_duration_not_halved_to_the_minimum`, `capsule-sdk/src/upload/tests.rs::adverse_targets_a_shorter_request_duration`, `capsule-sdk/src/upload/tests.rs::unusable_advice_is_clamped_rather_than_refused`, `capsule-sdk/src/upload/tests.rs::every_tier_sits_inside_the_protocol_bounds_and_is_aligned`.
- :rule[A2]: after a timeout the size holds until a run of chunks succeeds. `capsule-sdk/src/upload/tests.rs::after_a_stall_growth_waits_for_a_run_of_successes`.
- :rule[A3]: the lowest gaps go first. `capsule-sdk/src/upload/tests.rs::a_window_of_four_sends_the_four_lowest_ranges_at_once`.
- :rule[U1]: tiers open in order, and what is open is a prefix of the ladder on every kind of link. `capsule-sdk/src/staged/tests.rs::staged_opens_tiers_strictly_in_ladder_order`, `capsule-sdk/src/staged/tests.rs::staged_plan_is_always_a_ladder_prefix`.
- :rule[U2]: the original stays until its tier has custody. `capsule-sdk/src/verify/tests.rs::a_real_move_import_releases_its_source_through_the_resolved_verifier`, `capsule-sdk/src/verify/tests.rs::resolved_custody_retains_on_a_non_durable_verdict`.
- :rule[U3]: the planner refuses both together and takes either alone. `capsule-library/src/import/planner/tests.rs::staged_and_streaming_is_rejected_at_confirmation`.
- :rule[U5]: what is left comes from the feed, or from the storage verdict, and an open session is found by creating it again. `capsule-sdk/src/staged/tests.rs::resume_re_derives_only_missing_tiers_from_server_truth`, `capsule-sdk/src/ffi/tests/custody.rs::an_ffi_push_sends_nothing_the_server_holds`, `capsule-sdk/src/upload/tests.rs::create_existing_session_resumes_from_advertised_offset`.
- :rule[W1]: a lane waiting on its server is passed over, and a failing one spends only its own retries. `capsule-sdk/src/upload/queue/tests.rs::a_deferred_lane_is_passed_over_until_its_deadline`, `capsule-sdk/src/upload/queue/tests.rs::a_failing_server_costs_at_most_its_lanes_retry_budget`.
- :rule[W2]: both windows are capped, advice only lowers them, and the account's session cap bounds W. `capsule-sdk/src/upload/queue/tests.rs::lane_windows_are_clamped_into_the_compiled_bounds`, `capsule-sdk/src/upload/queue/tests.rs::a_session_holds_at_most_its_ranges_window`, `capsule-sdk/src/upload/queue/tests.rs::advice_lowers_the_windows_and_never_raises_them`, `capsule-sdk/src/upload/queue/tests.rs::the_live_session_cap_bounds_the_sessions_window`.
- :rule[W3]: a source that does not verify what it derives is sent one range at a time. `capsule-sdk/src/upload/tests.rs::a_source_that_does_not_verify_rederived_bytes_is_sent_one_range_at_a_time`.
- :rule[W5]: lanes take turns, and a lane sends its lowest tier first. `capsule-sdk/src/upload/queue/tests.rs::lanes_are_served_round_robin`, `capsule-sdk/src/upload/queue/tests.rs::tier_order_holds_inside_a_lane_whatever_the_enqueue_order`.
- :rule[W6]: a silent lane gives its budget back and waits a bound, a retry in silence does not save it, and a lane that only waits is left alone. `capsule-sdk/src/upload/queue/tests.rs::a_stalled_lane_gives_up_every_range_it_holds`, `capsule-sdk/src/upload/queue/tests.rs::a_reclaimed_lane_is_served_again_after_one_stall_bound`, `capsule-sdk/src/upload/queue/tests.rs::a_range_retried_in_silence_does_not_hide_a_stall`, `capsule-sdk/src/upload/queue/tests.rs::a_lane_that_holds_no_budget_is_never_stalled`, `capsule-sdk/src/push/tests.rs::a_lane_whose_retries_send_nothing_is_revoked`.
- :rule[W7]: rebuilding one lane leaves the others as they were. `capsule-sdk/src/upload/queue/tests.rs::rebuild_replaces_a_lane_from_its_own_server_truth_only`.
- :rule[W9]: the courier sends the origin's requests itself, from its own copy. `capsule-sdk/src/peering/delegation/tests.rs::the_delegate_uploads_every_request_verbatim_then_deletes_its_copy_on_custody`.

The lanes are tested in one process against mock servers. No test pushes several lanes to several real servers.

## Gaps

Scheduler [#1387](https://github.com/Capsulsaurus/Capsule/issues/1387), and the apps say nothing
while a transfer waits [#1893](https://github.com/Capsulsaurus/Capsule/issues/1893).
