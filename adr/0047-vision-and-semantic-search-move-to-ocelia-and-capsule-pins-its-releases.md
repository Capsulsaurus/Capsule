# ADR-0047 — Vision and semantic search move to Ocelia, a vertically integrated engine, and Capsule pins its releases

- **Status:** accepted
- **Date:** 2026-12-13
- **Supersedes:** [ADR-0016](0016-ml-weights-are-released-through-an-append-only-registry-not-client-builds.md)
- **Superseded by:** —
- **Contract:** [AI/ML Integrations](../capsule-docs/src/content/docs/design/ai.md), [People](../capsule-docs/src/content/docs/design/people.md), [Search — Semantic Search](../capsule-docs/src/content/docs/design/search.md#semantic-search), [Licensing — Model Weights and Datasets](../capsule-docs/src/content/docs/design/licensing.md#model-weights-and-datasets)
- **Issues:** #1276, #1286, #1287, #1394, #1453, #1571, #1623

## Context

Capsule planned four narrow models in compiled-in slots: an image–text embedder, an object detector, a face
detector and a face embedder. The placeholder names in those slots (MobileCLIP-B, YOLOv10, SCRFD, AdaFace) were mostly
licences that [Licensing W4](../capsule-docs/src/content/docs/design/licensing.md#model-weights-and-datasets)
forbids, and the AI page already said there was no admissible face model and that faces would be trained in-project.
Four resident models strain the memory and thermal budget of a phone, and each needs its own decode, preprocessing and
cutover.

Around them Capsule had designed a model-training and measurement programme (the Search Quality page), a runtime and
tier policy, and a project-signed weight registry with two offline root keys and hardware tokens (ADR-0016). None of
it was built. All of it is ML engineering that any photo library needs and that has nothing to do with Capsule's
encryption or storage.

Capsule already moves such work out when the boundary is clean: media decoding to rawshift and gamut, offline place
names to placewise ([ADR-0046](0046-placewise-with-a-rust-core-is-the-offline-geocoder.md)).

## Decision

On-device vision and semantic search are **Ocelia** ([visualcommons/ocelia](https://github.com/visualcommons/ocelia)), a separate open-source engine. Capsule is
its first adopter, and the engine is built to be adopted by photo apps with other security and storage models.

**One model, several heads.** Ocelia is one shared backbone with heads for the image–text embedding (with a
multilingual text tower), face detection, face embedding, quality and sensitivity. A single forward pass per photo
yields every output, so a device decodes and runs once. Zero-shot tags come from the embedding; there is no object
detector.

**The cut.** The engine is stateless. The host brings frames, ids, storage and keys.

| Ocelia owns                                                                                     | Capsule keeps                                                                   |
| ----------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------- |
| Models, training, dataset admission, evaluation and the search-quality harness                  | Opt-in, the AI namespace and containment                                        |
| Runtime, preprocessing shared with training, deterministic mode, known answers, batching policy | The `(model_id, model_version)` provenance gate and the vector index            |
| Pure functions: ranking, fusion, constrained face clustering, near-duplicate grouping, best-of  | Sealed, synced embedding derivatives and generation cutover                     |
| The release manifest, its mirrors and its build provenance                                      | People corrections as signed operations, and sharing a person                   |
|                                                                                                 | Lexical search, its grammar and index, hidden-asset rules, smart-album predicates |
|                                                                                                 | Pinning, fetching and the licence gate                                          |

Too generic would be an ML framework or a vector database; too narrow would be Capsule's types in Ocelia's API. Asset
ids are opaque bytes, and frames are RGB8 buffers the host decoded.

**Capsule pins releases in the build.** Each client build pins the Ocelia releases it enables by the hash of their
manifests. There is no project-signed registry. A new model or a withdrawal is a client release. Pipelines already
needed one, and the model and the system are tested together, so system releases will be more frequent than model
releases. No other subsystem needs a project-signed log: placewise packs are pinned by hash, server attestation keys
belong to each server, and the push relay holds no keys.

**Licence.** Ocelia's code and released weights are Apache-2.0, with a NOTICE that travels with any redistribution and a
trademark policy for the name. Contributions carry a DCO sign-off. A teacher model may be distilled when its weight
licence passes Licensing W3 and W4. Its own training data is recorded in the release manifest but not gated. The
student's training data must be admissible itself.

**Repository.** Ocelia's repository uses the SHA-256 object format. Capsule consumes it only as published crates,
never as a submodule or a git dependency, because a submodule cannot cross object formats.

## Consequences

- The AI page keeps the host contract. Runtime, batching, pipelines, tiers and model choice leave it. The Weight
  Registry page is deleted, and the Search Quality page moves to Ocelia.
- `capsule-core::ml` keeps its seams (`ModelRunner`, `Embedder`, the registry gate). Its inventory becomes one fixture
  lineage, `ocelia-dev`, with a row per head. `TaskKind::ObjectDetection` goes. Embedding derivatives are formatted
  `embedding/{model_id}/{task}`, so the two embedding heads of one release never collide. The catalog's vector tables
  are derived and are rebuilt.
- People clustering is Ocelia's constrained clustering over the synced faces, with the user's corrections as
  must-link and cannot-link constraints. Corrections stay in Capsule.
- Licensing W4 now says how a distilled release is judged.
- Risks Capsule accepts by depending on Ocelia:
  - Licence-clean data, faces above all, may keep a head unavailable for a long time.
  - A backbone change re-indexes every head at once.
  - Bit-exact known answers across processors are unproven, so devices may fall back to their own partition.
- #1276 becomes the integration: pin, fetch, check and call. #1394, #1571 and #1623 move to Ocelia or close.
