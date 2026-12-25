---
title: Signed Manifests and Provenance
description: The signed record behind every asset, the chain that makes its history tamper-evident, and what a new reader cannot detect
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:7d3c81cce7e27a153a508bdea7a86f7c98eea4d180b7bf9d36e776ae061ecf17
  basis: sha256:24eb7b752529edd49d46417e27364e1316ff5d6660493a6392867ce7f2e220c6
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/provenance/**
  - capsule-core/src/client_build.rs
  - capsule-library/src/lifecycle/provenance.rs
---

When a photo goes missing, or changes, someone must be able to say afterwards which device did it and whether it was allowed to. A backup from a faulty client and an attack look alike in a database row. They do not look alike in a chain of signed records.

## Threat

An attacker may hold a device's keys and sign valid records. A server may drop, reorder or re-serve old records, or re-encode one. A buggy client may overwrite good data. The limits:

- **A new reader cannot see that the end is missing.** A chain shows that nothing was removed _before_ its head. A device that has never seen the asset has no head to compare, so a server can serve it a shorter history that verifies. The server's receipts and a device that has seen more are the only remedies.
- **Authorship is a device, not a photographer.** A signature says which device sealed the file, and not who took the photo or when.
- **The manifest is readable by the server.** It holds no secret, and shows the owner, album, device, size, action and times.

## Asset Manifest

The manifest is one signed record per change. It names the whole blob by its address and signs a root over the hashes of its ciphertext chunks ([](/design/cryptography/encryption/#chunk-root)). STREAM detects damage inside a file, but a tag proves only that a holder of the key sealed a chunk, and every album member holds the key. The signed root lets a reader trust each chunk as it arrives.

::source{file="capsule-core/src/crypto/provenance/manifest.rs" symbol="ManifestCore"}

`device_sig` is by the sealing device's DSK, which the user's directory vouches for, and says who made it. `write_sig` is by the epoch's write-tier key and says they were allowed to. Both cover the canonical bytes of the core above, and [](/design/cryptography/write-authorization/) verifies them. The manifest is never inside a ciphertext. It is an object of its own, uploaded under the `provenance` role and stored verbatim, so the server's index can be rebuilt without its database ([](/design/filesystem/server/#recovering-the-index-from-blobs-alone)).

:::rules[Manifest]{complete}

M1. A manifest carries a device signature and a write signature, over the same bytes. Both, and both halves of each, must verify.

M2. `ciphertext_hash` is the content address of the original blob. Other blobs are named by hash only.

M3. `metadata_blob_hash` is present on `create`, `replace` and `metadata-update` and on nothing else. It binds the stored metadata to the client's signed sidecar ([](/design/metadata/#local-and-server-metadata-equivalence)).

M4. `created_by_user` and `created_by_device` name the signer of **this** record. The asset's creator is the signer of its `create`.

M5. `prior_provenance_hash` is null on a `create` and on no other action. `retention_until` is set only on a `delete` ([](/design/organization/#retention-window)), and so is `departed`, which says that the photo was moved to another album and holds the link to its entry there (:rule[design/organization#A4], :rule[design/organization#A8]). Client and server both refuse a violation.

M6. `wrapped_file_key` is present exactly when `key_mode` is `wrapped`, which only a `create` introduces, of an adopted drop ([](/design/web-upload/#why-adopt-in-place)) or of a photo another album holds ([](/design/organization/#several-albums)). The second carries `sealed_epoch`, the epoch in the original's header; no other record has it. A continuation that names the same ciphertext repeats both fields unchanged. A `replace` is never `wrapped`, and a chain that breaks either is refused.

M9. An action that keeps the file is signed at the album's current epoch, like any other, and seals its metadata there. `key_epoch` then names the epoch the file key comes from, since the file is not sealed again. It is written only where the two differ, and never by a `create` or a `replace`. A chain in which the epoch of the file key changes while the file stays is refused.

M7. The signed bytes are the served bytes. No surface re-encodes a manifest from a projection: the projection has no signature, and a signature covers one encoding.

M8. The manifest mirrors the key commitment of the original, as `key_commitment`, and of the metadata blob, as `metadata_key_commitment`, the latter wherever `metadata_blob_hash` is. A holder can check its key before it fetches a byte, and the server can check a header without one.

:::

`action` is a closed set ([](/design/authorization/#the-closed-action-set)). `client_version` and `timestamp` are for audit.

A key that is present and null signs differently from one that is absent. The rule for each field is part of the format:

:::rules[Wire presence]{complete}

W1. `prior_provenance_hash` and `retention_until` encode as a present `null` when unset. So do a derivative's `model_id` and `model_version`, and its `prior_provenance_hash`.

W2. `key_mode`, `wrapped_file_key`, `key_epoch`, `sealed_epoch`, `departed`, `metadata_blob_hash`, `upgraded_from` and `checkpoint`, and a derivative's `amk_version`, `protocol_version` and `generator`, encode as an absent key when unset. An absent `key_mode` means `derived`, and writing that out breaks verification.

W3. A key the reader does not know is kept verbatim, re-emitted canonically beside the known ones, and covered by both signatures. A record that only adds a key verifies on an older reader, and stripping the key breaks it ([](/design/versioning/#system-invariants), 2).

:::

## Client Build Identification

A defect in one shipped build should be traceable to every asset it wrote.

```text
client_version = client_id "/" semver "+" commit [".dirty"]      e.g. capsule-ios/1.4.2+9f3a1c7d2b4e
```

:::rules[Client build]{complete}

B1. A producer writes its exact build in this form, with at least 12 hexadecimal digits of the commit of its own tree, and nothing else: no system and no model. A client that injects no id writes `capsule-core`.

B2. The value is audit-only. Verification accepts any string, and the server enforces only a size bound ([](/design/threat-model/schema-rules/)).

:::

## Provenance of Library Modifications

Every change to data or metadata appends a record. The log exists to separate what happened from what is claimed, and to defeat stale revival: an old and perfectly valid manifest served again as if it were new.

### Chained, Append-Only Structure

```mermaid title="One asset's chain"
flowchart LR
    C["create<br/>prior: null"]:::client -->|"SHA-256 of the record"| U["metadata-update"]:::client
    U -->|"SHA-256"| D["delete<br/>retention_until"]:::client
    D -->|"SHA-256"| T["trash-restore<br/>head"]:::accent
```

::source{file="capsule-core/src/crypto/provenance/record.rs" symbol="ProvenanceRecord"}

:::rules[Chain]{complete}

C1. A record's `version` leads its encoding and is decoded before anything else. A record of a version the reader does not implement, or around a newer manifest, is kept and quarantined, never applied and never dropped.

C2. The record's `prior_provenance_hash` equals the manifest's, so that the link is signed. A record whose two copies differ is refused.

C3. A chain starts with exactly one `create`, and each later record names the hash of the one before it.

C4. Clients keep the verified head. Every record of the chain is verified again on a restore.

C5. A checkpoint also follows every record it stands for ([](#checkpoints)). A reader that lacks some of them, or all, goes from the last record it holds to the checkpoint.

:::

### Checkpoints

An album edited every day grows a chain that each new device has to fetch and verify whole. A checkpoint ends that: it is an ordinary edit that also says which records before it nobody needs any more.

```text
checkpoint = { after, replaced }      a signed field of a `metadata-update`
after      = hash of the record before the run, which is kept
replaced   = hashes of the run, oldest first; the last is `prior_provenance_hash`
```

::source{file="capsule-core/src/crypto/provenance/checkpoint.rs" symbol="Checkpoint"}

It is a field and not an action, so the update that carries it seals the live metadata again, and the newest sidecar stays bound to a kept record. A client older than the field reads an ordinary edit.

:::rules[Checkpoints]{complete}

K1. `replaced` holds 1 to 4096 hashes, none twice and none equal to `after`, and ends at the record's own prior. The field on another action, a third key in it, or another shape is a structural error.

K2. A checkpoint stands only for a `metadata-update`, a `delete` or a `trash-restore`. The `create`, a `replace`, a derivative record, an earlier checkpoint and a record of a version the reader does not implement are kept for good, and `after` names one of these.

K3. Only the account whose device signed the `create` signs one. A write key of a shared album is not enough.

K4. None is made of an asset in the trash: the open `delete` is what its window and its purge are read from.

K5. The records a reader holds after `after` must be the start of `replaced`, in order. One that is missing from the list, or listed elsewhere, refuses the checkpoint, so it cannot hide an edit from a device that saw it. A reader that never saw the run learns from the signed list how many records there were and their hashes, and not what they said.

K6. A record's position counts the replaced records too, so an edit made after a checkpoint still ranks after every edit before it ([](/design/metadata/merge/#register-order)).

K7. The owner's client puts one on the first edit after more than 64 replaceable records since the last kept one. It goes on keeping the records it holds. Two devices that each make one at once are ordinary concurrent edits: the server takes the first, and the second device makes its edit again on it.

K8. The server releases records only on a checkpoint whose device signature it has checked, and only the ones it held and could read when it judged it (:rule[design/filesystem/server#U5]). A client that keeps no chain judges a checkpoint from the `create`, never from the head it verified before.

:::

### What an Attacker With All Current Keys Still Cannot Do

Suppose an attacker holds every **current** device, album and write key. Against a reader that has seen a later head:

:::rules[What the chain guarantees]{complete}

A1. The attacker can append.

A2. It cannot rewrite a past record, which needs a signature of the device that signed it. Whoever also holds the past keys of those devices can.

A3. It cannot remove a record a reader holds, because the successors carry its hash. With a device key of the owner it can make a checkpoint, and the server then releases edits, deletes and restores for good. The checkpoint still lists their hashes, so what is gone is their content and not that they were there.

:::

Against a first-time reader only the first half of :rule[A2] stands ([](#threat)).

Nor can it give one record a second hash. A record's hash covers its signatures, and anyone can turn an ECDSA signature by a P-256 device into another one over the same bytes. Only one of the two verifies (:rule[design/cryptography/primitives#G5]). With both accepted, a server could show different devices different heads for the same statement and make their next records conflict.

### Legacy Inherited-Device Records

Early development builds wrote continuations that named the head's device while the current device signed. They never verify. They are not repaired and not accepted: the chain stalls at them, with a signal that distinguishes the defect from a forgery.

:::rules[Legacy records]{complete}

L1. Such a record is quarantined in place. It is never signed again, there is no migration, and later records on it fail as `ForgedChain`.

L2. A bad device signature is reported as this defect only if the record is a continuation, the signature verifies under another device of the same directory, and every other check passes. No one without an account's device key can produce that. Reporting changes and acceptance does not. A write by a shared album's member cannot meet it, and stays a bad signature.

:::

### Physical Storage

:::rules[Storage]{complete}

S1. A client's copy, beside the asset and kept after a hard delete as a tombstone, is a cache. The server's sequence is served unchanged and rebuilds it.

S2. The server reads the prior hash, the action and the retention time, to enforce the chain's advance and the purge floor without a key ([](/design/threat-model/validation/#server-side-validation-invariants)).

S3. No interface overwrites or deletes a record. The action set has no such action, and a write that does not advance the chain is refused. A checkpoint is the one write that lets the server release records, and it advances the chain.

:::

## Derivative Provenance

A thumbnail is what people look at, so replacing one is as good as replacing the photo. Derivatives are signed, and no client can silently overwrite another's.

::source{file="capsule-core/src/crypto/provenance/manifest.rs" symbol="DerivativeCore"}

:::rules[Derivatives]{complete}

D1. A derivative manifest is signed like an asset manifest, with both signatures, and names the source asset and the role. A valid one for another asset is refused.

D2. `role` is `thumbnail`, `preview` or `embedding`, and `format` is a closed set. The format `original` means that the tier is the original itself. It is local, has no blob, and is never sent and never accepted from a peer ([](/design/thumbnails/#derivative-provenance)).

D3. Every real write carries `amk_version` and `protocol_version`. They are absent only in fixtures older than the fields.

D4. Each `(asset, role)` has a chain of its own, and a change is a `derivative-replace` on it.

D5. A receiver walks a role's chain from its start. A refused or forked link stops the walk: what came before is kept, and the rest is quarantined and shown and never applied.

D6. The manifest travels as a blob of its own, served verbatim. Only it has the prefix and epoch that open the derivative.

D7. The server admits a derivative manifest at finalize only for the session's asset and under the device signature of an unrevoked device in the uploader's directory, as it does an asset's. Its epoch and time are its own, because a derivative may be made long after its photo.

:::

## Failure Modes

| Failure                                     | Contained by                                                       | Outcome                                  |
| ------------------------------------------- | ------------------------------------------------------------------ | ---------------------------------------- |
| An old, valid manifest is served again      | The chain, at client and server                                    | Quarantine                               |
| A suite is downgraded                       | Both signatures                                                    | Quarantine                               |
| A derivative is poisoned                    | Its chain and signatures                                           | Refused. The existing derivative is kept |
| A blob's header disagrees with its manifest | [](/design/cryptography/encryption/#header-and-manifest-agreement) | Refused at upload                        |

## Validation

- Manifest structure: `capsule-core/src/crypto/provenance/manifest/tests.rs::structural_rules_prior_hash_and_retention`, `structural_rule_wrapped_file_key_present_iff_wrapped`, `a_replace_never_carries_a_wrapped_file_key`, `structural_rule_metadata_blob_hash_present_iff_action_binds`, `default_new_fields_are_wire_absent`.
- Chain: `provenance/record/tests.rs::rewriting_a_past_record_is_detected_by_the_walk`, `dropping_a_record_is_detected`, `only_the_create_introduces_a_wrapped_file_key`, `manifest_prior_must_mirror_record_prior`, `a_newer_version_is_unsupported_on_every_decode_path`. A synced chain that changes its file key (:rule[M6]): `capsule-library/src/lifecycle/sync_apply/tests.rs::a_remote_chain_that_changes_its_file_key_is_refused`. The epoch of the file key (:rule[M9]): `provenance/record/tests.rs::a_later_record_keeps_the_epoch_of_the_file_key`, `capsule-library/src/lifecycle/provenance/tests.rs::an_older_asset_is_still_changed_after_a_rotation`, `capsule-library/src/lifecycle/sharing/tests.rs::a_link_opens_a_file_whose_record_is_of_a_later_epoch`.
- Checkpoints: `capsule-core/src/crypto/provenance/checkpoint/tests.rs::a_checkpoint_follows_whatever_part_of_its_run_is_held`, `a_held_record_the_checkpoint_leaves_out_refuses_it`, `only_the_assets_owner_signs_one`, `a_kept_record_is_never_replaced`, `an_asset_in_the_trash_is_not_checkpointed`, `a_checkpoint_is_due_after_a_long_run`, `a_malformed_checkpoint_breaks_the_structure`. Between devices: `capsule-library/src/lifecycle/rebase/tests.rs::a_device_that_never_saw_the_replaced_records_adopts_the_checkpoint`, `a_device_behind_a_checkpoint_keeps_its_own_edit`, `two_checkpoints_at_once_leave_one`, `a_checkpoint_over_a_held_delete_leaves_the_asset_live`. A client without a chain: `capsule-cli/src/syncverify/tests.rs::a_checkpoint_after_the_verified_head_is_judged_from_the_create`. The server: `capsule-server/tests/ops.rs::a_checkpoint_releases_records_only_on_the_owners_signature`, `a_checkpoint_over_a_lost_record_is_taken_and_edits_go_on`, `capsule-server/src/sync/reannounce/tests.rs::a_checkpoint_is_judged_against_the_records_held`.
- Unknown keys: `capsule-core/tests/provenance_forward_compat.rs::a_record_from_a_future_writer_verifies_and_round_trips_byte_identically`.
- Derivatives: `capsule-sdk/src/fetch/tests.rs::a_poisoned_replace_is_quarantined_and_the_existing_derivative_preserved` and `a_fork_quarantines_both_branches_and_keeps_the_prefix`. The server's check (:rule[D7]): `capsule-server/tests/upload.rs::a_derivative_manifest_is_admitted_only_under_its_signers_key`, `a_derivative_manifest_of_a_device_revoked_since_creation_is_refused`, `a_derivative_manifest_is_never_adopted_across_assets`.
- Legacy: `verify_asset/tests.rs::a_forged_device_sig_is_not_diagnosed_as_legacy`.
- The server refuses another encoding: `capsule-server/src/upload/signer/tests.rs::a_re_encoding_that_decodes_to_the_same_manifest_is_refused`.

Not tested: a record a checkpoint leaves out, shown to a reader that never held it, which cannot be detected either; a truncated history shown to a first-time reader, which cannot be detected, and a second valid signature on a record.

## Gaps

A history of more than 4096 records since the last kept one gets no checkpoint, because no reader walks that far either.
