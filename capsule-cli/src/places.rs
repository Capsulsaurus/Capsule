//! `capsule places` — names for the places a library's photos were taken, resolved offline
//! (SSoT: design/places § Place Names).

use std::fmt::Write as _;
use std::ops::ControlFlow;
use std::sync::Mutex;

use capsule_library::lifecycle::{LifecycleError, NamingProgress, StoredPlace, Workspace};
use capsule_library::places::datasets::{Catalogue, Credit, DatasetStore, Plan};
use capsule_library::places::{Languages, PlaceResolver};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::places::{DatasetError, fetch_datasets};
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

/// What `capsule places fetch --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FetchReport {
    /// The data release.
    pub version: String,
    /// The datasets this run fetched.
    pub fetched: Vec<String>,
    /// Those that were here already.
    pub held: Vec<String>,
    /// How many bytes the fetched ones are.
    pub bytes: u64,
    /// What was asked for that no dataset has, in English.
    pub gaps: Vec<String>,
}

/// `bytes` as a person reads a download's size.
fn megabytes(bytes: u64) -> String {
    format!("{} MB", bytes.div_ceil(1_000_000))
}

/// The question that comes before a fetch.
#[must_use]
pub fn fetch_prompt(plan: &Plan) -> String {
    format!(
        "Fetch {} of place-name data ({} files)?",
        megabytes(plan.download_bytes()),
        plan.missing.len()
    )
}

/// Fetch what `plan` is missing, telling `line` how far it has come. The user has agreed to the
/// size by now, so a metered connection is not asked about again.
///
/// # Errors
///
/// See [`fetch_datasets`].
pub async fn fetch(
    plan: &Plan,
    catalogue: &Catalogue,
    store: &DatasetStore,
    line: impl Fn(String) + Sync,
) -> Result<FetchReport, DatasetError> {
    let shown = Mutex::new(0);
    fetch_datasets(
        plan,
        catalogue.mirrors(),
        store,
        ConnectionClass::Unmetered,
        true,
        |progress| {
            // A line for every tenth of the way, not for every request.
            let tenth = progress.received * 10 / progress.total.max(1);
            let mut shown = shown
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if tenth > *shown {
                *shown = tenth;
                line(format!(
                    "Fetched {} of {}",
                    megabytes(progress.received),
                    megabytes(progress.total)
                ));
            }
        },
    )
    .await?;
    let names = |datasets: &[capsule_library::places::datasets::Dataset]| {
        datasets.iter().map(|d| d.name.clone()).collect()
    };
    Ok(FetchReport {
        version: plan.version.clone(),
        fetched: names(&plan.missing),
        held: names(&plan.held),
        bytes: plan.download_bytes(),
        gaps: plan.gaps.clone(),
    })
}

/// The lines a finished fetch prints.
#[must_use]
pub fn render_fetch(report: &FetchReport) -> String {
    let mut out = if report.fetched.is_empty() {
        format!("Every dataset is here already ({}).\n", report.version)
    } else {
        format!(
            "Fetched {} ({}). `capsule places names` uses them from now on.\n",
            report.fetched.join(", "),
            report.version
        )
    };
    for gap in &report.gaps {
        let _ = writeln!(out, "Note: {gap}");
    }
    out
}

/// The lines `capsule places credits` prints.
#[must_use]
pub fn render_credits(credits: &[Credit]) -> String {
    let mut out = String::new();
    for credit in credits {
        let _ = writeln!(out, "{} ({})", credit.title, credit.licence);
        let about = [&credit.credit, &credit.url].into_iter();
        let rest = credit.licence_url.iter().chain(&credit.notice);
        for line in about.chain(rest).chain(&credit.caveats) {
            if !line.is_empty() {
                let _ = writeln!(out, "  {line}");
            }
        }
    }
    out
}
