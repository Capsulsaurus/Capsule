//! The version registry: every version scheme of the repository, and the proof that none is
//! missing.
//!
//! [Version registry] is the page. Its tables are written from [`WIRE`], [`FORMATS`],
//! [`STORAGE`] and [`TOOLING`], through [`doc_tables`](crate::doc_tables), and hold the name of
//! each constant rather than its value.
//!
//! # What counts as a version constant
//!
//! A `const` or `static` in Rust that is not test code, and whose name says it is a version: it
//! ends in `VERSION`, `FORMAT`, `SCHEMA`, `PROTOCOL`, `CONTEXT`, `SUITE_ID` or `BUILD`,
//! optionally followed by `_MIN` or `_MAX`, or it ends in `_V` and a number. Each one found has
//! to be in a row or in [`NOT_A_SCHEME`] with the reason. One whose value is another constant of
//! the same name is a second name for that constant and not a second scheme.
//!
//! What this cannot see is a version written as a bare literal, or under a name that does not
//! say so.
//!
//! [Version registry]: https://docs/design/foundations/version-registry/

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use eyre::{Context, Result, bail, ensure};
use regex::Regex;
use tracing::debug;

use crate::doc_tables::{Table, markdown};
use crate::rust_sources::production_sources;

/// Repo-relative path of the page.
pub(crate) const PAGE: &str =
    "capsule-docs/src/content/docs/design/foundations/version-registry.md";

/// A constant and the file that declares it.
type Constant = (&'static str, &'static str);

/// One version scheme.
struct Row {
    scheme: &'static str,
    /// Where the value is. `{NAME}` stands for one of `constants`.
    declared: &'static str,
    constants: &'static [Constant],
    /// What makes the value move.
    bump: &'static str,
    /// The compatibility class, as the page defines them.
    class: &'static str,
}

/// `Wire and Protocol` on the page.
const WIRE: &[Row] = &[
    Row {
        scheme: "API path",
        declared: "`/v1` in the route attributes",
        constants: &[],
        bump: "A change the protocol window cannot span",
        class: "R",
    },
    Row {
        scheme: "OpenAPI dialect",
        declared: "{SPEC_VERSION}",
        constants: &[("SPEC_VERSION", "capsule-server/src/lib.rs")],
        bump: "Toolchain decision",
        class: "G",
    },
    Row {
        scheme: "OpenAPI `info.version`",
        declared: "the protocol date",
        constants: &[],
        bump: "With it, :rule[V1]",
        class: "—",
    },
    Row {
        scheme: "Protocol date",
        declared: "{PROTOCOL_VERSION}",
        constants: &[("PROTOCOL_VERSION", "capsule-core/src/crypto/primitives.rs")],
        bump: "Any semantic change, or a new closed-enum value",
        class: "W",
    },
    Row {
        scheme: "Server window",
        declared: "{DEFAULT_PROTOCOL_MIN} and {DEFAULT_PROTOCOL_MAX}",
        constants: &[
            (
                "DEFAULT_PROTOCOL_MIN",
                "capsule-server/src/upload/policy.rs",
            ),
            (
                "DEFAULT_PROTOCOL_MAX",
                "capsule-server/src/upload/policy.rs",
            ),
        ],
        bump: "Deprecation policy",
        class: "W",
    },
    Row {
        scheme: "Minimum client build",
        declared: "{DEFAULT_MIN_CLIENT_BUILD}",
        constants: &[(
            "DEFAULT_MIN_CLIENT_BUILD",
            "capsule-server/src/upload/policy.rs",
        )],
        bump: "Deprecation policy",
        class: "W",
    },
    Row {
        scheme: "Sync cursor",
        declared: "{CURSOR_VERSION}, {EPOCH_CURSOR_VERSION}",
        constants: &[
            ("CURSOR_VERSION", "capsule-server/src/sync/cursor.rs"),
            ("EPOCH_CURSOR_VERSION", "capsule-server/src/sync/cursor.rs"),
        ],
        bump: "Layout change; old cursors answer as malformed",
        class: "R",
    },
    Row {
        scheme: "Peering protocol",
        declared: "{PEERING_PROTOCOL} and {PEERING_PROTOCOL_MIN}",
        constants: &[
            ("PEERING_PROTOCOL", "capsule-sdk/src/peering/channel.rs"),
            ("PEERING_PROTOCOL_MIN", "capsule-sdk/src/peering/channel.rs"),
        ],
        bump: "Frame or order change",
        class: "W",
    },
    Row {
        scheme: "Offer exchange",
        declared: "{OFFER_EXCHANGE_PROTOCOL}",
        constants: &[(
            "OFFER_EXCHANGE_PROTOCOL",
            "capsule-sdk/src/peering/channel.rs",
        )],
        bump: "Offer or answer frame change",
        class: "W",
    },
    Row {
        scheme: "Hand-off container",
        declared: "{HAND_OFF_FORMAT}",
        constants: &[("HAND_OFF_FORMAT", "capsule-sdk/src/peering/delegation.rs")],
        bump: "Layout change",
        class: "R",
    },
    Row {
        scheme: "Enrollment payload",
        declared: "{ENROLLMENT_PAYLOAD_VERSION}",
        constants: &[(
            "ENROLLMENT_PAYLOAD_VERSION",
            "capsule-core/src/enrollment.rs",
        )],
        bump: "Payload change",
        class: "R",
    },
    Row {
        scheme: "Federation contexts",
        declared: "{REQUEST_CONTEXT}, {HINT_CONTEXT}",
        constants: &[
            ("REQUEST_CONTEXT", "capsule-server/src/federation/scheme.rs"),
            ("HINT_CONTEXT", "capsule-server/src/federation/hints.rs"),
        ],
        bump: "Signed bytes change",
        class: "R",
    },
    Row {
        scheme: "Federation request, SDK side",
        declared: "{REQUEST_CONTEXT}",
        constants: &[("REQUEST_CONTEXT", "capsule-sdk/src/federation.rs")],
        bump: "With the server's",
        class: "R",
    },
];

/// `Signed and Sealed Formats` on the page.
const FORMATS: &[Row] = &[
    Row {
        scheme: "Crypto suite",
        declared: "{CRYPTO_SUITE_ID}",
        constants: &[("CRYPTO_SUITE_ID", "capsule-core/src/crypto/primitives.rs")],
        bump: "Any primitive changes",
        class: "R",
    },
    Row {
        scheme: "MLS ciphersuite",
        declared: "{PINNED_CIPHERSUITE_ID}",
        constants: &[(
            "PINNED_CIPHERSUITE_ID",
            "capsule-core/src/crypto/authority/openmls_authority/mod.rs",
        )],
        bump: "New suite id",
        class: "R",
    },
    Row {
        scheme: "Derivation labels",
        declared: "{Label}, one per derivation",
        constants: &[("Label", "capsule-core/src/crypto/label.rs")],
        bump: "Salt, input or output change",
        class: "R",
    },
    Row {
        scheme: "Signature contexts",
        declared: "{SignedKind}, one per kind of object",
        constants: &[("SignedKind", "capsule-core/src/crypto/signed_kind.rs")],
        bump: "Choice or order of the signed bytes changes",
        class: "R",
    },
    Row {
        scheme: "Blob header",
        declared: "{BLOB_FORMAT_VERSION}",
        constants: &[(
            "BLOB_FORMAT_VERSION",
            "capsule-core/src/crypto/encryption/header.rs",
        )],
        bump: "Layout, geometry or AAD change",
        class: "R",
    },
    Row {
        scheme: "Provenance record",
        declared: "{PROVENANCE_RECORD_VERSION}",
        constants: &[(
            "PROVENANCE_RECORD_VERSION",
            "capsule-core/src/crypto/provenance/record.rs",
        )],
        bump: "Field meaning change",
        class: "Q",
    },
    Row {
        scheme: "Asset manifest",
        declared: "{ASSET_MANIFEST_VERSION} and its number, {ASSET_MANIFEST_SCHEMA}",
        constants: &[
            (
                "ASSET_MANIFEST_SCHEMA",
                "capsule-core/src/crypto/provenance/manifest.rs",
            ),
            (
                "ASSET_MANIFEST_VERSION",
                "capsule-core/src/crypto/provenance/manifest.rs",
            ),
        ],
        bump: "Non-additive change",
        class: "Q",
    },
    Row {
        scheme: "Derivative manifest",
        declared: "{DERIVATIVE_MANIFEST_VERSION} and its number, {DERIVATIVE_MANIFEST_SCHEMA}",
        constants: &[
            (
                "DERIVATIVE_MANIFEST_SCHEMA",
                "capsule-core/src/crypto/provenance/manifest.rs",
            ),
            (
                "DERIVATIVE_MANIFEST_VERSION",
                "capsule-core/src/crypto/provenance/manifest.rs",
            ),
        ],
        bump: "Non-additive change",
        class: "R",
    },
    Row {
        scheme: "Sidecar",
        declared: "{SIDECAR_SCHEMA_V1}; the newest a server takes is {MAX_KNOWN_SIDECAR_SCHEMA}",
        constants: &[
            (
                "MAX_KNOWN_SIDECAR_SCHEMA",
                "capsule-server/src/negotiation.rs",
            ),
            (
                "SIDECAR_SCHEMA_V1",
                "capsule-core/src/sidecar/sidecar_v1.rs",
            ),
        ],
        bump: "Non-additive change",
        class: "Q",
    },
    Row {
        scheme: "Album and stack documents",
        declared: "{ALBUM_DOC_SCHEMA_V1}, {STACK_DOC_SCHEMA_V1}",
        constants: &[
            (
                "ALBUM_DOC_SCHEMA_V1",
                "capsule-core/src/sidecar/album_doc.rs",
            ),
            (
                "STACK_DOC_SCHEMA_V1",
                "capsule-core/src/sidecar/stack_doc.rs",
            ),
        ],
        bump: "Non-additive change",
        class: "Q",
    },
    Row {
        scheme: "LQIP",
        declared: "{LQIP_FORMAT_V2}",
        constants: &[("LQIP_FORMAT_V2", "capsule-core/src/lqip/mod.rs")],
        bump: "Any encoding change",
        class: "F",
    },
    Row {
        scheme: "Share metadata",
        declared: "{SHARE_METADATA_VERSION}",
        constants: &[(
            "SHARE_METADATA_VERSION",
            "capsule-core/src/sharing/record.rs",
        )],
        bump: "Non-additive change",
        class: "R",
    },
    Row {
        scheme: "Custody receipt",
        declared: "{RECEIPT_VERSION}; {RECEIPT_VERSION_V1} is still read",
        constants: &[
            ("RECEIPT_VERSION", "capsule-core/src/crypto/receipts.rs"),
            ("RECEIPT_VERSION_V1", "capsule-core/src/crypto/receipts.rs"),
        ],
        bump: "Non-additive change",
        class: "R",
    },
    Row {
        scheme: "Storage attestation",
        declared: "{STORAGE_ATTESTATION_VERSION}",
        constants: &[(
            "STORAGE_ATTESTATION_VERSION",
            "capsule-core/src/crypto/storage_attestation.rs",
        )],
        bump: "Non-additive change",
        class: "R",
    },
    Row {
        scheme: "Moderation entry",
        declared: "{MODERATION_ENTRY_VERSION}",
        constants: &[(
            "MODERATION_ENTRY_VERSION",
            "capsule-core/src/crypto/moderation_record.rs",
        )],
        bump: "Non-additive change",
        class: "R",
    },
    Row {
        scheme: "Attestation-key succession",
        declared: "{ATTESTATION_SUCCESSION_VERSION}",
        constants: &[(
            "ATTESTATION_SUCCESSION_VERSION",
            "capsule-core/src/crypto/attestation_keys.rs",
        )],
        bump: "Signed fields change",
        class: "R",
    },
    Row {
        scheme: "Owner ledger",
        declared: "{LEDGER_VERSION}; {LEDGER_VERSION_V1} is read only",
        constants: &[
            ("LEDGER_VERSION_V1", "capsule-server/src/ledger/mod.rs"),
            ("LEDGER_VERSION", "capsule-server/src/ledger/mod.rs"),
        ],
        bump: "New kind or field",
        class: "R",
    },
    Row {
        scheme: "Directory copy",
        declared: "{DIRECTORY_COPY_VERSION}",
        constants: &[(
            "DIRECTORY_COPY_VERSION",
            "capsule-server/src/ledger/directory.rs",
        )],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Backup artifact",
        declared: "{ARTIFACT_FORMAT_VERSION}",
        constants: &[("ARTIFACT_FORMAT_VERSION", "capsule-core/src/backup/mod.rs")],
        bump: "Required entry or crypto change",
        class: "R",
    },
    Row {
        scheme: "Recovery kit",
        declared: "{RECOVERY_KIT_FORMAT}",
        constants: &[("RECOVERY_KIT_FORMAT", "capsule-core/src/backup/kit.rs")],
        bump: "File or printed layout change",
        class: "R",
    },
    Row {
        scheme: "Device cohort",
        declared: "{DEVICE_COHORT_V1}, and on Linux {MACHINE_ID_PREHASH_V1}",
        constants: &[
            ("MACHINE_ID_PREHASH_V1", "capsule-sdk/src/cohort/mod.rs"),
            ("DEVICE_COHORT_V1", "capsule-core/src/cohort.rs"),
        ],
        bump: "Input change",
        class: "—",
    },
    Row {
        scheme: "Import scope",
        declared: "{IMPORT_SCOPE_V1}",
        constants: &[("IMPORT_SCOPE_V1", "capsule-core/src/import/scope.rs")],
        bump: "Input change",
        class: "—",
    },
];

/// `Local Storage` on the page.
const STORAGE: &[Row] = &[
    Row {
        scheme: "Library layout",
        declared: "{CURRENT_LIBRARY_VERSION}, which a backup and a peer's artifact state too",
        constants: &[(
            "CURRENT_LIBRARY_VERSION",
            "capsule-core/src/sidecar/library_version.rs",
        )],
        bump: "Incompatible layout",
        class: "R, for an older value too",
    },
    Row {
        scheme: "Library config",
        declared: "{LIBRARY_CONFIG_VERSION}",
        constants: &[(
            "LIBRARY_CONFIG_VERSION",
            "capsule-core/src/sidecar/library_config.rs",
        )],
        bump: "Non-additive change",
        class: "R",
    },
    Row {
        scheme: "Catalog",
        declared: "{SCHEMA_VERSION} (library); the oldest it migrates is {BASELINE_VERSION}",
        constants: &[
            ("BASELINE_VERSION", "capsule-library/src/db/migrate.rs"),
            ("SCHEMA_VERSION", "capsule-library/src/db/schema.rs"),
        ],
        bump: "One appended step",
        class: "R",
    },
    Row {
        scheme: "CLI database",
        declared: "{SCHEMA_VERSION} (CLI)",
        constants: &[("SCHEMA_VERSION", "capsule-cli/src/db/migrate.rs")],
        bump: "One appended step",
        class: "R",
    },
    Row {
        scheme: "Album store",
        declared: "{ALBUM_STORE_VERSION}",
        constants: &[(
            "ALBUM_STORE_VERSION",
            "capsule-core/src/crypto/keys/albumstore.rs",
        )],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Sealed secret",
        declared: "{SEALED_SECRET_VERSION}",
        constants: &[(
            "SEALED_SECRET_VERSION",
            "capsule-core/src/crypto/keys/sealed_secret.rs",
        )],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Device signer record",
        declared: "{DEVICE_SIGNER_VERSION}",
        constants: &[("DEVICE_SIGNER_VERSION", "capsule-library/src/account.rs")],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Attestation key pins",
        declared: "{PIN_FILE_VERSION}",
        constants: &[(
            "PIN_FILE_VERSION",
            "capsule-library/src/library/key_pins.rs",
        )],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Kept moderation entries",
        declared: "{FILE_VERSION}",
        constants: &[(
            "FILE_VERSION",
            "capsule-library/src/library/moderation_evidence.rs",
        )],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Sync position",
        declared: "{POSITION_VERSION}, kept by an app; another version starts the feed over",
        constants: &[("POSITION_VERSION", "capsule-sdk/src/sync/position.rs")],
        bump: "Encoding change",
        class: "F",
    },
    Row {
        scheme: "Rewrite commit record",
        declared: "{RECORD_VERSION}",
        constants: &[("RECORD_VERSION", "capsule-library/src/lifecycle/commit.rs")],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "Import record",
        declared: "{FORMAT}, on the first line of each run's file, and {RELOCATING_FORMAT} for a run \
                   that relocates; the latest a build reads is {NEWEST_FORMAT}",
        constants: &[
            ("FORMAT", "capsule-library/src/import/record.rs"),
            ("RELOCATING_FORMAT", "capsule-library/src/import/record.rs"),
            ("NEWEST_FORMAT", "capsule-library/src/import/record.rs"),
        ],
        bump: "Line format change",
        class: "R",
    },
    Row {
        scheme: "Copy of the records",
        declared: "{COPY_VERSION}; a copy of another version is made anew from the files",
        constants: &[(
            "COPY_VERSION",
            "capsule-library/src/lifecycle/record_copy.rs",
        )],
        bump: "Encoding change",
        class: "F",
    },
    Row {
        scheme: "Quarantine note",
        declared: "{NOTE_VERSION}",
        constants: &[("NOTE_VERSION", "capsule-library/src/lifecycle/integrity.rs")],
        bump: "Encoding change",
        class: "R",
    },
    Row {
        scheme: "MLS group state",
        declared: "{GROUP_STATE_VERSION}",
        constants: &[(
            "GROUP_STATE_VERSION",
            "capsule-core/src/crypto/authority/openmls_authority/mod.rs",
        )],
        bump: "Encoding change, OpenMLS's own storage included",
        class: "R",
    },
    Row {
        scheme: "Server migrations",
        declared: "the migrations themselves",
        constants: &[],
        bump: "Append only, checksummed",
        class: "R",
    },
    Row {
        scheme: "Sealed TOTP secret",
        declared: "{SEAL_V1}, a prefix of the stored text",
        constants: &[("SEAL_V1", "capsule-server/src/auth/account_key.rs")],
        bump: "Encoding change",
        class: "R",
    },
];

/// `Product and Tooling Surfaces` on the page.
const TOOLING: &[Row] = &[
    Row {
        scheme: "Workspace",
        declared: "`Cargo.toml`",
        constants: &[],
        bump: "Semver at release",
        class: "—",
    },
    Row {
        scheme: "Web and docs packages",
        declared: "their `package.json`",
        constants: &[],
        bump: "With the workspace",
        class: "—",
    },
    Row {
        scheme: "CLI tree",
        declared: "{COMMAND_TREE_SCHEMA} in `capsule-cli/cli-surface.json`",
        constants: &[("COMMAND_TREE_SCHEMA", "capsule-cli/src/cli/mod.rs")],
        bump: "Rename or removal in the document format",
        class: "G",
    },
    Row {
        scheme: "CLI `--json`",
        declared: "{SCHEMA} (CLI), one number for every command",
        constants: &[("SCHEMA", "capsule-cli/src/output.rs")],
        bump: "A member removed, renamed or given another meaning",
        class: "—",
    },
    Row {
        scheme: "Server doctor `--json`",
        declared: "{SCHEMA} (server doctor)",
        constants: &[("SCHEMA", "capsule-server/src/cli/doctor.rs")],
        bump: "A member removed, renamed or given another meaning",
        class: "—",
    },
    Row {
        scheme: "Export sidecar",
        declared: "{SIDECAR_FORMAT}, the first key of each JSON sidecar of an export",
        constants: &[("SIDECAR_FORMAT", "capsule-library/src/export/document.rs")],
        bump: "A member removed, renamed or given another meaning",
        class: "R",
    },
    Row {
        scheme: "Export manifest",
        declared: "{MANIFEST_FORMAT}, the first key of an export's `capsule-export.json`",
        constants: &[("MANIFEST_FORMAT", "capsule-library/src/export/document.rs")],
        bump: "A member removed, renamed or given another meaning, or a new role",
        class: "F",
    },
    Row {
        scheme: "Edit folder record",
        declared: "{FORMAT}, the first key of an edit folder's `capsule-edit.json`",
        constants: &[("FORMAT", "capsule-library/src/export/edit.rs")],
        bump: "A member removed, renamed or given another meaning, or a new kind of file",
        class: "R",
    },
    Row {
        scheme: "FFI surface",
        declared: "{SCHEMA} in `capsule-sdk/bindings-surface.json`",
        constants: &[("SCHEMA", "xtask/src/bindings_surface.rs")],
        bump: "Reader would misread",
        class: "G",
    },
    Row {
        scheme: "wasm surface",
        declared: "`capsule-wasm/wasm-surface.d.ts`",
        constants: &[],
        bump: "None stated",
        class: "—",
    },
    Row {
        scheme: "Sidecar schema document",
        declared: "{FORMAT} in `capsule-core/metadata-schema.json`",
        constants: &[("FORMAT", "xtask/src/metadata_schema.rs")],
        bump: "Reader would misread",
        class: "G",
    },
    Row {
        scheme: "Benchmark results",
        declared: "{SCHEMA} (benchmarks)",
        constants: &[("SCHEMA", "xtask/src/bench_apps.rs")],
        bump: "Reader would misread",
        class: "G",
    },
    Row {
        scheme: "Model version",
        declared: "the ML registry, per task",
        constants: &[],
        bump: "New weights or pipeline",
        class: "F",
    },
    Row {
        scheme: "Weight registry",
        declared: "planned ([#1276](https://github.com/Capsulsaurus/Capsule/issues/1276))",
        constants: &[],
        bump: "Record format change",
        class: "R",
    },
    Row {
        scheme: "Derivative generator",
        declared: "{STILL_GENERATOR_VERSION}, with a number for each row of settings",
        constants: &[(
            "STILL_GENERATOR_VERSION",
            "capsule-core/src/media/derivative.rs",
        )],
        bump: "Output change",
        class: "F",
    },
    Row {
        scheme: "Android `versionCode`",
        declared: "`gradle.properties`",
        constants: &[],
        bump: "Every upload, strictly up",
        class: "—",
    },
    Row {
        scheme: "Apple build number",
        declared: "`capsule-swift/Project.swift`",
        constants: &[],
        bump: "Every upload, strictly up",
        class: "—",
    },
    Row {
        scheme: "Docs versions",
        declared: "`capsule-docs/public/versions.json`",
        constants: &[],
        bump: "One per minor release",
        class: "F",
    },
];

/// Constants whose names match and which version nothing.
const NOT_A_SCHEME: &[(&str, &str, &str)] = &[
    (
        "PROTOCOL",
        "capsule-server/src/negotiation.rs",
        "a header name",
    ),
    (
        "PROTOCOL_MIN",
        "capsule-server/src/negotiation.rs",
        "a header name",
    ),
    (
        "PROTOCOL_MAX",
        "capsule-server/src/negotiation.rs",
        "a header name",
    ),
    (
        "MIN_CLIENT_BUILD",
        "capsule-server/src/negotiation.rs",
        "a header name",
    ),
    (
        "SIDECAR_SCHEMA",
        "capsule-server/src/negotiation.rs",
        "a header name",
    ),
    ("SCHEMA", "capsule-cli/src/cli/mod.rs", "a clap argument id"),
    (
        "SCHEMA",
        "capsule-app/src/remember.rs",
        "the name of the key store's items, which never changes",
    ),
    (
        "CLIENT_BUILD",
        "capsule-sdk/src/net/negotiation.rs",
        "the workspace version, which has a row",
    ),
    (
        "MAX_ROSTER_VERSION",
        "capsule-server/src/membership/mod.rs",
        "a limit on an album's own counter",
    ),
    (
        "MAX_FIRST_VERSION",
        "capsule-server/src/directory/succession.rs",
        "a limit on an account's own counter",
    ),
    (
        "ALBUM_CONTEXT",
        "capsule-core/src/crypto/authority/openmls_authority/context.rs",
        "the codepoint of a group-context extension",
    ),
    (
        "NO_IMAGE_PROTOCOL",
        "capsule-cli/src/tui/library.rs",
        "a message",
    ),
    (
        "DNG_VERSION",
        "capsule-core/src/media/whole/tiff.rs",
        "a TIFF tag number",
    ),
    (
        "TAG_DNG_VERSION",
        "capsule-core/src/media/tiff_bounds.rs",
        "a TIFF tag number",
    ),
    (
        "TAG_EXIF_VERSION",
        "xtask/src/screenshot/capture_exif.rs",
        "a TIFF tag number",
    ),
    (
        "TPM_CC_FLUSH_CONTEXT",
        "capsule-library/src/signers/tbs.rs",
        "a TPM command code",
    ),
    (
        "PROTOCOL_VERSION",
        "ptpip-rs/src/packet.rs",
        "the camera protocol's version, fixed by its standard",
    ),
    (
        "EXT_DEVICE_INFO_VERSION",
        "ptpip-rs/src/vendor/sony.rs",
        "the camera vendor's version",
    ),
];

/// The tables of the page, after proving them complete against the sources under `root`.
pub(crate) fn tables(root: &Path) -> Result<Vec<Table>> {
    let found = scan(root)?;
    let faults = faults(&found, &rows(), root)?;
    if !faults.is_empty() {
        bail!(
            "the version registry (xtask/src/version_registry.rs) does not match the code:\n  {}",
            faults.join("\n  ")
        );
    }
    [
        ("wire", WIRE),
        ("formats", FORMATS),
        ("storage", STORAGE),
        ("tooling", TOOLING),
    ]
    .into_iter()
    .map(|(name, rows)| {
        Ok(Table {
            name,
            markdown: render(rows)?,
        })
    })
    .collect()
}

fn rows() -> Vec<&'static Row> {
    [WIRE, FORMATS, STORAGE, TOOLING]
        .into_iter()
        .flatten()
        .collect()
}

fn render(rows: &[Row]) -> Result<String> {
    let cells = rows
        .iter()
        .map(|row| {
            let mut declared = row.declared.to_string();
            for (name, file) in row.constants {
                let slot = format!("{{{name}}}");
                ensure!(
                    declared.contains(&slot),
                    "{}: {name} is not shown",
                    row.scheme
                );
                declared = declared.replace(&slot, &format!(":source[{name}]{{file=\"{file}\"}}"));
            }
            Ok(vec![
                row.scheme.to_string(),
                declared,
                row.bump.to_string(),
                row.class.to_string(),
            ])
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(markdown(
        &["Scheme", "Declared as", "Bump rule", "Class"],
        &cells,
    ))
}

/// Everything wrong between the version constants `found` and the registry.
fn faults(found: &BTreeSet<(String, String)>, rows: &[&Row], root: &Path) -> Result<Vec<String>> {
    let registered: BTreeSet<Constant> = rows
        .iter()
        .flat_map(|row| row.constants.iter().copied())
        .collect();
    let excused: BTreeSet<Constant> = NOT_A_SCHEME
        .iter()
        .map(|(name, file, _)| (*name, *file))
        .collect();
    let mut faults = Vec::new();
    for (name, file) in found {
        let key = (name.as_str(), file.as_str());
        if !registered.contains(&key) && !excused.contains(&key) {
            faults.push(format!("{name} in {file} has no row"));
        }
    }
    for (name, file) in registered.union(&excused) {
        let source = fs::read_to_string(root.join(file)).unwrap_or_default();
        if !declares(&source, name)? {
            faults.push(format!("{name} is not declared in {file}"));
        }
    }
    for (name, file) in registered.intersection(&excused) {
        faults.push(format!("{name} in {file} has a row and an excuse"));
    }
    Ok(faults)
}

/// Whether `source` declares `name`. A registry row may also name an enum.
fn declares(source: &str, name: &str) -> Result<bool> {
    let item = Regex::new(&format!(
        r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static|enum)\s+{name}\b"
    ))
    .context("the pattern compiles")?;
    Ok(item.is_match(source))
}

/// Every version constant in the Rust sources git tracks, with its file.
fn scan(root: &Path) -> Result<BTreeSet<(String, String)>> {
    let mut found = BTreeSet::new();
    for (file, source) in production_sources(root)? {
        for name in version_constants(&source)? {
            debug!(name, file, "found a version constant");
            found.insert((name, file.clone()));
        }
    }
    Ok(found)
}

/// The names of the version constants `source` declares.
fn version_constants(source: &str) -> Result<Vec<String>> {
    let declaration = Regex::new(
        r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+([A-Z][A-Z0-9_]*):[^=;]+=\s*([^;]+);",
    )
    .context("the pattern compiles")?;
    let version = Regex::new(
        r"(?:^|_)(?:VERSION|FORMAT|SCHEMA|PROTOCOL|CONTEXT|SUITE_ID|BUILD)(?:_MIN|_MAX)?$|_V[0-9]+$",
    )
    .context("the pattern compiles")?;
    Ok(declaration
        .captures_iter(source)
        .filter(|found| version.is_match(&found[1]))
        .filter(|found| found[2].trim().rsplit("::").next() != Some(&found[1]))
        .map(|found| found[1].to_string())
        .collect())
}

#[cfg(test)]
mod tests;
