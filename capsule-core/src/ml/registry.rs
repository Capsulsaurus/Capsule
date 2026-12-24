//! The known-models seam and the embedding-provenance invariant (SSoT: [AI/ML — The Engine] +
//! [AI/ML — Pinned Releases] + [AI/ML — Embedding Provenance]; ADR-0047).
//!
//! On-device vision is **one model lineage with several heads**: a single engine release (Ocelia)
//! ships every head — the semantic embedding, face detection, face embedding — and each Capsule
//! build pins exactly one release by hash. The inventory is therefore one [`ModelRow`] per
//! [`TaskKind`] (one row per head), every row naming the same lineage `model_id` at the same
//! `canonical_version`. Every embedding Capsule stores carries the tuple `(model_id,
//! model_version)` plus the task (head) that produced it, and:
//!
//! - the vector index **refuses inserts** whose `model_id` is **unknown to the inventory** for
//!   that task ([`Registry::check_insert`]) — a buggy or new client producing embeddings from an
//!   unrecognized model is rejected at the insert API, never silently mixed in;
//! - a *superseded-but-known* version (the canonical lineage at an older version) is **admitted as
//!   a stale-flagged row** ([`Registry::is_stale`]) — it is the regeneration queue and is excluded
//!   from queries until regenerated from the originals; the refusal targets unknown models, not
//!   known-but-old ones;
//! - a new engine release **increments `model_version` for the whole lineage**
//!   ([`Registry::bump_version`]) — one release ships every head, so every head's pre-swap
//!   entries become stale by the same rule;
//! - cross-`(model_id, task, model_version)` comparison is forbidden — vector spaces differ, and
//!   two heads of one lineage are two spaces.
//!
//! Each task has **exactly one** row, `(model_id, task)` is unique, and the canonical inventory
//! names one lineage — so pinning a new release is a one-place edit that propagates by
//! `model_id` to every consumer. This module owns those *canonical inventory rows* and the
//! version-bump **swap primitive**; the background per-asset **regeneration orchestration** that
//! consumes the resulting staleness lives in [`crate::ml::regen`], and the provenance gate the
//! [vector index](crate::ml::EmbeddingInsert) calls is [`Registry::check_insert`].
//!
//! [AI/ML — The Engine]: https://docs/design/ai/#the-engine
//! [AI/ML — Pinned Releases]: https://docs/design/ai/#pinned-releases
//! [AI/ML — Embedding Provenance]: https://docs/design/ai/#embedding-provenance

// The identity vocabulary these rows are written in lives in the `domain` leaf — `db` names its
// `vec0` columns with the same types, and importing them from `ml` closed a `db -> ml -> db`
// cycle. Re-exported so `crate::ml::TaskKind` (and every other spelling) still resolves.
pub use crate::domain::model_identity::{
    DistanceMetric, EmbeddingDim, ModelId, ModelVersion, RegistryError, TaskKind,
};
use crate::ml::index::{EmbeddingProvenance, VectorTableSpec};

/// The fixture lineage the canonical inventory names until a real Ocelia release is pinned by hash
/// (#1276). Not a release: no weights stand behind it, and the [`FixtureRunner`](crate::ml::FixtureRunner)
/// is the only runner that declares it.
pub const FIXTURE_LINEAGE: &str = "ocelia-dev";

/// What a task produces: a stored embedding vector, or detections that feed downstream stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOutput {
    /// A normalized embedding stored in the vector index.
    Embedding {
        /// Vector dimensionality.
        dim: EmbeddingDim,
        /// Ranking metric.
        metric: DistanceMetric,
    },
    /// Bounding boxes / landmarks (not stored as vectors here).
    Detection,
}

/// One inventory row: one head of the pinned engine lineage ([AI/ML — The Engine]) — the task it
/// serves, the lineage that serves it, the lineage's current version, and what the head produces.
///
/// [AI/ML — The Engine]: https://docs/design/ai/#the-engine
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRow {
    /// The task (head) this row serves. Exactly one row per task.
    pub task: TaskKind,
    /// The lineage id. Shared by every head of one release, so `(model_id, task)` — not
    /// `model_id` alone — identifies a row.
    pub model_id: ModelId,
    /// The lineage's current canonical version. A release bump moves every head's version
    /// together and flags prior entries stale.
    pub canonical_version: ModelVersion,
    /// What the head produces.
    pub output: TaskOutput,
}

impl ModelRow {
    /// The embedding `(dim, metric)` if this row produces stored embeddings.
    pub fn embedding_spec(&self) -> Option<(EmbeddingDim, DistanceMetric)> {
        match self.output {
            TaskOutput::Embedding { dim, metric } => Some((dim, metric)),
            TaskOutput::Detection => None,
        }
    }

    /// The derivative `format` string for this head's embeddings, `embedding/{model_id}/{task}`
    /// with the task in its kebab wire form (e.g. `embedding/ocelia-dev/semantic-search`) — the
    /// value carried in [`DerivativeCore::format`](crate::crypto::provenance::DerivativeCore::format).
    /// The task is part of the format because two heads of one lineage produce two vector spaces.
    pub fn embedding_format(&self) -> String {
        format!("embedding/{}/{}", self.model_id, self.task.wire_name())
    }
}

/// The model inventory seam and the embedding-provenance gate.
#[derive(Debug, Clone)]
pub struct Registry {
    rows: Vec<ModelRow>,
}

impl Registry {
    /// The compiled-in inventory: one row per [`TaskKind`], every row a head of the
    /// [`FIXTURE_LINEAGE`] at version `1`. This is the seam the vector index gates against and the
    /// regeneration loop walks.
    ///
    /// `ocelia-dev` is a **fixture lineage**: it stands in until a real Ocelia release is pinned by
    /// hash (#1276, [AI/ML — Pinned Releases]), at which point this constructor names that release
    /// instead; every embedding stored under the fixture then trails the canonical lineage and is
    /// regenerated like any other stale entry.
    ///
    /// [AI/ML — Pinned Releases]: https://docs/design/ai/#pinned-releases
    pub fn canonical() -> Self {
        let lineage = ModelId::from(FIXTURE_LINEAGE);
        let version = ModelVersion::from("1");
        let head = |task, output| ModelRow {
            task,
            model_id: lineage.clone(),
            canonical_version: version.clone(),
            output,
        };
        let rows = vec![
            head(
                TaskKind::SemanticSearch,
                TaskOutput::Embedding {
                    dim: EmbeddingDim(512),
                    metric: DistanceMetric::Cosine,
                },
            ),
            head(TaskKind::FaceDetection, TaskOutput::Detection),
            head(
                TaskKind::FaceRecognition,
                TaskOutput::Embedding {
                    dim: EmbeddingDim(512),
                    metric: DistanceMetric::Cosine,
                },
            ),
        ];
        debug_assert!(
            Self::invariants_hold(&rows),
            "inventory must have exactly one row per task, all of one lineage at one version"
        );
        tracing::trace!(
            model_id = %lineage,
            model_version = %version,
            heads = rows.len(),
            "ml registry: canonical inventory built"
        );
        Self { rows }
    }

    /// The inventory invariant: every task has exactly one row (so `(model_id, task)` is unique)
    /// and every row names the same lineage at the same version.
    fn invariants_hold(rows: &[ModelRow]) -> bool {
        let one_per_task = TaskKind::ALL
            .iter()
            .all(|t| rows.iter().filter(|r| r.task == *t).count() == 1)
            && rows.len() == TaskKind::ALL.len();
        let one_lineage = rows.windows(2).all(|w| {
            w[0].model_id == w[1].model_id && w[0].canonical_version == w[1].canonical_version
        });
        one_per_task && one_lineage
    }

    /// Every inventory row.
    pub fn rows(&self) -> &[ModelRow] {
        &self.rows
    }

    /// The pinned lineage and its current version — what every row names. `None` only for an
    /// empty inventory, which [`canonical`](Self::canonical) never builds.
    pub fn lineage(&self) -> Option<(&ModelId, &ModelVersion)> {
        self.rows
            .first()
            .map(|r| (&r.model_id, &r.canonical_version))
    }

    /// The canonical row (head) for `task`.
    pub fn canonical_for(&self, task: TaskKind) -> Option<&ModelRow> {
        self.rows.iter().find(|r| r.task == task)
    }

    /// The row for `(model_id, task)`, if `model_id` is the lineage that serves `task`.
    pub fn row_for(&self, model_id: &ModelId, task: TaskKind) -> Option<&ModelRow> {
        self.canonical_for(task).filter(|r| &r.model_id == model_id)
    }

    /// The current version of lineage `model_id`, if it is a known lineage. Every head of a
    /// lineage shares one version, so this needs no task — the lookup a provenance tag that names
    /// only `(model_id, model_version)` (an [`AiTag`](crate::sidecar::AiTag)) is checked against.
    pub fn version_of(&self, model_id: &ModelId) -> Option<&ModelVersion> {
        self.rows
            .iter()
            .find(|r| &r.model_id == model_id)
            .map(|r| &r.canonical_version)
    }

    /// Whether `model_id` is a known lineage (it serves at least one task).
    pub fn is_canonical(&self, model_id: &ModelId) -> bool {
        self.version_of(model_id).is_some()
    }

    /// Pin the lineage at `version` — every head moves together, since one release ships them
    /// all. Embeddings stored at the prior version become [stale](Self::is_stale). They go on
    /// answering queries until the user has them [regenerated](crate::ml::regenerate_stale).
    pub fn set_canonical_version(&mut self, version: ModelVersion) {
        tracing::debug!(model_version = %version, heads = self.rows.len(), "ml registry: pinning lineage version");
        for row in &mut self.rows {
            row.canonical_version = version.clone();
        }
    }

    /// Swap to the lineage's next release by **incrementing** its canonical `model_version` — the
    /// contract's "a model swap increments `model_version`" ([AI/ML — Embedding Provenance]),
    /// applied to **every head at once**: one engine release ships all heads, so a bump can never
    /// leave one head behind. Nothing is regenerated by it. A numeric version is treated as an integer generation and advanced
    /// by one; a non-numeric version gets a `+1` suffix so the tuple still changes. Returns the new
    /// canonical version, or `None` for an empty inventory. This is the swap half of the
    /// version-bump regeneration loop — its regeneration half is
    /// [`regen::regenerate_stale`](crate::ml::regenerate_stale), which walks the now-stale entries
    /// [`stale_embedding_assets`](crate::ml::VectorIndex::stale_embedding_assets) reports for each
    /// embedding head and replaces each per-asset.
    ///
    /// [AI/ML — Embedding Provenance]: https://docs/design/ai/#embedding-provenance
    pub fn bump_version(&mut self) -> Option<ModelVersion> {
        let (model_id, current) = self.lineage()?;
        let next = match current.as_str().parse::<u64>() {
            Ok(n) => n.wrapping_add(1).to_string(),
            Err(_) => format!("{current}+1"),
        };
        let next = ModelVersion::from(next);
        tracing::info!(
            model_id = %model_id,
            from = %current,
            to = %next,
            "ml registry: lineage version bumped; every head's prior embeddings are now stale"
        );
        self.set_canonical_version(next.clone());
        Some(next)
    }

    /// The embedding dimension for `task`, if it produces embeddings.
    pub fn dim_for(&self, task: TaskKind) -> Option<EmbeddingDim> {
        self.canonical_for(task)?.embedding_spec().map(|(d, _)| d)
    }

    /// The ranking metric for `task`, if it produces embeddings.
    pub fn metric_for(&self, task: TaskKind) -> Option<DistanceMetric> {
        self.canonical_for(task)?.embedding_spec().map(|(_, m)| m)
    }

    /// Whether `(model_id, version)` is the *current* canonical pair for `task`.
    pub fn is_current(&self, task: TaskKind, model_id: &ModelId, version: &ModelVersion) -> bool {
        self.row_for(model_id, task)
            .is_some_and(|r| &r.canonical_version == version)
    }

    /// Whether an entry tagged `(model_id, version)` for `task` is **stale** — i.e. the task has a
    /// canonical row but the pair is not the current one. Stale entries are admitted but excluded
    /// from queries until regenerated from the originals.
    pub fn is_stale(&self, task: TaskKind, model_id: &ModelId, version: &ModelVersion) -> bool {
        self.canonical_for(task).is_some() && !self.is_current(task, model_id, version)
    }

    /// The embedding-provenance gate the vector index calls on every insert ([AI/ML — Pinned
    /// Releases]): accept any version of the **known** lineage for an embedding task, returning
    /// its `(dim, metric)`. An **unknown** model or a non-embedding task is refused; a
    /// *superseded-but-known* version is **not** refused here — it is admitted (and, being
    /// non-current, [stale](Self::is_stale)).
    ///
    /// [AI/ML — Pinned Releases]: https://docs/design/ai/#pinned-releases
    pub fn check_insert(
        &self,
        task: TaskKind,
        model_id: &ModelId,
        _version: &ModelVersion,
    ) -> Result<(EmbeddingDim, DistanceMetric), RegistryError> {
        let row = self
            .row_for(model_id, task)
            .ok_or_else(|| RegistryError::NonCanonical {
                task,
                model_id: model_id.clone(),
            })?;
        row.embedding_spec()
            .ok_or(RegistryError::NotAnEmbeddingTask { task })
    }
}

/// The partition tables this inventory's embedding heads need — the `db`-side description of the
/// `vec0` schema, with no `ml` type in sight. Hand it to
/// `DatabaseDriver::create_vector_tables` to
/// materialize the whole schema up front instead of on first use.
impl Registry {
    /// One [`VectorTableSpec`] per embedding-producing head (detection heads store no vectors).
    pub fn vector_tables(&self) -> Vec<VectorTableSpec> {
        self.rows
            .iter()
            .filter_map(|r| {
                r.embedding_spec().map(|(dim, metric)| VectorTableSpec {
                    task: r.task,
                    model_id: r.model_id.clone(),
                    dim,
                    metric,
                })
            })
            .collect()
    }
}

/// The inventory seen through the vector index's eyes: the three questions `db` asks, answered by
/// delegating to the inherent inventory methods. This impl **is** the inverted `db -> ml` edge —
/// `db` names the trait, `ml` supplies the implementation, so the dependency now runs one way.
impl EmbeddingProvenance for Registry {
    fn check_insert(
        &self,
        task: TaskKind,
        model_id: &ModelId,
        version: &ModelVersion,
    ) -> Result<(EmbeddingDim, DistanceMetric), RegistryError> {
        Registry::check_insert(self, task, model_id, version)
    }

    fn embedding_spec(&self, task: TaskKind) -> Option<(EmbeddingDim, DistanceMetric)> {
        self.canonical_for(task)?.embedding_spec()
    }

    fn canonical_model(&self, task: TaskKind) -> Option<(ModelId, ModelVersion)> {
        self.canonical_for(task)
            .map(|r| (r.model_id.clone(), r.canonical_version.clone()))
    }
}

impl Default for Registry {
    fn default() -> Self {
        Self::canonical()
    }
}

#[cfg(test)]
mod tests;
