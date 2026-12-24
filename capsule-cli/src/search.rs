//! `capsule search`: the library's own search, as lines or one JSON document (design/search).
//!
//! The library does the work ([`Workspace::search`]); this module opens the view that was asked
//! for, and projects and prints what comes back.

use std::fmt::Write as _;

use capsule_core::search::compile::Word;
use capsule_core::search::query::{Diagnostic, Expr};
use capsule_core::search::{Compiled, Query};
use capsule_core::sidecar::Predicate;
use capsule_library::library::{GateError, GateKeeper, GatedView, LocalAuthError, LocalAuthGate};
use capsule_library::lifecycle::{
    MatchClass, NameHit, SearchResults, SearchScope, Suggestions, Workspace,
};
use serde::Serialize;
use uuid::Uuid;

/// Opening the library took its passphrase in this very run, which is the fresh credential a
/// gated view asks for.
struct PassphraseJustGiven;

impl LocalAuthGate for PassphraseJustGiven {
    fn authenticate(&self, _: GatedView) -> Result<(), LocalAuthError> {
        Ok(())
    }
}

/// The scope of a search inside `view`, which the open workspace proves may be opened; the
/// library's own scope for `None`.
///
/// # Errors
///
/// [`GateError`] when the view does not open.
pub fn scope(_unlocked: &Workspace, view: Option<GatedView>) -> Result<SearchScope, GateError> {
    let Some(view) = view else {
        return Ok(SearchScope::Library);
    };
    let mut keeper = GateKeeper::new();
    keeper.open(view, &PassphraseJustGiven)?;
    keeper.guard(view).map(SearchScope::Gated)
}

/// A remark on the query, with its English sentence.
#[derive(Debug, Serialize)]
pub struct Remark {
    #[serde(flatten)]
    diagnostic: Diagnostic,
    message: String,
}

/// One asset found.
#[derive(Debug, Serialize)]
pub struct FoundAsset {
    /// The asset.
    pub asset_id: Uuid,
    /// Its album.
    pub album_id: Uuid,
    /// The capture time it is dated by.
    pub capture_timestamp: String,
    /// How it matched the free text, when there is any.
    pub matched: Option<MatchClass>,
}

/// What `capsule search query` prints.
#[derive(Debug, Serialize)]
pub struct QueryReport {
    /// The query in its canonical form.
    pub query: String,
    /// What was dropped, not found or read as plain text.
    pub diagnostics: Vec<Remark>,
    /// The words of free text and what each was read as.
    pub words: Vec<Word>,
    /// The names that contain one of them.
    pub names: Vec<NameHit>,
    /// How many assets match.
    pub total: usize,
    /// Whether a short word stopped early, so that more may match.
    pub more: bool,
    /// The first of them.
    pub assets: Vec<FoundAsset>,
}

/// What `capsule search explain` prints.
#[derive(Debug, Serialize)]
pub struct ExplainReport {
    /// The query in its canonical form.
    pub query: String,
    /// Its syntax tree; `null` for an empty query.
    pub tree: Option<Expr>,
    /// What would run, and what a saved search would keep.
    pub predicate: Predicate,
    /// What was dropped, not found or read as plain text.
    pub diagnostics: Vec<Remark>,
    /// The words of free text and what each was read as.
    pub words: Vec<Word>,
}

fn remarks(query: &Query, compiled: &Compiled) -> Vec<Remark> {
    query
        .diagnostics
        .iter()
        .chain(&compiled.diagnostics)
        .map(|diagnostic| Remark {
            diagnostic: diagnostic.clone(),
            message: diagnostic.kind.to_string(),
        })
        .collect()
}

/// `results` with the first `limit` assets, or all of them.
#[must_use]
pub fn report(ws: &Workspace, results: &SearchResults, limit: Option<usize>) -> QueryReport {
    let assets = results
        .hits
        .iter()
        .take(limit.unwrap_or(usize::MAX))
        .filter_map(|hit| {
            let asset = ws.asset(&hit.id)?;
            Some(FoundAsset {
                asset_id: hit.id,
                album_id: asset.album_id,
                capture_timestamp: asset.sidecar.effective_capture_timestamp().to_owned(),
                matched: hit.matched,
            })
        })
        .collect();
    QueryReport {
        query: results.query.to_string(),
        diagnostics: remarks(&results.query, &results.compiled),
        words: results.compiled.words.clone(),
        names: results.names.clone(),
        total: results.hits.len(),
        more: results.more,
        assets,
    }
}

/// How a query is read.
#[must_use]
pub fn explain(query: Query, compiled: Compiled) -> ExplainReport {
    ExplainReport {
        query: query.to_string(),
        diagnostics: remarks(&query, &compiled),
        tree: query.expr,
        predicate: compiled.predicate,
        words: compiled.words,
    }
}

fn render_remarks(out: &mut String, remarks: &[Remark], words: &[Word]) {
    for remark in remarks {
        let _ = if remark.diagnostic.text.is_empty() {
            writeln!(out, "Note: {}.", remark.message)
        } else {
            writeln!(out, "Note: {}: {}.", remark.diagnostic.text, remark.message)
        };
    }
    for word in words {
        if let Some(name) = &word.read_as {
            let _ = writeln!(out, "Nothing has {:?}; showing {name:?}.", word.text);
        }
    }
}

fn render_names(out: &mut String, names: &[NameHit]) {
    for name in names {
        let kind = format!("{:?}", name.kind).to_lowercase();
        let _ = writeln!(out, "{kind:<7} {:>7}  {}", name.assets, name.name);
    }
}

/// The report as lines: what to know about the query, the names, then the assets.
#[must_use]
pub fn render(report: &QueryReport) -> String {
    let mut out = String::new();
    render_remarks(&mut out, &report.diagnostics, &report.words);
    render_names(&mut out, &report.names);
    for asset in &report.assets {
        let _ = writeln!(out, "{}  {}", asset.asset_id, asset.capture_timestamp);
    }
    let shown = report.assets.len();
    let _ = match (report.total, shown) {
        (0, _) => writeln!(out, "No photos match."),
        (total, shown) if shown < total => {
            writeln!(out, "Showing {shown} of {total}; --limit shows more.")
        }
        (1, _) => writeln!(out, "1 photo matches."),
        (total, _) => writeln!(out, "{total} photos match."),
    };
    if report.more {
        out.push_str("The search stopped early on a very short word, so more may match.\n");
    }
    out
}

/// Suggestions as lines.
#[must_use]
pub fn render_suggestions(suggestions: &Suggestions) -> String {
    let mut out = String::new();
    render_names(&mut out, &suggestions.names);
    if suggestions.names.is_empty() {
        out.push_str("No name starts like that.\n");
    }
    out
}

/// The explanation as lines.
///
/// # Errors
///
/// When the predicate cannot be written as JSON, which no value of it does.
pub fn render_explain(report: &ExplainReport) -> serde_json::Result<String> {
    let mut out = String::new();
    render_remarks(&mut out, &report.diagnostics, &report.words);
    let _ = writeln!(out, "Read as:   {}", report.query);
    let predicate = serde_json::to_string_pretty(&report.predicate)?;
    let _ = writeln!(out, "Would run: {predicate}");
    Ok(out)
}
