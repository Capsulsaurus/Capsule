//! `capsule places` — names for the places a library's photos were taken, resolved offline
//! (SSoT: design/places § Place Names).

use std::ops::ControlFlow;

use capsule_library::lifecycle::{LifecycleError, NamingProgress, StoredPlace, Workspace};
use capsule_library::places::{Languages, PlaceResolver};
use serde::Serialize;

/// What `capsule places names --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NamesReport {
    /// The geocoder the names came from.
    pub dataset: &'static str,
    /// Its data's version.
    pub version: String,
    /// `bundled` for the data inside the program, `installed` for fetched packs.
    pub tier: &'static str,
    /// The languages asked for, in order, comma-separated.
    pub language: String,
    /// The cells that had no current name when the run began.
    pub cells: u64,
    /// The cells this run resolved.
    pub resolved: u64,
    /// Those of them that straddle a boundary.
    pub straddling: u64,
    /// The assets named at their exact location, inside a straddling cell.
    pub assets: u64,
}

/// Where an asset was taken, in words, as `capsule show --json` prints it.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct PlaceReport {
    /// The whole name.
    pub label: String,
    /// The country.
    pub country: Option<String>,
    /// The state, province or region.
    pub admin1: Option<String>,
    /// The city.
    pub city: Option<String>,
    /// The geocoder the name came from.
    pub dataset: String,
    /// Its data's version.
    pub version: String,
    /// The languages it was asked for in, in order, comma-separated.
    pub language: String,
}

/// No name: `Debug` output reaches logs.
impl std::fmt::Debug for PlaceReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlaceReport(redacted)")
    }
}

impl From<StoredPlace> for PlaceReport {
    fn from(place: StoredPlace) -> Self {
        Self {
            label: place.name.label,
            country: place.name.country,
            admin1: place.name.admin1,
            city: place.name.city,
            dataset: place.dataset,
            version: place.version,
            language: place.language,
        }
    }
}

/// Parse one `--language`: a BCP-47 tag, or `local`.
///
/// # Errors
///
/// Text that is not a language tag.
pub fn parse_language(text: &str) -> Result<String, String> {
    Languages::new([text])
        .map(|language| language.to_string())
        .map_err(|error| error.to_string())
}

/// Name every place in `ws` that has no current name in `languages`, telling `line` how far the
/// run has come.
///
/// # Errors
///
/// The library cannot be read or written, or the geocoder's data cannot be read.
pub fn names(
    ws: &Workspace,
    resolver: &dyn PlaceResolver,
    languages: &Languages,
    line: impl Fn(String),
) -> Result<NamesReport, LifecycleError> {
    let NamingProgress {
        cells,
        resolved,
        straddling,
        assets,
    } = ws.name_places(resolver, languages, |progress| {
        line(format!(
            "Named {} of {} places",
            progress.resolved, progress.cells
        ));
        ControlFlow::Continue(())
    })?;
    let dataset = resolver.dataset();
    Ok(NamesReport {
        dataset: dataset.name,
        version: dataset.version.clone(),
        tier: dataset.tier.as_str(),
        language: languages.to_string(),
        cells,
        resolved,
        straddling,
        assets,
    })
}

/// The line a finished run prints.
#[must_use]
pub fn render_names(report: &NamesReport) -> String {
    let data = format!("{} {}, {}", report.dataset, report.version, report.tier);
    if report.cells == 0 {
        format!("Every place already has its name ({data}).\n")
    } else {
        format!(
            "Named {} places in {} ({data}).\n",
            report.resolved, report.language
        )
    }
}
