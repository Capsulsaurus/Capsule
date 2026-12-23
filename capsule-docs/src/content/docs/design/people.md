---
title: People
description: The planned face clustering on the device, and the signed corrections that make every device show the same people
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:33094ba260b4e90158aabe5a4b80e89c1365be6fec6098af3f1696ce076fc827
  basis: sha256:de92ee442a6edc556e556e6fe34ac39cf6e243bb49d3f45a5ea473277a506cb7
governs:
  - capsule-core/src/sidecar/planned.rs
---

**Nothing on this page is built** ([#1287](https://github.com/Capsulsaurus/Capsule/issues/1287)). No code clusters faces, and a person is named today only by labelling a region ([](/design/organization/#labels)). Grouping photos by who is in them needs face embeddings, which are biometric data, so it happens on the user's devices and the server sees neither the embeddings nor the names ([](/design/ai/#synced-embeddings)).

## Risk

A clustering model is wrong often, and is replaced from time to time. Work the user did, a name, a merge, "not this person", must survive both, and every device must show the same people.

People are therefore a function of two inputs: faces, and the user's corrections, the only stored people state. **Identical results rest on the synced embedding.** Two platforms that run one model do not produce bit-identical vectors, so each asset has one published embedding, sealed and synced, and every device clusters that one and never its own (:rule[design/ai#Y3]). A device that has not yet received some embeddings can show other clusters until it does.

## Model

:::rules[Faces and people]{complete planned="#1287"}

M1. A face is one detection on one asset, its model, version and box with its embedding. It is AI output and lives only in AI-namespaced derivatives.

M2. A person is a UUIDv7 that the user has named, merged or otherwise touched. An untouched cluster is a computed view with no stored identity.

M3. People are a pure function of the synced faces and the corrections, in `asset_id` order with fixed seeds. The same synced inputs give the same people on every device. A vector computed locally and not published is never an input.

:::

## Clustering

:::rules[Clustering]{complete planned="#1287"}

C1. A new import never re-clusters the library. A detection that overlaps a face on the same asset at IoU above 0.5 is that face.

C2. Faces are grouped by Ocelia's constrained clustering over the synced faces, with every `Is` and `IsNot` as a must-link or cannot-link constraint. It is deterministic for the same inputs in `asset_id` order, so every device computes the same groups. A low-quality face is never a cluster's seed.

C3. Corrections apply after clustering and always win.

C4. The clustering constants come with the release's manifest and are never user settings (:rule[design/ai#I1]).

:::

## Corrections

Corrections are the people section of the library-settings document ([](/design/metadata/settings/)), which waits on [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454). The section is two maps of registers:

```text
persons:     person_id → { name (≤ 256 bytes), merged_into, hidden, cover, birth_date }
assignments: FaceAnchor → Is(person_id) | IsNot(person_id) | NotAFace
FaceAnchor = asset_id and box, in [0, 1] of the display orientation
```

:::rules[Corrections]{complete planned="#1287, #1454"}

R1. A correction is a signed operation. Each entry is a register over an optional value, so a stamped `None` is a tombstone and a replay changes nothing. It is user data and never AI output.

R2. Naming creates a person for a cluster and writes one `Is` per core face.

R3. Merging sets `merged_into` on the source and deletes nothing, so clearing it undoes the merge. Chains are followed to their end. A cycle resolves to the smallest `person_id` in it and is shown to the user.

R4. A split, or "not this person", writes `IsNot` for the moved faces, and `Is` for their new person if one is named. Clustering never reassigns a face to a person it is not.

R5. `NotAFace` removes a detection from every cluster.

R6. Ignoring sets `hidden`. The faces stay assigned, so the person does not come back as a new cluster.

:::

### Corrections Outlive Models

:::rules[Model changes]{complete planned="#1287"}

O1. A correction is anchored by asset and box and not by a model's face id. After a model change, new detections that match an anchor at IoU above 0.5 inherit its assignment. Names, merges, hidden people and birth dates are never reset.

O2. An anchor that matches nothing is kept verbatim and shown as unmatched.

:::

## Sharing a Person With an Album

:::rules[Sharing]{complete planned="#1287"}

S1. A name is private to its owner, since no co-member can read the settings document. The owner may publish a person into an album they can write: the id, the name and at most 16 representative embeddings, sealed under the album key.

S2. A co-member's client matches its own clusters against the record and suggests the name. Nothing changes until that member accepts, as a correction in their own library.

S3. A shared record is a register any album writer may edit. A co-member who renamed the person locally keeps their own name.

S4. A stamped `None` withdraws the record. Names already accepted stay, as the co-members' own data.

:::

## Search and Smart Albums

:::rules[Using people]{complete planned="#1287"}

Q1. A named person is a search term (:rule[design/search#B1]) and may be named by a smart album, by a `person_id` that survives a model change. An unnamed cluster cannot be.

:::

## Validation

Nothing is tested. The tests to write: byte-identical people from any arrival order; batches equal to one pass, within the deferred rule; a re-detection that creates no face; `IsNot` never overridden, and merge then clear restoring both; a model change that keeps every correction and reports unmatched anchors; and a shared name that stays a suggestion until accepted, and loses to the member's own.

## Gaps

Clustering and corrections [#1287](https://github.com/Capsulsaurus/Capsule/issues/1287), one synced embedding per asset and model [#1286](https://github.com/Capsulsaurus/Capsule/issues/1286), library settings [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454).
