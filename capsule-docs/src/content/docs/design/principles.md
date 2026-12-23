---
title: Core Principles
description: The core principles that guide the design and development of Capsule
audit:
  commit: 2345aa14a0b5798633254bd26ec0f8b5a15a20b7
  date: 2026-12-23
  digest: sha256:c3d3504dea926c5314bab1474385695afb3135f572228bcd3b9107f9749a7d9b
  basis: sha256:3fbca95bf8c632cbe60a53688e9618bbf69d238f4af9d6daafabb430d1bcb530
governs: none # binds every component rather than any one file
---

A photo library outlives the software that wrote it. Over its life it meets crashes, full disks, half-finished
uploads, old clients, new clients and a server nobody can vouch for. No list of features answers that; a small set of
habits, held everywhere, does. This page states them in order of priority: where two conflict, the earlier one wins.

## Threat

The failure these principles answer is quiet loss: a byte, an edit or an audit record that disappears without anyone
being told. A crash, a refused write or a quarantined file is acceptable, because a person can see it and act. The
[](/design/threat-model/) turns that into attackers and defenses, and [](/design/versioning/#system-invariants) into
nine invariants.

## Principles

:::rules[Principles, in order of priority]{complete}

P1. Capsule never deletes data unexpectedly. It deletes only in the strict cases a page names, and otherwise stops
early. A client's storage is assumed losable, so the server's durability is checked before a client relies on it
([](/design/transfer/durability/#verify-before-destroy)).

P2. A faulty, malicious or version-mismatched client never does irreparable damage to a user's data. The defenses are
owned by the [](/design/threat-model/).

P3. Metadata is encrypted with the data. Every boundary (album, peer, event, user, version) contains a failure: what
breaks on one side of it does not spread to the other.

P4. The filesystem can be rebuilt after partial corruption. Sidecars are the canonical metadata; a client's database
is a cache that can be rebuilt from them.

P5. Every media file is paired with a CBOR sidecar that holds all its stable and user-editable metadata and can be
read without a database.

P6. The original is the source of truth, and anything that is not an original can be rebuilt and is treated that way.

P7. A process can be repeated. Running it again from the same inputs gives the same result, and a retry does no more
than the first run.

P8. A file written whole is staged and renamed, never overwritten in place. Databases and append-only logs keep their
own crash safety and are the exceptions.

P9. Old software and new software meet. Old clients ignore what they do not know and keep it; new clients tolerate
what is missing ([](#postels-law-asymmetric)).

P10. A feature behaves the same whatever the connection. Each one works offline or needs the server, and says which:
an edit made offline is complete on the device, and sending it later is a separate step that can wait.

P11. Buffers and files written whole are 4 KiB-aligned unless a case demands otherwise. The rule does not reach
offsets inside a blob: a sealed blob starts with its header, so its chunks sit off the grid.

:::

### Postel's Law (asymmetric)

The usual advice is to be liberal in what one accepts. Taken literally it lets an old client accept a new structure,
drop the half it does not understand and sign the rest. Capsule splits the advice by whether the version is known.

:::rules[Liberal inside a version, closed across versions]{complete}

L1 (planned #1503). Inside a schema version it knows, a reader keeps unknown fields verbatim, at every depth, and
tolerates missing optional ones. Today a sidecar keeps them at the top level only.

L2. A structure announcing a schema version (`sidecar_schema`, `crypto_suite_id`, `protocol_version`) above the
receiver's maximum is never applied, written or parsed on a best-effort basis. A client keeps its bytes; a server
refuses the write. [](/design/threat-model/schema-rules/) has the grammar.

:::

## Single Source of Truth

Two pages that state the same choice will one day state two choices. So each subject has one owner, and everyone else
links to it.

:::rules[One owner per subject]{complete}

S1. Every primitive, construction, format and component identity is declared on exactly one page.

S2. Other pages link the declaration. Explaining a behaviour elsewhere is fine ("the tags catch a reordered chunk");
restating the choice ("we use SHA-256") is not.

:::

<!-- map:start -->

| Domain                                                                            | Owner doc                                      |
| --------------------------------------------------------------------------------- | ---------------------------------------------- |
| Principles                                                                        | [](/design/principles/)                        |
| System invariants, Album protocol version pinning                                 | [](/design/versioning/)                        |
| Outbound licence, Dependency-licence policy                                       | [](/design/licensing/)                         |
| Component dependencies                                                            | [](/development/components/)                   |
| Cryptographic primitives, Constructions, Version identifiers                      | [](/design/cryptography/primitives/)           |
| Key hierarchy, Account roots and recovery                                         | [](/design/cryptography/keys/)                 |
| Device keys, Device directory, Safety codes                                       | [](/design/cryptography/devices/)              |
| Album keys, Key delivery, Rotation                                                | [](/design/cryptography/album-keys/)           |
| Write authorization                                                               | [](/design/cryptography/write-authorization/)  |
| Asset and metadata encryption                                                     | [](/design/cryptography/encryption/)           |
| MLS membership, Ciphersuite binding                                               | [](/design/cryptography/mls/)                  |
| Comments                                                                          | [](/design/cryptography/comments/)             |
| Provenance chains, Signed manifests                                               | [](/design/cryptography/provenance/)           |
| Key envelopes                                                                     | [](/design/core/crypto/envelopes/)             |
| Payload inventory, Plaintext release                                              | [](/design/core/crypto/payloads/)              |
| Signature coverage                                                                | [](/design/core/crypto/signature-coverage/)    |
| MLS resilience                                                                    | [](/design/mls-resilience/)                    |
| CRDTs, Identifiers, Geolocation, Sidecar schema                                   | [](/design/metadata/)                          |
| Merge rules, Register order                                                       | [](/design/metadata/merge/)                    |
| Export stripping, Coarse location                                                 | [](/design/metadata/privacy/)                  |
| Library settings document                                                         | [](/design/metadata/settings/)                 |
| LQIP, Thumbnail and preview formats                                               | [](/design/thumbnails/)                        |
| Derivative generator versions, Re-optimisation policy                             | [](/design/core/media/derivative-versions/)    |
| Engine integration, Pinned model releases, Model identities, Embedding provenance | [](/design/ai/)                                |
| Alerts, Delivery, Wake tier                                                       | [](/design/notifications/)                     |
| Catalogs, Locale resolution, Error codes                                          | [](/design/i18n/)                              |
| API surface to transport map                                                      | [](/design/api-surfaces/)                      |
| Transport security                                                                | [](/design/networking/)                        |
| Connection classes, Admission                                                     | [](/design/networking-admission/)              |
| Retry classes, Server advice                                                      | [](/design/networking-adverse/)                |
| Identity binding, Auth flow                                                       | [](/design/authentication/)                    |
| OIDC sign-in                                                                      | [](/design/oidc/)                              |
| Tokens                                                                            | [](/design/sessions/)                          |
| Device cohorts                                                                    | [](/design/cohorts/)                           |
| Device enrollment                                                                 | [](/design/device-enrollment/)                 |
| Transfer failure model                                                            | [](/design/transfer/)                          |
| Upload protocol                                                                   | [](/design/transfer/upload/)                   |
| Upload client                                                                     | [](/design/transfer/upload-client/)            |
| Download                                                                          | [](/design/transfer/download/)                 |
| Transfer scheduler                                                                | [](/design/transfer/scheduler/)                |
| Storage durability, Verify-before-destroy                                         | [](/design/transfer/durability/)               |
| Image latency budget                                                              | [](/design/protocol/transfer/image-latency/)   |
| Sync feed                                                                         | [](/design/sync/)                              |
| Sync criteria                                                                     | [](/design/transfer/auto-sync/)                |
| Share links                                                                       | [](/design/share-links/)                       |
| Upload links, Guest drops                                                         | [](/design/web-upload/)                        |
| Federation trust, Capability tokens                                               | [](/design/federation/)                        |
| Egress pull                                                                       | [](/design/federation/pull/)                   |
| Aggregated albums                                                                 | [](/design/federation/albums/)                 |
| Client filesystem, Local index                                                    | [](/design/filesystem/client/)                 |
| Library self-maintenance, Atomic-write granularity                                | [](/design/filesystem/maintenance/)            |
| Offline-first requirements                                                        | [](/design/local-gallery/)                     |
| Import pipeline                                                                   | [](/design/import/pipeline/)                   |
| Tethered camera import                                                            | [](/design/import/camera-import/)              |
| Plaintext export, Archive format                                                  | [](/design/export/)                            |
| Backup container, Escrow, Recovery paths                                          | [](/design/backup-recovery/)                   |
| Stacking                                                                          | [](/design/organization/)                      |
| Trash retention                                                                   | [](/design/organization/deletion/)             |
| Smart-album predicate                                                             | [](/design/organization/smart-albums/)         |
| Search grammar, Search index                                                      | [](/design/search/)                            |
| Places, Map clustering, Place names                                               | [](/design/places/)                            |
| Face clustering, People corrections                                               | [](/design/people/)                            |
| Memory generators, Memory state                                                   | [](/design/memories/)                          |
| Server filesystem                                                                 | [](/design/filesystem/server/)                 |
| Owner ledger, Index rebuild                                                       | [](/design/filesystem/ledger/)                 |
| Required services, Server clock, Migrations                                       | [](/design/filesystem/operations/)             |
| Quota accounting and enforcement                                                  | [](/design/quota/)                             |
| Failure classes                                                                   | [](/design/server/storage/failure-matrix/)     |
| Lifecycle action set, Freshness gates, Server-side membership                     | [](/design/authorization/)                     |
| Rate limits                                                                       | [](/design/rate-limits/)                       |
| Account activity log                                                              | [](/design/activity-log/)                      |
| Moderation, Reporting, Blocklists                                                 | [](/design/moderation/)                        |
| Metric catalogue                                                                  | [](/design/server/runtime/metrics/)            |
| SDK guarantees                                                                    | [](/design/sdk/network-path/)                  |
| LAN discovery, Peer channel                                                       | [](/design/peering/)                           |
| Upload delegation                                                                 | [](/design/peering-delegation/)                |
| Client validation duties, Sandboxed decoder                                       | [](/design/clients/)                           |
| UI elements                                                                       | [](/design/apps/shared/ui-inventory/)          |
| Image inspection tools                                                            | [](/design/apps/shared/inspection-tools/)      |
| Client OS floors                                                                  | [](/design/apps/shared/client-floor/)          |
| Brand and docs-site presentation                                                  | [](/development/visual-language/)              |
| OS integrations                                                                   | [](/design/platform-integrations/)             |
| Background transfer                                                               | [](/design/apps/platform/background-transfer/) |
| Push relay                                                                        | [](/design/apps/platform/push-relay/)          |
| Client classes                                                                    | [](/design/threat-model/)                      |
| Risk register                                                                     | [](/design/threat-model/risks/)                |
| Damage scenarios                                                                  | [](/design/threat-model/scenarios/)            |
| Schema evolution, Deprecation                                                     | [](/design/threat-model/schema-rules/)         |
| Refuse-by-default validation invariants                                           | [](/design/threat-model/validation/)           |
| Test layers                                                                       | [](/development/testing/)                      |
| Performance metrics, Benchmarks                                                   | [](/development/performance/)                  |
| Supply-chain policy                                                               | [](/development/supply-chain/)                 |
| The cycle                                                                         | [](/development/cycle/)                        |
| Sandbox requirements                                                              | [](/development/sandbox/)                      |
| Developer-reference generation, Audit status                                      | [](/design/developer-docs/)                    |

<!-- map:end -->

## Doc Structure

How a page is written, and what it must contain, is [](/design/developer-docs/#writing-a-page).

## Implementation Status

Whether a rule is built is stated on the rule, not on the page: [](/design/developer-docs/#implementation-status).

## Audit Status

How a page comes to be shown as audited is [](/design/developer-docs/#audit-status).

## Validation

A principle is enforced where it is made concrete, so these tests belong to other pages:

- Nothing is lost when a process dies: `capsule-e2e/tests/kill_anywhere.rs::every_seeded_kill_converges_to_durable_once_and_indexed_once`.
- A newer catalog is left alone: `capsule-library/src/db/migrate/tests.rs::refusal_leaves_the_catalog_untouched`.
- Unknown keys survive a re-sign: `capsule-core/tests/codec_properties.rs::sidecar_unknown_fields_survive_a_re_sign`.

:rule[P10] and :rule[P11] have no test that checks them everywhere.

### Validation Tiers

A test's tier is decided by what is mocked, not by where the file lives.

:::rules[Tiers]{complete}

T1. A unit test mocks every peer and external system. It is deterministic and fast.

T2. A smoke test runs one module's real implementation with real I/O and backing services, such as a Postgres
container, and mocks its peers.

T3. An end-to-end test wires several modules against real infrastructure. The list of cases is bounded by the index in
[`capsule-e2e`](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-e2e/src/lib.rs); wanting more of them is a
sign of unwanted coupling.

:::

## Gaps

- Unknown keys nested inside a known sidecar value are dropped or refused ([#1503](https://github.com/Capsulsaurus/Capsule/issues/1503)).
