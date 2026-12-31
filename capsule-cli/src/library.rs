//! `capsule library init`, `info`, `rebuild` and `repair-config`: the commands that need no
//! passphrase.

use std::path::{Path, PathBuf};

use capsule_library::library::{
    LibraryError, init_library, open_library_to_rebuild, rebuild_index_watched,
};
use capsule_library::lifecycle::unanchored_sidecars;
use colored::Colorize as _;
use eyre::{Result, eyre};
use jiff::Timestamp;
use serde::Serialize;

use crate::cli::ProgressArg;
use crate::import_stop::ImportStopper;
use crate::integrity::quoted;
use crate::output::{Done, complete, print_json, say, tell};
use crate::progress::Shown;

complete!(Created<'_>, Info);
use crate::{describe_library_error, library_info_unanchored, open_library_or_err};

/// What `capsule library init --json` prints.
#[derive(Debug, Serialize)]
struct Created<'a> {
    path: &'a Path,
    name: &'a str,
}

/// `capsule library init`.
pub(crate) fn init(path: &Path, name: &str, json: bool) -> Result<()> {
    tell(format!("Creating library '{name}' at {}...", path.display()).green());
    init_library(path, name)
        .map_err(|e| eyre!("Failed to create library: {}", describe_error(&e)))?
        .close()
        .map_err(|e| eyre!("Failed to close library: {e}"))?;
    if json {
        return print_json(&Created { path, name });
    }
    say(format!("Library created at {}", path.display()).green());
    Ok(())
}

/// Why the library did not open, with the command that helps where one does.
pub(crate) fn describe_error(error: &LibraryError) -> String {
    match error {
        LibraryError::Unfinished(root) => format!(
            "{error}: remove {root}, then run `capsule library init {root} --name NAME`.",
            root = quoted(root)
        ),
        LibraryError::ConfigUnreadable { path, .. } => {
            let library = path.ancestors().nth(2).unwrap_or(path);
            format!(
                "{error}: `capsule library repair-config {} --name NAME`.",
                quoted(library)
            )
        }
        other => other.to_string(),
    }
}

/// `capsule library repair-config`.
pub(crate) fn repair_config(path: &Path, name: Option<String>, json: bool) -> Result<()> {
    let name = name.unwrap_or_else(|| {
        let whole = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let folder = whole.file_name().unwrap_or(whole.as_os_str());
        folder.to_string_lossy().into_owned()
    });
    capsule_library::library::repair_config(path, &name)
        .map_err(|e| eyre!("Failed to repair the config: {}", describe_error(&e)))?;
    if json {
        return print_json(&Done(
            serde_json::json!({ "path": path, "name": name, "repaired": true }),
        ));
    }
    say(format!("The library is called '{name}', and its config is written again.").green());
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
    say("Library info:".green());
    say(format_args!("  Name:            {}", info.name));
    say(format_args!("  Schema version:  {}", info.schema_version));
    let moment = |at: Option<Timestamp>| at.map_or_else(|| "never".to_owned(), |at| at.to_string());
    say(format_args!(
        "  Last opened:     {}",
        moment(info.last_opened_at)
    ));
    say(format_args!(
        "  Last scrubbed:   {}",
        moment(info.last_scrubbed_at)
    ));
    let (count_line, hint) = library_info_unanchored(info.unanchored_sidecars);
    say(format_args!("  {count_line}"));
    if let Some(hint) = hint {
        tell(hint.yellow());
    }
    Ok(())
}

/// `capsule library rebuild`.
pub(crate) fn rebuild(path: &Path, progress: ProgressArg, json: bool) -> Result<()> {
    tell(format!("Rebuilding index for {}...", path.display()).yellow());
    let lib = open_library_to_rebuild(path).map_err(|e| describe_library_error(path, &e))?;
    ImportStopper::default().listen(json);
    let shown = Shown::begin(progress);
    let skipped =
        rebuild_index_watched(&lib, shown.progress()).map_err(|e| eyre!("Rebuild failed: {e}"))?;
    drop(shown);
    lib.close()
        .map_err(|e| eyre!("Failed to close library: {e}"))?;
    if json {
        return print_json(&Done(
            serde_json::json!({ "path": path, "rebuilt": true, "skipped": skipped }),
        ));
    }
    say("Index rebuilt successfully.".green());
    if skipped > 0 {
        say(format!(
            "{skipped} record(s) or folder(s) of photos could not be read, and what they hold is not in \
             it. Run `capsule library check --library {}` to see which.",
            path.display()
        )
        .yellow());
    }
    Ok(())
}
