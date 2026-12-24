---
title: AI/ML Integrations
description: On-device AI through the Ocelia engine, its separation from user data, the provenance of its outputs, and one canonical embedding per asset
audit: none
governs:
  - capsule-core/src/ml
  - capsule-core/src/domain/model_identity.rs
  - capsule-library/src/db/vector.rs
---

Search by meaning, people and text in photos need a model to look at every photo. The server cannot, and sending photos elsewhere would end the encryption. So all inference runs on the user's devices, and only after the user opts in. What the models say then syncs, beside things the user wrote, between devices that may run different models.

The models are not Capsule's. They come from Ocelia, a separate open-source engine: one backbone with a head per task, released with a manifest that names its files, licences and known answers (:adr[0047]). This page is what Capsule does around it: which release runs, where its outputs live, and how they stay comparable.

## Threat

A model is often wrong, and its output must never overwrite what a person wrote or decide anything for them. Vectors of two models, or of two machines that round differently, cannot be compared, and mixing them corrupts results without an error. A weight file is code-like input from the internet, so a build accepts only the bytes it pinned.

**Limits.** Byte-identical vectors across processors are a hypothesis that no released runtime has tested here; a device that fails the check falls back to its own partition (:rule[E6]). The server learns that an asset has one more sealed blob per head, of a size the release fixes. No model ships: what is built runs against a fixture that hashes its input, and no app or command calls it.

## Scope

:::rules[Where AI runs]{complete}

S1. The server has no ML role. It runs no inference, hosts no weights and ships no model. It stores AI outputs only as sealed metadata and sealed derivatives, checked like any upload. Scanning content on the server is ruled out ([](/design/moderation/)).

S2 (planned #1276). Nothing runs before the user opts in. Each feature is offered separately, with its disk cost shown before anything is fetched.

:::

## AI Output Containment

:::rules[Containment]{complete}

O1. AI outputs live in a namespace of their own, by structure and not by policy ([](/design/metadata/#tag-provenance-and-namespacing)). An AI output never overwrites a user field; a user's correction writes a user field, and a re-run leaves it alone. :rule[C3] is the one exception.

O2. Every AI output carries `(model_id, model_version)` and the head that produced it. Outputs of a superseded generation are stale and excluded from queries until regenerated.

O3. Promoting an AI tag to a user tag is an explicit, signed lifecycle operation, never automatic ([](/design/authorization/#the-closed-action-set)). It makes a new user entry and leaves the AI entry separate.

O4 (planned #1287, #1289). AI grouping is a pure function of the input assets and the release: sorted asset ids, fixed seeds, byte-identical output on every run ([](/design/metadata/#grouping-convergence-requirement)).

:::

## The Engine

Capsule links the crates of [Ocelia](https://github.com/visualcommons/ocelia) and calls them through the `ModelRunner` seam. It relies on four things:

- one forward pass per photo returns every enabled head's output;
- a deterministic CPU mode whose known answers match byte for byte on a conforming device;
- the release manifest, which names each file's hash, the heads with their dimensions and metrics, the licences, and the known answers;
- pure functions for ranking, fusion and constrained face clustering, so that every device computes the same result from the same synced inputs.

Model choice, training, evaluation and the runtime are Ocelia's. A release is a lineage `model_id` and a `model_version`. Each head of it is a task, and its outputs are identified by the pair and the task.

::source{file="capsule-core/src/ml/registry.rs" symbol="Registry"}

### Model Batching

When background AI work runs is Capsule's, because only the host knows the device's power, heat and other work.

:::rules[Batching]{complete}

B1. Background AI work runs in micro-batches of 8, 4 or 1, chosen by the device's memory budget, and pauses at a thermal threshold.

:::

::source{file="capsule-core/src/ml/orchestrator.rs" symbol="BatchMode"}

### Pinned Releases

:::rules[Pinned releases]{planned="#1276" complete}

L1. A Capsule build pins each Ocelia release it enables by the SHA-256 of its manifest. The pinned manifests are the only source of the `(model_id, model_version)` pairs a client knows. A new release, or a withdrawn one, is a client release.

L2. A synced AI output whose pair the build does not pin is refused, and the asset's other data is kept.

L3 (planned #1453). A release is pinned only when its manifest's weight licence, training datasets and teacher models pass [](/design/licensing/#model-weights-and-datasets).

:::

### Fetching and Readiness

:::rules[Fetching and readiness]{planned="#1276" complete}

D1. Weights are fetched on demand for each enabled feature, never bundled in an app, a server image or an installer.

D2. The bytes must match the manifest's hashes whatever served them. Mirrors are tried in the manifest's order. A user or operator may override a URL, never a hash.

D3. A fetched release first runs its known-answer input on this device. An exact match makes it ready on the shared index; a deterministic head within tolerance makes it ready on this platform's partition (:rule[E6]); anything else leaves the previous release serving. The outcome is logged with its provider, release and deviation.

:::

### Generation Cutover

A new release must not break the index a user already has.

:::rules[Cutover]{complete}

G1. Regenerating a library that has an index starts only on the user's explicit decision ([](/design/core/media/derivative-versions/#policy)). A raised version starts nothing.

G2. Regeneration goes asset by asset over originals and writes new rows beside the old ones.

G3. The previous generation answers queries until the new one covers every asset it covers. A query is encoded by the generation that answers, and any other runner is refused. Cutover is atomic per task and platform partition. Old rows go only in it, never by truncating first. A run that ended just before it leaves a decision about no asset, which only cuts over. "Superseded" in :rule[O2] means superseded by a completed cutover, and smart albums follow the current generation.

G4 (planned #1276). A decision is asked for only after the new release passes readiness, the previous release stays installed until the cutover, and assets imported meanwhile are processed by both. Today they are embedded by the new one alone, so a search finds them after the cutover.

:::

A release changes every head at once, since they share a backbone. So a new release regenerates every enabled task, each cut over on its own.

## Embedding Provenance

Vectors are comparable only if the same release and head produced them in the same way.

:::rules[Embeddings]{complete}

E1. Every stored embedding carries its `(model_id, model_version)` and its task, and embeddings of two pairs or two tasks are never compared. A single ranking or grouping never mixes generations.

E2. The index refuses an insert whose model is unknown to it. A known, superseded version is admitted as stale, which is what a regeneration would embed, and is excluded from queries unless its generation still answers (:rule[G3]).

E3 (planned #1276). The refusal covers the whole pair, against the pinned manifests. Today any version of a known model is admitted.

E4. A runner that does not produce the task's current pair is refused before the index is touched.

E5 (planned #1286). A device publishes a vector only after matching the release's known answer exactly. A head Capsule enables by default is sized for the weakest supported device.

E6. A device that does not match exactly keeps its vectors under a platform discriminator, and they are never merged into the shared index. The worst case is duplicated work, never wrong results.

:::

::source{file="capsule-core/src/ml/index.rs" symbol="EmbeddingInsert"}

### Synced Embeddings

An embedding is computed once per asset and shared, so devices compare the same stored vector. Only the text query is encoded on every device.

:::rules[Synced embeddings]{planned="#1286" complete}

Y1. An image embedding is an `embedding`-role derivative, sealed, chained and charged to quota like any other ([](/design/cryptography/provenance/#derivative-provenance)). It is the asset's canonical vector for that pair and task.

Y2. The indexing queue fetches the asset's embedding for the current release first. It runs inference only when there is none, or when the one there names a model the device does not know.

Y3. A device that computes a vector, satisfies :rule[E5] and holds the write tier publishes it as the first link. One that finds a link for the same pair and task discards its own and adopts that. It never publishes a competing link.

Y4. A new release is a `derivative-replace` naming the new pair.

Y5. Album members open it with the album key, so a reader never re-indexes an album it cannot write.

Y6 (planned #1287). Face boxes and face embeddings are published the same way once their role joins the closed set, which is a `protocol_version` change.

:::

### Database Indexing and View Generation

Embeddings live in the local catalog, through `sqlite-vec`, in one table per head and model, partitioned by platform and version.

:::rules[Index]{complete}

V1. The index is derived state. It is refilled by inference over originals.

V2 (planned #1286). It is refilled from the synced embeddings first.

V3. An embedding from another model, or from an older version of the current one, is stale, so pinning a release of a new lineage never mixes two vector spaces.

:::

## Semantic Indexing

### Semantic Search

:::rules[Semantic search]{complete}

Q1. The query is embedded and compared on the device, against vectors of the current generation and partition only. How the result merges with lexical search is [](/design/search/#semantic-search)'s.

Q2 (planned #1276). A device without the embedding head's weights runs lexical search only and says so. It never sends a query anywhere to be embedded.

Q3. Similarity is a ranking, never a stored fact: never in a sidecar, never a smart-album term.

Q4 (planned #1276). Structured terms narrow the candidates first, and a small set is ranked exactly rather than filtered after a global top-k. A hit only semantic search produced is marked as one.

:::

### Image Categorization & Tagging

Zero-shot tagging reuses the semantic embeddings. There is no separate scene or object classifier, and no expression model.

## Dense Tagging

Faces come from the face heads of the same release. [](/design/people/) owns clustering and corrections.

### Identity Refinement

:::rules[People and models]{planned="#1287" complete}

I1. A model never learns on the device. Confirming, rejecting, merging and splitting write the user's corrections, never weights, and clustering constants belong to a release, never to a person or user. A better metric is a new release.

I2. A correction is anchored by an asset and a box, not by a vector, so it outlives the model ([](/design/people/#corrections-outlive-models)). Pseudo-labels from confident matches are AI outputs, never user labels.

I3. The review queue orders unassigned faces by distance to the nearest named person's faces.

:::

### Sensitive Content

The sensitivity head flags content a user may not want on screen, above all what a guest just sent.

:::rules[Sensitivity]{planned="#1621" complete}

C1. Clients blur flagged content by default. The flag is advisory and never blocks, and the server never sees it.

C2. It runs at import, and on the provisioning user's client when a drop arrives, before review ([](/design/web-upload/)). A flagged drop raises `drop_sensitive` ([](/design/notifications/#alert-classes)).

C3. On an adopted asset the flag is the AI field `sensitivity_ai`. Dismissing it writes `flagged: false` with the same model pair. Re-runs of that release leave the dismissal alone, and a later generation evaluates the asset again.

:::

## Text Recognition

Recognising text is the first AI feature after v1.

:::rules[Recognised text]{planned="#1288" complete}

X1. The platform recogniser comes first, each pinned as a lineage. An offline recogniser gives the CLI and desktop the feature. Its output is read by a person and never compared, so it may run on any accelerator.

X2. Recognised text is never a caption or a label. It carries its pair and travels as a model-tagged derivative.

X3. It is indexed for free-text search ([](/design/search/#indexed-axes)). The smart-album `text` term reads only the published derivative.

:::

## Quality Assessment

:::rules[Best shot]{planned="#1289" complete}

A1. Evaluation of a group runs strictly after grouping, keyed by the group, the hash of its sorted member ids and the model pair, so a membership change invalidates it. Ties break by asset id.

A2. Its only durable outcome is the `role = primary` pointer ([](/design/organization/#asset-stacking)).

:::

## Validation

- Containment: `capsule-library/tests/ml_orchestrator.rs::auto_tag_lands_matching_labels_in_the_ai_namespace_only`, `capsule-library/tests/model_regen_e2e.rs::e2e_case_10_stale_ai_tags_are_excluded_until_regenerated`, `capsule-library/src/lifecycle/metadata/tests.rs::promote_ai_tag_applies_the_label_rule`.
- Provenance: `capsule-library/src/db/vector/tests.rs::insert_refuses_unknown_model`, `capsule-library/src/db/vector/tests.rs::superseded_but_known_version_is_admitted_as_stale`, `capsule-library/src/db/vector/tests.rs::platform_partitions_are_not_merged`, `capsule-library/tests/ml_orchestrator.rs::embed_and_store_refuses_a_non_canonical_runner`.
- Cutover: `capsule-library/tests/ml_regen.rs::a_run_that_died_before_its_cutover_can_still_be_finished`, `capsule-library/src/db/vector/tests.rs::a_new_version_answers_only_once_it_covers_what_the_old_one_did`, `capsule-library/src/db/vector/tests.rs::a_new_lineage_takes_over_from_a_table_of_another_dimension`, `capsule-library/tests/model_regen_e2e.rs::e2e_case_10_regeneration_is_resumable_and_the_old_index_answers_meanwhile`.
- Known answer and batching: `capsule-core/src/ml/orchestrator/tests.rs::a_non_bit_exact_device_falls_back_to_its_own_partition`, `capsule-core/src/ml/orchestrator/tests.rs::thermal_pause_triggers_at_threshold`.
- Not tested: a real Ocelia release on any platform, pinning, readiness, synced embeddings, sensitivity and recognised text. All are unbuilt.

### Implementation Status

Built, against the fixture runner and the fixture lineage `ocelia-dev`: the registry gate, the orchestrator, the vector index, tagging, search, and the regeneration loop with its decision and cutover. Nothing else on this page is.

## Gaps

Pinning, fetching and calling Ocelia [#1276](https://github.com/Capsulsaurus/Capsule/issues/1276), synced embeddings [#1286](https://github.com/Capsulsaurus/Capsule/issues/1286), people [#1287](https://github.com/Capsulsaurus/Capsule/issues/1287), recognised text [#1288](https://github.com/Capsulsaurus/Capsule/issues/1288), near-duplicates [#1289](https://github.com/Capsulsaurus/Capsule/issues/1289), licence gate [#1453](https://github.com/Capsulsaurus/Capsule/issues/1453), sensitivity [#1621](https://github.com/Capsulsaurus/Capsule/issues/1621).
