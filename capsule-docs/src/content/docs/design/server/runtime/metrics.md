---
title: Metrics
description: The metric catalogue for server and client, with the privacy rules that bound it and the endpoint that serves it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:9debf52be593527f1cb2e58ab21dd926b2329610a2432928f650d0e923128f60
governs:
  - capsule-server/src/request_span.rs
  - capsule-server/src/health
  - capsule-server/src/routes/health.rs
  - capsule-sdk/src/events.rs
---

An operator needs to know that uploads fail, a disk fills or a scrub found rot, before a user does. Metrics tell them, and they are also the easiest place to leak: a per-account counter is a diary. This page is the closed catalogue of what may be measured and the rules that keep it from describing anyone.

No metrics endpoint exists. Built today are the request span, structured logs, `/livez` and `/readyz`, and the SDK's transfer events.

## Threat

A metrics endpoint left reachable, a label that names a person, a series set that grows until it takes the server down. On a server with one user every counter is that user's activity, which no label rule can fix; that is why the endpoint is off by default and never public.

## Privacy Rules

:::rules[Privacy]{complete planned="#1389"}

P1. No client metric leaves the device: no telemetry, no push gateway, no third party. A user may export the page by hand ([](/design/clients/#developer-live-metrics)).

P2. No label names an account, device, session, asset, album, blob address, upload, link, peer, hostname, address, file name or User-Agent.

P3. Every label is a compile-time enum or a route template; an unknown route is `<unmatched>`. A process has at most 5,000 series.

P4. Nothing is derived from content. The server never decrypts to measure, and sizes are ciphertext sizes. Gauges count the whole deployment.

:::

## Endpoint

:::rules[Endpoint]{complete planned="#1389"}

E1. The format is [OpenMetrics 1.0](https://github.com/prometheus/OpenMetrics/blob/main/specification/OpenMetrics.md) text on a separate listener, unset by default and never on the public one.

E2. Loopback and a Unix socket need no authentication. Any other address requires a bearer token, compared in constant time, or `serve` refuses to start. TLS is the operator's proxy.

E3. A scrape runs no query: gauges are sampled on a timer. Maintenance commands write their results to a table that `serve` reads, so no gateway is needed.

:::

Types: C counter, G gauge, H histogram with fixed buckets. "tm" is _to measure_: no threshold is set until a baseline exists. The prefix `capsule_` is omitted. The tables below are closed.

## Server: Runtime

| Name                            | Type | Unit | Labels                                   | SLI or alert                                      |
| ------------------------------- | ---- | ---- | ---------------------------------------- | ------------------------------------------------- |
| `build_info`                    | G    | 1    | `version`, `protocol`                    | —                                                 |
| `process_start_time_seconds`    | G    | s    | —                                        | > 3 restarts in 15 min                            |
| `ready`                         | G    | 0/1  | `check` (db, schema, blob_root)          | 0 for 2 min: page                                 |
| `clock_regressions_total`       | C    | 1    | —                                        | Any                                               |
| `blocking_pool_queue`           | G    | jobs | `pool` (hash, fs)                        | tm                                                |
| `http_requests_total`           | C    | 1    | `route`, `method`, `status_class`        | Error SLI: 5xx share; > 1% for 10 min             |
| `http_request_duration_seconds` | H    | s    | `route`, `method`                        | p95 tm. Bulk routes excluded from the latency SLI |
| `http_rejections_total`         | C    | 1    | `code` (the `error.*` enum)              | Rate change; tm                                   |
| `rate_limited_total`            | C    | 1    | `scope` (source, account, lineage, link) | tm                                                |
| `protocol_refusals_total`       | C    | 1    | `reason` (below, above, build)           | Rise after an upgrade                             |
| `sign_in_total`                 | C    | 1    | `method`, `outcome`                      | Failure share; tm                                 |

## Server: Database

| Name                          | Type | Unit  | Labels                       | SLI or alert                         |
| ----------------------------- | ---- | ----- | ---------------------------- | ------------------------------------ |
| `db_pool_connections`         | G    | 1     | `state` (idle, used)         | Used = max for 5 min                 |
| `db_acquire_duration_seconds` | H    | s     | —                            | p95 > 100 ms (tm)                    |
| `db_query_duration_seconds`   | H    | s     | `port` (the state-port enum) | tm                                   |
| `db_errors_total`             | C    | 1     | `port`, `kind`               | `unreachable` > 0 for 1 min: page    |
| `db_size_bytes`               | G    | bytes | `table` (closed set)         | Growth; tm                           |
| `db_expired_rows`             | G    | 1     | `table`                      | Rising for 24 h: `gc` is not running |

## Server: Transfer and Ingestion

| Name                               | Type | Unit  | Labels                                              | SLI or alert                       |
| ---------------------------------- | ---- | ----- | --------------------------------------------------- | ---------------------------------- |
| `upload_sessions`                  | G    | 1     | `state`                                             | —                                  |
| `upload_sessions_ended_total`      | C    | 1     | `outcome` (completed, failed, discarded, cancelled) | Failed share > 1%                  |
| `upload_bytes_total`               | C    | bytes | `role`                                              | Ingest rate                        |
| `upload_chunk_duration_seconds`    | H    | s     | —                                                   | p95 tm                             |
| `upload_chunk_refusals_total`      | C    | 1     | `code`                                              | Checksum refusals > 0: investigate |
| `upload_processing_queue`          | G    | 1     | —                                                   | Oldest > 10 min                    |
| `upload_processing_oldest_seconds` | G    | s     | —                                                   | > 600                              |
| `finalize_duration_seconds`        | H    | s     | `size_class`                                        | p95 tm                             |
| `finalize_failures_total`          | C    | 1     | `reason`                                            | `hash` or `storage` > 0: page      |
| `assets_indexed_total`             | C    | 1     | `kind` (upload, adoption, federation)               | —                                  |
| `fetch_bytes_total`                | C    | bytes | `role`                                              | —                                  |
| `fetch_first_byte_seconds`         | H    | s     | `role`                                              | p95 < 100 ms (goal, tm)            |
| `fetch_total`                      | C    | 1     | `outcome` (full, range, gone, missing, denied)      | `missing` rising                   |
| `sync_page_duration_seconds`       | H    | s     | `scope`                                             | p95 tm                             |
| `sync_cursor_refusals_total`       | C    | 1     | `reason` (stale, forged)                            | `stale` without a rebuild          |

## Server: Storage and Efficiency

`blob_root_degraded` and `blobs_lost` measure the states of :rule[design/transfer#F4] and :rule[design/transfer#R2].

| Name                            | Type | Unit  | Labels                                     | SLI or alert                                                       |
| ------------------------------- | ---- | ----- | ------------------------------------------ | ------------------------------------------------------------------ |
| `blob_root_free_bytes`          | G    | bytes | —                                          | < reserve × 2: warn; < reserve: page                               |
| `blob_root_degraded`            | G    | 0/1   | —                                          | 1: page                                                            |
| `blob_fsync_duration_seconds`   | H    | s     | `target` (stage, dir, ledger)              | p99 tm                                                             |
| `blob_fsync_errors_total`       | C    | 1     | `target`                                   | Any: page                                                          |
| `blob_read_errors_total`        | C    | 1     | —                                          | Any                                                                |
| `blobs`                         | G    | 1     | `role`                                     | —                                                                  |
| `blob_bytes`                    | G    | bytes | `role`                                     | —                                                                  |
| `blob_dedupe_hits_total`        | C    | 1     | `kind` (owner, session)                    | —                                                                  |
| `blob_dedupe_saved_bytes_total` | C    | bytes | —                                          | Efficiency; no alert                                               |
| `derivative_bytes_ratio`        | G    | ratio | —                                          | Derivative ÷ original bytes; tm                                    |
| `blob_overhead_bytes`           | G    | bytes | `part` (filesystem, rows, receipt, ledger) | Per blob, against [](/design/filesystem/server/#per-blob-overhead) |
| `assets_awaiting_original`      | G    | 1     | —                                          | Oldest > 14 d (tm)                                                 |
| `gc_findings`                   | G    | 1     | —                                          | > 0                                                                |
| `quota_accounts`                | G    | 1     | `state`                                    | Counts only, never per account                                     |

## Server: Integrity and Compliance

"Compliance" means checks that a promise in the design holds, not regulation. Until the endpoint exists, `ledger_unsigned_entries` is a field of the `ERROR` line that a late checkpoint logs (:rule[design/filesystem/ledger#L2]).

| Name                                 | Type | Unit  | Labels                                       | SLI or alert                                                                 |
| ------------------------------------ | ---- | ----- | -------------------------------------------- | ---------------------------------------------------------------------------- |
| `scrub_findings`                     | G    | 1     | `class`                                      | Any class but `orphan` and `stale_stage` > 0                                 |
| `scrub_truncated`                    | G    | 0/1   | —                                            | 1 twice running                                                              |
| `scrub_oldest_unread_seconds`        | G    | s     | —                                            | > 45 d; goal ≤ 30 d                                                          |
| `scrub_bytes_hashed_total`           | C    | bytes | —                                            | —                                                                            |
| `blobs_lost`                         | G    | 1     | `state` (awaiting, unrepairable)             | > 0: page                                                                    |
| `quarantine_objects`                 | G    | 1     | `reason`                                     | Rising                                                                       |
| `ledger_faults`                      | G    | 1     | `kind`                                       | > 0: page                                                                    |
| `ledger_append_errors_total`         | C    | 1     | —                                            | Any                                                                          |
| `ledger_unsigned_entries`            | G    | 1     | —                                            | > 64 or older than 5 s (:rule[design/filesystem/ledger#L2])                  |
| `receipts_issued_total`              | C    | 1     | —                                            | —                                                                            |
| `receipts_missing`                   | G    | 1     | —                                            | Indexed blob without one: > 0: page                                          |
| `receipt_signing_duration_seconds`   | H    | s     | —                                            | tm                                                                           |
| `verify_verdicts_total`              | C    | 1     | `verdict`, `deep`                            | `durable=false` > 0: investigate                                             |
| `job_last_success_timestamp_seconds` | G    | s     | `job` (gc, purge, scrub, scrub_deep, backup) | Age past its cadence ([](/design/server/storage/failure-matrix/#scheduling)) |
| `job_duration_seconds`               | G    | s     | `job`                                        | tm                                                                           |
| `retention_overdue_assets`           | G    | 1     | —                                            | Trash past its window and unpurged for 72 h                                  |
| `tls_or_key_expiry_seconds`          | G    | s     | `key` (tls, attestation)                     | < 14 d                                                                       |

## Client (Local Only)

Read through the diagnostics snapshot ([](/design/clients/#developer-live-metrics)) and `capsule diagnostics --json`. Never scraped or uploaded. The snapshot has the retries and the integrity rejections today; the rest is not measured yet ([#1833](https://github.com/Capsulsaurus/Capsule/issues/1833)). Labels may name formats and classes, never an asset.

| Name                                     | Type | Unit  | Labels             | Target                                                                  |
| ---------------------------------------- | ---- | ----- | ------------------ | ----------------------------------------------------------------------- |
| Chain timings                            | H    | s     | `format`           | [](/development/performance/) owns them                                 |
| `import_assets_total`                    | C    | 1     | `outcome`          | Failed share; tm                                                        |
| `import_stage_seconds`                   | H    | s     | `stage`, `format`  | tm                                                                      |
| `derivatives_deferred`                   | G    | 1     | `reason`           | —                                                                       |
| `derivative_bytes`                       | H    | bytes | `rung`, `format`   | tm ([](/design/protocol/transfer/image-latency/))                       |
| `upload_goodput_bytes_per_second`        | G    | B/s   | `connection_class` | tm                                                                      |
| `chunk_retries_total`                    | C    | 1     | `reason`           | tm                                                                      |
| `custody_lag_seconds`                    | H    | s     | —                  | Sealed to receipt; tm                                                   |
| `transfer_wait_seconds`                  | H    | s     | `class`            | Enqueue to first byte; tm                                               |
| `transfer_cancelled_total`               | C    | 1     | `class`, `stage`   | —                                                                       |
| `image_stage_seconds`                    | H    | s     | `surface`, `stage` | The image-latency budget                                                |
| `cache_hits_total`, `cache_misses_total` | C    | 1     | `rung`             | Hit share; tm                                                           |
| `client_findings`                        | G    | 1     | `code`             | [](/design/server/storage/failure-matrix/)                              |
| `cache_bytes`                            | G    | bytes | `rung`             | Within the budget                                                       |
| `integrity_rejections_total`             | C    | 1     | `state`            | Any is surfaced                                                         |
| `originals_unsafe`                       | G    | 1     | —                  | Assets with no durable verdict                                          |
| `sync_staleness_seconds`                 | G    | s     | —                  | The `sync_stale` rule                                                   |
| `staging_bytes`                          | G    | bytes | —                  | Within [](/design/apps/platform/background-transfer/#staging-directory) |
| `os_window_seconds`                      | H    | s     | `mechanism`, `end` | tm                                                                      |

## SLIs

| SLI              | Definition                                                    | Objective  |
| ---------------- | ------------------------------------------------------------- | ---------- |
| Availability     | Non-5xx share of non-bulk requests                            | to measure |
| Durability       | `blobs_lost{state="unrepairable"}` is 0                       | Always     |
| Ingest           | Share of sessions completed, of those that received all bytes | to measure |
| Receipt coverage | `receipts_missing` is 0                                       | Always     |

Uptime is measured from outside. A process cannot report its own absence.

## Validation

Nothing to test yet. With [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389): the registry equals these tables; random requests and ids create no series outside the closed sets; no planted id, address or file name appears in the output; a non-loopback listener with no token refuses to start; and a client session opens no connection beyond its configured servers.

## Gaps

The whole page, with three open decisions (a pull endpoint or an OTLP exporter, the operator's backup marker, and whether totals are exposed at all on a single-user server): [#1389](https://github.com/Capsulsaurus/Capsule/issues/1389).
