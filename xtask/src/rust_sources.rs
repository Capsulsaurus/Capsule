//! The Rust sources a registry is checked against.

use std::fs;
use std::path::Path;
use std::process::Command;

use eyre::{Context, Result, ensure};

/// Every Rust file git tracks under `root` that is not test code, with its text.
pub(crate) fn production_sources(root: &Path) -> Result<Vec<(String, String)>> {
    let listed = Command::new("git")
        .args(["ls-files", "*.rs"])
        .current_dir(root)
        .output()
        .context("listing the Rust sources")?;
    ensure!(listed.status.success(), "git ls-files failed");
    Ok(String::from_utf8(listed.stdout)?
        .lines()
        .filter(|file| !is_test_code(file))
        // A file deleted in the working tree is still listed.
        .filter_map(|file| Some((file.to_string(), fs::read_to_string(root.join(file)).ok()?)))
        .collect())
}

/// Tests, benches, fuzz targets and generated text name things without declaring any.
fn is_test_code(file: &str) -> bool {
    file.ends_with("tests.rs")
        || file == "capsule-i18n/src/generated.rs"
        || ["tests", "benches", "fuzz", "examples"]
            .iter()
            .any(|dir| file.split('/').any(|part| part == *dir))
}
