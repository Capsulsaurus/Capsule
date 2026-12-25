//! Turns the guest's exported file system into the disk every guest boots, and makes the corpus.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::error::{Context as _, Failure, Reason, Result};
use crate::machine::hash_file;
use crate::oracle::disks::{Scratch, files_under};
use crate::process::tool;
use crate::state::State;

/// Where the host script mounts the exported file system, read-only.
const GUEST_TAR: &str = "/guest.tar";

/// Builds `images/` and `corpus/`.
pub fn build(state: &State) -> Result<Value> {
    state.check_space()?;
    let images = state.path("images");
    for name in ["base.raw", "vmlinuz", "initrd", "base.sha256"] {
        state.claim(images.join(name))?;
    }
    let show = |name: &str| images.join(name).display().to_string();
    let base = show("base.raw");
    let _ = fs::remove_file(&base);
    tool(
        "mke2fs",
        &[
            "-q", "-F", "-t", "ext4", "-L", "root", "-d", GUEST_TAR, &base, "6G",
        ],
    )?;
    for name in ["vmlinuz", "initrd"] {
        let _ = fs::remove_file(images.join(name));
        tool(
            "debugfs",
            &[
                "-R",
                &format!("dump /boot/out/{name} {}", show(name)),
                &base,
            ],
        )?;
    }
    let hash = hash_file(&images.join("base.raw"))?;
    fs::write(images.join("base.sha256"), &hash).doing("writing the image's hash")?;

    let corpus = state.path("corpus");
    if !corpus.join("manifest.json").exists() {
        let made = Scratch::new("corpus")?;
        tool(
            "python3",
            &[
                "-I",
                "/usr/share/capsule-sandbox/corpus.py",
                &made.0.display().to_string(),
            ],
        )?;
        place(state, &made.0, &corpus)?;
    }
    Ok(json!({ "image": hash, "corpus": hash_file(&corpus.join("manifest.json"))? }))
}

/// Moves a corpus into its place, each file claimed under its own name. Its manifest goes last, so
/// that a corpus with one is whole.
fn place(state: &State, made: &Path, corpus: &Path) -> Result<()> {
    if !state.is_only_ours("corpus")? {
        return Err(Failure::new(
            Reason::StateDir,
            "corpus/ holds files the sandbox did not make: move them away",
        ));
    }
    let mut files = files_under(made)?;
    files.sort_by_key(|file| (file.ends_with("manifest.json"), file.clone()));
    let mut to = Vec::new();
    for file in &files {
        to.push(
            corpus.join(
                file.strip_prefix(made)
                    .doing("naming a file of the corpus")?,
            ),
        );
    }
    state.claim_all(&to)?;
    for (from, to) in files.iter().zip(&to) {
        fs::copy(from, to).doing("writing the corpus")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
