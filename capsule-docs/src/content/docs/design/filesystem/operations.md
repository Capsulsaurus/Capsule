---
title: Server Operations
description: The services a server requires, its clock, schema migrations, integrity scrub, and the bound on everything that grows
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:945be0ba6edf4dd29244033b1d550a6b4b23ba731110691775f745e2af01c277
  basis: sha256:31317a05b009aff86766e41aa898685bd87f1022e078a9445083b1c7771b39c9
governs:
  - capsule-server/src/postgres
  - capsule-server/src/store/sweep.rs
  - capsule-server/src/scrub
  - capsule-server/src/boot.rs
  - capsule-server/src/health
  - capsule-server/migration/src
  - capsule-sdk/src/deadline.rs
---

A self-hosted server is run by someone who is not watching it. It must refuse to start when it would be unsafe, tell the operator what is wrong without guessing who is to blame, and not fill a disk by itself.

## Risk

A database that is unreachable or at the wrong schema, a clock that jumped, bytes that rotted since anyone looked, and a table that grows without limit. One limit matters: a clock that is behind is refused (:rule[CK3]), and one that ran ahead is found only by a purge that has an earlier one of the same boot to compare with (:rule[CK6], :rule[CK7]).

## Required Services

Two systems are required: a blob store and PostgreSQL 18. PostgreSQL holds the durable index and every expiring record: upload sessions, sign-in sessions and ceremonies, rate counters, federation leases.

:::rules[Services]{complete}

S1. The server refuses to start without `DATABASE_URL` unless started with `--memory`, which binds every port to its in-memory adapter and warns on every start. It is a development profile, never a deployment mode.

S2. Each state port has exactly two adapters, PostgreSQL and in-memory, held to one conformance suite. No other store backs a port.

S3. Each expiring port keeps its own typed table, and a read treats a row at or past its expiry as absent, so deleting expired rows is housekeeping and never correctness. No generic expiry or compare-and-set layer is introduced.

S4. There is no degraded mode. Sessions, revocation and every security budget fail closed, so an unreachable database is an outage: logged at `ERROR` and answered `503` with `Retry-After`, never a guess. A session whose acknowledged bytes are gone stays a `500`, because no wait repairs it.

:::

Availability comes from PostgreSQL's own standby and failover, and from the blob root's storage, both outside Capsule.

## Server Clock

The server's clock is the trusted one. It stamps receipts and ledger entries and decides retention windows and expiry. A clock that jumps forward can close a retention window early, and what a purge then removes cannot be brought back.

A clock ahead looks the same as a server that was stopped for a while, so one reading of it proves nothing. The host also counts the time since it booted, asleep or not, and changing the wall clock does not move that count. A purge therefore keeps both, and the next one compares how far each has moved.

:::rules[Clock]{complete}

CK1. No deadline crosses the wire as an instant. Each is a whole number of seconds, counted from the answer or the request that carries it, and judged on the server's clock. An instant inside a signed object stays, because the signature covers it, and so does one that states the past or announces a date nothing judges. The host keeps that clock synchronized ([](/guides/self-hosting/#clock)).

CK2. Receipts and ledger entries keep the clock's value. The server never invents a time to keep them monotonic, and durations it measures within one process use the monotonic clock. The collector's grace window is measured on the wall clock against a stored mark.

CK3. At boot, a clock more than five minutes behind the newest recorded receipt or entry refuses to start, naming both instants.

CK4. An operator acknowledges a recorded future instant by naming exactly that instant, once. The acknowledgement is logged and stored, and a value that is not the instant read is refused, so a setting left in place cannot hide a later fault.

CK5. A backward step of more than one second at runtime is logged at `ERROR` with its size.

CK6. A retention purge does not run when the wall clock and the host's time since boot moved more than one minute apart, in either direction, since the last purge that was applied. It logs `ERROR` with both, exits non-zero, and keeps the reading it was refused against, so the next one is refused too. It runs once the two agree again, or once an operator names exactly the instant of that last purge. The purge it admits replaces that instant, so a setting left in place cannot hide a later jump.

CK7. The first purge of all, and the first after the host booted, have nothing to compare with. They run and log a warning, because a refusal would stop every purge after a restart until someone answered it. A purge that moved to another host counts as after a boot. A clock that jumped before such a purge is not detected. Where the count should be there and cannot be read, no purge runs.

:::

## Schema Migrations

:::rules[Migrations]{complete}

M1. `serve` never migrates. It refuses a schema behind the binary and names the migration command.

M2. A schema ahead of the binary is tolerated for rolling deploys, so a destructive migration is split in two.

M3. An applied migration is never edited. Each records a checksum of its source, and boot refuses a mismatch or a missing one.

M4. Concurrent migration runs are serialized by a PostgreSQL advisory lock held for the whole run. A second run waits, then finds what the first one left.

:::

## Integrity Scrub

The scrub compares the database with the blob store on a code path separate from every write, so one bug cannot hide another. It cannot know which side of a disagreement is wrong: a dangling reference looks the same whether the blob was lost or the row was written in error, and the two call for opposite actions. A blob whose bytes are not its address's is the exception, because the address itself says which side is wrong.

::source{file="capsule-server/src/scrub/mod.rs" symbol="Finding"}

:::rules[Scrub]{complete}

K1. The scrub is read-only, except for the quarantine and the loss records of :rule[K6] and for a receipt it finds missing from an unbroken owner ledger, which it appends when the host holds the attestation key (:rule[design/transfer/durability#R8]). It classifies and reports with both sides' evidence and never adjudicates; repair stays with the collector, the rebuild or the operator.

K2. Every committed reference resolves to a blob, except the original of an asset still awaiting it, and every blob is referenced by something the collector counts.

K3. Each asset's chain walks back to a `create` through retained manifests, its head names a held provenance blob, and the facts PostgreSQL mirrors match the manifest. Signatures are the client's check.

K4. Every owner ledger verifies against its anchor and every entry has its row ([](/design/filesystem/ledger/)). The scrub reads the anchor and never moves it.

K5. A deep pass re-hashes blobs under a byte budget and resumes from a durable position. Run daily, it re-reads every blob at least every 30 days: a pass that is behind that pace reads past its budget and logs that it did. A pass reads at least one blob, so one larger than the budget is not passed over.

K6. A blob that fails its re-hash, or cannot be read, is quarantined and recorded lost, and one a row names and the store does not hold is recorded lost. These are the only findings the scrub acts on. An address already lost is reported with its age, and one whose bytes are back is cleared.

K7. The re-hash reads past the page cache, so it checks the disk rather than memory.

K8. Debris is listed, and everything in quarantine whose address was not repaired.

K9. The quarantine's count, bytes and oldest entry are reported on every run.

K10. Every account's stored pulled quota total equals what its subscriptions derive. A drift is reported here and repaired by `rebuild --apply`.

K12. Every receipt is in its owner's ledger, and the owner's own chain counts from 1 without a gap or a wrong link. A receipt that is in neither place is reported as lost.

K11. Findings are logged structured, and a non-zero count is the exit signal.

:::

## Growth and Retention

:::rules[Bounds]{complete}

G1. Every table and directory that grows with traffic has a stated bound, in the page that owns the data.

G2. Rows that only answer a replayed lifecycle write (`applied_manifests`) are kept 30 days, and an older replay is answered from the chain. The chain gives the asset's present position, not the one the write was given.

:::

| Store               | Grows with         | Bound                                                                               |
| ------------------- | ------------------ | ----------------------------------------------------------------------------------- |
| `blobs/`            | Finalized blobs    | Referenced blobs; the rest are collected                                            |
| `ledger/`           | Every write        | Never rewritten; grows with the owner's lifetime writes and goes with the account   |
| `custody_receipts`  | Blob finalizations | One row each, without the receipt's bytes (:rule[design/transfer/durability#R8])    |
| `applied_manifests` | Lifecycle writes   | :rule[G2]                                                                           |
| `asset_superseded`  | Edits              | Until purge, or a checkpoint (:rule[design/filesystem/server#U3])                   |
| `moderation_events` | Operator actions   | The account's lifetime, as evidence ([](/design/moderation/#the-moderation-record)) |
| `activity_events`   | Account events     | Bounded by age and count ([](/design/activity-log/#retention))                      |
| `quarantine/`       | Objects set aside  | [](/design/filesystem/server/#quarantine-retention)                                 |

## Per-Blob Overhead

By estimate, not measurement: a finalized blob costs about 5 KB in its owner's ledger. About 4 KB of that is its receipt, most of it one 3,309-byte ML-DSA-65 signature, and the ledger's own signature is shared by up to 64 entries (:rule[design/filesystem/ledger#L2]). Add a 16-byte tag per 65,520-byte chunk, about half a kilobyte of rows, and filesystem slack.

## Validation

- Services: `capsule-server/src/boot/tests.rs::a_durable_backend_without_a_database_url_refuses_by_name`, `capsule-server/src/boot/tests.rs::an_unmigrated_database_refuses_and_names_the_migration_command`.
- Migrations: `capsule-server/src/postgres/tests.rs::an_edited_migration_is_drift_and_does_not_send_the_operator_to_migrate`, `capsule-server/src/postgres/tests.rs::an_ordinal_ahead_of_the_binary_is_not_fatal`, `capsule-server/src/postgres/tests.rs::concurrent_migration_runs_are_serialized`.
- Scrub: `capsule-server/src/boot/tests.rs::the_assembled_scrub_reports_the_drift_the_stores_quota_ledger_audits` and the corruption matrix in `capsule-server/src/scrub/tests.rs`.
- Deep pass: `capsule-server/src/scrub/tests.rs::a_daily_deep_pass_reads_every_blob_within_30_days`, `capsule-server/src/scrub/tests.rs::deep_passes_go_on_from_each_other_and_read_a_blob_past_the_budget`, `capsule-server/src/scrub/tests.rs::a_damaged_blob_is_quarantined_and_stays_reported_until_it_is_back`.
- Old replays: `capsule-server/src/index/postgres/tests.rs::a_replay_older_than_its_row_is_answered_from_the_chain`.
- Receipts: `capsule-server/src/scrub/tests/ledger_check.rs::a_receipt_the_ledger_lacks_is_appended_or_reported`.
- Clock: `capsule-server/src/openapi/tests.rs::no_deadline_crosses_the_wire_as_an_instant`, `capsule-server/src/clock/tests.rs::a_clock_behind_what_was_recorded_is_refused_naming_both_instants`, `capsule-server/src/clock/tests.rs::an_acknowledgement_names_the_instant_and_does_not_outlive_it`, `capsule-server/src/clock/tests.rs::only_a_backward_step_past_the_tolerance_is_reported`, `capsule-server/src/attestation/postgres/tests.rs::the_newest_instant_outlives_the_bytes_of_the_receipts_that_held_it`, `capsule-server/src/attestation/postgres/tests.rs::an_append_beside_the_upgrade_keeps_its_newer_instant`.
- :rule[CK6]: `capsule-server/src/gc/tests.rs::a_clock_that_jumped_past_the_retention_floor_purges_nothing`, `capsule-server/src/gc/purge_clock/tests.rs::a_clock_that_jumped_admits_no_pass_until_it_agrees_or_is_acknowledged`, and through the binary on PostgreSQL `capsule-server/tests/binary.rs::a_purge_refuses_a_clock_that_jumped_since_the_last_one`.
- :rule[CK7]: `capsule-server/tests/binary.rs::a_purge_refuses_a_clock_that_jumped_since_the_last_one` reads both warnings, `capsule-server/src/gc/purge_clock/tests.rs::a_count_that_cannot_be_read_refuses_and_a_platform_without_one_does_not`.
- Outage: `capsule-server/tests/conformance.rs::an_unreachable_store_is_503_with_retry_after_on_every_route`.
- Not tested: a disk that returns different bytes from its cache.

## Gaps

Metrics are [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389).
