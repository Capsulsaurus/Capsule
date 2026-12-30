//! No domain-separation string is written outside its registry.
//!
//! `capsule_core::crypto::label::Label` holds every derivation label, and `SignedKind` every
//! hybrid signature context. A type cannot stop someone hashing a literal, or a Swift signer
//! deriving under a name of its own, so this reads the sources: a string literal shaped like a
//! versioned domain has to be a registered one, and in Rust it has to be written in its registry
//! and nowhere else.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use capsule_core::crypto::label::Label;
use capsule_core::crypto::signed_kind::SignedKind;
use regex::Regex;

/// Where the registries themselves are written.
const REGISTRIES: &[&str] = &[
    "capsule-core/src/crypto/label.rs",
    "capsule-core/src/crypto/signed_kind.rs",
];

/// A reader that verifies the product's signatures and may share no code with it (development/sandbox,
/// O4). It writes the registered contexts out itself, and a string that is not registered still fails.
const INDEPENDENT_READER: &str = "capsule-sandbox/src/oracle/records.rs";

/// Every registered label and context.
fn registered() -> impl Iterator<Item = &'static str> {
    let labels = Label::ALL.iter().map(|label| label.as_str());
    labels.chain(SignedKind::ALL.iter().map(|kind| kind.context()))
}

/// Strings of the same shape that are neither, each with its reason.
const OTHER: &[(&str, &str)] = &[
    ("capsule-federation-request-v1", "an Ed25519 context"),
    ("capsule-federation-hint-v1", "an Ed25519 context"),
    ("attestation-key-succession/v1", "a record's version field"),
    ("moderation-entry/v1", "a record's version field"),
    ("asset-manifest/v1", "a record's version field"),
    ("derivative-manifest/v1", "a record's version field"),
    ("storage-attestation/v1", "a record's version field"),
    ("custody-receipt/v1", "a record's version field"),
    ("custody-receipt/v2", "a record's version field"),
    ("owner-ledger/v1", "a record's version field"),
    ("owner-ledger/v2", "a record's version field"),
    ("sealed-secret/v1", "a record's version field"),
    (
        "capsule-export/v1",
        "the format field of an export's manifest",
    ),
    (
        "capsule-export-sidecar/v1",
        "the format field of an exported sidecar",
    ),
    (
        "capsule-edit-folder/v1",
        "the format field of an edit folder's record",
    ),
    (
        "share-metadata/v2",
        "a record's version field, and the label that seals it",
    ),
];

/// A whole literal that names Capsule or a slash-separated purpose, and ends in a version.
fn domain_literal() -> Regex {
    Regex::new(
        r#""((?:EXPORTER-)?[Cc]apsule[-/ ][A-Za-z0-9/ -]*[-/ ]v[0-9]+/?|[a-z][a-z-]*(?:/[a-z][a-z0-9-]*)*/v[0-9]+)""#,
    )
    .expect("the pattern compiles")
}

fn literals(source: &str) -> BTreeSet<String> {
    let pattern = domain_literal();
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//") && !line.trim_start().starts_with('*'))
        .flat_map(|line| {
            pattern
                .captures_iter(line)
                .map(|found| found[1].to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether `path` is test code: by a whole directory name or the end of its file name, never by a
/// part of either, since `attestation` holds `test`.
fn is_test_code(path: &str) -> bool {
    const DIRECTORIES: &[&str] = &[
        "tests",
        "benches",
        "fuzz",
        "examples",
        "Tests",
        "UITests",
        "test",
        "androidTest",
    ];
    path.ends_with("/tests.rs")
        || path.ends_with("_tests.rs")
        || path.split('/').any(|part| DIRECTORIES.contains(&part))
}

/// Rust, Swift and Kotlin sources in git, without tests and the vendored trees.
fn sources(root: &Path) -> Vec<String> {
    let listed = Command::new("git")
        .args(["ls-files", "*.rs", "*.swift", "*.kt"])
        .current_dir(root)
        .output()
        .expect("git lists files");
    assert!(listed.status.success());
    String::from_utf8(listed.stdout)
        .expect("paths are UTF-8")
        .lines()
        .filter(|path| {
            !["rawshift/", "ptpip-rs/", "xtask/"]
                .iter()
                .any(|tree| path.starts_with(tree))
                && !is_test_code(path)
        })
        .map(str::to_string)
        .collect()
}

#[test]
fn every_domain_string_is_a_registered_one() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent");
    let mut seen = BTreeSet::new();
    let mut wrong = Vec::new();
    for path in sources(root) {
        // A file deleted in the working tree is still listed.
        let Ok(source) = fs::read_to_string(root.join(&path)) else {
            continue;
        };
        for literal in literals(&source) {
            let registered = registered().any(|text| text == literal);
            let other = OTHER.iter().any(|(text, _)| *text == literal);
            let native = Path::new(&path)
                .extension()
                .is_some_and(|kind| kind != "rs");
            let may_write =
                native || path == INDEPENDENT_READER || REGISTRIES.contains(&path.as_str());
            if !(other || registered && may_write) {
                wrong.push(format!("{path}: {literal}"));
            }
            seen.insert(literal);
        }
    }
    assert!(
        wrong.is_empty(),
        "take these from `Label` or `SignedKind`, adding them there if they are new:\n{}",
        wrong.join("\n")
    );
    assert!(seen.contains("asset-file/v1"), "the registry was read");
    assert!(
        seen.contains("capsule/software-signer/p256/v1"),
        "the native signers were read"
    );
}

#[test]
fn the_pattern_knows_a_label_from_other_text() {
    for text in registered() {
        // A draft fixes the text of each KEM combiner's label, which has no version.
        if ![Label::XWing, Label::Mlkem768P256]
            .map(Label::as_str)
            .contains(&text)
        {
            let line = format!("let x = b\"{text}\";");
            assert_eq!(literals(&line).len(), 1, "{line}");
        }
    }
    assert!(literals("let x = \"capsule-cli/0.1.0\";").is_empty());
    assert!(literals("/// salted under \"asset-file/v1\"").is_empty());
}

#[test]
fn only_test_code_is_left_out() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask has a parent");
    let scanned = sources(root);
    for path in [
        "capsule-core/src/crypto/storage_attestation.rs",
        "capsule-library/src/library/attestations.rs",
        "capsule-server/src/attestation/mod.rs",
        "capsule-server/src/attestation/postgres.rs",
    ] {
        assert!(scanned.iter().any(|file| file == path), "{path}");
    }
    for path in [
        "capsule-core/src/crypto/storage_attestation/tests.rs",
        "capsule-cli/src/escrow_tests.rs",
        "capsule-core/fuzz/fuzz_targets/storage_attestation.rs",
        "capsule-swift/App/Tests/AlertRoutingTests.swift",
        "capsule-android/src/test/kotlin/com/justin13888/capsule/AlertTapTest.kt",
    ] {
        assert!(is_test_code(path), "{path}");
    }
}
