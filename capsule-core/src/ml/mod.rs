//! On-device ML orchestration and the model inventory seam (SSoT: [AI/ML Integrations]).
//!
//! This module owns the *structure* the AI design fixes — independent of which model actually
//! runs:
//!
//! - the `registry` — the **canonical model inventory** (one row per task, each a head of the one
//!   pinned engine lineage) and the
//!   **embedding-provenance invariant** (every embedding carries `(model_id, model_version)`;
//!   the [vector index](crate::ml::EmbeddingInsert) refuses inserts from **unknown** models, while a
//!   *superseded-but-known* version is admitted as a stale-flagged row and excluded from
//!   queries until regenerated). It owns the version-bump [swap
//!   primitive](Registry::bump_version);
//! - the `regen` loop — the background per-asset **regeneration orchestration** that consumes
//!   the staleness a swap creates: it walks
//!   [`stale_embedding_assets`](crate::ml::VectorIndex::stale_embedding_assets) and re-embeds
//!   each asset at the new canonical version through an injected [`Embedder`]
//!   seam, resumably and per-asset (never a global truncate). The production implementor is
//!   [`RunnerEmbedder`], which rebuilds the derived index by re-reading
//!   each **original** through [`AssetSource`] and re-running the
//!   canonical model through [`ModelRunner`] — the same two seams first-time
//!   indexing uses, so a regenerated vector equals what a fresh import would produce.
//!
//! - the `runner` seam — the [`ModelRunner`] trait every consumer routes
//!   per-task inference over decoded pixels through, and the deterministic
//!   [`FixtureRunner`] double. The real runner (the pinned engine release on ONNX/CoreML/NNAPI)
//!   rides the **default-off, weight-fetching `inference` feature** — a follow-up,
//!   never part of the default gate;
//! - the `orchestrator` — the deterministic execution path for the engine's heads: run the
//!   canonical model over an asset, land semantic + face vectors in the right `vec0` partition
//!   ([platform-partition fallback](orchestrator::resolve_partition)), and write zero-shot
//!   [AI tags](orchestrator::auto_tag) into `tags_ai` as a signed metadata update through the
//!   [`AiTagSink`] seam — implemented by
//!   `Workspace`, named as a trait so `ml` does not import
//!   `lifecycle` (which imports `ml`); plus the device-bound batching/thermal policy.
//!
//! Real per-platform inference is deferred behind the [`Embedder`] /
//! [`ModelRunner`] seams (the real runner is a later slice), exactly as live
//! MLS group state is deferred behind [`AlbumAuthority`](crate::crypto::authority::AlbumAuthority)
//! with `ReferenceAuthority` standing in; the deterministic
//! [`DeterministicEmbedder`] and
//! [`FixtureRunner`] drive every path with no model weights. The local
//! vector index is the [`VectorIndex`] port; its SQLite adapter is `capsule-library`'s catalog. No model weights are committed to this repository.
//!
//! [AI/ML Integrations]: https://docs/design/ai/

mod index;
mod orchestrator;
mod regen;
mod registry;
mod runner;

pub use index::{
    EmbeddingInsert, EmbeddingProvenance, EmbeddingRecord, KnnHit, VectorIndex, VectorIndexError,
    VectorTableSpec,
};
pub use orchestrator::{
    AiTagSink, AssetSource, BatchMode, CANONICAL_PARTITION, KnownAnswer, MICRO_BATCH_SIZES,
    OrchestratorError, StoreError, auto_tag, choose_batch_mode, embed_and_store, micro_batch_size,
    resolve_partition, semantic_search, should_pause_for_heat,
};
pub use regen::{
    DeterministicEmbedder, EmbedError, Embedder, RegenDecision, RegenError, RegenPlan, RegenReport,
    RunnerEmbedder, plan_regeneration, regenerate_stale,
};
pub use registry::{
    DistanceMetric, EmbeddingDim, FIXTURE_LINEAGE, ModelId, ModelRow, ModelVersion, Registry,
    RegistryError, TaskKind, TaskOutput,
};
pub use runner::{BBox, Detection, Embedding, FixtureRunner, Frame, ModelRunner, RunnerError};
