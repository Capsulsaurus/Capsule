//! Regeneration of stale embeddings, which only a user's decision starts (SSoT: [AI/ML —
//! Generation Cutover], and design/core/media/derivative-versions § Policy).
//!
//! Pinning a new engine release [increments](crate::ml::Registry::bump_version) the lineage's
//! canonical `model_version`. The embeddings stored before it are then stale, and nothing else
//! happens: they go on answering queries. [`plan_regeneration`] says what a run would do, and
//! [`RegenPlan::confirm`] turns that into the [`RegenDecision`] without which [`regenerate_stale`]
//! does nothing. A decision covers the assets it counted at the version it named, so a later
//! release or an asset that went stale since needs another.
//!
//! A run writes new vectors beside the old ones, one asset at a time. Once the new generation covers
//! every asset the old one covers, the index [cuts over](crate::ml::VectorIndex::cut_over) in one
//! step and the old vectors go. A run keeps no cursor: what is left is what is still stale, so one
//! that is stopped goes on under the same decision, and a `budget` bounds each call.
//!
//! Real per-platform inference is deferred behind the [`Embedder`] seam exactly as live MLS state
//! is deferred behind [`AlbumAuthority`](crate::crypto::authority::AlbumAuthority): the
//! deterministic [`DeterministicEmbedder`] reference double drives the loop end-to-end with no
//! model weights, and a later slice supplies the on-device runner.
//!
//! [AI/ML — Generation Cutover]: https://docs/design/ai/#generation-cutover

use std::collections::BTreeSet;

use thiserror::Error;
use uuid::Uuid;

use crate::ml::index::{EmbeddingInsert, VectorIndex, VectorIndexError};
use crate::ml::{AssetSource, Frame, ModelId, ModelRunner, ModelVersion, Registry, TaskKind};

/// The embedder seam the regeneration loop drives: "produce the canonical embedding for an asset
/// under a task". Abstracting it keeps the orchestration testable with a deterministic double and
/// independent of any real model runtime.
pub trait Embedder {
    /// The `(model_id, model_version)` this embedder produces for `task`, or `None` if it does not
    /// serve that task (e.g. a non-embedding task). The loop refuses an embedder whose declared
    /// pair is not the registry canonical — its outputs would otherwise be stored under a tuple
    /// they did not produce.
    fn model(&self, task: TaskKind) -> Option<(ModelId, ModelVersion)>;

    /// The `platform` partition discriminator for this embedder's outputs (incomparable across
    /// platforms; see the E2EE fallback in `ai.md`).
    fn platform(&self) -> &str;

    /// Produce the embedding vector for `asset_id` under `task`. Its length must equal the task's
    /// registry-declared dimension (the vector index re-checks this on insert).
    fn embed(&self, asset_id: &str, task: TaskKind) -> Result<Vec<f32>, EmbedError>;
}

/// A failure producing an embedding for an asset.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("embedding asset `{asset_id}` for {task:?} failed: {reason}")]
pub struct EmbedError {
    /// The asset that failed to embed.
    pub asset_id: String,
    /// The task being embedded.
    pub task: TaskKind,
    /// A human-readable reason (logging / diagnostics).
    pub reason: String,
}

/// Failures from the regeneration loop.
#[derive(Debug, Error)]
pub enum RegenError {
    /// The task has no canonical embedding model (unknown task, or a detection task with no stored
    /// vectors to regenerate).
    #[error("task {task:?} has no canonical embedding model to regenerate")]
    NotAnEmbeddingTask {
        /// The task.
        task: TaskKind,
    },
    /// The embedder does not produce the registry's canonical `(model_id, model_version)` for the
    /// task — regeneration is refused before any output is stored, so the index never gains a
    /// vector tagged with a tuple the embedder did not produce.
    #[error(
        "embedder model `{declared_id}` v`{declared_version}` is not canonical for task {task:?} \
         (canonical `{canonical_id}` v`{canonical_version}`)"
    )]
    NonCanonicalEmbedder {
        /// The task.
        task: TaskKind,
        /// The embedder's declared model id.
        declared_id: ModelId,
        /// The embedder's declared model version.
        declared_version: ModelVersion,
        /// The registry's canonical model id.
        canonical_id: ModelId,
        /// The registry's canonical model version.
        canonical_version: ModelVersion,
    },
    /// The user decided on another model version, or on another partition.
    #[error("the decision covers {decided}, and this run would be for {wanted}")]
    NotDecided {
        /// What was decided on.
        decided: String,
        /// What the run would do.
        wanted: String,
    },
    /// Producing an embedding failed.
    #[error(transparent)]
    Embed(#[from] EmbedError),
    /// Writing the fresh embedding to the vector index failed.
    #[error(transparent)]
    Vector(#[from] VectorIndexError),
}

/// The outcome of one regeneration invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegenReport {
    /// The task regenerated.
    pub task: TaskKind,
    /// How many stale embeddings were rebuilt in this invocation.
    pub regenerated: usize,
    /// How many assets of the decision are still stale after this invocation.
    pub remaining: usize,
    /// Whether the new generation answers queries now. A finished run leaves this `false` only when
    /// assets that the decision did not cover went stale meanwhile.
    pub cut_over: bool,
}

impl RegenReport {
    /// Whether everything decided on is regenerated.
    pub fn is_complete(&self) -> bool {
        self.remaining == 0
    }
}

/// What a regeneration would do, for the user to decide on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegenPlan {
    task: TaskKind,
    platform: String,
    model_id: ModelId,
    model_version: ModelVersion,
    assets: BTreeSet<String>,
}

impl RegenPlan {
    /// The task whose embeddings are stale.
    #[must_use]
    pub fn task(&self) -> TaskKind {
        self.task
    }

    /// How many assets would be embedded again.
    #[must_use]
    pub fn count(&self) -> usize {
        self.assets.len()
    }

    /// The model they would be embedded with.
    #[must_use]
    pub fn target(&self) -> (&ModelId, &ModelVersion) {
        (&self.model_id, &self.model_version)
    }

    /// The user agreed to exactly this. Call it for nothing else.
    #[must_use]
    pub fn confirm(self) -> RegenDecision {
        tracing::info!(
            task = ?self.task,
            assets = self.assets.len(),
            model_version = %self.model_version,
            "ml regen: the user decided on a regeneration"
        );
        RegenDecision(self)
    }

    fn describe(&self) -> String {
        format!(
            "{:?} by {} {} in `{}`",
            self.task, self.model_id, self.model_version, self.platform
        )
    }
}

/// A user's decision to regenerate what one [`RegenPlan`] counted. It is never stored, so nothing
/// can start a run on its strength later.
#[derive(Debug)]
pub struct RegenDecision(RegenPlan);

/// What regenerating `task`'s stale embeddings in `platform` would do, or `None` when none is
/// stale and the canonical generation answers. It changes nothing.
///
/// A plan of no assets is one whose embeddings are all made and which only has to cut over: a run
/// that stopped before its last step, or whose last asset was purged.
///
/// # Errors
///
/// [`RegenError::NotAnEmbeddingTask`], or the index's failure.
pub fn plan_regeneration<I: VectorIndex>(
    db: &I,
    registry: &Registry,
    task: TaskKind,
    platform: &str,
) -> Result<Option<RegenPlan>, RegenError> {
    let canon = registry
        .canonical_for(task)
        .filter(|row| row.embedding_spec().is_some())
        .ok_or(RegenError::NotAnEmbeddingTask { task })?;
    let assets: BTreeSet<String> = db
        .stale_embedding_assets(registry, task, platform)?
        .into_iter()
        .collect();
    let superseded =
        db.answering_model(registry, task, platform)?
            .is_some_and(|(model_id, version)| {
                model_id != canon.model_id || version != canon.canonical_version
            });
    Ok((superseded || !assets.is_empty()).then(|| RegenPlan {
        task,
        platform: platform.to_owned(),
        model_id: canon.model_id.clone(),
        model_version: canon.canonical_version.clone(),
        assets,
    }))
}

/// Embed the assets of `decision` that are still stale, and cut over once the new generation covers
/// what the old one does.
///
/// `budget` bounds the invocation: `Some(n)` embeds up to `n` assets (call again until
/// [`RegenReport::is_complete`]); `None` embeds all. Assets are taken in sorted order, and each is
/// stored before the next is begun, so a run can be interrupted at any point.
///
/// # Errors
///
/// [`RegenError::NotDecided`] when the canonical model or the embedder's partition is no longer what
/// the user decided on, and [`RegenError::NonCanonicalEmbedder`]; both before the index is touched.
pub fn regenerate_stale<I: VectorIndex, E: Embedder>(
    db: &I,
    registry: &Registry,
    embedder: &E,
    decision: &RegenDecision,
    budget: Option<usize>,
) -> Result<RegenReport, RegenError> {
    let RegenDecision(decided) = decision;
    let task = decided.task;
    let canon = registry
        .canonical_for(task)
        .filter(|r| r.embedding_spec().is_some())
        .ok_or(RegenError::NotAnEmbeddingTask { task })?;
    let wanted = RegenPlan {
        platform: embedder.platform().to_owned(),
        model_id: canon.model_id.clone(),
        model_version: canon.canonical_version.clone(),
        assets: BTreeSet::new(),
        task,
    };
    if wanted.describe() != decided.describe() {
        return Err(RegenError::NotDecided {
            decided: decided.describe(),
            wanted: wanted.describe(),
        });
    }

    // The embedder must declare the current canonical tuple, or its outputs are refused wholesale.
    match embedder.model(task) {
        Some((id, version)) if id == canon.model_id && version == canon.canonical_version => {}
        other => {
            let (declared_id, declared_version) =
                other.unwrap_or_else(|| (ModelId::from(""), ModelVersion::from("")));
            return Err(RegenError::NonCanonicalEmbedder {
                task,
                declared_id,
                declared_version,
                canonical_id: canon.model_id.clone(),
                canonical_version: canon.canonical_version.clone(),
            });
        }
    }

    let platform = embedder.platform().to_string();
    let mut worklist = db.stale_embedding_assets(registry, task, &platform)?;
    worklist.retain(|asset| decided.assets.contains(asset));
    let total = worklist.len();
    let take = budget.unwrap_or(total);
    tracing::info!(
        ?task,
        platform = %platform,
        model_id = %canon.model_id,
        model_version = %canon.canonical_version,
        stale = total,
        chunk = take,
        "ml regen: starting a regeneration chunk"
    );

    let mut regenerated = 0;
    for asset_id in worklist.iter().take(take) {
        tracing::trace!(?task, asset_id, "ml regen: re-embedding a stale asset");
        let vector = embedder.embed(asset_id, task)?;
        db.insert_embedding(
            registry,
            EmbeddingInsert {
                asset_id,
                task,
                model_id: &canon.model_id,
                model_version: &canon.canonical_version,
                platform: &platform,
                vector: &vector,
            },
        )?;
        regenerated += 1;
        tracing::debug!(
            ?task,
            asset_id,
            model_version = %canon.canonical_version,
            "ml regen: embedded at the canonical version"
        );
    }

    let remaining = total - regenerated;
    let cut_over = remaining == 0 && db.cut_over(registry, task, &platform)?;
    tracing::info!(
        ?task,
        platform = %platform,
        regenerated,
        remaining,
        cut_over,
        "ml regen: chunk complete"
    );
    Ok(RegenReport {
        task,
        regenerated,
        remaining,
        cut_over,
    })
}

/// The production [`Embedder`]: regeneration **re-runs inference over the originals**.
///
/// This is the adapter that makes regeneration mean what [AI/ML — Embedding
/// Provenance](https://docs/design/ai/#embedding-provenance) says it means. The vector index is
/// derived state, and a new generation of it is made by re-reading each asset's
/// original plaintext through the [`AssetSource`] seam and re-running the canonical model through
/// the [`ModelRunner`] seam — never by copying, re-labelling, or restoring the stale vector. It is
/// the same pair of seams [`embed_and_store`](crate::ml::embed_and_store) uses for first-time
/// indexing, so the regenerated vector is byte-identical to what a fresh import would produce.
///
/// `partition` is the `vec0` partition the outputs belong to — resolve it with
/// [`resolve_partition`](crate::ml::resolve_partition) rather than assuming
/// [`CANONICAL_PARTITION`](crate::ml::CANONICAL_PARTITION), so a device that failed the
/// known-answer check regenerates within its own partition instead of polluting the shared one.
#[derive(Debug, Clone, Copy)]
pub struct RunnerEmbedder<'a, R, S> {
    /// Where the originals come from (and whose catalog holds the index).
    source: &'a S,
    /// The inference seam the canonical model runs behind.
    runner: &'a R,
    /// The `vec0` partition these outputs belong to.
    partition: &'a str,
}

impl<'a, R: ModelRunner, S: AssetSource> RunnerEmbedder<'a, R, S> {
    /// An embedder that reads `source`'s originals and re-runs `runner` over them, writing into
    /// `partition`.
    pub fn new(source: &'a S, runner: &'a R, partition: &'a str) -> Self {
        Self {
            source,
            runner,
            partition,
        }
    }

    /// The catalog holding the vector index these embeddings are regenerated into — pass it to
    /// [`regenerate_stale`] so the work-list and the writes address one index.
    pub fn index(&self) -> &'a S::Index {
        self.source.vector_index()
    }
}

impl<R: ModelRunner, S: AssetSource> Embedder for RunnerEmbedder<'_, R, S> {
    fn model(&self, task: TaskKind) -> Option<(ModelId, ModelVersion)> {
        self.runner.model(task)
    }

    fn platform(&self) -> &str {
        self.partition
    }

    fn embed(&self, asset_id: &str, task: TaskKind) -> Result<Vec<f32>, EmbedError> {
        let fail = |reason: String| EmbedError {
            asset_id: asset_id.to_string(),
            task,
            reason,
        };
        // Index rows key assets by their string form; the store keys them by UUID.
        let uuid =
            Uuid::parse_str(asset_id).map_err(|e| fail(format!("asset id is not a UUID: {e}")))?;
        // The originals are the source of truth the derived index is rebuilt from.
        let bytes = self
            .source
            .read_plaintext(&uuid)
            .map_err(|e| fail(format!("reading the original failed: {e}")))?;
        self.runner
            .embed_image(task, &[Frame::new(&bytes)])
            .map_err(|e| fail(e.to_string()))?
            .into_iter()
            .next()
            .ok_or_else(|| fail("runner returned no embedding".to_string()))
    }
}

/// A deterministic reference embedder — **no real inference**, no model weights. It maps
/// `(asset_id, canonical_version)` to a stable L2-normalized vector, so:
///
/// - the same asset re-embeds identically within a version (idempotent inserts);
/// - a version bump yields a *different* vector — a genuine re-embed, not a copy of the old one;
/// - a query is reproduced by [embedding the same key](Self::embed_key), giving an exact match.
///
/// It stands in for the on-device model runner the way
/// [`ReferenceAuthority`](crate::crypto::authority::ReferenceAuthority) stands in for live MLS
/// state: enough to exercise the regeneration orchestration end-to-end and deterministically.
#[derive(Debug, Clone)]
pub struct DeterministicEmbedder {
    registry: Registry,
    platform: String,
}

impl DeterministicEmbedder {
    /// A reference embedder for `platform` producing the current canonical inventory.
    pub fn new(platform: impl Into<String>) -> Self {
        Self {
            registry: Registry::canonical(),
            platform: platform.into(),
        }
    }

    /// A reference embedder pinned to a specific `registry` — use a version-bumped registry to
    /// model the post-swap model that produces the new canonical version.
    pub fn with_registry(platform: impl Into<String>, registry: Registry) -> Self {
        Self {
            registry,
            platform: platform.into(),
        }
    }

    /// Embed an arbitrary `key` (an asset id, or a query concept) at `task`'s canonical version —
    /// the query side of the reference vector space. Returns an empty vector for a non-embedding
    /// task.
    pub fn embed_key(&self, key: &str, task: TaskKind) -> Vec<f32> {
        match self.registry.canonical_for(task).and_then(|r| {
            r.embedding_spec()
                .map(|(dim, _)| (dim.get(), r.canonical_version.clone()))
        }) {
            Some((dim, version)) => seeded_unit_vector(key, version.as_str(), dim),
            None => Vec::new(),
        }
    }
}

impl Embedder for DeterministicEmbedder {
    fn model(&self, task: TaskKind) -> Option<(ModelId, ModelVersion)> {
        let row = self.registry.canonical_for(task)?;
        // Only embedding tasks produce stored vectors.
        row.embedding_spec()?;
        Some((row.model_id.clone(), row.canonical_version.clone()))
    }

    fn platform(&self) -> &str {
        &self.platform
    }

    fn embed(&self, asset_id: &str, task: TaskKind) -> Result<Vec<f32>, EmbedError> {
        let row = self
            .registry
            .canonical_for(task)
            .ok_or_else(|| EmbedError {
                asset_id: asset_id.to_string(),
                task,
                reason: "no canonical model for task".into(),
            })?;
        let (dim, _) = row.embedding_spec().ok_or_else(|| EmbedError {
            asset_id: asset_id.to_string(),
            task,
            reason: "task does not produce stored embeddings".into(),
        })?;
        Ok(seeded_unit_vector(
            asset_id,
            row.canonical_version.as_str(),
            dim.get(),
        ))
    }
}

/// FNV-1a 64-bit hash — a small, dependency-free, deterministic mixer for seeding.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// SplitMix64 — a deterministic PRNG step for filling a vector from a seed.
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A deterministic L2-normalized vector of length `dim`, seeded by `(key, version)`. Distinct keys
/// give distinct directions; the same key at a different version gives a distinct vector (so a
/// version bump is a genuine re-embed). Embeddings are normalized, so cosine ranks as the inner
/// product — matching the vector index's metric.
fn seeded_unit_vector(key: &str, version: &str, dim: usize) -> Vec<f32> {
    let mut state = fnv1a64(key.as_bytes()) ^ fnv1a64(version.as_bytes()).rotate_left(32);
    let mut v = Vec::with_capacity(dim);
    for _ in 0..dim {
        // Top 53 bits → a double in [0, 1); map to [-1, 1).
        let unit = (splitmix64(&mut state) >> 11) as f64 / (1u64 << 53) as f64;
        v.push((unit * 2.0 - 1.0) as f32);
    }
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    } else if dim > 0 {
        v[0] = 1.0;
    }
    v
}
