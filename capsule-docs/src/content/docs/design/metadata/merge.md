---
title: Merge Rules
description: How concurrent metadata edits converge, what the argument for that is, and where it does not hold yet
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c992a7ba1abd308fb602f40e065ab80549a36a35a2b56ec8689479d6903a3220
  basis: sha256:a4b8320b39aafb1bae247735f83c4ace50affe14eee44178b5ba6af6ec7fcc32
governs:
  - capsule-core/src/metadata/crdt/**
  - capsule-core/src/sidecar/region.rs
  - capsule-core/src/sidecar/album_doc.rs
  - capsule-core/src/sidecar/stack_doc.rs
---

Two devices edit one photo while neither can see the other. Later they meet, directly or through a server that cannot
read either edit. Nobody is there to ask which one was meant. The merge has to give both devices the same answer, and
must not quietly throw a person's words away to get it.

## Risk

The failure is a lost edit that nobody notices: a caption overwritten by an older one, a removed tag that comes back, a
rename that wins because its device's clock was wrong. A divergence is the milder version: both devices keep an answer,
and they are different answers.

Merging decides between writes that are already authorized. It does not decide who may write: a device that holds the
album's write key can overwrite any field, visibly and in the chain (:rule[design/threat-model#C2]).

## Design

Fields that hold many values are sets in which every add has an id, so a remove names the add it removes and never one
it has not seen. Fields that hold one value are registers, in which one write wins. Both are merged on the client,
inside the sidecar, because the server cannot read them. Membership of an album is neither: MLS commits already give it
a total order.

```mermaid title="Two devices edit offline, then meet"
sequenceDiagram
  participant A as Device A
  participant S as Server
  participant B as Device B
  Note over A,B: both hold the chain at head H
  A->>S: update, chained on H
  S-->>A: accepted, head is H1
  B->>S: update, chained on H
  S-->>B: refused, the head is H1
  B->>S: fetch what it missed
  Note over B: designed: merge, re-sign on H1 and send again
```

The last step is the part that is missing. The server refuses the stale write, so nothing is overwritten, but no client
merges the two sidecars and re-signs (:rule[design/metadata#L3]). A test of the sets and registers alone does not show
that two devices converge.

## Add ids

An add id is `(device id, counter)`. The whole construction rests on it being unique: if one id ever names two adds, a
remove of the first removes the second.

:::rules[Add ids]{complete}

O1. A device's counter rises by one per add, per asset and per set, and never repeats once it has reached a written
sidecar.

O2 (planned #1595). After a restart the counter starts one past the highest the device's own signed sidecars show, removed adds
included. It starts at zero only when none bears the device id, which in practice means a new device id. Today a sidecar that does not read is skipped, which can lower the start and repeat a counter.

O3 (planned #1534). A remove names an add id the receiver has observed. One that does not is refused, and is not a no-op.
The operation refuses it; merging another replica's set takes the union of its removes without that check.

:::

::source{file="capsule-core/src/metadata/crdt/or_set.rs" symbol="AddId"}

::source{file="capsule-core/src/metadata/crdt/or_set.rs" symbol="OrSet"}

## Register order

Every register needs an answer to one question: of two writes, which is later? A clock cannot answer it, because a
device chooses its own clock. The answer is the write's **position in signed history**: how many accepted writes came
before it, which every reader can check and no device can choose (:adr[0043]).

An asset already has such a history, its provenance chain. Album, stack and group documents get one of their own: each
version names the version it replaces. A write's **stamp** is then three values, compared in order: its depth in that
history, the writing device's id, and the hash of the value. The second and third only matter between two writes at one
depth, which can happen only before a server has seen both, or between two devices that sync by peering alone.

```mermaid title="Two offline edits of one caption"
sequenceDiagram
  participant A as Device A
  participant S as Server
  participant B as Device B
  Note over A,B: both hold the chain at depth 7
  A->>S: caption "Lake", stamp (8, A, …)
  S-->>A: accepted, depth 8
  B->>S: caption "Pond", stamp (8, B, …)
  S-->>B: refused, the head is now 8
  B->>B: merge, re-sign at depth 9
  B->>S: caption "Pond", stamp (9, B, …)
  S-->>B: accepted. Every device shows "Pond", and "Lake" is in the log
```

**Why this converges.** Stamps are totally ordered and unique per value. A register's state is the highest stamp it has
seen and the sixteen highest of the rest. Both are functions of the set of writes seen, not of the order they arrived in,
so merging is commutative, associative and idempotent, with or without a server. A server only makes depths unique on
one history.

**What it means for people.** Between two edits made apart, the one accepted last wins: the device that syncs later
re-signs on top. A clock that is wrong changes nothing, and a stamp cannot jump ahead, because its depth is checked
against the history that carries it.

:::rules[Register order]{complete planned="#1534"}

R1. A register write's stamp is its depth in the history that carries it, then its device id, then the SHA-256 of its
canonical value. The higher stamp wins. `ts` is recorded for display and audit and orders nothing.

R2. An asset register's depth is the provenance depth of the manifest that seals it. A document register's depth is the
version number of the document that carries it.

R3. Each album, stack and group document version names the hash of the version it replaces and its version number. A
server accepts a version only if it names the current one, as for an asset chain.

R4. A reader refuses a write whose depth is greater than that of the record or version that carries it, and quarantines
the carrier ([](/design/threat-model/scenarios/#quarantine-surfaces)).

R5. A write refused because its base is stale is merged with the current state and re-signed on it. A device re-stamps
only its own writes, and only those that still differ from the merged value.

R6. Each register keeps its sixteen highest displaced writes by the same order, without duplicates, so the log converges
as the value does. A client can offer any of them back.

R7. A write whose stamp does not parse changes nothing.

:::

:::rules[Registers today]{complete}

D1. The code orders by `ts` and then device id, so a wrong clock reorders edits, two values with one `ts` from one device
diverge, and the log is kept in arrival order. :rule[R1] to :rule[R7] replace this.

D2 (planned #1503). A rating keeps no displaced log, in the schema or on the wire.

:::

::source{file="capsule-core/src/metadata/crdt/lww.rs" symbol="Lww"}

## Operations

A sealed operation is smaller than a sealed document, and shows the server less of what changed. The design sends
operations and reconciles them into the sidecar, which stays the source of truth. Today a `metadata-update` carries the
whole re-sealed sidecar, and the library merges the records of an album, a stack and a group, not two sidecars.

:::rules[How operations travel]{open="the operation's own encoding" planned="#1606"}

T1. Operations are encrypted and sent, not state. Applying them is commutative and associative, so arrival order and
stale replays do not matter.

T2. An operation names known fields only, and reconciling it re-emits unknown keys verbatim.

T3. Each operation carries the `prior_provenance_hash` link, like any lifecycle action
([](/design/authorization/#the-closed-action-set)).

T4. The same path carries each album's group assertion ([](/design/federation/#the-album-group-assertion)) and the
settings document ([](/design/metadata/settings/)). The default-album designation does not travel on it: it is a
non-secret pointer on the server ([](/design/organization/#the-default-album)).

:::

## Grouping

Grouping is where two devices disagree most visibly, because the same album then looks different on each. The requirement
is :rule[design/metadata#F1]; this is how each structure meets it, and the list is closed.

| Structure                                       | Mechanism                                       | Why it converges                                                            | Today                                                                         |
| ----------------------------------------------- | ----------------------------------------------- | --------------------------------------------------------------------------- | ----------------------------------------------------------------------------- |
| Tags                                            | OR-set                                          | Union of adds and of removes                                                | Holds, given unique add ids                                                   |
| Regions                                         | Map of registers, each with a set of labels     | A delete is final; live writes keep the later shape and the union of labels | Holds over the code's register order                                          |
| Single values                                   | Register                                        | Depends on [](#register-order)                                              | Converges by clock, and a wrong clock wins                                    |
| Smart albums, unnamed people, aggregated albums | Computed views                                  | Nothing is stored: membership is a function of the inputs                   | Smart albums: label term only. Aggregated albums built. People not built      |
| People corrections                              | Registers in the settings document              | People are a function of faces and corrections                              | Not built                                                                     |
| Album membership                                | One home album and ordered lifecycle operations | A replayed move does nothing; concurrent moves are ordered by MLS commits   | Not on MLS yet ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)) |

:::rules[Grouping]{complete}

G1. Album membership is not a CRDT. It has a total order of its own.

:::

## AI tags

A model's guess and a person's statement look alike once stored. So they are stored apart
(:rule[design/metadata#W1]), and only a person moves one across.

:::rules[AI tags]{complete}

W1. Every AI tag carries the id and version of the model that made it. Tags of different models are never compared, and
old ones are stale once a new release completes its cutover ([](/design/ai/#generation-cutover)).

W2. Promoting is an explicit signed act of the user, never automatic, and copies the tag to `tags_user` under a fresh add
id.

W3. Dismissing is a remove from `tags_ai` by the original add id.

W4. A later ML field that overlays one a user can edit (a face label, a location guess) uses the same two namespaces.

:::

## Failure handling

A remove of an add nobody observed is refused at the operation. A write with an unreadable time is ignored. A record
signed for another album, stack or group is refused before it is merged. A stale write is refused by the server and stays
on the device that made it.

## Validation

- Sets: `capsule-core/tests/crdt_laws.rs::or_set_merge_is_commutative_associative_idempotent`, `capsule-core/src/metadata/crdt/or_set/tests.rs::remove_of_unobserved_add_id_is_rejected`.
- Add ids: `capsule-core/src/metadata/crdt/counter/tests.rs::reseed_never_reuses_a_written_counter`, `capsule-library/src/lifecycle/open/tests.rs::add_id_counter_reseeds_strictly_greater_after_reopen`.
- Regions: `capsule-core/tests/crdt_laws.rs::region_merge_is_commutative_associative_idempotent`, `capsule-core/src/sidecar/region/tests.rs::a_delete_absorbs_an_edit_stamped_after_it`.
- Registers: `capsule-core/src/metadata/crdt/lww/tests.rs::merge_converges`, `superseded_log_is_capped` and `unparseable_timestamp_is_a_no_op` in the same file.
- Records: `capsule-core/tests/crdt_laws.rs::album_doc_merge_is_commutative_associative_idempotent`, `stack_doc_merge_is_commutative_associative_idempotent`.

There is no law test for registers with their logs, none for a set whose add id is issued twice, and none that drives two
devices through a server to one sidecar.

## Gaps

- Nested unknown keys and the rating log ([#1503](https://github.com/Capsulsaurus/Capsule/issues/1503)).
- Album membership on MLS ([#1359](https://github.com/Capsulsaurus/Capsule/issues/1359)).
- The register order and the re-sign of a stale write ([#1534](https://github.com/Capsulsaurus/Capsule/issues/1534)); a merged remove of an unobserved add has no issue yet.
