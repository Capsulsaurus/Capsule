---
title: Derivative Versions
description: The generator tuple in derivative manifests and the user-started runs that regenerate outdated derived data
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:a36fbc3b2042b0181ac170928d28280ac07eb424dc15fe8235bfc259ec9ae929
governs:
  - capsule-core/src/media/derivative.rs
  - capsule-core/src/crypto/provenance/manifest.rs
  - capsule-library/src/lifecycle/derivatives.rs
  - capsule-core/src/ml/regen.rs
---

Encoders improve, and a library then holds thumbnails of several generations. A client that cannot tell them apart either never improves one or regenerates everything, spending the user's battery, quota and upload without asking. This page gives a derivative a recorded generator, and gives the user alone the decision to replace it. The generator is recorded, and the decision before embeddings are regenerated is built. No client replaces a derivative yet.

## Risk

An update that silently re-uploads a whole library. A re-encode of a re-encode that looks worse than what it replaced. Two app versions that each consider the other's work outdated and replace it forever. Two devices that fork a chain, so a later link can no longer be accepted.

## Generator Tuple

The tuple is `(family, version, params)`, a signed map in the derivative manifest. `family` is `still`, `video` or `embedding`. `version` counts changes to the code that affect output: decoder, resize, colour, encoder or its pinned build. `params` is the opaque number of a row of settings: long edge, quality, subsampling, effort. Both numbers are `u16` from 1. Every build now holds its preview to 3072 px ([](/design/thumbnails/)). Earlier CLI builds kept the source's resolution, which is a row of its own in each format. No build lists that row as one to replace, so the larger preview is never taken for an outdated one.

The server sees the tuple in plaintext. It reveals the age of the client build, as `generated_by_client` already does.

:::rules[Generator tuple]{complete}

T1. Every derivative written after the freeze ([](/design/foundations/version-registry/#the-freeze)) carries the tuple. A manifest without one reads as outdated. `generated_by_client` is audit-only and never compared.

T2. Tuples are compared only within one `(family, role, format)`. A known lower tuple is outdated. One this build does not list is unknown, which is never outdated: an older client paints a newer client's work and never replaces it.

T3. `version` and `params` are constants beside the code they describe. A golden test per role and format fails when the output changes and neither was raised.

T4. For `embedding`, `version` is the pipeline version, and `model_id` and `model_version` keep their meaning ([](/design/ai/#embedding-provenance)).

T5. The tuple is an additive key: an older reader keeps it under both signatures, as it does any unknown key. Inside, it holds those three keys and no other, so what is added later goes beside it.

T6. `cuts` is reserved beside the tuple, for the signed lengths at which a partly fetched preview may be shown ([](/design/protocol/transfer/image-latency/#progressive-preview)). Nothing writes it, and a reader keeps it unread.

:::

Only the still generator exists. The local `original` marker carries no tuple, because nothing generated it.

## What Can Be Re-Optimised

Thumbnails and previews with an outdated tuple and embeddings of a superseded model ([](/design/ai/#generation-cutover)) are replaced by `derivative-replace`. A format a newer build can now encode is added by `derivative-add`. A newer LQIP format, or a newer metadata extractor, is a `metadata-update`, and as-imported values are never overwritten ([](/design/metadata/#as-imported-and-user-values)). Both derivative actions are in the closed set and nothing emits one. What the library does not have at all is made without an action, as the next link of its role's chain (:rule[design/thumbnails#M4]). Originals are never re-optimised (:rule[design/thumbnails#M2]).

### Units and Atomicity

:::rules[Units]{planned="#1813" open="what an album index holds"}

A1. The unit is the smallest the computation allows: one image, one role and one format; one image's LQIP or embedding; all extracted fields of one image. Each lands whole or not at all.

A2. A run over many units is never one transaction. A stop or a crash keeps every finished unit and leaves the rest as they were.

A3. Only a unit computed over many images may show a partial state. Its state, count and target version are visible, the old one answers until the new one is complete, and a crash resumes it or leaves it `in-progress`. No such unit exists today.

:::

## Policy

:::rules[Who decides]{complete}

P1. Nothing is re-optimised without the user's explicit decision. There is no standing opt-in: an update, a newer generator, a model release or a sync starts no run. The embedding loop does nothing without a decision made from a plan the user saw, and no client replaces any other derivative at all.

P2 (planned #1813). A decision starts one run and names its outputs, its scope (image, selection, album or library) and its target version. Before it, the user sees how many units change, the bytes to upload and the quota needed.

P3. A decision covers exactly the units, version and device it was made for. A later version or a wider scope needs a new one. It is not stored: a run may pause and resume within it, and after a restart the user is asked again.

P4 (planned #1813). A client may say that newer versions exist. It never starts, preselects or repeats a request the user declined for the same version.

P5 (planned #1813). Repair is not re-optimisation. Data that is missing, corrupt or fails verification is restored without asking: fetched first, and generated only where no valid copy can be fetched. Repair never replaces a valid derivative.

P6. The policy covers derived data that is stored, signed or uploaded. A purely local cache, such as the search index, is rebuilt without asking. A new asset is always generated with the current version.

P7 (planned #1813). The CLI counts current, outdated, unknown and missing derivatives per role, and starts a run only with the facts of :rule[P2] shown and confirmed. With `--json` and no explicit yes it refuses.

:::

:::rules[Eligibility]{planned="#1813" complete}

E1. A unit failing any rule of this block is skipped and reported by its reason.

E2. The account owns the album, so the quota charge is the owner's, and the device holds its write tier at the current epoch and the AMK.

E3. The original's plaintext is local and matches the signed sidecar hash. Nothing is downloaded for this.

E4. The asset is not in the trash, held or awaiting custody, and the build has the target encoder.

E5. The account is below its soft quota limit, and the device is charging on an unmetered link unless the decision waived that ([](/design/sync/#auto-syncing)).

:::

## Replacement

The device the user decided on does the work. It generates, checks that the candidate is no worse, then publishes it as a link of the role's chain. Another device swaps the tier when it has the new blob. One that was offline keeps painting its cache and resolves the new link at its next sync. A share link serves the addresses its record names, and the collector keeps them while it lives.

:::rules[Non-regression]{planned="#1813" open="the perceptual metric and its tolerance, #1395"}

N1. Before signing, the candidate decodes in the sandboxed path to exactly the tier's dimensions and orientation, carries no EXIF, XMP or ICC beyond the tier's contract, and opens after sealing.

N2. It is at most 1.25 times the current derivative's size, and scores no lower against the source by the tier's metric, within its tolerance. A current derivative that itself does not decode waives this rule.

N3. A failure keeps the current derivative and records the asset, role, format and tuple as declined, so it is not retried until the tuple changes.

:::

:::rules[Publishing]{planned="#1813" complete}

R1. No client re-optimises, and no old blob is released, until the server, which verifies a manifest's signer (:rule[design/cryptography/provenance#D7]), also compares the role's chain head atomically before it accepts a link.

R2. The order is: seal, upload the blob, upload the manifest, finalize. The old derivative serves until then, and a failed upload changes nothing. The local file is replaced atomically after the server's receipt.

R3. The effective derivative of a role and format is the last accepted link naming that format, because a role's chain holds every format.

R4. If two devices race, the chain decides: both name one predecessor and the second is refused. The loser discards its output, adopts the winner and does not retry.

R5. The old manifest stays in the chain. The old blob is released once the replacement is finalized, and swept after the grace window ([](/design/filesystem/server/#deletion-and-garbage-collection)). Both count in quota until then.

R6. The key has a fresh prefix ([](/design/cryptography/encryption/#re-keying-on-rewrite)). Uploads run in the `backup` class, the lowest ([](/design/transfer/scheduler/)).

R7. A federated peer receives the replacement as a new manifest, inside its pull budget ([](/design/quota/#federated-blobs)).

:::

## Validation

The regeneration that exists is the local embedding loop: `capsule-library/tests/ml_regen.rs::a_run_does_only_what_was_decided`, `capsule-library/tests/ml_regen.rs::regeneration_is_resumable_by_rederiving_the_worklist` and `capsule-library/tests/model_regen_e2e.rs::e2e_case_10_model_regen_after_version_bump`.

The tuple: `capsule-core/src/media/tests.rs::each_derivative_is_its_golden`, `a_generator_is_outdated_only_when_this_build_lists_it`, `a_preview_at_full_resolution_is_never_outdated_by_a_capped_one`, `capsule-core/src/crypto/provenance/manifest/tests.rs::a_derivative_signs_its_generator_and_reads_without_one`.

Not tested, because unbuilt: a stop or kill at each step; each eligibility and non-regression rule alone; two devices racing; the quota after the sweep.

## Gaps

Metric [#1395](https://github.com/Capsulsaurus/Capsule/issues/1395), runs, repair and album index [#1813](https://github.com/Capsulsaurus/Capsule/issues/1813). Whether a writer in a shared album may re-optimise with the owner's consent is open ([#1567](https://github.com/Capsulsaurus/Capsule/issues/1567)). Until it is settled :rule[E2] refuses.
