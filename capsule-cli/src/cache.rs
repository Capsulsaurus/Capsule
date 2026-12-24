//! `capsule cache`: the local cache held within the connection-class budget (SSoT:
//! design/filesystem/client § Automatic cache management).
//!
//! The policy and its orchestration are `capsule-sdk::cache_budget`'s; this module is the
//! reference client's wiring of them:
//!
//! - [`CacheSettingsStore`] — the user's **base budget** setting, persisted in the CLI's
//!   `settings.json`, defaulting to [`DEFAULT_BASE_CACHE_BUDGET`] while unset.
//! - [`sweep`] — one eviction sweep through [`CacheBudget::sweep`], rendered as the
//!   [`SweepReport`] `capsule cache sweep --json` prints.
//! - [`FetchReport`] — what `capsule cache fetch` asked the server for and what came back, the
//!   other half of a sweep: an evicted original is absent until something fetches it.
//! - [`transfer_plan`], [`path_plan`] and [`push_options`] — the bulk-transfer half: a push
//!   samples the class through the same port, lays the CLI's path flags over it, and plans from
//!   the resulting path snapshot; a plan that holds bulk work back stages the push so its
//!   preview and original tiers wait ([`TransferPlan::upload_policy`]).
//!
//! The class source is a parameter everywhere, so tests drive every class through
//! [`InMemoryConnectionClass`](capsule_sdk::cache_budget::InMemoryConnectionClass) while the
//! binary passes the process's one path
//! ([`Admission::process`](capsule_sdk::net::admission::Admission::process)).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use capsule_library::import::UploadPolicy;
use capsule_library::library::EvictionReport;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::cache_budget::{
    CacheBudget, CachePlan, ConnectionClassSource, DEFAULT_BASE_CACHE_BUDGET, plan_for,
};
use capsule_sdk::net::ConnectionClass;
use capsule_sdk::net::path::{
    Execution, HeldAdvice, LinkBehaviour, PathCost, PathGeneration, PathInterface, PathSample,
    PathSnapshot, PowerState, ThermalState, TransferPlan, plan_transfer,
};
use capsule_sdk::upload::queue::LaneWindows;
use serde::Serialize;
use serde_json::{Map, Value};
use thiserror::Error;
use tracing::{debug, info, instrument};
use uuid::Uuid;

use crate::integrity::FetchedOriginals;
use crate::remote;

/// The CLI settings file, beside `session.json` in the config directory.
pub const SETTINGS_FILE_NAME: &str = "settings.json";

/// The settings key holding the user's base cache budget, in bytes.
pub const BASE_BUDGET_KEY: &str = "cache_base_budget_bytes";

/// Everything the settings store can fail with.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// Reading or writing the settings file failed.
    #[error("settings I/O error at {path}: {source}")]
    Io {
        /// The offending path.
        path: String,
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// The settings file exists but is not a JSON object, or its base budget is not a
    /// non-negative integer.
    #[error("malformed settings file at {path}: {reason}")]
    Malformed {
        /// The offending path.
        path: String,
        /// What was wrong with it.
        reason: String,
    },
}

/// Where the base budget a plan scaled from came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSource {
    /// No setting: [`DEFAULT_BASE_CACHE_BUDGET`].
    Default,
    /// The user's `cache budget --set` value.
    Setting,
}

/// The user's base cache budget and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BaseBudget {
    /// The base budget in bytes, before the connection-class multiplier.
    pub bytes: u64,
    /// Whether it is the user's setting or the default.
    pub source: BudgetSource,
}

/// The file-backed store for the CLI's settings, of which this module owns one key.
///
/// The file is a JSON object; keys this module does not own are preserved verbatim on every
/// write, so a later setting can share the file without a migration.
#[derive(Debug)]
pub struct CacheSettingsStore {
    path: PathBuf,
}

impl CacheSettingsStore {
    /// A store backed by `path` (typically `<config_dir>/settings.json`).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The backing file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The base budget: the user's setting, or [`DEFAULT_BASE_CACHE_BUDGET`] when none is
    /// stored (including when the file does not exist).
    pub fn base_budget(&self) -> Result<BaseBudget, SettingsError> {
        let settings = self.load()?;
        let budget = match settings.get(BASE_BUDGET_KEY) {
            None | Some(Value::Null) => BaseBudget {
                bytes: DEFAULT_BASE_CACHE_BUDGET,
                source: BudgetSource::Default,
            },
            Some(value) => BaseBudget {
                bytes: value.as_u64().ok_or_else(|| {
                    self.malformed(format!(
                        "`{BASE_BUDGET_KEY}` must be a non-negative integer, found {value}"
                    ))
                })?,
                source: BudgetSource::Setting,
            },
        };
        debug!(path = %self.path.display(), bytes = budget.bytes, source = ?budget.source, "read the base cache budget");
        Ok(budget)
    }

    /// Store `bytes` as the base budget, or clear the setting back to the default with `None`.
    /// Every other key in the file is kept.
    #[instrument(level = "debug", skip(self), fields(path = %self.path.display()))]
    pub fn set_base_budget(&self, bytes: Option<u64>) -> Result<(), SettingsError> {
        self.write_key(BASE_BUDGET_KEY, bytes.as_ref())?;
        info!(bytes = ?bytes, "base cache budget setting written");
        Ok(())
    }

    /// The setting `key` holds, or `None` when nothing is stored there.
    ///
    /// # Errors
    ///
    /// The file cannot be read, or holds something else under `key`.
    pub fn read_key<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>, SettingsError> {
        match self.load()?.remove(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value)
                .map(Some)
                .map_err(|error| self.malformed(format!("`{key}`: {error}"))),
        }
    }

    /// Store `value` under `key`, or clear it with `None`. Every other key in the file is kept.
    ///
    /// # Errors
    ///
    /// The file cannot be read or written.
    pub fn write_key<T: Serialize>(
        &self,
        key: &str,
        value: Option<&T>,
    ) -> Result<(), SettingsError> {
        let mut settings = self.load()?;
        match value {
            Some(value) => {
                let value = serde_json::to_value(value)
                    .map_err(|error| self.malformed(error.to_string()))?;
                settings.insert(key.to_owned(), value);
            }
            None => {
                settings.remove(key);
            }
        }
        self.store(settings)
    }

    fn store(&self, settings: Map<String, Value>) -> Result<(), SettingsError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| self.io_error(source))?;
        }
        let json = serde_json::to_vec_pretty(&Value::Object(settings))
            .map_err(|error| self.malformed(error.to_string()))?;
        std::fs::write(&self.path, json).map_err(|source| self.io_error(source))
    }

    /// The settings object, empty when the file does not exist.
    fn load(&self) -> Result<Map<String, Value>, SettingsError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(source) => return Err(self.io_error(source)),
        };
        match serde_json::from_slice(&bytes) {
            Ok(Value::Object(settings)) => Ok(settings),
            Ok(other) => Err(self.malformed(format!("expected a JSON object, found {other}"))),
            Err(error) => Err(self.malformed(error.to_string())),
        }
    }

    fn io_error(&self, source: std::io::Error) -> SettingsError {
        SettingsError::Io {
            path: self.path.display().to_string(),
            source,
        }
    }

    fn malformed(&self, reason: String) -> SettingsError {
        SettingsError::Malformed {
            path: self.path.display().to_string(),
            reason,
        }
    }
}

/// The connection class as `--json` spells it: the networking table's names.
#[must_use]
pub const fn class_name(class: ConnectionClass) -> &'static str {
    match class {
        ConnectionClass::Unmetered => "unmetered",
        ConnectionClass::Metered => "metered",
        ConnectionClass::Constrained => "constrained",
        ConnectionClass::Adverse => "adverse",
        ConnectionClass::Offline => "offline",
    }
}

/// One cache plan, as `capsule cache budget --json` prints it and `capsule cache sweep --json`
/// embeds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanReport {
    /// The connection class the plan was made for.
    pub connection_class: &'static str,
    /// The user's base budget, before the class multiplier.
    pub base_budget_bytes: u64,
    /// Whether the base budget is the user's setting or the default.
    pub base_budget_source: BudgetSource,
    /// The reclaimable bytes retained on this class.
    pub budget_bytes: u64,
    /// Whether bulk transfers wait for an unmetered link on this class.
    pub defer_bulk: bool,
}

impl PlanReport {
    /// The report for `plan`, scaled from `base`.
    #[must_use]
    pub fn new(plan: &CachePlan, base: BaseBudget) -> Self {
        Self {
            connection_class: class_name(plan.class),
            base_budget_bytes: base.bytes,
            base_budget_source: base.source,
            budget_bytes: plan.budget_bytes,
            defer_bulk: plan.defer_bulk,
        }
    }
}

/// One evicted representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvictedRepresentation {
    /// The asset the representation belongs to.
    pub asset_id: String,
    /// Its tier (`thumbnail`, `preview` or `original`).
    pub tier: String,
    /// The bytes its eviction reclaimed.
    pub bytes: i64,
}

/// What one `capsule cache sweep` did: the `--json` document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SweepReport {
    /// The plan the sweep ran under.
    pub plan: PlanReport,
    /// How many representations were evicted.
    pub evicted_count: usize,
    /// Total bytes reclaimed.
    pub bytes_reclaimed: i64,
    /// The evicted representations, in the order the sweep reclaimed them.
    pub evicted: Vec<EvictedRepresentation>,
}

impl SweepReport {
    fn new(plan: &CachePlan, base: BaseBudget, report: EvictionReport) -> Self {
        let evicted: Vec<EvictedRepresentation> = report
            .evicted
            .into_iter()
            .map(|row| EvictedRepresentation {
                asset_id: row.uuid,
                tier: row.tier,
                bytes: row.bytes,
            })
            .collect();
        Self {
            plan: PlanReport::new(plan, base),
            evicted_count: evicted.len(),
            bytes_reclaimed: report.bytes_reclaimed,
            evicted,
        }
    }
}

/// Where one original ended up after a `capsule cache fetch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchStatus {
    /// Fetched, verified and back in the library.
    Fetched,
    /// It was in the library already; nothing was asked for.
    AlreadyPresent,
    /// It is still not in the library; `reason` says why.
    Failed,
}

/// One original asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FetchedOriginal {
    /// The asset it belongs to.
    pub asset_id: Uuid,
    /// Where it ended up.
    pub status: FetchStatus,
    /// Why it failed, for a [`FetchStatus::Failed`] one only.
    pub reason: Option<String>,
}

/// What one `capsule cache fetch` did: the `--json` document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FetchReport {
    /// Originals fetched and put back.
    pub fetched: usize,
    /// Originals named that were in the library already.
    pub already_present: usize,
    /// Originals still absent.
    pub failed: usize,
    /// Every original asked for.
    pub originals: Vec<FetchedOriginal>,
}

impl FetchReport {
    /// The report before anything is fetched, over `assets`, or over every original `workspace`
    /// does not hold when none are named. An original to fetch stands as failed until
    /// [`Self::settle`] says otherwise.
    pub fn plan(workspace: &Workspace, assets: &[Uuid]) -> Self {
        let mut asked: Vec<Uuid> = if assets.is_empty() {
            workspace.assets_without_original()
        } else {
            assets.to_vec()
        };
        asked.sort_unstable();
        asked.dedup();
        let originals = asked
            .into_iter()
            .map(|asset_id| {
                let (status, reason) = if workspace.has_original(&asset_id) {
                    (FetchStatus::AlreadyPresent, None)
                } else if workspace.asset(&asset_id).is_some() {
                    (FetchStatus::Failed, None)
                } else {
                    let unknown = "this library holds no such asset".to_owned();
                    (FetchStatus::Failed, Some(unknown))
                };
                FetchedOriginal {
                    asset_id,
                    status,
                    reason,
                }
            })
            .collect();
        let mut report = Self {
            originals,
            ..Self::default()
        };
        report.count();
        report
    }

    /// About how many bytes the originals asked for are, by their signed records.
    pub fn wanted_bytes(&self, workspace: &Workspace) -> u64 {
        self.wanted()
            .iter()
            .filter_map(|asset| workspace.asset(asset)?.chain.records().first().cloned())
            .map(|record| record.manifest.core.plaintext_size)
            .sum()
    }

    /// The originals to ask the server for.
    pub fn wanted(&self) -> BTreeSet<Uuid> {
        self.originals
            .iter()
            .filter(|original| original.status == FetchStatus::Failed && original.reason.is_none())
            .map(|original| original.asset_id)
            .collect()
    }

    /// Record what became of each original that was asked for.
    pub fn settle(&mut self, fetched: &FetchedOriginals) {
        for original in &mut self.originals {
            match fetched.get(&original.asset_id) {
                Some(Ok(())) => original.status = FetchStatus::Fetched,
                Some(Err(reason)) => original.reason = Some(reason.clone()),
                None => {}
            }
        }
        self.count();
        info!(
            fetched = self.fetched,
            already_present = self.already_present,
            failed = self.failed,
            "cache fetch complete"
        );
    }

    fn count(&mut self) {
        let of = |status| {
            self.originals
                .iter()
                .filter(|original| original.status == status)
                .count()
        };
        (self.fetched, self.already_present, self.failed) = (
            of(FetchStatus::Fetched),
            of(FetchStatus::AlreadyPresent),
            of(FetchStatus::Failed),
        );
    }

    /// Why the run exits non-zero, or `None` when every original asked for is in the library.
    #[must_use]
    pub fn failed_run_reason(&self) -> Option<String> {
        (self.failed > 0).then(|| format!("{} original(s) were not fetched", self.failed))
    }
}

/// The plan the current class allows from `base`, without sweeping.
pub fn current_plan<S: ConnectionClassSource>(source: S, base: BaseBudget) -> PlanReport {
    let (plan, _) = CacheBudget::new(source, base.bytes).current_plan();
    PlanReport::new(&plan, base)
}

/// Run one eviction sweep under the budget `source`'s class allows from `base`.
/// `run_sweep` is the sweep itself, normally
/// `|budget| capsule_library::library::cache_sweep(&library.db, &library.root, budget)`.
///
/// # Errors
///
/// Whatever the sweep returns.
#[instrument(level = "debug", skip(source, run_sweep), fields(base = base.bytes))]
pub fn sweep<S: ConnectionClassSource, E>(
    source: S,
    base: BaseBudget,
    run_sweep: impl FnOnce(i64) -> Result<EvictionReport, E>,
) -> Result<SweepReport, E> {
    let outcome = CacheBudget::new(source, base.bytes).sweep(run_sweep)?;
    let report = SweepReport::new(&outcome.plan, base, outcome.report);
    info!(
        class = report.plan.connection_class,
        budget_bytes = report.plan.budget_bytes,
        evicted = report.evicted_count,
        bytes_reclaimed = report.bytes_reclaimed,
        "cache sweep complete"
    );
    Ok(report)
}

/// The plan a transfer schedules under: the class `source` reports now. Only the class and its
/// bulk deferral matter to a transfer, so the byte budget is planned from the default base and
/// no settings file is read.
pub fn transfer_plan<S: ConnectionClassSource>(source: &S) -> CachePlan {
    let plan = plan_for(source.current(), DEFAULT_BASE_CACHE_BUDGET);
    debug!(
        class = class_name(plan.class),
        defer_bulk = plan.defer_bulk,
        "sampled the transfer plan"
    );
    plan
}

/// What the CLI's path flags say about the path, each overriding what the class source
/// reports. `None` keeps the source's (or the desktop default's) value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathFlags {
    /// `--path-cost`.
    pub cost: Option<PathCost>,
    /// `--path-interface`.
    pub interface: Option<PathInterface>,
    /// `--power`.
    pub power: Option<PowerState>,
    /// `--thermal`.
    pub thermal: Option<ThermalState>,
    /// `--background-deadline`: the run is a background task the OS ends this long from now.
    pub background_deadline: Option<Duration>,
}

/// The path the CLI reports: `class` as a desktop sample, with `flags` laid over it. A class of
/// `adverse` is link behaviour, not a path, so it reads as an unmetered path.
#[must_use]
pub fn path_sample(class: ConnectionClass, flags: PathFlags) -> PathSample {
    let mut sample = PathSample::from_class(class);
    if let Some(cost) = flags.cost {
        sample.cost = cost;
    }
    if let Some(interface) = flags.interface {
        sample.interface = interface;
    }
    if let Some(power) = flags.power {
        sample.power = power;
    }
    if let Some(thermal) = flags.thermal {
        sample.thermal = thermal;
    }
    if let Some(deadline) = flags.background_deadline {
        sample.execution = Execution::Background { deadline };
    }
    sample
}

/// The plan a CLI transfer runs under: the class `source` reports now, with `flags` laid over
/// it. A class source that reports `adverse` plans as an adverse link over an unmetered path.
pub fn path_plan<S: ConnectionClassSource>(source: &S, flags: PathFlags) -> TransferPlan {
    let class = source.current();
    let sample = path_sample(class, flags);
    let snapshot = PathSnapshot {
        sample,
        generation: PathGeneration(1),
    };
    let link = LinkBehaviour {
        adverse: class == ConnectionClass::Adverse,
    };
    let plan = plan_transfer(&snapshot, link, HeldAdvice::none(), LaneWindows::default());
    debug!(
        ?sample,
        class = class_name(plan.class),
        admission = ?plan.admission,
        hold = ?plan.hold,
        "planned the transfer from the path"
    );
    plan
}

/// The push configuration for the CLI's push flags under `plan`.
///
/// The push runs on the plan's class, and a plan that holds bulk work back stages the push
/// whatever `staged` says: the index tier still publishes each asset, while the preview and
/// original tiers wait until the path allows them, through the staged scheduler's tier gate.
#[must_use]
pub fn push_options(
    plan: &TransferPlan,
    dry_run: bool,
    force: bool,
    staged: bool,
) -> remote::PushOptions {
    let requested = if staged {
        UploadPolicy::Staged
    } else {
        UploadPolicy::Full
    };
    let policy = plan.upload_policy(requested);
    if policy != requested {
        info!(
            class = class_name(plan.class),
            hold = ?plan.hold,
            "bulk transfers are held back on this path: staging the push"
        );
    }
    remote::PushOptions {
        dry_run,
        force,
        policy,
        connection: plan.class,
        path: Some(*plan),
    }
}

#[cfg(test)]
mod tests;
