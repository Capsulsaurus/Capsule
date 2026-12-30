//! `capsule library init`, `info` and `rebuild`: the commands that need no passphrase.

use std::path::{Path, PathBuf};

use capsule_library::library::{init_library, open_library_to_rebuild, rebuild_index};
use capsule_library::lifecycle::unanchored_sidecars;
use colored::Colorize as _;
use eyre::{Result, eyre};
use jiff::Timestamp;
use serde::Serialize;

use crate::output::{Done, complete, print_json};

complete!(Created<'_>, Info);
use crate::{describe_library_error, library_info_unanchored, open_library_or_err, progress};

/// What `capsule library init --json` prints.
#[derive(Debug, Serialize)]
struct Created<'a> {
    path: &'a Path,
    name: &'a str,
}

/// `capsule library init`.
pub(crate) fn init(path: &Path, name: &str, json: bool) -> Result<()> {
    progress(
        json,
        format!("Creating library '{name}' at {}...", path.display()).green(),
    );
    init_library(path, name)
        .map_err(|e| eyre!("Failed to create library: {e}"))?
        .close()
        .map_err(|e| eyre!("Failed to close library: {e}"))?;
    if json {
        return print_json(&Created { path, name });
    }
    println!(
        "{}",
        format!("Library created at {}", path.display()).green()
    );
    Ok(())
}

/// What `capsule library info --json` prints.
#[derive(Debug, Serialize)]
struct Info {
    path: PathBuf,
    name: String,
    schema_version: u8,
    last_opened_at: Option<Timestamp>,
    last_scrubbed_at: Option<Timestamp>,
    /// Sidecars no provenance chain anchors. The assets they name are hidden.
    unanchored_sidecars: usize,
}

/// `capsule library info`.
pub(crate) fn info(path: &Path, json: bool) -> Result<()> {
    let lib = open_library_or_err(path)?;
    let config = lib.config();
    let at = |seconds| Timestamp::from_second(seconds).ok();
    let info = Info {
        path: path.to_owned(),
        name: config.library_name.clone(),
        schema_version: config.schema_version,
        last_opened_at: at(config.last_opened_at),
        last_scrubbed_at: config.last_scrubbed_at.and_then(at),
        unanchored_sidecars: unanchored_sidecars(path).len(),
    };
    lib.close()
        .map_err(|e| eyre!("Failed to close library: {e}"))?;
    tracing::debug!(?info, "library info");
    if json {
        return print_json(&info);
    }
    println!("{}", "Library info:".green());
    println!("  Name:            {}", info.name);
    println!("  Schema version:  {}", info.schema_version);
    let moment = |at: Option<Timestamp>| at.map_or_else(|| "never".to_owned(), |at| at.to_string());
    println!("  Last opened:     {}", moment(info.last_opened_at));
    println!("  Last scrubbed:   {}", moment(info.last_scrubbed_at));
    let (count_line, hint) = library_info_unanchored(info.unanchored_sidecars);
    println!("  {count_line}");
    if let Some(hint) = hint {
        println!("{}", hint.yellow());
    }
    Ok(())
}

/// `capsule library rebuild`.
pub(crate) fn rebuild(path: &Path, json: bool) -> Result<()> {
    progress(
        json,
        format!("Rebuilding index for {}...", path.display()).yellow(),
    );
    let lib = open_library_to_rebuild(path).map_err(|e| describe_library_error(path, e))?;
    rebuild_index(&lib).map_err(|e| eyre!("Rebuild failed: {e}"))?;
    lib.close()
        .map_err(|e| eyre!("Failed to close library: {e}"))?;
    if json {
        return print_json(&Done(serde_json::json!({ "path": path, "rebuilt": true })));
    }
    println!("{}", "Index rebuilt successfully.".green());
    Ok(())
}
