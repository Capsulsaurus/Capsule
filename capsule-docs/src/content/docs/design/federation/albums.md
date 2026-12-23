---
title: Aggregated albums
description: Several people's albums on several servers, shown as one, without any server knowing
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:870462d50c306be894b1472504e77c298dbb563a9a0dc591e6f09c1341eac238
  basis: sha256:84787bbdc66745aa48226c7ac8d83c2834b9d224f367ca1b8e56fa9812e18219
governs:
  - capsule-core/src/federation
  - capsule-library/src/lifecycle/groups.rs
---

A wedding has thirty photographers on thirty servers. They want one album. Making one server own it would put everyone's photos under one operator and one quota, and would need a data structure that several servers change together. An **aggregated album** avoids both. Each contributor keeps an ordinary album with a single home server, and clients present them as one.

## Threat

A stranger may try to inject an album into someone's view. A participant may forge another's claim, or a name. A server should not learn that the albums belong together.

Two limits apply:

- The library can make, open and merge assertions, and no client has a command for aggregated albums.

- There is no kick from the group. Each contributor controls only their own album.

## Design

Each contributor writes a small **assertion** into their own album's encrypted metadata stream: this album belongs to group G. The group is the union of these assertions. There is no shared object, so there is nothing to agree on and no server that has to know.

```mermaid title="Who is in the view"
flowchart LR
    A1[Album on server A] -->|asserts G| V
    A2[Album on server B] -->|asserts G| V
    A3[Stranger's album, asserts G] -.->|viewer holds no key: not admitted| V
    V[Computed view, ordered by capture time]
```

## Rules

:::rules[Protocol — The assertion]{complete}

A1. An assertion carries the group's id, the account that created it, its name and hints about where sibling albums live. It does not store its album's id but signs over it, so an assertion copied into another album does not verify.

A2. It is sealed under the album's key, so no server can read it. Unknown keys are kept and stay under the signature.

A3. The assertion is signed by the contributor's device key, and names the device and its account (:rule[design/cryptography/keys#I5]).

A4. A reader verifies the signature both when it opens the operation and when it merges the assertion. It says which account it expects, the one whose album it is, and finds the device in the directory it holds of that account (:rule[design/cryptography/devices#D10]). It refuses an assertion that is unsigned or does not verify, and one from an account whose devices it has never seen. A merge that makes a new version of one's own assertion signs it ([](/design/metadata/merge/#register-order)).

:::

::source{file="capsule-core/src/federation/mod.rs" symbol="AlbumGroupAssertion"}

:::rules[Protocol — Membership]{complete}

M1. An album joins the view only if the viewer holds its key and it asserts the group's id. A hint says where to ask and admits nothing, so a stranger's album cannot inject itself.

:::

:::rules[Capsule policy — Rendering]{complete}

M2. The view is computed, ordered by capture time and then asset id. Nothing is stored, it holds no keys and it is no boundary of access, like every view album ([](/design/organization/)).

:::

:::rules[Protocol — Name]{complete}

M3. Only the account that created the group names it, and the view shows the name from an album of theirs. Every participant's album has a history of its own, so no order between two accounts' names could be checked. A contributor's assertion keeps the name it was invited under, and the creator's devices converge by the register order (:rule[design/metadata/merge#R1]).

:::

:::rules[Capsule policy — Partial views]{complete}

M4. An unreachable server degrades only its own part of the view, visibly, and removes nothing.

M5. Blocking a server or a user drops their part from the viewer's view.

M6. The cover is the viewer's own setting and is honoured only when it names an included asset.

:::

Leaving removes one's own assertion. Unsharing one's own album additionally cuts the others' access to what they have not fetched.

## Validation

`federation/tests.rs::injection_is_refused_by_the_inclusion_rule`, `federation/tests.rs::assertion_signs_and_verifies_and_tamper_is_caught`, `federation/tests.rs::signing_bytes_commit_to_group_facts`, `federation/tests.rs::renames_on_two_devices_converge`, `federation/tests.rs::partial_view_degrades_visibly_without_removal`, `federation/tests.rs::moderation_drops_a_single_origin` and `federation/tests.rs::an_assertion_keeps_unknown_keys_under_the_signature`; in the library `lifecycle/groups/tests.rs::a_group_operation_must_be_signed_by_the_albums_writer` `lifecycle/groups/tests.rs::a_merge_refuses_an_assertion_its_writer_did_not_sign` and `lifecycle/groups/tests.rs::a_contributor_does_not_rename_the_group`.

## Gaps

- [#1770](https://github.com/Capsulsaurus/Capsule/issues/1770): no command makes or shows an aggregated album.
