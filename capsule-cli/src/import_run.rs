//! One `capsule import` run with nothing printed: the import the TUI's import screen runs.
//!
//! It is the same pipeline the subcommand drives — the source read (the crate's
//! `read_import_source`: the filesystem scanner, which reads the sidecars of Capsule's own
//! export, or a provider's source adapter), the pure planner, and the one executor — over a workspace the caller opened,
//! and it ends in the same [`ImportReport`] `capsule import --json` prints. It imports in copy
//! mode only: a move deletes sources once the server holds them, which belongs to
//! `capsule import --move --push`.

use std::path::{Path, PathBuf};

use capsule_core::domain::ImportMode;
use capsule_library::import::{
    CancellationToken, DefaultAlbumContext, Exclusions, ForeignExports, ImportConfig, ScanResult,
    SourceMetadataIndex, execute_with_source_metadata, plan,
};
use capsule_library::lifecycle::Workspace;
use eyre::{Result, eyre};

use crate::cli::ImportProviderArg;
use crate::import_report::ImportReport;

/// Import `paths`, read as `provider`'s export (or as plain files and folders), into
/// `workspace`, copying every source, and report every file's outcome.
///
/// A run with nothing new to import reports its skips (duplicates, unreadable sources), exactly as
/// `capsule import --json` does, and adds only the run's record to the library.
///
/// # Errors
///
/// The sources could not be read, planned or executed — the cases that fail `capsule import`.
/// One unreadable file is not one of them: it is that file's outcome in the report.
pub(crate) fn import_sources(
    workspace: &mut Workspace,
    provider: Option<ImportProviderArg>,
    paths: &[PathBuf],
) -> Result<ImportReport> {
    tracing::info!(sources = paths.len(), ?provider, "import: starting");
    let (scan_result, source_metadata) = crate::read_import_source(
        provider,
        ForeignExports::Refuse,
        paths,
        workspace.root(),
        &Exclusions::default(),
        false,
        &capsule_library::progress::Progress::default(),
    )?;
    import_scanned(workspace, &scan_result, &source_metadata)
}

/// Plan and execute an already-read source into `workspace`, copying every source: the half of
/// [`import_sources`] after the source read, shared with `capsule camera import`, whose source is
/// the camera adapter's staged objects.
///
/// # Errors
///
/// The scan could not be planned or executed.
pub(crate) fn import_scanned(
    workspace: &mut Workspace,
    scan_result: &ScanResult,
    source_metadata: &SourceMetadataIndex,
) -> Result<ImportReport> {
    let (candidates, files) = (scan_result.candidates.len(), scan_result.total_files());
    let config = ImportConfig {
        import_mode: ImportMode::Copy,
        force_reimport_duplicates: false,
        album: workspace.default_albums(&DefaultAlbumContext::default()),
        ..Default::default()
    };
    let plan_result = plan(scan_result, workspace.db(), &config)
        .map_err(|e| failed("Planning the import failed", workspace.root(), &e))?;
    tracing::debug!(candidates, files, "import: planned");
    let summary = execute_with_source_metadata(
        &plan_result,
        workspace,
        &config,
        source_metadata,
        |_| {},
        &CancellationToken::new(),
    )
    .map_err(|e| failed("The import failed", workspace.root(), &e))?;
    let mut report = ImportReport::new(candidates, files, &summary)
        .with_stranded(workspace.stranded_originals());
    let lines = crate::import_lines(&report, false);
    let about = format!("Import into the library {}", workspace.root().display());
    let kept = crate::keep_import_report(workspace.root(), about, &lines, &summary);
    report.report_file = kept.map(|path| path.display().to_string());
    tracing::info!(
        imported = report.imported,
        duplicates = report.duplicates,
        duplicates_in_trash = report.duplicates_in_trash,
        errors = report.errors,
        "import: finished"
    );
    Ok(report)
}

/// `what` failed with `error`, or because of the disk of the library at `root`, which is then said.
pub(crate) fn failed(what: &str, root: &Path, error: &impl std::fmt::Display) -> eyre::Report {
    let error = error.to_string();
    let why = capsule_library::library::volume_failure(root, &error).unwrap_or(error);
    eyre!("{what}: {why}")
}

#[cfg(test)]
mod tests;
