---
title: Version Registry
description: Every version scheme in the repository, where its value is declared, its bump rule and what a reader does with a newer one
maturity: tentative
audit: none
governs:
  - capsule-core/src/crypto/primitives.rs
  - capsule-core/src/sidecar/library_version.rs
  - capsule-core/src/backup/mod.rs
  - capsule-server/src/upload/policy.rs
  - capsule-server/src/sync/cursor.rs
  - capsule-server/migration/src/**
  - capsule-sdk/src/peering/channel.rs
  - capsule-library/src/db/schema.rs
  - capsule-cli/src/db/migrate.rs
  - capsule-core/src/crypto/authority/openmls_authority/mod.rs
  - capsule-core/src/crypto/keys/albumstore.rs
  - capsule-core/src/crypto/provenance/manifest.rs
  - capsule-core/src/crypto/provenance/record.rs
  - capsule-core/src/crypto/storage_attestation.rs
  - capsule-core/src/enrollment.rs
  - capsule-core/src/lqip/mod.rs
  - capsule-core/src/sharing/mod.rs
  - capsule-core/src/sidecar/sidecar_v1.rs
  - capsule-library/src/account.rs
  - capsule-library/src/library/key_pins.rs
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

A version that nothing compares protects nothing: the custody receipt and the library config each carry one that no
reader checks. A version bumped in one place and not in another splits the system in two. And a table of values kept by
hand goes stale: this page once listed values that the code had already left behind. So it names where each value is
declared and holds no number of its own. A name with a dotted underline opens the declaration as it is in the code.

Nothing is released. Until [](#the-freeze), no scheme has a first-available version and none has a patch.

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

| Scheme                 | Declared as                                                                                                                                             | Bump rule                                       | Class |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ----- |
| API path               | `/v1` in the route attributes                                                                                                                           | A change the protocol window cannot span        | R     |
| OpenAPI dialect        | :source[SPEC_VERSION]{file="capsule-server/src/lib.rs"}                                                                                                 | Toolchain decision                              | G     |
| OpenAPI `info.version` | the framework's default                                                                                                                                 | :rule[V1]                                       | —     |
| Protocol date          | :source[PROTOCOL_VERSION]{file="capsule-core/src/crypto/primitives.rs"}                                                                                 | Any semantic change, or a new closed-enum value | W     |
| Server window          | :source[DEFAULT_PROTOCOL_MIN]{file="capsule-server/src/upload/policy.rs"} and :source[DEFAULT_PROTOCOL_MAX]{file="capsule-server/src/upload/policy.rs"} | Deprecation policy                              | W     |
| Minimum client build   | :source[DEFAULT_MIN_CLIENT_BUILD]{file="capsule-server/src/upload/policy.rs"}                                                                           | Deprecation policy                              | W     |
| Sync cursor            | :source[CURSOR_VERSION]{file="capsule-server/src/sync/cursor.rs"}, :source[EPOCH_CURSOR_VERSION]{file="capsule-server/src/sync/cursor.rs"}              | Layout change; old cursors answer as malformed  | R     |
| Peering protocol       | :source[PEERING_PROTOCOL]{file="capsule-sdk/src/peering/channel.rs"} and :source[PEERING_PROTOCOL_MIN]{file="capsule-sdk/src/peering/channel.rs"}       | Frame or order change                           | W     |
| Offer exchange         | :source[OFFER_EXCHANGE_PROTOCOL]{file="capsule-sdk/src/peering/channel.rs"}                                                                             | Offer or answer frame change                    | W     |
| Hand-off container     | :source[HAND_OFF_FORMAT]{file="capsule-sdk/src/peering/delegation.rs"}                                                                                  | Layout change                                   | R     |
| Enrollment payload     | :source[ENROLLMENT_PAYLOAD_VERSION]{file="capsule-core/src/enrollment.rs"}                                                                              | Payload change                                  | R     |
| Federation contexts    | :source[REQUEST_CONTEXT]{file="capsule-server/src/federation/scheme.rs"}, :source[HINT_CONTEXT]{file="capsule-server/src/federation/hints.rs"}          | Signed bytes change                             | R     |

## Signed and Sealed Formats

| Scheme                    | Declared as                                                                                       | Bump rule                       | Class |
| ------------------------- | ------------------------------------------------------------------------------------------------- | ------------------------------- | ----- |
| Crypto suite              | :source[CRYPTO_SUITE_ID]{file="capsule-core/src/crypto/primitives.rs"}                            | Any primitive changes           | R     |
| MLS ciphersuite           | :source[PINNED_CIPHERSUITE_ID]{file="capsule-core/src/crypto/authority/openmls_authority/mod.rs"} | New suite id                    | R     |
| HKDF labels               | :source[info]{file="capsule-core/src/crypto/primitives.rs"}, one per derivation                   | Salt, input or output change    | R     |
| Blob header               | planned ([#1357](https://github.com/Capsulsaurus/Capsule/issues/1357))                            | Layout, geometry or AAD change  | R     |
| Provenance record         | :source[PROVENANCE_RECORD_VERSION]{file="capsule-core/src/crypto/provenance/record.rs"}           | Field meaning change            | Q     |
| Asset manifest            | :source[ASSET_MANIFEST_VERSION]{file="capsule-core/src/crypto/provenance/manifest.rs"}            | Non-additive change             | Q     |
| Derivative manifest       | :source[DERIVATIVE_MANIFEST_VERSION]{file="capsule-core/src/crypto/provenance/manifest.rs"}       | Non-additive change             | R     |
| Sidecar                   | :source[SIDECAR_SCHEMA_V1]{file="capsule-core/src/sidecar/sidecar_v1.rs"}                         | Non-additive change             | Q     |
| Album and stack documents | a leading schema field, as in the sidecar                                                         | Non-additive change             | Q     |
| LQIP                      | :source[LQIP_FORMAT_V1]{file="capsule-core/src/lqip/mod.rs"}                                      | Any encoding change             | F     |
| Share metadata            | :source[SHARE_METADATA_VERSION]{file="capsule-core/src/sharing/mod.rs"}                           | Non-additive change             | R     |
| Custody receipt           | :source[RECEIPT_VERSION]{file="capsule-server/src/attestation/mod.rs"}                            | Non-additive change             | —     |
| Storage attestation       | :source[STORAGE_ATTESTATION_VERSION]{file="capsule-core/src/crypto/storage_attestation.rs"}       | Non-additive change             | R     |
| Owner ledger              | :source[LEDGER_VERSION]{file="capsule-server/src/ledger/mod.rs"}                                  | New kind or field               | R     |
| Directory copy            | :source[DIRECTORY_COPY_VERSION]{file="capsule-server/src/ledger/directory.rs"}                    | Encoding change                 | R     |
| Backup artifact           | :source[ARTIFACT_FORMAT_VERSION]{file="capsule-core/src/backup/mod.rs"}                           | Required entry or crypto change | R     |
| Device cohort             | :source[DEVICE_COHORT_V1]{file="capsule-core/src/cohort.rs"}                                      | Input change                    | —     |
| Import scope              | :source[IMPORT_SCOPE_V1]{file="capsule-core/src/import/scope.rs"}                                 | Input change                    | —     |

### Reserved names

A name is reserved when a v1 writer never emits it and a v1 reader refuses it, so a later version can define it without
giving old data a new meaning. These are held for an owner group key, which does not exist: the HKDF label prefix
`owner-group/`, the MLS exporter label prefix `capsule ogk`, the master-seal purpose `ogk`, and a separate escrow slot
kind. `key_epoch` in a blob header is an album epoch or 0 and never anything else. Only the escrow slots are enforced
today: each refuses a blob of another kind.

## Local Storage

| Scheme               | Declared as                                                                          | Bump rule                | Class                     |
| -------------------- | ------------------------------------------------------------------------------------ | ------------------------ | ------------------------- |
| Library layout       | :source[CURRENT_LIBRARY_VERSION]{file="capsule-core/src/sidecar/library_version.rs"} | Incompatible layout      | R, for an older value too |
| Library config       | none                                                                                 | None stated              | —                         |
| Catalog              | :source[SCHEMA_VERSION]{file="capsule-library/src/db/schema.rs"} (library)           | One appended step        | R                         |
| CLI database         | :source[SCHEMA_VERSION]{file="capsule-cli/src/db/migrate.rs"} (CLI)                  | One appended step        | R                         |
| Album store          | :source[ALBUM_STORE_VERSION]{file="capsule-core/src/crypto/keys/albumstore.rs"}      | Encoding change          | R                         |
| Device signer record | :source[DEVICE_SIGNER_VERSION]{file="capsule-library/src/account.rs"}                | Encoding change          | R                         |
| Attestation key pins | :source[PIN_FILE_VERSION]{file="capsule-library/src/library/key_pins.rs"}            | Encoding change          | R                         |
| MLS group state      | none                                                                                 | None stated              | —                         |
| Server migrations    | the migrations themselves                                                            | Append only, checksummed | R                         |

## Product and Tooling Surfaces

| Scheme                | Declared in                                                                | Bump rule                                | Class |
| --------------------- | -------------------------------------------------------------------------- | ---------------------------------------- | ----- |
| Workspace             | `Cargo.toml`                                                               | Semver at release                        | —     |
| Web and docs packages | their `package.json`                                                       | With the workspace                       | —     |
| CLI tree              | `capsule-cli/cli-surface.json`                                             | Rename or removal in the document format | G     |
| CLI `--json`          | unversioned ([#1385](https://github.com/Capsulsaurus/Capsule/issues/1385)) | Undefined                                | —     |
| FFI surface           | `capsule-sdk/bindings-surface.json`                                        | Reader would misread                     | G     |
| wasm surface          | `capsule-wasm/wasm-surface.d.ts`                                           | None stated                              | —     |
| Model version         | the ML registry, per task                                                  | New weights or pipeline                  | F     |
| Weight registry       | planned ([#1276](https://github.com/Capsulsaurus/Capsule/issues/1276))     | Record format change                     | R     |
| Derivative generator  | planned ([#1362](https://github.com/Capsulsaurus/Capsule/issues/1362))     | Output change                            | F     |
| Android `versionCode` | `gradle.properties`                                                        | Every upload, strictly up                | —     |
| Apple build number    | `capsule-swift/Project.swift`                                              | Every upload, strictly up                | —     |
| Docs versions         | `capsule-docs/public/versions.json`                                        | One per minor release                    | F     |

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

:::rules[Versions]{open="rows for the schemes under Gaps"}

V1 (planned #1609). The OpenAPI document's `info.version` is the protocol date, since the document is the contract.

V2 (planned #1609). A verifier refuses an unknown receipt version and keeps the bytes.

V3 (planned #1609). Store build numbers come from the release workflow's run number and attempt, so a rebuild never
repeats one.

V4 (planned #1536). A test fails when a version constant has no row here, or a row names a constant that does not exist.

V5. No value is reused or edited, and a patch never changes bytes: one that does is a new version.

:::

### Before the Freeze

Nothing is released, so any format may change in place with no bump, reader or migration. Such a change carries the
`format-break` label, discards test data and re-records the golden fixtures in the same pull request. Overwriting a
recorded fixture is legitimate only now.

### The Freeze

The freeze is the commit that tags the first release holding real data
([#687](https://github.com/Capsulsaurus/Capsule/issues/687)).

:::rules[At the freeze and after]{complete}

F1 (planned #687). Every row gains a first-available version, and every class "—" is closed or accepted by the owner.

F2 (planned #687). Golden fixtures become append-only.

F3 (planned #687). Blob header, label, signature-context and generator changes are in before it, because none is
additive.

F4 (planned #687). The first library layout change after the freeze ships with a migrator. Until then a newer or older
layout is refused.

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

- Wire and records: `capsule-e2e/tests/golden_wire.rs::the_current_protocol_version_has_golden_fixtures`.
- Catalog steps: `capsule-library/src/db/migrate/tests.rs::shipped_steps_are_immutable`, and the same test name in `capsule-cli/src/db/migrate/tests.rs`.
- Peering: `capsule-sdk/src/peering/tests.rs::version_window_negotiates_the_highest_common_version`.
- Cursor: `capsule-server/src/sync/cursor/tests.rs::a_cursor_of_the_wrong_shape_is_malformed_not_unauthentic`.

No test covers the refusal of another library layout, the library config, or the HKDF labels beyond being distinct.

## Gaps

- Receipt versions are not compared ([#1609](https://github.com/Capsulsaurus/Capsule/issues/1609), :rule[V2]).
- `--json` output is unversioned ([#1385](https://github.com/Capsulsaurus/Capsule/issues/1385)).
- No row yet for peering adverts, MLS exporter labels and benchmark results.
- The MLS group state carries no format version at all ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)).
