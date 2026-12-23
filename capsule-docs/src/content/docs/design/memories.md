---
title: Memories
description: The planned On This Day, trip, person and birthday memories, generated on the device, and the small state that syncs
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:a991c0a7330d34fff75e13a94a9115dc810b879ed503a1b96eaef3cba20ef6e3
  basis: sha256:0a29d048881e8fc134918c3b2cca3224bdd87b0c1377463cad935c0faf125af3
governs:
  - capsule-core/src/sidecar/planned.rs
---

**Nothing on this page is built** ([#1290](https://github.com/Capsulsaurus/Capsule/issues/1290)). A memory is a titled, ordered set of assets the app offers without being asked: this day in past years, a trip, a person over time, a birthday. It is generated on the client, and the server cannot tell that one exists.

## Risk

A memory shown unasked can hurt, or can reveal a photo the user hid. Two devices that generate different memories cannot share what was seen or dismissed. So generation is a function every device computes alike, exclusions apply before it, and only the user's reaction to a memory syncs.

## Generators

| Generator   | Members                                                                                                                                                         | Shown                                                |
| ----------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------- |
| On This Day | Assets captured on today's month and day in an earlier year                                                                                                     | That day and for 7 days                              |
| Trip        | A run of consecutive days, at least 20 assets, far from where the library was in the weeks around it (:rule[M5]), split by place clusters ([](/design/places/)) | On its anniversaries, and once 30 days after it ends |
| Person      | A named person's assets, sampled evenly across the years                                                                                                        | At most once per person per quarter                  |
| Birthday    | Assets of a named person with a birth date, spread evenly across years                                                                                          | From 3 days before through the day                   |

:::rules[Generation]{complete planned="#1290"}

M1. A generator is a pure function of the local index, today's local date and the library settings. The same inputs give the same memories and ids on every device, in any asset order. Devices on different dates show the memories of their own date.

M2 (planned #1290). A memory's id is the UUIDv5 of its generator and key (date, trip span or `person_id`), since every device must derive it alike and it must reveal no creation time. The namespace is not chosen yet, so the id cannot be computed as written.

M3. A generator evaluates every day since it last ran, so a week without opening the app loses nothing.

M4. Members are in order of effective capture time. Rejected assets and non-primary stack members are left out, and a set is trimmed to 60 with picks and high ratings preferred.

M5. No home is stored or inferred. A trip's days are those whose place clusters are all more than 100 km from every cluster with assets in the 8 weeks before the run and the 8 weeks after it, so a move or a second home needs no setting and no location is kept as "home".

M6 (planned #1287). Person and birthday memories need named people.

:::

## Exclusions

:::rules[Exclusions]{complete planned="#1290"}

X1. Hidden and trashed assets are never members, and a memory never reveals that one exists. The hidden filter applies again when a memory is rendered, so a saved memory does not show an asset hidden since.

X2. A hidden person (:rule[design/people#R6]) never gets a memory.

X3. A user may exclude a person, a place or a date range. Exclusions apply before generation.

:::

## Synced State

:::rules[State]{complete planned="#1290, #1454"}

S1. The library-settings document ([](/design/metadata/settings/)) holds a register per memory id: whether it was seen, whether it was dismissed and is never shown again, and, if saved, the list of its assets. Exclusions are registers in the same section, which the schema does not hold yet.

S2. A saved memory is a snapshot. It keeps its members when a later run would choose others, and is never regenerated away.

:::

## Validation

Nothing is tested. The tests to write: the same memories from any asset order; a run after a gap equal to daily runs; no hidden, trashed or excluded member, saved memories included; and a saved memory unchanged by regeneration.

## Gaps

Memories [#1290](https://github.com/Capsulsaurus/Capsule/issues/1290), people [#1287](https://github.com/Capsulsaurus/Capsule/issues/1287), places [#988](https://github.com/Capsulsaurus/Capsule/issues/988), library settings [#1454](https://github.com/Capsulsaurus/Capsule/issues/1454).
