---
title: Version Registry
description: Every version scheme in the repository, where its value is declared, its bump rule and what a reader does with a newer one
audit: none
governs:
  - xtask/src/version_registry.rs
  - xtask/src/doc_tables.rs
  - capsule-core/src/crypto/primitives.rs
  - capsule-core/src/crypto/label.rs
  - capsule-core/src/sidecar/library_version.rs
  - capsule-core/src/backup/mod.rs
  - capsule-server/src/upload/policy.rs
  - capsule-server/src/sync/cursor.rs
  - capsule-server/migration/src/**
  - capsule-sdk/src/peering/channel.rs
  - capsule-library/src/db/schema.rs
  - capsule-cli/src/db/migrate.rs
  - capsule-cli/src/output.rs
  - capsule-core/src/crypto/authority/openmls_authority/mod.rs
  - capsule-core/src/crypto/keys/albumstore.rs
  - capsule-core/src/crypto/keys/sealed_secret.rs
  - capsule-core/src/crypto/provenance/manifest.rs
  - capsule-core/src/crypto/provenance/record.rs
  - capsule-core/src/crypto/storage_attestation.rs
  - capsule-core/src/enrollment.rs
  - capsule-core/src/lqip/mod.rs
  - capsule-core/src/sharing/mod.rs
  - capsule-core/src/sidecar/sidecar_v1.rs
  - capsule-library/src/account.rs
  - capsule-library/src/library/key_pins.rs
  - capsule-library/src/lifecycle/commit.rs
  - capsule-library/src/lifecycle/integrity.rs
  - capsule-library/src/lifecycle/record_copy.rs
  - capsule-sdk/src/peering/delegation.rs
  - capsule-server/src/attestation/mod.rs
  - capsule-server/src/ledger/directory.rs
  - capsule-server/src/ledger/mod.rs
---

A release, a peer and a stored file each carry version numbers, and there are dozens of them. Nobody can say what a
change breaks unless every one has a known owner, a rule for when it moves, and a stated behaviour for a reader that is
too old. This page is that list. [](/design/versioning/) owns the invariants behind it, and each scheme's own page owns
what the version means.

## Risk

A version that nothing compares protects nothing: the library config carries one that no reader checks. A version bumped in one place and not in another splits the system in two. And a table of values kept by
hand goes stale: this page once listed values that the code had already left behind. So it names where each value is
declared and holds no number of its own. A name with a dotted underline opens the declaration as it is in the code.

The tables are generated from a registry in `xtask`, by `mise run doc-tables`. A version constant is a Rust constant
outside the tests whose name says it is one: it ends in `VERSION`, `FORMAT`, `SCHEMA`, `PROTOCOL`, `CONTEXT`, `SUITE_ID`
or `BUILD`, with or without `_MIN` or `_MAX`, or in `_V` and a number. A constant that only repeats another of the same
name is not a second scheme. A few that match and version nothing, such as header names, are listed in the registry with
the reason. A version written as a bare literal, or under another name, is out of the check's sight, so those rows are
kept by hand.

Until [](#the-freeze), no scheme has a first-available version and none has a patch.

## Compatibility Classes

The classes are closed. Whatever the class, an object a reader does not understand is never modified
([](/design/versioning/#system-invariants), invariant 3).

| Class | A reader that meets a newer value                                |
| ----- | ---------------------------------------------------------------- |
| R     | Refuses to apply the whole object and leaves its bytes untouched |
| Q     | Quarantines the object verbatim and continues                    |
| F     | Falls back: the object is derived or advisory                    |
| W     | Negotiates a window; refuses writes outside it, keeps reads      |
| G     | Refuses to generate or build; affects only the repository        |
| —     | Nothing compares it                                              |

## Wire and Protocol

<!-- table:wire:start -->

| Scheme                       | Declared as                                                                                                                                             | Bump rule                                       | Class |
| ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ----- |
| API path                     | `/v1` in the route attributes                                                                                                                           | A change the protocol window cannot span        | R     |
| OpenAPI dialect              | :source[SPEC_VERSION]{file="capsule-server/src/lib.rs"}                                                                                                 | Toolchain decision                              | G     |
| OpenAPI `info.version`       | the protocol date                                                                                                                                       | With it, :rule[V1]                              | —     |
| Protocol date                | :source[PROTOCOL_VERSION]{file="capsule-core/src/crypto/primitives.rs"}                                                                                 | Any semantic change, or a new closed-enum value | W     |
| Server window                | :source[DEFAULT_PROTOCOL_MIN]{file="capsule-server/src/upload/policy.rs"} and :source[DEFAULT_PROTOCOL_MAX]{file="capsule-server/src/upload/policy.rs"} | Deprecation policy                              | W     |
| Minimum client build         | :source[DEFAULT_MIN_CLIENT_BUILD]{file="capsule-server/src/upload/policy.rs"}                                                                           | Deprecation policy                              | W     |
| Sync cursor                  | :source[CURSOR_VERSION]{file="capsule-server/src/sync/cursor.rs"}, :source[EPOCH_CURSOR_VERSION]{file="capsule-server/src/sync/cursor.rs"}              | Layout change; old cursors answer as malformed  | R     |
| Peering protocol             | :source[PEERING_PROTOCOL]{file="capsule-sdk/src/peering/channel.rs"} and :source[PEERING_PROTOCOL_MIN]{file="capsule-sdk/src/peering/channel.rs"}       | Frame or order change                           | W     |
| Offer exchange               | :source[OFFER_EXCHANGE_PROTOCOL]{file="capsule-sdk/src/peering/channel.rs"}                                                                             | Offer or answer frame change                    | W     |
| Hand-off container           | :source[HAND_OFF_FORMAT]{file="capsule-sdk/src/peering/delegation.rs"}                                                                                  | Layout change                                   | R     |
| Enrollment payload           | :source[ENROLLMENT_PAYLOAD_VERSION]{file="capsule-core/src/enrollment.rs"}                                                                              | Payload change                                  | R     |
| Federation contexts          | :source[REQUEST_CONTEXT]{file="capsule-server/src/federation/scheme.rs"}, :source[HINT_CONTEXT]{file="capsule-server/src/federation/hints.rs"}          | Signed bytes change                             | R     |
| Federation request, SDK side | :source[REQUEST_CONTEXT]{file="capsule-sdk/src/federation.rs"}                                                                                          | With the server's                               | R     |

<!-- table:wire:end -->

## Signed and Sealed Formats

<!-- table:formats:start -->

| Scheme                     | Declared as                                                                                                                                                                                            | Bump rule                                   | Class |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------- | ----- |
| Crypto suite               | :source[CRYPTO_SUITE_ID]{file="capsule-core/src/crypto/primitives.rs"}                                                                                                                                 | Any primitive changes                       | R     |
| MLS ciphersuite            | :source[PINNED_CIPHERSUITE_ID]{file="capsule-core/src/crypto/authority/openmls_authority/mod.rs"}                                                                                                      | New suite id                                | R     |
| Derivation labels          | :source[Label]{file="capsule-core/src/crypto/label.rs"}, one per derivation                                                                                                                            | Salt, input or output change                | R     |
| Signature contexts         | :source[SignedKind]{file="capsule-core/src/crypto/signed_kind.rs"}, one per kind of object                                                                                                             | Choice or order of the signed bytes changes | R     |
| Blob header                | :source[BLOB_FORMAT_VERSION]{file="capsule-core/src/crypto/encryption/header.rs"}                                                                                                                      | Layout, geometry or AAD change              | R     |
| Provenance record          | :source[PROVENANCE_RECORD_VERSION]{file="capsule-core/src/crypto/provenance/record.rs"}                                                                                                                | Field meaning change                        | Q     |
| Asset manifest             | :source[ASSET_MANIFEST_VERSION]{file="capsule-core/src/crypto/provenance/manifest.rs"} and its number, :source[ASSET_MANIFEST_SCHEMA]{file="capsule-core/src/crypto/provenance/manifest.rs"}           | Non-additive change                         | Q     |
| Derivative manifest        | :source[DERIVATIVE_MANIFEST_VERSION]{file="capsule-core/src/crypto/provenance/manifest.rs"} and its number, :source[DERIVATIVE_MANIFEST_SCHEMA]{file="capsule-core/src/crypto/provenance/manifest.rs"} | Non-additive change                         | R     |
| Sidecar                    | :source[SIDECAR_SCHEMA_V1]{file="capsule-core/src/sidecar/sidecar_v1.rs"}; the newest a server takes is :source[MAX_KNOWN_SIDECAR_SCHEMA]{file="capsule-server/src/negotiation.rs"}                    | Non-additive change                         | Q     |
| Album and stack documents  | :source[ALBUM_DOC_SCHEMA_V1]{file="capsule-core/src/sidecar/album_doc.rs"}, :source[STACK_DOC_SCHEMA_V1]{file="capsule-core/src/sidecar/stack_doc.rs"}                                                 | Non-additive change                         | Q     |
| LQIP                       | :source[LQIP_FORMAT_V2]{file="capsule-core/src/lqip/mod.rs"}                                                                                                                                           | Any encoding change                         | F     |
| Share metadata             | :source[SHARE_METADATA_VERSION]{file="capsule-core/src/sharing/record.rs"}                                                                                                                             | Non-additive change                         | R     |
| Custody receipt            | :source[RECEIPT_VERSION]{file="capsule-core/src/crypto/receipts.rs"}; :source[RECEIPT_VERSION_V1]{file="capsule-core/src/crypto/receipts.rs"} is still read                                            | Non-additive change                         | R     |
| Storage attestation        | :source[STORAGE_ATTESTATION_VERSION]{file="capsule-core/src/crypto/storage_attestation.rs"}                                                                                                            | Non-additive change                         | R     |
| Moderation entry           | :source[MODERATION_ENTRY_VERSION]{file="capsule-core/src/crypto/moderation_record.rs"}                                                                                                                 | Non-additive change                         | R     |
| Attestation-key succession | :source[ATTESTATION_SUCCESSION_VERSION]{file="capsule-core/src/crypto/attestation_keys.rs"}                                                                                                            | Signed fields change                        | R     |
| Owner ledger               | :source[LEDGER_VERSION]{file="capsule-server/src/ledger/mod.rs"}; :source[LEDGER_VERSION_V1]{file="capsule-server/src/ledger/mod.rs"} is read only                                                     | New kind or field                           | R     |
| Directory copy             | :source[DIRECTORY_COPY_VERSION]{file="capsule-server/src/ledger/directory.rs"}                                                                                                                         | Encoding change                             | R     |
| Backup artifact            | :source[ARTIFACT_FORMAT_VERSION]{file="capsule-core/src/backup/mod.rs"}                                                                                                                                | Required entry or crypto change             | R     |
| Recovery kit               | :source[RECOVERY_KIT_FORMAT]{file="capsule-core/src/backup/kit.rs"}                                                                                                                                    | File or printed layout change               | R     |
| Device cohort              | :source[DEVICE_COHORT_V1]{file="capsule-core/src/cohort.rs"}, and on Linux :source[MACHINE_ID_PREHASH_V1]{file="capsule-sdk/src/cohort/mod.rs"}                                                        | Input change                                | —     |
| Import scope               | :source[IMPORT_SCOPE_V1]{file="capsule-core/src/import/scope.rs"}                                                                                                                                      | Input change                                | —     |

<!-- table:formats:end -->

### Reserved names

A name is reserved when a v1 writer never emits it and a v1 reader refuses it, so a later version can define it without
giving old data a new meaning. These are held for an owner group key, which does not exist: the HKDF label prefix
`owner-group/`, the MLS exporter label prefix `capsule ogk`, the master-seal purpose `ogk`, and a separate escrow slot
kind. `key_epoch` in a blob header is an album epoch or 0 and never anything else. Only the escrow slots are enforced
today: each refuses a blob of another kind.

## Local Storage

<!-- table:storage:start -->

| Scheme                  | Declared as                                                                                                                                                                                                                                                                                               | Bump rule                                       | Class                     |
| ----------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ------------------------- |
| Library layout          | :source[CURRENT_LIBRARY_VERSION]{file="capsule-core/src/sidecar/library_version.rs"}, which a backup and a peer's artifact state too                                                                                                                                                                      | Incompatible layout                             | R, for an older value too |
| Library config          | :source[LIBRARY_CONFIG_VERSION]{file="capsule-core/src/sidecar/library_config.rs"}                                                                                                                                                                                                                        | Non-additive change                             | R                         |
| Catalog                 | :source[SCHEMA_VERSION]{file="capsule-library/src/db/schema.rs"} (library); the oldest it migrates is :source[BASELINE_VERSION]{file="capsule-library/src/db/migrate.rs"}                                                                                                                                 | One appended step                               | R                         |
| CLI database            | :source[SCHEMA_VERSION]{file="capsule-cli/src/db/migrate.rs"} (CLI)                                                                                                                                                                                                                                       | One appended step                               | R                         |
| Album store             | :source[ALBUM_STORE_VERSION]{file="capsule-core/src/crypto/keys/albumstore.rs"}                                                                                                                                                                                                                           | Encoding change                                 | R                         |
| Sealed secret           | :source[SEALED_SECRET_VERSION]{file="capsule-core/src/crypto/keys/sealed_secret.rs"}                                                                                                                                                                                                                      | Encoding change                                 | R                         |
| Device signer record    | :source[DEVICE_SIGNER_VERSION]{file="capsule-library/src/account.rs"}                                                                                                                                                                                                                                     | Encoding change                                 | R                         |
| Attestation key pins    | :source[PIN_FILE_VERSION]{file="capsule-library/src/library/key_pins.rs"}                                                                                                                                                                                                                                 | Encoding change                                 | R                         |
| Kept moderation entries | :source[FILE_VERSION]{file="capsule-library/src/library/moderation_evidence.rs"}                                                                                                                                                                                                                          | Encoding change                                 | R                         |
| Sync position           | :source[POSITION_VERSION]{file="capsule-sdk/src/sync/position.rs"}, kept by an app; another version starts the feed over                                                                                                                                                                                  | Encoding change                                 | F                         |
| Rewrite commit record   | :source[RECORD_VERSION]{file="capsule-library/src/lifecycle/commit.rs"}                                                                                                                                                                                                                                   | Encoding change                                 | R                         |
| Import record           | :source[FORMAT]{file="capsule-library/src/import/record.rs"}, on the first line of each run's file, and :source[RELOCATING_FORMAT]{file="capsule-library/src/import/record.rs"} for a run that relocates; the latest a build reads is :source[NEWEST_FORMAT]{file="capsule-library/src/import/record.rs"} | Line format change                              | R                         |
| Copy of the records     | :source[COPY_VERSION]{file="capsule-library/src/lifecycle/record_copy.rs"}; a copy of another version is made anew from the files                                                                                                                                                                         | Encoding change                                 | F                         |
| Quarantine note         | :source[NOTE_VERSION]{file="capsule-library/src/lifecycle/integrity.rs"}                                                                                                                                                                                                                                  | Encoding change                                 | R                         |
| MLS group state         | :source[GROUP_STATE_VERSION]{file="capsule-core/src/crypto/authority/openmls_authority/mod.rs"}                                                                                                                                                                                                           | Encoding change, OpenMLS's own storage included | R                         |
| Server migrations       | the migrations themselves                                                                                                                                                                                                                                                                                 | Append only, checksummed                        | R                         |
| Sealed TOTP secret      | :source[SEAL_V1]{file="capsule-server/src/auth/account_key.rs"}, a prefix of the stored text                                                                                                                                                                                                              | Encoding change                                 | R                         |

<!-- table:storage:end -->

## Product and Tooling Surfaces

<!-- table:tooling:start -->

| Scheme                  | Declared as                                                                                                                 | Bump rule                                                                 | Class |
| ----------------------- | --------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------- | ----- |
| Workspace               | `Cargo.toml`                                                                                                                | Semver at release                                                         | —     |
| Web and docs packages   | their `package.json`                                                                                                        | With the workspace                                                        | —     |
| CLI tree                | :source[COMMAND_TREE_SCHEMA]{file="capsule-cli/src/cli/mod.rs"} in `capsule-cli/cli-surface.json`                           | Rename or removal in the document format                                  | G     |
| CLI `--json`            | :source[SCHEMA]{file="capsule-cli/src/output.rs"} (CLI), one number for every command                                       | A member removed, renamed or given another meaning                        | —     |
| Server doctor `--json`  | :source[SCHEMA]{file="capsule-server/src/cli/doctor.rs"} (server doctor)                                                    | A member removed, renamed or given another meaning                        | —     |
| Export sidecar          | :source[SIDECAR_FORMAT]{file="capsule-library/src/export/document.rs"}, the first key of each JSON sidecar of an export     | A member removed, renamed or given another meaning                        | R     |
| Export manifest         | :source[MANIFEST_FORMAT]{file="capsule-library/src/export/document.rs"}, the first key of an export's `capsule-export.json` | A member removed, renamed or given another meaning, or a new role         | F     |
| Edit folder record      | :source[FORMAT]{file="capsule-library/src/export/edit.rs"}, the first key of an edit folder's `capsule-edit.json`           | A member removed, renamed or given another meaning, or a new kind of file | R     |
| FFI surface             | :source[SCHEMA]{file="xtask/src/bindings_surface.rs"} in `capsule-sdk/bindings-surface.json`                                | Reader would misread                                                      | G     |
| wasm surface            | `capsule-wasm/wasm-surface.d.ts`                                                                                            | None stated                                                               | —     |
| Sidecar schema document | :source[FORMAT]{file="xtask/src/metadata_schema.rs"} in `capsule-core/metadata-schema.json`                                 | Reader would misread                                                      | G     |
| Benchmark results       | :source[SCHEMA]{file="xtask/src/bench_apps.rs"} (benchmarks)                                                                | Reader would misread                                                      | G     |
| Model version           | the ML registry, per task                                                                                                   | New weights or pipeline                                                   | F     |
| Weight registry         | planned ([#1276](https://github.com/Capsulsaurus/Capsule/issues/1276))                                                      | Record format change                                                      | R     |
| Derivative generator    | :source[STILL_GENERATOR_VERSION]{file="capsule-core/src/media/derivative.rs"}, with a number for each row of settings       | Output change                                                             | F     |
| Android `versionCode`   | `gradle.properties`                                                                                                         | Every upload, strictly up                                                 | —     |
| Apple build number      | `capsule-swift/Project.swift`                                                                                               | Every upload, strictly up                                                 | —     |
| Docs versions           | `capsule-docs/public/versions.json`                                                                                         | One per minor release                                                     | F     |

<!-- table:tooling:end -->

## What Forces What

```mermaid title="Which version bump forces which"
flowchart TB
    prim["A primitive changes"] --> suite["Crypto suite"]
    suite --> proto["Protocol date"]
    suite --> backup["Backup artifact"]
    header["Blob header"] --> proto
    enum["Closed enum value"] --> proto
    sidecar["Sidecar schema"] --> proto
    manifest["Manifest or record version"] --> proto
    lqip["LQIP format"] -.-> sidecar
    proto --> golden["New golden fixtures"]
    proto --> window["Server window"]
    window --> client["Client releases:<br/>versionCode, build number"]
    weights["Model version"] --> gen["Derivative generator"]
    path["API path"] --> window
    cli["CLI tree or --json"] --> docs["Docs version"]
    client --> docs
```

An arrow means the bump is not complete until the target is raised or re-recorded. LQIP forces a sidecar bump only if
the map's shape changes. Catalog, CLI database and migrations stand alone.

## Rules

:::rules[Versions]{complete}

V1. The OpenAPI document's `info.version` is the protocol date, since the document is the contract.

V2. A verifier refuses a custody receipt of an unknown version as evidence, once its signature verifies, and whoever holds
its bytes keeps them.

V3 (planned #1816). Store build numbers come from the release workflow's run number and attempt, so a rebuild never
repeats one.

V4. A check fails when a version constant has no row here, when a row names a constant that does not exist, and when the
tables differ from the registry they are generated from.

V5. No value is reused or edited, and a patch never changes bytes: one that does is a new version.

:::

### Before the Freeze

Before the freeze no release holds data that has to be read later, so any format but those of a client library may
change in place with no bump, reader or migration. Such a change carries the `format-break` label, discards test data and re-records the golden fixtures in the same pull request. Overwriting a
recorded fixture is legitimate only now.

The formats of a client library are the exception, because real libraries exist from the alpha on. They are pinned since
library version 4, before the first real photo goes into a local library. A change of one comes with a version bump, and
with a migration that loses nothing ([](/design/versioning/#client-library-format)).

### The Freeze

The freeze is the commit that tags the first release holding real data
([#687](https://github.com/Capsulsaurus/Capsule/issues/687)).

:::rules[At the freeze and after]{complete}

F1 (planned #687). Every row gains a first-available version, and every class "—" is closed or accepted by the owner.

F2 (planned #687). Golden fixtures become append-only.

F3 (planned #687). Blob header, label, signature-context and generator changes are in before it, because none is
additive.

F4 (planned #687). The formats of a client library do not wait for the freeze: :rule[design/versioning#L1] says when
they are pinned, and :rule[design/versioning#L2] what a change of one ships with. A newer or older layout is refused
until there is a migrator.

:::

### After the Freeze

A value passes through these stages, and no others:

| Stage      | Meaning                                                                                    |
| ---------- | ------------------------------------------------------------------------------------------ |
| Added      | New value, readers first, writers one release later                                        |
| Current    | The only value new writes use                                                              |
| Superseded | Readable forever; no new writes                                                            |
| Deprecated | Announced ([](/design/threat-model/schema-rules/#min-supported-client-deprecation-policy)) |
| Withdrawn  | Writes refused, reads kept                                                                 |

## Validation

- The tables: `xtask/src/version_registry/tests.rs::the_registry_matches_the_code`, `a_constant_without_a_row_is_a_fault` and `a_row_without_its_constant_is_a_fault`.
- Wire and records: `capsule-e2e/tests/golden_wire.rs::the_current_protocol_version_has_golden_fixtures`.
- Catalog steps: `capsule-library/src/db/migrate/tests.rs::shipped_steps_are_immutable`, and the same test name in `capsule-cli/src/db/migrate/tests.rs`.
- The document's date: `capsule-server/src/openapi/tests.rs::the_document_describes_the_shared_contract`.
- Receipts: `capsule-library/src/library/receipts/tests.rs::a_receipt_of_an_unknown_version_is_no_evidence_and_is_kept`.
- Peering: `capsule-sdk/src/peering/tests.rs::version_window_negotiates_the_highest_common_version`.
- Cursor: `capsule-server/src/sync/cursor/tests.rs::a_cursor_of_the_wrong_shape_is_malformed_not_unauthentic`.
- Library layout: `capsule-library/tests/golden_library.rs::a_library_of_another_version_is_refused_untouched`.
- Copy of the records: `capsule-library/src/lifecycle/record_copy/tests.rs::the_copy_of_another_library_or_version_is_made_anew`.

No test covers the version of the library config, which nothing compares.

## Gaps

- Receipt versions are not compared ([#1609](https://github.com/Capsulsaurus/Capsule/issues/1609), :rule[V2]).
- Store build numbers wait for a workflow that uploads to a store ([#1816](https://github.com/Capsulsaurus/Capsule/issues/1816), :rule[V3]).
