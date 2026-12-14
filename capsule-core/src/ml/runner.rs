//! The inference seam — a [`ModelRunner`] trait the orchestrator consumes, plus a deterministic
//! [`FixtureRunner`] for tests (SSoT: [AI/ML Integrations]).
//!
//! Real per-platform runners (ONNX Runtime / CoreML / NNAPI) implement this trait behind the
//! **default-off, weight-fetching `inference` feature** (the real runner over the pinned engine
//! release is a feature-gated follow-up — it downloads weights at runtime, so it is never part of
//! the default gate). Until
//! then [`FixtureRunner`] stands in — exactly as
//! [`ReferenceAuthority`](crate::crypto::authority::ReferenceAuthority) stands in for live MLS
//! behind [`AlbumAuthority`](crate::crypto::authority::AlbumAuthority). The fixture maps an input's
//! bytes to a reproducible L2-normalized vector by expanding SHA-256, so identical content embeds
//! identically and semantic matches are testable without any model weights.
//!
//! The runner works over **decoded pixels** conceptually (a real runner decodes + resizes the
//! frame bytes and runs the model); the fixture hashes the bytes. Two embedding tasks produce
//! stored vectors ([`SemanticSearch`](TaskKind::SemanticSearch),
//! [`FaceRecognition`](TaskKind::FaceRecognition)); the detection head
//! ([`FaceDetection`](TaskKind::FaceDetection)) produces boxes/landmarks that feed downstream
//! stages.
//!
//! [AI/ML Integrations]: https://docs/design/ai/

use thiserror::Error;

use crate::crypto::hash;
use crate::ml::{ModelId, ModelVersion, Registry, TaskKind};

/// An embedding vector (L2-normalized by convention, so cosine ranks like the inner product).
pub type Embedding = Vec<f32>;

/// One image (or video keyframe) handed to a runner. The offline core passes the asset's bytes; a
/// real runner decodes + runs the model, the fixture hashes them.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// The image bytes.
    pub bytes: &'a [u8],
}

impl<'a> Frame<'a> {
    /// A frame over `bytes`.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }
}

/// A normalized bounding box (coordinates in `[0, 1]`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BBox {
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// A detection from a detection task (object box, face box + landmarks downstream).
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    /// Where.
    pub bbox: BBox,
    /// Optional class label.
    pub label: Option<String>,
    /// Confidence in `[0, 1]`.
    pub score: f32,
}

/// Errors a runner can return.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RunnerError {
    /// The runner cannot serve this task (e.g. an embedding call on a detection task).
    #[error("runner does not support task {0:?}")]
    Unsupported(TaskKind),
    /// Inference failed.
    #[error("inference failed: {0}")]
    Inference(String),
}

/// The inference seam every consumer routes through. Implemented by real per-platform runners
/// (behind the `inference` feature) and by [`FixtureRunner`] for tests.
pub trait ModelRunner {
    /// The platform partition tag for this runner's outputs (incomparable across platforms).
    fn platform(&self) -> &str;

    /// The `(model_id, model_version)` this runner produces for `task`, if it serves it. Must equal
    /// the registry's canonical row for the output to be accepted by the index.
    fn model(&self, task: TaskKind) -> Option<(ModelId, ModelVersion)>;

    /// Embed images for an embedding task (`SemanticSearch`, `FaceRecognition`). One vector per
    /// frame, in order.
    fn embed_image(
        &self,
        task: TaskKind,
        frames: &[Frame<'_>],
    ) -> Result<Vec<Embedding>, RunnerError>;

    /// Embed text into the semantic-search space — for natural-language queries and the zero-shot
    /// tagging that reuses the semantic embedder.
    fn embed_text(&self, texts: &[&str]) -> Result<Vec<Embedding>, RunnerError>;

    /// Detect faces for the detection head (`FaceDetection`). One list per frame, in order.
    fn detect(
        &self,
        task: TaskKind,
        frames: &[Frame<'_>],
    ) -> Result<Vec<Vec<Detection>>, RunnerError>;
}

/// Expand SHA-256 of `(model, bytes)` into a deterministic, L2-normalized `dim`-vector.
///
/// `model` is the `(model_id, model_version)` the caller declares, folded into the digest so the
/// fixture models the one property a real model swap has: **a version bump changes the output for
/// unchanged pixels**. Without the fold a "v2" fixture would reproduce v1's vectors byte-for-byte
/// and a regeneration could not be distinguished from copying the stale vector forward — which is
/// exactly what E2E case 10 (the index is in `capsule-e2e`) has to tell apart.
/// Within one version the fixture keeps its contract: identical bytes produce an identical vector,
/// distinct bytes produce near-orthogonal ones, and image bytes embed identically to the same text
/// (both fold the same semantic-search pair).
fn deterministic_embedding(model: &str, bytes: &[u8], dim: usize) -> Embedding {
    let mut out: Embedding = Vec::with_capacity(dim);
    let mut counter: u32 = 0;
    while out.len() < dim {
        let mut input = Vec::with_capacity(model.len() + bytes.len() + 5);
        input.extend_from_slice(model.as_bytes());
        // A byte that cannot occur in the UTF-8 `model` tag, so `(model, bytes)` is unambiguous.
        input.push(0xFF);
        input.extend_from_slice(bytes);
        input.extend_from_slice(&counter.to_le_bytes());
        let digest = hash::hash_bytes(&input);
        for pair in digest.0.as_chunks::<2>().0 {
            if out.len() == dim {
                break;
            }
            // Map two bytes to roughly [-1, 1).
            let v = i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
            out.push(v);
        }
        counter += 1;
    }
    l2_normalize(&mut out);
    out
}

fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// A deterministic, weightless runner for tests. Declares the canonical model versions from a
/// [`Registry`] (so its outputs satisfy the embedding-provenance invariant) and embeds by hashing
/// input bytes — content equality ⇒ vector equality, which makes semantic matches reproducible.
#[derive(Debug, Clone)]
pub struct FixtureRunner {
    platform: String,
    registry: Registry,
}

impl FixtureRunner {
    /// A fixture on `platform` declaring the canonical inventory's model versions.
    pub fn new(platform: &str) -> Self {
        Self {
            platform: platform.to_string(),
            registry: Registry::canonical(),
        }
    }

    /// A fixture whose declared model versions come from `registry` — for simulating a model swap
    /// (a runner that produces the *new* canonical version after a bump).
    pub fn with_registry(platform: &str, registry: Registry) -> Self {
        Self {
            platform: platform.to_string(),
            registry,
        }
    }

    fn dim(&self, task: TaskKind) -> Result<usize, RunnerError> {
        self.registry
            .dim_for(task)
            .map(crate::ml::EmbeddingDim::get)
            .ok_or(RunnerError::Unsupported(task))
    }

    /// The digest-domain tag for `task`'s canonical head — what makes the fixture's output
    /// version-sensitive (see [`deterministic_embedding`]). The task is part of the tag because
    /// two heads of one lineage embed into two distinct spaces.
    fn model_tag(&self, task: TaskKind) -> Result<String, RunnerError> {
        let row = self
            .registry
            .canonical_for(task)
            .ok_or(RunnerError::Unsupported(task))?;
        Ok(format!(
            "{}/{}@{}",
            row.model_id,
            task.wire_name(),
            row.canonical_version
        ))
    }
}

impl ModelRunner for FixtureRunner {
    fn platform(&self) -> &str {
        &self.platform
    }

    fn model(&self, task: TaskKind) -> Option<(ModelId, ModelVersion)> {
        self.registry
            .canonical_for(task)
            .map(|r| (r.model_id.clone(), r.canonical_version.clone()))
    }

    fn embed_image(
        &self,
        task: TaskKind,
        frames: &[Frame<'_>],
    ) -> Result<Vec<Embedding>, RunnerError> {
        let dim = self.dim(task)?;
        let model = self.model_tag(task)?;
        Ok(frames
            .iter()
            .map(|f| deterministic_embedding(&model, f.bytes, dim))
            .collect())
    }

    fn embed_text(&self, texts: &[&str]) -> Result<Vec<Embedding>, RunnerError> {
        // Text shares the semantic-search space — same model tag, so identical content still
        // embeds identically across the image and text sides.
        let dim = self.dim(TaskKind::SemanticSearch)?;
        let model = self.model_tag(TaskKind::SemanticSearch)?;
        Ok(texts
            .iter()
            .map(|t| deterministic_embedding(&model, t.as_bytes(), dim))
            .collect())
    }

    fn detect(
        &self,
        task: TaskKind,
        frames: &[Frame<'_>],
    ) -> Result<Vec<Vec<Detection>>, RunnerError> {
        match task {
            TaskKind::FaceDetection => {
                // The fixture has no real detector; it reports no detections deterministically.
                Ok(frames.iter().map(|_| Vec::new()).collect())
            }
            other => Err(RunnerError::Unsupported(other)),
        }
    }
}

#[cfg(test)]
mod tests;
