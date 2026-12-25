//! Turns the guest's exported file system into the disk every guest boots, and makes the corpus.

use std::fs;

use serde_json::{Value, json};

use crate::error::{Context as _, Result};
use crate::machine::hash_file;
use crate::process::tool;
use crate::state::State;

/// Builds `images/` and `corpus/` from `images/guest.tar`.
pub fn build(state: &State) -> Result<Value> {
    state.check_space()?;
    let images = state.path("images");
    for name in ["guest.tar", "base.raw", "vmlinuz", "initrd", "base.sha256"] {
        state.claim(images.join(name))?;
    }
    let show = |name: &str| images.join(name).display().to_string();
    let base = show("base.raw");
    let _ = fs::remove_file(&base);
    tool(
        "mke2fs",
        &[
            "-q",
            "-F",
            "-t",
            "ext4",
            "-L",
            "root",
            "-d",
            &show("guest.tar"),
            &base,
            "6G",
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
        tool(
            "python3",
            &[
                "-I",
                "/usr/share/capsule-sandbox/corpus.py",
                &corpus.display().to_string(),
            ],
        )?;
        for file in crate::oracle::disks::files_under(&corpus)? {
            // Some names are not text, and the manifest of paths is: those files are found again
            // by the directory they are in.
            if file.to_str().is_some_and(|name| !name.contains('\n')) {
                state.claim(file)?;
            }
        }
    }
    Ok(json!({ "image": hash, "corpus": hash_file(&corpus.join("manifest.json"))? }))
}
