//! `screenshot-tui`: the CLI reference's TUI screenshots, pinned to the commit they show.
//!
//! 1. Refuse a dirty working tree, so the commit recorded is the code that was drawn.
//! 2. Run `capsule-cli`'s `gen_tui_screens`, which drives the real TUI to a fixed set of
//!    screens over a port answering with fixed data, and prints every cell of each frame as
//!    JSON ([`Screen`]). The CLI is spawned rather than linked so xtask does not build its
//!    codec stack for every other task.
//! 3. Render each frame to a standalone SVG under `capsule-docs/public/images/cli/` ([`svg`]),
//!    dropping any SVG there that no screen wrote.
//! 4. Write `manifest.json` beside them and the generated block of
//!    `reference/cli.md` between its markers, both naming the commit ([`manifest`]).
//!
//! Every output is a pure function of the frames and the commit, so two runs on one commit are
//! byte-identical. The images and the page are then committed on top of the captured commit.

mod manifest;
mod svg;

use std::fs;
use std::path::Path;
use std::process::Command;

use eyre::{Context, Result, bail};
use serde::Deserialize;

/// Where the images and the manifest go, relative to the repo root.
const OUT_DIR: &str = "capsule-docs/public/images/cli";
/// The page whose generated block embeds them, relative to the repo root.
const PAGE: &str = "capsule-docs/src/content/docs/reference/cli.md";
/// The site path `OUT_DIR` is served under.
const SITE_DIR: &str = "/images/cli";

/// The document `gen_tui_screens` prints.
#[derive(Debug, Deserialize)]
struct Capture {
    screens: Vec<Screen>,
}

/// One drawn frame: its name, captions and every cell, row-major.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Screen {
    /// File-name stem.
    pub name: String,
    /// The figure caption.
    pub caption: String,
    /// The image's alt text.
    pub alt: String,
    /// Columns.
    pub width: u16,
    /// Rows.
    pub height: u16,
    /// `width * height` cells, row-major.
    pub cells: Vec<Cell>,
}

/// One terminal cell as ratatui holds it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Cell {
    /// The grapheme drawn; a wide one covers the cells after it.
    pub symbol: String,
    /// Foreground, as ratatui's `Color` displays: `Reset`, a name, `#RRGGBB` or an index.
    pub fg: String,
    /// Background, spelled as `fg`.
    pub bg: String,
    /// ratatui `Modifier` flag names (`BOLD`, `ITALIC`, `UNDERLINED`, …).
    pub modifiers: Vec<String>,
}

/// `screenshot-tui`: capture, render and write. Takes no arguments.
pub(crate) fn run(root: &Path, mut args: impl Iterator<Item = String>) -> Result<()> {
    if let Some(arg) = args.next() {
        bail!("unknown argument `{arg}`; usage: xtask screenshot-tui");
    }
    let dirty = git(root, &["status", "--porcelain"])?;
    if !dirty.trim().is_empty() {
        bail!(
            "the working tree has uncommitted changes; commit them first so the recorded commit is what was captured:\n{dirty}"
        );
    }
    let commit = git(root, &["rev-parse", "HEAD"])?.trim().to_owned();
    tracing::info!(%commit, "capturing the TUI screens");

    let output = Command::new(env!("CARGO"))
        .current_dir(root)
        .args(["run", "-q", "-p", "capsule-cli", "--bin", "gen_tui_screens"])
        .output()
        .context("running gen_tui_screens")?;
    if !output.status.success() {
        bail!(
            "gen_tui_screens failed ({}):\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let capture: Capture =
        serde_json::from_slice(&output.stdout).context("parsing gen_tui_screens output")?;
    if capture.screens.is_empty() {
        bail!("gen_tui_screens printed no screens");
    }

    let out_dir = root.join(OUT_DIR);
    fs::create_dir_all(&out_dir).with_context(|| format!("creating {}", out_dir.display()))?;
    let mut written = Vec::new();
    for screen in &capture.screens {
        let file = format!("{}.svg", screen.name);
        let path = out_dir.join(&file);
        let text = svg::render(screen).with_context(|| format!("rendering {}", screen.name))?;
        fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        tracing::info!(path = %path.display(), "wrote screenshot");
        written.push(file);
    }
    remove_stale(&out_dir, &written)?;

    let manifest = manifest::Manifest::new(&commit, &capture.screens);
    let manifest_path = out_dir.join("manifest.json");
    fs::write(&manifest_path, manifest.to_json()?)
        .with_context(|| format!("writing {}", manifest_path.display()))?;

    let page_path = root.join(PAGE);
    let page = fs::read_to_string(&page_path)
        .with_context(|| format!("reading {}", page_path.display()))?;
    let block = manifest::page_block(&manifest, &capture.screens, SITE_DIR);
    let updated = manifest::replace_block(&page, &block).with_context(|| format!("in {PAGE}"))?;
    fs::write(&page_path, updated).with_context(|| format!("writing {}", page_path.display()))?;
    tracing::info!(
        screens = capture.screens.len(),
        commit = %commit,
        "screenshots written; commit them as a follow-up naming the captured commit"
    );
    Ok(())
}

/// Delete the SVGs in `dir` that this run did not write: a screen that was dropped.
fn remove_stale(dir: &Path, written: &[String]) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let svg = path.extension().is_some_and(|ext| ext == "svg");
        if svg && !written.iter().any(|w| w == name) {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            tracing::info!(path = %path.display(), "removed a stale screenshot");
        }
    }
    Ok(())
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8(output.stdout).context("git printed non-UTF-8")
}
