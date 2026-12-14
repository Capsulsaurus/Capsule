//! Model-identity vocabulary — the names a task, a model, and a vector space are identified by.
//!
//! These types are **shared vocabulary, not ML behaviour**. Two very different layers need them:
//!
//! - the [vector index](crate::ml::VectorIndex) names its `vec0` tables after a [`TaskKind`], sizes
//!   their columns with an [`EmbeddingDim`], ranks them by a [`DistanceMetric`], and partitions
//!   them by a [`ModelVersion`] — all before any model has run;
//! - the [model registry](crate::ml::Registry) uses the same names to *describe* the models it
//!   declares.
//!
//! They used to live in `ml::registry`, which forced `db` to `use crate::ml` merely to spell its
//! own column types — closing a `db -> ml -> db` module cycle. Hoisting them into `domain` (a leaf
//! with no outgoing crate edges) turns that cycle into the DAG `domain <- db <- ml`. The behaviour
//! that reads these names — the canonical inventory, the swap primitive, and the provenance gate —
//! stays in [`crate::ml::Registry`]; only the vocabulary moved. Every name here is re-exported
//! from [`crate::ml`], so `capsule_core::ml::TaskKind` and friends resolve unchanged.
//!
//! [`RegistryError`] rides along because it *is* vocabulary: it names a task and a model id and
//! nothing else, and the vector index has to be able to spell it to carry a refusal outward.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A canonical ML task — one head of the pinned on-device vision engine release ([AI/ML — The
/// Engine]; ADR-0047).
///
/// The engine is one model lineage with several heads, released together and pinned by hash in
/// each Capsule build; a task names a head, never a model. There is no object-detection head:
/// zero-shot tags are scored against the [semantic embedding](TaskKind::SemanticSearch).
///
/// Closed enum per protocol version: an unknown value is a **structural error**, never a
/// "future value to ignore". A post-v1 head commits to a full inventory row (and a new variant
/// here) when it ships.
///
/// [AI/ML — The Engine]: https://docs/design/ai/#the-engine
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskKind {
    /// The semantic image embedding: natural-language and similarity search, and the space
    /// zero-shot tags are scored in.
    SemanticSearch,
    /// The face-detection head: face bounding boxes and landmarks.
    FaceDetection,
    /// The face-embedding head: per-face vectors for matching and clustering.
    FaceRecognition,
}

impl TaskKind {
    /// Every committed task, in inventory order.
    pub const ALL: [TaskKind; 3] = [
        TaskKind::SemanticSearch,
        TaskKind::FaceDetection,
        TaskKind::FaceRecognition,
    ];

    /// The task's kebab-case wire name — the string its serde form carries, and the segment it
    /// contributes to an embedding derivative format (`embedding/{model_id}/{task}`) and to the
    /// vector index's companion rows.
    pub const fn wire_name(self) -> &'static str {
        match self {
            TaskKind::SemanticSearch => "semantic-search",
            TaskKind::FaceDetection => "face-detection",
            TaskKind::FaceRecognition => "face-recognition",
        }
    }

    /// The task whose [`wire_name`](Self::wire_name) is `s`, if any.
    pub fn from_wire_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.wire_name() == s)
    }
}

/// A model lineage identifier (stable across versions; e.g. `ocelia-dev`). One lineage serves
/// several tasks — one [`ModelRow`](crate::ml::ModelRow) per head — so `(model_id, task)`, not the
/// id alone, names a vector space. Serializes transparently as its string so it interoperates
/// with the `model_id` fields on [`AiTag`](crate::sidecar::AiTag) and
/// [`DerivativeCore`](crate::crypto::provenance::DerivativeCore).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelId(pub String);

/// A lineage version. Bumped for every head at once when a new engine release is pinned; old
/// embeddings at a prior version are flagged stale. Serializes transparently as its string (see [`ModelId`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelVersion(pub String);

macro_rules! str_newtype {
    ($t:ty) => {
        impl $t {
            /// The underlying string.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl From<&str> for $t {
            fn from(s: &str) -> Self {
                Self(s.to_string())
            }
        }
        impl From<String> for $t {
            fn from(s: String) -> Self {
                Self(s)
            }
        }
        impl fmt::Display for $t {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}
str_newtype!(ModelId);
str_newtype!(ModelVersion);

/// The dimensionality of an embedding vector for an embedding-producing task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EmbeddingDim(pub u32);

impl EmbeddingDim {
    /// The dimension as a `usize` (for buffer sizing).
    pub fn get(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for EmbeddingDim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The distance metric a vector index ranks an embedding task by.
///
/// Embeddings are L2-normalized, so **cosine distance ranks identically to the inner product**
/// — this is the design's inner-product ranking intent, expressed with the metric the SQLite
/// `vec0` engine implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DistanceMetric {
    /// Cosine distance over normalized vectors (== inner-product ranking).
    Cosine,
    /// Squared Euclidean (L2) distance.
    L2,
}

/// Refusals from the embedding-provenance invariant — produced by the
/// [gate](crate::ml::EmbeddingProvenance) the vector index calls on every insert, and
/// carried outward by [`VectorIndexError`](crate::ml::VectorIndexError).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RegistryError {
    /// The `model_id` is not a known inventory model for the task (an unknown model). A stale but
    /// *known* version is **not** this error — it is admitted as a stale row.
    #[error("model `{model_id}` is not known for task {task:?}")]
    NonCanonical {
        /// The task.
        task: TaskKind,
        /// The offending model id.
        model_id: ModelId,
    },
    /// The task does not produce stored embeddings (e.g. a detection task).
    #[error("task {task:?} does not produce stored embeddings")]
    NotAnEmbeddingTask {
        /// The task.
        task: TaskKind,
    },
}

#[cfg(test)]
mod tests;
