---
title: Smart Albums
description: The closed predicate a smart album or saved search stores, and the rules that make every device compute the same members
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:d5aa62ab5c73009869ae710accf25f984055c9e862c1525caaa2cda1055d3397
governs:
  - capsule-core/src/sidecar/smart_album.rs
  - capsule-core/src/sidecar/smart_album/gps.rs
  - capsule-core/src/sidecar/smart_album/predicate.rs
  - capsule-core/src/search/fold.rs
---

The predicate and its evaluation are built, and search runs them. Saving one is not. A smart album is a predicate the user saves, such as "rated 4 or more, taken in 2024". Its members are computed on every device and stored on none. Search compiles into the same grammar ([](/design/search/#compiling-to-a-predicate)).

## Risk

A definition syncs to every device and cannot be reviewed there. If two devices evaluate it differently, the user sees two albums under one name. If it carried code, a regular expression or unbounded input, a compromised device could run it on all the others. So the grammar is closed, and every term reads only synced data with pinned arithmetic.

## The predicate

```text
definition = smart_album_id (UUIDv7), predicate_schema (1), display_name (≤ 256 bytes), predicate, sort?
predicate  = All [predicate]   AND; empty matches every asset
           | Any [predicate]   OR; empty matches none
           | Not predicate
           | Term field operator operand
sort       = a closed key set; the default is capture_time, newest first
```

Every field reads the effective value: the user's register if written, otherwise the imported field ([](/design/metadata/#as-imported-and-user-values)). The table is closed for schema 1.

| Class    | Fields                                                                                                          | Operators                                  | Operand                                                                                                                                              |
| -------- | --------------------------------------------------------------------------------------------------------------- | ------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| temporal | `capture_time`, `import_time`                                                                                   | `before`, `after`, `in_range`              | RFC 3339 date or date-time, half-open `[start, end)` for a range. Without an offset it is the capture's local wall-clock time; with one, the instant |
| enum     | `content_type`, `media_kind` (`photo`, `video`, `live`), `media_subtype`, `gps.datum`                           | `eq`, `in`                                 | values of the field's closed enum; `content_type` also takes the named set `raw`                                                                     |
| numeric  | `rating`, `dimensions.width`, `dimensions.height`, `capture_settings.iso`, `capture_settings.focal_length_35mm` | `eq`, `gte`, `lte`, `in_range`             | `u32`, or `[lo, hi]`                                                                                                                                 |
| state    | `cull`, `hidden`                                                                                                | `is`                                       | `pick`, `neutral`, `reject`; `true`, `false`                                                                                                         |
| set      | `tags_user`, `tags_ai`, `stack_type`, `people_cluster`, `album_id`, `device_id`                                 | `contains`, `contains_any`, `contains_all` | at most 64 members of at most 256 bytes                                                                                                              |
| text     | `text` (caption, labels at every level, recognised text), `camera` (make, model), `lens` (make, model)          | `matches` (substring), `eq` (whole value)  | 1 to 256 bytes                                                                                                                                       |
| spatial  | `gps`                                                                                                           | `within`, `near`                           | a WGS-84 box as south, west, north, east, where west > east crosses the antimeridian; or a WGS-84 point and a radius of 1 m to 20,000 km             |
| presence | `gps`, `caption`, `tags_user`, `camera_id`, `capture_settings`                                                  | `exists`                                   | `true`, `false`                                                                                                                                      |

:::rules[Definitions]{complete planned="#1454"}

D1. Definitions are in the library-settings document ([](/design/metadata/settings/)). A whole definition is one register, deleted by a stamped `None`, so predicates are never merged in part.

D2. Membership is computed and never stored. Editing a definition or an asset moves and re-encrypts nothing.

D3. The grammar is declarative and bounded: at most 64 terms and a depth of 8.

D4. An unknown field or operator, or an operand of the wrong type, is rejected, not tolerated.

D5. Extending the grammar needs a later `predicate_schema`, and a new sidecar field also needs a sidecar schema bump. A device keeps a newer definition byte for byte and never evaluates it.

:::

:::rules[Evaluation]{complete}

E1. Evaluation is a pure function of the definition and the decryptable assets, in `asset_id` order, and is byte-identical on every platform.

E2. A term names only synced data: no place-name cache, suggester, embedding or semantic similarity. Search resolves those before it saves.

E3. Text compares after NFC, Unicode default case folding and the removal of diacritics. The result for every code point is fixed for a schema and pinned by a digest, so a library with newer Unicode tables that changes one is a new schema. Vowel signs, viramas and the marks that make another letter stay.

E4. `within` and `near` use the location normalized to WGS-84 and geodesic distance on its ellipsoid, computed with pure-Rust `libm` everywhere. A GCJ-02 location normalizes approximately, and so may fall just across a boundary, but does so identically on every device.

E5. A definition that asks for hidden assets is evaluated only in a context that passed the Hidden view's gate (:rule[design/local-gallery#SR1]). Elsewhere it matches nothing.

E6 (planned #1276). A `tags_ai` term reads the current generation of its task and never a pinned release, and results of a superseded generation do not match ([](/design/ai/#generation-cutover)).

E7 (planned #1287). A `people_cluster` term names a `person_id`, which survives a change of model.

E8 (planned #1288). Recognised text is read from the synced derivative and never from a device's own unpublished result.

E9 (planned #1454). A saved search stores the predicate the live search ran, and opens in search as the same chips.

:::

## Validation

The label term is tested in `capsule-core/src/sidecar/smart_album/tests.rs::matching_ignores_case_and_accents_but_takes_the_whole_label`. The other terms, the bounds and the gate on hidden assets are tested in `capsule-core/src/sidecar/smart_album/predicate/tests.rs`. The location terms are tested in `capsule-core/src/sidecar/smart_album/gps/tests.rs::spatial_terms_normalize_gcj02` and its neighbours, and against the location index ([](/design/places/#validation)). Definitions have no code. No test evaluates one predicate on two targets and compares the bytes.

## Open Decisions

1. Whether smart albums ship before the library-settings document, with definitions kept on one device.

## Gaps

Library settings [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454). Terms on people [#1287](https://github.com/Capsulsaurus/Capsule/issues/1287), AI tags [#1276](https://github.com/Capsulsaurus/Capsule/issues/1276) and recognised text [#1288](https://github.com/Capsulsaurus/Capsule/issues/1288).
