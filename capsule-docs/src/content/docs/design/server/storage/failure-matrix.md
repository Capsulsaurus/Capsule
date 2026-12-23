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
---

When something is wrong with a library, three questions matter: does it heal by itself, who has to act, and what do they run? Today the answers are spread over half a dozen commands that each report their own way. This page is the one table that answers them. It classifies only: behaviour belongs to the pages it links.

## Risk

An operator who cannot tell a self-healing finding from lost data ignores both. A repair command that guesses wrong destroys the last copy. And a check that stopped half-way but reported success is worse than none.

## Classes

| Code | Class         | Meaning                                             |
| ---- | ------------- | --------------------------------------------------- |
| `S`  | Self-heals    | Repaired unattended; reported for information       |
| `U`  | User action   | The account holder must act on a device             |
| `A`  | Admin action  | The operator must act on the server                 |
| `X`  | Unrecoverable | No known copy; the record is kept and the user told |

:::rules[Classification]{complete}

C1. No class permits deletion to clear a finding. `S→X` moves when no holder can produce the bytes.

C2 (planned #1384). Every scrub class, client finding and fetch error maps to exactly one row, and an unmapped one fails the build.

:::

In the tables **State** is built, or the issue that builds the rest. Read from the code, not executed.

## Server: Scrub

::source{file="capsule-server/src/scrub/mod.rs" symbol="Finding"}

| Finding                   | Class | Automatic response                                 | Command                               | State                                               |
| ------------------------- | ----- | -------------------------------------------------- | ------------------------------------- | --------------------------------------------------- |
| `dangling_reference`      | A     | Row kept                                           | `capsule push`, else restore the blob | Built                                               |
| `orphan`                  | S     | Collected after the grace window                   | `capsule-server gc --apply`           | Built                                               |
| `byte_mismatch`           | A     | Quarantined and recorded lost                      | `capsule push`, else restore the blob | Built                                               |
| `blob_unreadable`         | A     | The same                                           | The same; check the disk              | Built                                               |
| `blob_lost`               | S→X   | Reported with its age until a client re-uploads it | `capsule push`, else restore the blob | Built                                               |
| `chain_head_unresolvable` | A     | None                                               | Restore the blob; client re-announce  | Built                                               |
| `manifest_unreadable`     | A     | Kept; it may be a newer client's record            | Upgrade the server, else restore      | Built                                               |
| `chain_broken`            | A     | None                                               | Restore; investigate first            | Built                                               |
| `mirrored_fact_mismatch`  | A     | None; neither side is trusted                      | Investigate; restore the database     | Built                                               |
| `ledger_broken`           | A     | The owner's writes are refused                     | `rebuild`, then `rebuild --apply`     | Built                                               |
| `ledger_entry_unindexed`  | A     | None                                               | `rebuild --apply`                     | Built                                               |
| `receipt_unledgered`      | S     | Appended at boot, or by a scrub with the key       | —                                     | Built                                               |
| `receipt_lost`            | A     | None                                               | Restore the ledger from backup        | Built                                               |
| `receipt_chain_broken`    | A     | None                                               | Investigate; restore the ledger       | Built                                               |
| `pulled_quota_drift`      | A     | None                                               | `rebuild --apply`                     | Built                                               |
| `stale_stage`             | S     | Removed at next boot                               | —                                     | Built                                               |
| `debris`                  | A     | None                                               | Inspect by hand                       | Built                                               |
| `quarantined`             | A     | None                                               | `capsule-server quarantine`           | Built; retention :rule[design/filesystem/server#Q3] |

## Server: Other

| Finding                             | Found by               | Class | Automatic response                          | Command                                                                                             | State                                                        |
| ----------------------------------- | ---------------------- | ----- | ------------------------------------------- | --------------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| `fsync_failed`, stage               | Chunk write            | A     | The session fails; no new writes            | Replace the disk; restart                                                                           | Built; :rule[design/transfer#F1]                             |
| `fsync_failed`, commit or directory | Finalization           | A     | No row written; no new writes               | The same                                                                                            | Built; :rule[design/transfer#F2]                             |
| `fsync_failed`, ledger              | Append                 | A     | The owner's ledger is sealed; no new writes | Replace the disk; restart, then `rebuild`                                                           | Built; :rule[design/transfer#F3]                             |
| `storage_full`                      | Any write              | A     | `507`                                       | Add space; `gc --apply`                                                                             | Built; reserve :rule[design/quota#E6]                        |
| `blob_lost`                         | Scrub, verify, read    | S→X   | Quarantined, and dropped from the feed      | `capsule push`, else restore                                                                        | Built                                                        |
| `ledger_behind_anchor`              | Append, rebuild, scrub | A     | The owner's writes are refused              | `rebuild --apply`                                                                                   | Built                                                        |
| `ledger_anchor_mismatch`            | Append, rebuild, scrub | A     | The same; never accepted by itself          | `rebuild --apply --accept-rewrites`                                                                 | Built                                                        |
| `ledger_torn_tail`                  | Append                 | S     | Tail cut                                    | —                                                                                                   | Built                                                        |
| `gc_dangling`                       | `gc`                   | A     | Row kept                                    | As `dangling_reference`                                                                             | Built                                                        |
| `gc_withheld`                       | `gc`                   | A     | No blob is marked or swept                  | Set the key; `rebuild`; restore the ledger; accept the break (:rule[design/filesystem/server#GC10]) | Built; :rule[design/filesystem/server#GC9]                   |
| `gc_claims_unreadable`              | `gc`                   | A     | The pass stops; nothing is swept            | Fix the database; rerun                                                                             | Built                                                        |
| `schema_behind`, `schema_drift`     | Boot                   | A     | Refuses to start                            | `capsule-server-migration up`                                                                       | Built                                                        |
| `clock_regressed`                   | Boot, runtime          | A     | None yet                                    | Fix the clock                                                                                       | :rule[design/filesystem/operations#CK3]                      |
| `database_unreachable`              | Any request            | A     | `503`                                       | Restore PostgreSQL                                                                                  | Built                                                        |
| `backup_stale`, `backup_unverified` | Operator's job marker  | A     | None: Capsule does not run the backup       | The restore drill                                                                                   | [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389) |

## Client: Library

Each row is a finding of [](/design/filesystem/maintenance/#repair).

| Finding              | Class | Command                       | State                                              |
| -------------------- | ----- | ----------------------------- | -------------------------------------------------- |
| `bundle_unindexed`   | S     | On open                       | Built                                              |
| `index_inconsistent` | U     | `capsule library rebuild`     | Built                                              |
| `chain_missing`      | U     | Listed; left untouched        | Built                                              |
| `sidecar_malformed`  | U     | Listed; left untouched        | Quarantine :rule[design/filesystem/maintenance#R5] |
| `sidecar_missing`    | U     | —                             | :rule[design/filesystem/maintenance#R5]            |
| `signature_invalid`  | U     | —                             | :rule[design/filesystem/maintenance#R5]            |
| `original_missing`   | S     | `capsule restore`             | :rule[design/filesystem/maintenance#R6]            |
| `original_corrupt`   | S→X   | `capsule restore`             | :rule[design/filesystem/maintenance#C1]            |
| `capture_time_fault` | U     | `capsule repair capture-time` | Built                                              |
| `catalog_newer`      | U     | Upgrade; never rebuild to fit | Built                                              |

## Client: Transfer, Keys, Sync, Backup

| Finding                                                 | Found by             | Class | Automatic response             | Command                          | State                                           |
| ------------------------------------------------------- | -------------------- | ----- | ------------------------------ | -------------------------------- | ----------------------------------------------- |
| `transfer_stalled`                                      | Stall bound          | S     | Resume from server truth       | —                                | Built                                           |
| `session_lost`                                          | `404` on resume      | S     | New session, bounded           | —                                | Built                                           |
| `source_changed`                                        | Identity, chunk tags | U     | Nothing more sent              | Re-import, `capsule push`        | Built                                           |
| `hash_mismatch`                                         | Address check        | S     | Bytes discarded                | —                                | Built; retry :rule[design/transfer/download#V8] |
| `blob_unsupported`, `key_wrong`, `sealed_bad_at_source` | Opening a blob       | U     | —                              | Per state                        | :rule[design/transfer/download#V9]              |
| `key_pending`                                           | Epoch not held       | S     | Held and retried               | —                                | Built                                           |
| `custody_lost`                                          | Verdict, feed        | S→X   | The next push re-uploads it    | `capsule verify`, `capsule push` | Built                                           |
| `not_durable`                                           | `capsule verify`     | U     | Release refused                | `capsule push`                   | Built                                           |
| `cursor_stale`                                          | `409`                | S     | Resync from zero, re-announce  | `capsule sync reannounce`        | Built                                           |
| `cursor_rewind`                                         | High-water mark      | A     | Page refused                   | Contact the operator             | Built in the CLI; :rule[design/sync#C8]         |
| `stale_revival`                                         | Chain                | U     | Quarantined                    | Review                           | Built                                           |
| `sync_unverified`                                       | `verify_asset`       | U     | Kept, not listed, judged again | `capsule sync --library`         | Built                                           |
| `sync_server_behind`                                    | Resync               | U     | Kept, not listed               | `capsule sync reannounce`        | Built                                           |
| `album_version_newer`                                   | Entry version        | U     | Page kept, not applied         | Upgrade                          | Built                                           |
| `quota_exceeded`                                        | Create               | U     | Queue paused                   | Free space or raise the limit    | Built                                           |
| `disk_full`                                             | Write                | U     | Partial kept                   | Free space                       | :rule[design/transfer#F12]                      |
| `recovery_check_due`                                    | Cadence              | U     | None yet                       | Recovery check                   | :rule[design/backup-recovery#Q2]                |
| `backup_amk_missing`                                    | Verification         | U     | Restore refused                | Export again                     | Built                                           |
| `backup_signature_broken`                               | Verification         | X     | That artifact is refused       | Another artifact                 | Built                                           |
| `restore_conflict`                                      | Commit               | U     | Set aside                      | Review                           | :rule[design/backup-recovery#B9]                |

## Doctor

:::rules[Doctor]{complete planned="#1384"}

D1. `capsule-server doctor` and `capsule doctor` read one finding table, so a code has one class everywhere. They are read-only: they run the checks above and print the command, and never run one.

D2. Without flags they run the cheap checks: structure, configuration, job age and recorded losses. `--deep` adds re-hashing and needs a byte budget.

D3. Exit 0 means every requested check ran to its end with nothing beyond `S`; 1 means a `U`, `A` or `X` finding; 2 a refused usage or configuration; 3 no finding, but a check could not run or was cut short, which is not a clean result. A finding outranks 3, and 2 outranks both.

D4. `--json` prints one document: each check with its status and counts, each finding with its code, class, subject, evidence and command, and whether every check completed. At most 1,000 findings per code are listed and all are counted. A new member is additive; a changed meaning raises the schema number.

D5. No key, token, caption, file name or plaintext hash appears in the output.

:::

## Scheduling

Jobs run from the operator's timer, not inside `serve` ([](/guides/self-hosting/#maintenance)).

| Job             | Cadence     | Alert                             | State                                                        |
| --------------- | ----------- | --------------------------------- | ------------------------------------------------------------ |
| `scrub`         | Daily       | Non-zero, or 48 h without one     | Built                                                        |
| `scrub --deep`  | Daily slice | Any blob unread for 30 days       | Built: :rule[design/filesystem/operations#K5]                |
| `gc --apply`    | Daily       | Non-zero, or 72 h without success | Built                                                        |
| `purge --apply` | Daily       | Non-zero                          | Built                                                        |
| `doctor --json` | Hourly      | Exit not 0                        | [#1384](https://github.com/Capsulsaurus/Capsule/issues/1384) |

## Validation

Scrub classes are covered by `capsule-server/src/scrub/tests.rs::the_report_counts_by_class` and the corruption cases beside it. The single table and the doctor commands are not built and not tested.

## Gaps

Doctor and the single table, with one open decision (exit 3): [#1384](https://github.com/Capsulsaurus/Capsule/issues/1384).
