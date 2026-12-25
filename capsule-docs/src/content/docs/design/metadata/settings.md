---
title: Library Settings Document
description: The encrypted per-owner document that syncs smart albums, people and memories between the owner's devices
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:80c0897544f3c119d45505ef41792c5226f755e92932911da978eedb9059799c
governs:
  - capsule-core/src/sidecar/planned.rs
---

Some settings belong to the owner and to no asset: a smart album's definition, the name given to a face, which folder
imports where. They have to reach every device of the owner, survive the loss of all of them, and be read by nobody
else. This page specifies one encrypted document for all of it. Nothing of it is built, and it is deferred past v1
([#1454](https://github.com/Capsulsaurus/Capsule/issues/1454)).

## Threat

An album's other members are the adversary that shapes this. They hold the album's keys, so a smart album called "before
the divorce" must not be sealed under any of them. The server is the second: it holds the document and may withhold,
replay or reorder its operations. A lost or rotated master key is the third, because a document whose key is gone is
gone.

## Design

The document is a set of keyed maps of registers. It is never sent whole: each change is a signed, sealed operation, and
a device folds the operations it has into the document it shows. The shape is generated on
[](/design/metadata/#the-library-settings-document). What each section holds is owned by
[](/design/organization/#smart-album-definition-schema), [](/design/federation/),
[](/design/people/#corrections) and [](/design/memories/#synced-state).

```mermaid title="One change to a setting (designed)"
sequenceDiagram
  participant D as Device
  participant S as Server
  participant O as Other device of the owner
  D->>D: sign the operation, linked to the one before
  D->>D: seal it under a key derived from the settings key and a fresh nonce
  D->>S: header and ciphertext
  O->>S: pull
  S-->>O: header and ciphertext
  O->>O: open, verify, fold
```

## Rules

:::rules[Envelope and key]{complete planned="#1454"}

Y1. Every section is a keyed map of registers over an optional value, and a stamped `None` is a tombstone. The document
has no signature field: each operation is signed. A cover that is absent or `None` falls back to the newest constituent
asset.

Y2. It is readable by the owner's devices and by no album member, so it is keyed under a dedicated subkey of the account
master key and never under an album key.

Y3. `settings_doc_id` is an identifier and not a key: a random UUIDv7 held in the sealed identity. It is not derived from
the master key, so it survives rotation.

Y4. An operation uses the metadata-blob wire format ([](/design/cryptography/encryption/#metadata-blob-wire-format)) with
`key_epoch = 0` and this content key. Both derivations are proposed:

```text
settings_key = HKDF-SHA512(ikm = master key, salt = settings_doc_id, info = "library-settings-key/v1", length = 32)
content key  = HKDF-SHA512(ikm = settings_key, salt = settings_doc_id || nonce, info = "library-settings/v1", length = 32)
```

Y5. A fresh nonce per write re-rolls both the key and the nonce, and a reused nonce is refused.

:::

:::rules[Versions, merge and rotation]{complete planned="#1454"}

M1. The encoding is [](/design/metadata/#canonical-cbor-encoding). A device whose known maximum is below
`settings_schema` does not write. A smart album with a newer `predicate_schema` is kept verbatim and neither evaluated
nor stripped.

M2. Each change is a device-signed, sealed `(section, key, stamped value)` operation with the `prior_provenance_hash`
link. The `ts` inside it is audit-only, there are no cross-field invariants, and the server sees only the header and the
ciphertext. Operations of one document are ordered as [](/design/metadata/merge/#register-order) is decided.

M3. A master-key rotation re-seals every live operation under the new settings key, with a fresh nonce, before the old
master key is dropped. An operation sealed under the old key and delivered later is opened with it, re-sealed on
receipt, and the old key is kept until every device has acknowledged the new one.

M4. A sponsored account holds no settings document until sponsored accounts are built
([#1386](https://github.com/Capsulsaurus/Capsule/issues/1386)).

:::

## Failure handling

A rotation interrupted before the last re-seal keeps the old master key, so nothing becomes unreadable. A withheld
operation breaks the chain link, so the gap shows. A server that replays an old document to a device that has seen none
of it is not detected, as everywhere (:rule[design/threat-model#N7]).

## Validation

None: there is no code. When there is, merges must converge byte-identically in every permutation, and after a rotation
every live operation must open under the new key at the same `settings_doc_id`, also when the rotation was interrupted.

## Open Decisions

1. Both derivations of :rule[Y4].
2. The register order, with every other register.
3. Whether this page becomes the contract before v1.

## Gaps

- The document ([#1454](https://github.com/Capsulsaurus/Capsule/issues/1454)).
