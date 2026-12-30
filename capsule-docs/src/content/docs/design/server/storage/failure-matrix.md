---
title: Failure Matrix
description: Every finding in one table, who must act on it, and the command that reports and resolves it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:da4f153551f3acc7f136dd66ab87ccdfb37a151c736b1fdd2e5d83e4ac55eba7
governs:
  - capsule-server/src/scrub
  - capsule-server/src/gc
  - capsule-server/src/ledger
  - capsule-server/src/quota
  - capsule-library/src/library
  - capsule-sdk/src/fetch.rs
  - capsule-core/src/doctor.rs
  - capsule-server/src/doctor.rs
  - capsule-server/src/jobs.rs
  - capsule-cli/src/doctor.rs
---

When something is wrong with a library, three questions matter: does it heal by itself, who has to act, and what do they run? This page is the one table that answers them, and `capsule doctor` and `capsule-server doctor` read the same table in the code. It classifies only: behaviour belongs to the pages it links.

## Risk

An operator who cannot tell a self-healing finding from lost data ignores both. A repair command that guesses wrong destroys the last copy. And a check that stopped half-way but reported success is worse than none.

## Classes

| Code | Class         | Meaning                                             |
| ---- | ------------- | --------------------------------------------------- |
| `S`  | Self-heals    | Repaired unattended; reported for information       |
| `U`  | User action   | The account holder must act on a device             |
| `A`  | Admin action  | The operator must act on the server                 |
| `X`  | Unrecoverable | No known copy; the record is kept and the user told |

`S→X` is at risk: it heals once a holder gives the bytes back, and is lost if there is none. Until then somebody has to look, so a doctor counts it as a finding.

:::rules[Classification]{complete}

C1. No class permits deletion to clear a finding. `S→X` moves when no holder can produce the bytes.

C2. Every scrub class, client finding and fetch error maps to exactly one row, and an unmapped one fails the build.

:::

A test holds these tables equal to the one in the code. **State** is built, or the issue that builds the rest.

## Server: Scrub

::source{file="capsule-server/src/scrub/mod.rs" symbol="Finding"}

| Finding                   | Class | Automatic response                                 | Command                                                       | State                                               |
| ------------------------- | ----- | -------------------------------------------------- | ------------------------------------------------------------- | --------------------------------------------------- |
| `dangling_reference`      | A     | Row kept                                           | `capsule push`, else restore the blob                         | Built                                               |
| `orphan`                  | S     | Collected after the grace window                   | `capsule-server gc --apply`                                   | Built                                               |
| `byte_mismatch`           | A     | Quarantined and recorded lost                      | `capsule push`, else restore the blob                         | Built                                               |
| `blob_unreadable`         | A     | The same                                           | Check the disk; `capsule push`, else restore the blob         | Built                                               |
| `blob_lost`               | S→X   | Reported with its age until a client re-uploads it | `capsule push`, else restore the blob                         | Built                                               |
| `chain_head_unresolvable` | A     | None                                               | Restore the blob; `capsule sync reannounce`                   | Built                                               |
| `manifest_unreadable`     | A     | Kept; it may be a newer client's record            | Upgrade the server, else restore the blob                     | Built                                               |
| `chain_broken`            | A     | None                                               | Investigate, then restore the blob                            | Built                                               |
| `mirrored_fact_mismatch`  | A     | None; neither side is trusted                      | Investigate; restore the database                             | Built                                               |
| `ledger_broken`           | A     | The owner's writes are refused                     | `capsule-server rebuild`, then restore the ledger from backup | Built                                               |
| `ledger_entry_unindexed`  | A     | None                                               | `capsule-server rebuild --apply`                              | Built                                               |
| `receipt_unledgered`      | S     | Appended at boot, or by a scrub with the key       | —                                                             | Built                                               |
| `receipt_lost`            | A     | None                                               | Restore the ledger from backup                                | Built                                               |
| `receipt_chain_broken`    | A     | None                                               | Investigate; restore the ledger from backup                   | Built                                               |
| `pulled_quota_drift`      | A     | None                                               | `capsule-server rebuild --apply`                              | Built                                               |
| `stale_stage`             | S     | Removed at next boot                               | —                                                             | Built                                               |
| `debris`                  | A     | None                                               | `capsule-server scrub` names it; inspect it by hand           | Built                                               |
| `quarantined`             | A     | None                                               | `capsule-server quarantine`                                   | Built; retention :rule[design/filesystem/server#Q3] |

A purged row keeps its chain head and names no blob, because the purge took them all. That is no finding.

## Server: Other

| Finding                  | Found by                          | Class | Automatic response                                 | Command                                                      | State                                                                                  |
| ------------------------ | --------------------------------- | ----- | -------------------------------------------------- | ------------------------------------------------------------ | -------------------------------------------------------------------------------------- |
| `fsync_failed`           | Chunk write, finalization, append | A     | The write fails, and no new writes until a restart | Replace the disk; restart, then `capsule-server rebuild`     | Built; :rule[design/transfer#F1], :rule[design/transfer#F2], :rule[design/transfer#F3] |
| `storage_full`           | Any write                         | A     | `507`                                              | Add space; `capsule-server gc --apply`                       | Built; reserve :rule[design/quota#E6]                                                  |
| `ledger_behind_anchor`   | Append, rebuild, scrub            | A     | The owner's writes are refused                     | `capsule-server rebuild --apply`                             | Built                                                                                  |
| `ledger_anchor_mismatch` | Append, rebuild, scrub            | A     | The same; never accepted by itself                 | `capsule-server rebuild --apply --accept-rewrites`           | Built                                                                                  |
| `ledger_torn_tail`       | Append                            | S     | Tail cut                                           | —                                                            | Built                                                                                  |
| `gc_withheld`            | `gc`, doctor                      | A     | No blob is marked or swept                         | Set `ATTESTATION_KEY_SEED` on this host                      | Built; :rule[design/filesystem/server#GC9]                                             |
| `gc_claims_unreadable`   | `gc`                              | A     | The pass stops; nothing is swept                   | Fix the database; `capsule-server gc --apply`                | Built                                                                                  |
| `schema_behind`          | Boot                              | A     | Refuses to start                                   | `capsule-server-migration up`                                | Built                                                                                  |
| `schema_drift`           | Boot                              | A     | Refuses to start                                   | Restore the migration's source; ship the change as a new one | Built                                                                                  |
| `clock_regressed`        | Boot, runtime, doctor             | A     | Refuses to start; a step while it runs is logged   | Fix the clock                                                | Built; :rule[design/filesystem/operations#CK3]                                         |
| `database_unreachable`   | Any request                       | A     | `503`                                              | Restore PostgreSQL                                           | Built                                                                                  |
| `job_overdue`            | Doctor                            | A     | None                                               | Run the job; check its timer                                 | Built                                                                                  |
| `backup_stale`           | Operator's job marker             | A     | None: Capsule does not run the backup              | Run the backup                                               | [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389)                           |
| `backup_unverified`      | Operator's job marker             | A     | None: Capsule does not run the backup              | Run the restore drill                                        | [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389)                           |

## Client: Library

Each row is a finding of [](/design/filesystem/maintenance/#repair).

| Finding                   | Class | Command                                              | State                                           |
| ------------------------- | ----- | ---------------------------------------------------- | ----------------------------------------------- |
| `bundle_unindexed`        | S     | —                                                    | Built                                           |
| `index_inconsistent`      | U     | `capsule library rebuild`                            | Built                                           |
| `original_without_record` | U     | `capsule library check --repair`                     | Built; :rule[design/filesystem/maintenance#R5]  |
| `sidecar_unreadable`      | U     | `capsule library check --repair`                     | Built; :rule[design/filesystem/maintenance#R5]  |
| `sidecar_refused`         | U     | `capsule library check --repair`                     | Built; :rule[design/filesystem/maintenance#R5]  |
| `chain_missing`           | U     | Restore the library's files from a backup            | Built; :rule[design/filesystem/maintenance#R5]  |
| `chain_unreadable`        | U     | Restore the library's files from a backup            | Built; :rule[design/filesystem/maintenance#R5]  |
| `chain_refused`           | U     | Restore the library's files from a backup            | Built; :rule[design/filesystem/maintenance#R5]  |
| `metadata_lost`           | U     | Restore the library's files from a backup            | Built; :rule[design/filesystem/maintenance#R10] |
| `original_missing`        | S→X   | `capsule library check --repair`                     | Built; :rule[design/filesystem/maintenance#R6]  |
| `original_corrupt`        | S→X   | `capsule library check --content --repair`           | Built; :rule[design/filesystem/maintenance#R6]  |
| `original_unreadable`     | U     | Check the disk and the file's permissions            | Built; :rule[design/filesystem/maintenance#R11] |
| `record_unreadable`       | U     | Check the disk and the file's permissions            | Built; :rule[design/filesystem/maintenance#R11] |
| `files_misplaced`         | U     | `capsule library check` says where; move them back   | Built; :rule[design/filesystem/maintenance#L7]  |
| `files_twice`             | U     | `capsule library check` says which history is longer | Built; :rule[design/filesystem/maintenance#L7]  |
| `files_missing`           | U     | Look for renamed files, else restore from a backup   | Built; :rule[design/filesystem/maintenance#L8]  |
| `capture_time_fault`      | U     | `capsule repair capture-time`                        | Built                                           |
| `catalog_newer`           | U     | Update Capsule                                       | Built                                           |

## Client: Transfer, Keys, Sync, Backup

| Finding                   | Found by             | Class | Automatic response              | Command                                         | State                                           |
| ------------------------- | -------------------- | ----- | ------------------------------- | ----------------------------------------------- | ----------------------------------------------- |
| `transfer_stalled`        | Stall bound          | S     | Resume from server truth        | —                                               | Built                                           |
| `session_lost`            | `404` on resume      | S     | New session, bounded            | —                                               | Built                                           |
| `source_changed`          | Identity, chunk tags | U     | Nothing more sent               | Import it again; `capsule push`                 | Built                                           |
| `hash_mismatch`           | Address check        | S     | Bytes discarded                 | —                                               | Built; retry :rule[design/transfer/download#V8] |
| `blob_gone`               | Fetch                | X     | The asset is shown as lost      | —                                               | Built                                           |
| `access_revoked`          | Fetch                | U     | None                            | `capsule sync`; ask the album's owner           | Built                                           |
| `original_pending`        | Fetch                | S     | Shown as waiting; fetched later | —                                               | Built                                           |
| `server_failed`           | Fetch                | A     | Tried again                     | `capsule-server doctor`                         | Built                                           |
| `request_refused`         | Fetch                | U     | None                            | Update Capsule                                  | Built                                           |
| `signed_out`              | Any request          | U     | None                            | `capsule auth login`                            | Built                                           |
| `blob_too_large`          | Fetch                | A     | Bytes discarded                 | Contact the operator                            | Built                                           |
| `blob_unsupported`        | Opening a blob       | U     | Kept                            | Update Capsule                                  | Built; :rule[design/transfer/download#V9]       |
| `key_wrong`               | Opening a blob       | U     | Kept                            | `capsule sync`                                  | Built; :rule[design/transfer/download#V9]       |
| `sealed_bad_at_source`    | Opening a blob       | U     | Discarded                       | Import it again on the device that made it      | Built; :rule[design/transfer/download#V9]       |
| `key_pending`             | Epoch not held       | S     | Held and retried                | —                                               | Built                                           |
| `key_overdue`             | Epoch not held       | U     | Held and retried                | `capsule push` on a device that holds the album | Built                                           |
| `custody_lost`            | Verdict, feed        | S→X   | The next push re-uploads it     | `capsule verify`, then `capsule push`           | Built                                           |
| `not_durable`             | `capsule verify`     | U     | Release refused                 | `capsule push`                                  | Built                                           |
| `cursor_stale`            | `409`                | S     | Resync from zero, re-announce   | `capsule sync reannounce`                       | Built                                           |
| `cursor_rewind`           | High-water mark      | A     | Page refused                    | Contact the operator                            | Built                                           |
| `stale_revival`           | Chain                | U     | Quarantined                     | Review it; `capsule sync forget`                | Built                                           |
| `sync_refused`            | `verify_asset`       | U     | Quarantined                     | Review it; `capsule sync forget`                | Built                                           |
| `sync_unverified`         | `verify_asset`       | U     | Kept, not listed, judged again  | `capsule sync --library`                        | Built                                           |
| `sync_server_behind`      | Resync               | U     | Kept, not listed                | `capsule sync reannounce`                       | Built                                           |
| `sync_stale`              | Last completed sync  | U     | An alert                        | `capsule push`, then `capsule sync`             | Built                                           |
| `album_version_newer`     | Entry version        | U     | Page kept, not applied          | Update Capsule                                  | Built                                           |
| `quota_low`               | Quota state          | U     | An alert                        | Free space or raise the limit                   | Built                                           |
| `quota_exceeded`          | Create               | U     | Queue paused                    | Free space or raise the limit                   | Built                                           |
| `disk_full`               | Write                | U     | Partial kept                    | Free space                                      | :rule[design/transfer#F12]                      |
| `device_storage_failed`   | Write                | U     | The partial is deleted          | Replace the disk                                | Built                                           |
| `quarantine_pending`      | Quarantine surfaces  | U     | An alert                        | `capsule library quarantine`                    | Built                                           |
| `recovery_check_due`      | Cadence              | U     | An alert                        | `capsule auth recovery --check`                 | Built; :rule[design/backup-recovery#Q4]         |
| `backup_amk_missing`      | Verification         | U     | Restore refused                 | Export again                                    | Built                                           |
| `backup_signature_broken` | Verification         | X     | That artifact is refused        | Use another artifact                            | Built                                           |
| `restore_conflict`        | Commit               | U     | Set aside                       | Review it                                       | Built; :rule[design/backup-recovery#B9]         |

## Doctor

:::rules[Doctor]{complete}

D1. `capsule-server doctor` and `capsule doctor` read one finding table, so a code has one class everywhere. They run the checks above and print the command, and never run one. The server's writes nothing at all. The device's opens the library, which finishes an interrupted write as any open does, and changes nothing else.

D2. Without flags they run the cheap checks: structure, configuration, job age and recorded losses. `--deep` adds re-hashing under a byte budget, 1 GiB unless given. It starts at the first blob every time and leaves the scrub's own position alone.

D3. Exit 0 means every requested check ran to its end with nothing beyond `S`; 1 means a `U`, `A` or `X` finding; 2 a refused usage or configuration; 3 no finding, but a check could not run or was cut short, which is not a clean result. A finding outranks 3, and 2 outranks both.

D4. `--json` prints one document: each check with its status and counts, each finding with its code, class, subject, evidence and command, and whether every check completed. At most 1,000 findings per code are listed and all are counted. A new member is additive; a changed meaning raises the schema number.

D5. No key, token, caption, file name or plaintext hash appears in the output.

:::

## Scheduling

Jobs run from the operator's timer, not inside `serve` ([](/guides/self-hosting/#maintenance)).

| Job             | Cadence     | Alert                             | State                                         |
| --------------- | ----------- | --------------------------------- | --------------------------------------------- |
| `scrub`         | Daily       | Non-zero, or 48 h without one     | Built                                         |
| `scrub --deep`  | Daily slice | Any blob unread for 30 days       | Built: :rule[design/filesystem/operations#K5] |
| `gc --apply`    | Daily       | Non-zero, or 72 h without success | Built                                         |
| `purge --apply` | Daily       | Non-zero                          | Built                                         |
| `doctor --json` | Hourly      | Exit not 0                        | Built                                         |

A job that completes records when it did. `gc` and `purge` record only an applied run that nothing withheld. The server's doctor reports `job_overdue` once `scrub` is 48 hours old, `gc` or `purge` 72, or a round of `scrub --deep` 30 days, and for a job that never ran.

## Validation

- One table: `capsule-core/src/doctor/tests.rs::the_page_and_the_table_hold_the_same_rows`. Every enum of findings is matched without a fallback, so an unmapped one does not compile.
- Scrub classes: `capsule-server/src/scrub/tests.rs::the_report_counts_by_class` and the corruption cases beside it.
- Exit statuses, by the real binaries: `capsule-server/tests/binary.rs::the_doctor_exits_by_what_it_found_and_changes_nothing`, `capsule-server/tests/binary.rs::a_database_that_does_not_answer_is_the_doctors_finding`, `capsule-cli/tests/json_contract.rs::doctor_json_exits_by_what_it_found_and_names_no_file`.
- Read-only: `capsule-server/src/scrub/tests.rs::a_read_only_pass_finds_the_same_and_writes_nothing`.
- Job age: `capsule-server/src/doctor/tests.rs::a_job_that_stopped_running_is_a_finding_and_no_other_is`, `capsule-server/tests/binary.rs::the_doctor_is_satisfied_once_every_job_has_run`.

## Gaps

Backup markers are [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389). A doctor reports what a check can see at rest: `index_inconsistent`, and the findings of a transfer, are named by the command that meets them.
