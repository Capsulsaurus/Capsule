---
title: Search
description: The planned on-device search, its query grammar, its index, and how a query becomes the predicate a smart album stores
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:cc0dfc2178e5db1c26902eb6ec0bb36ddd5262d81b876953fdaca9d1d9c7419a
  basis: sha256:a32af6c9f56bcf30ecb2bd0372e8d44e0726e8153cb928f8fddf6958f246a4e9
governs:
  - capsule-core/src/sidecar/smart_album.rs
---

**No search is built** ([#1381](https://github.com/Capsulsaurus/Capsule/issues/1381)). The Apple app filters a list in memory, and semantic ranking runs against a test fixture only. The server holds ciphertext and cannot evaluate a query, so search must run on the device over the device's own catalog, and the server must never see one. This page is the contract for that: one grammar, one index, and one predicate tree.

## Risk

Search is where hidden photos leak: a suggestion that completes a label used only on hidden assets says they exist. It is also where devices disagree, since a fuzzy match or an embedding differs between them while a saved search must not. And a query is raw user input next to SQL.

A query, a row of chips and a smart album are therefore one value. Text and chips are two renderings of one syntax tree, which compiles to the predicate a smart album stores ([](/design/organization/smart-albums/)). **The index and recent searches sit in the catalog, which is plaintext on the device** ([](/design/filesystem/client/#threat)).

## Design

```mermaid title="From a query to results"
flowchart LR
    text["Text or chips"]:::client --> ast["Syntax tree and<br/>diagnostics"]:::accent
    ast --> resolve["Resolve names,<br/>places, fuzzy words"]:::client
    resolve --> pred["Predicate"]:::accent
    pred --> run["Index, then confirm<br/>with the core"]:::store
    pred -->|save| smart["Smart album"]:::client
```

:::rules[Where it runs]{complete planned="#1381"}

A1. Search runs on the device and sends nothing. The grammar is in the stateless core, so every client parses identically, and the index is in the library beside the catalog.

A2. The CLI is the reference client: query, suggest, recent, clear and an `explain` that prints the syntax tree, its canonical text and the predicate, each with `--json`.

A3. A client with no keys, as the web client is in v1, has no search. With in-browser decryption it runs the same grammar over an index built in the tab.

:::

## The Index

The index is derived: rebuildable from the sidecars, the album and stack records and the place-name cache, never synced, backed up or sent.

### Full-Text: FTS5 Trigram

Trigrams match any substring of three or more characters, inside words and in scripts written without spaces, with no segmenter or stemmer per language (:adr[0020]).

:::rules[Full text]{complete planned="#1381"}

F1. The tables are SQLite FTS5 with the `trigram` tokenizer, case-insensitive and without diacritics, in the catalog and in the SQLite the library bundles, never the operating system's.

F2. A vocabulary table holds each name once, with its kind and id, and a caption table holds captions. A name is not copied into a row per asset.

F3. A fragment of one or two characters cannot match a trigram. It is found by a scan of folded names, then captions, which stops at 20,000 rows or 50 ms and then says that more may match.

F4. Every query string is built from parsed tokens, each quoted and bound as a parameter. Raw input never reaches a `MATCH` expression or SQL.

F5. A hit is a candidate, which the core's own term evaluation confirms or drops, because SQLite's folding is not the predicate's.

F6. Dates, rating, cull, kind, album and location are ordinary indexes and not full text.

:::

### Suggestions: fst

:::rules[Suggestions]{complete planned="#1381"}

S1. An immutable `fst` map of every folded vocabulary key answers fuzzy prefixes with a Levenshtein automaton, which must be linear to build. The budget is 0 edits up to 3 characters, 1 up to 7 and 2 beyond, a transposition counting as one, and none past 64 characters.

S2. Candidates are ordered by edit distance, then kind (people, labels, places, albums, cameras), then visible carriers, then key bytes. The order is total, so one library suggests the same everywhere.

S3. The map streams in key order, so a lookup runs one pass per distance, keeps the best 256, and stops after the pass that fills them. It visits at most 65,536 keys and marks the list incomplete when it stops there.

S4. Changes go to a small in-memory delta, and a key with no carrier left is filtered. The map is rebuilt in the background at 4,096 changes or when idle, and replaced by rename, never in place, so a live mapping never sees a truncated file.

S5. On open the header and checksum are checked before mapping. A bad file is rebuilt, and suggestions fall back to full text until it is.

:::

### Budgets

These are targets that nobody has measured ([#1465](https://github.com/Capsulsaurus/Capsule/issues/1465)).

| Measure                                           | 1,000,000 assets | 5,000,000 assets |
| ------------------------------------------------- | ---------------- | ---------------- |
| Index on disk                                     | < 64 MiB         | < 320 MiB        |
| Heap beyond mapped pages                          | < 8 MiB          | < 16 MiB         |
| One suggestion lookup (p95, warm)                 | < 16 ms          | < 16 ms          |
| First page of results (p95, warm; cold within 2×) | < 200 ms         | < 200 ms         |
| Full rebuild from the catalog                     | < 60 s           | < 5 min          |

### What Search Sees

:::rules[Scope and freshness]{complete planned="#1381"}

E1. Index rows change in the same transaction as the catalog row they describe, and a catalog rebuild rebuilds them.

E2. Hidden and trashed assets are outside the default search. Inside the Hidden view and Trash a search is scoped to that view, and the Hidden view's runs only behind its gate (:rule[design/local-gallery#SR1]).

E3. Visible and hidden carriers of a key are counted apart, and default suggestions draw only on keys with a visible one.

E4. A remote album contributes only its breadcrumbs until it is promoted ([](/design/federation/)).

:::

## Indexed Axes

Each axis reads the effective value: the user's if set, else the imported one.

| Axis                      | Source                                                                                      | Index                                  |
| ------------------------- | ------------------------------------------------------------------------------------------- | -------------------------------------- |
| Labels                    | asset, live region, stack and album labels ([](/design/organization/#labels))               | vocabulary                             |
| AI tags                   | `tags_ai`, current generation                                                               | vocabulary                             |
| People                    | named people ([](/design/people/)); until then, region labels                               | vocabulary                             |
| Place names               | the place-name cache ([](/design/places/#the-cache))                                        | vocabulary                             |
| Captions, recognised text | `caption`; text recognition of the current model ([](/design/ai/#text-recognition))         | full text                              |
| Albums, camera, lens      | the container album; `camera_id`, `capture_settings`                                        | vocabulary                             |
| Dates, kind, rating, cull | effective capture time, import time, `content_type` and Live Photo stacks, `rating`, `cull` | B-tree                                 |
| Location                  | effective `gps`                                                                             | [](/design/places/#the-location-index) |

:::rules[Axes]{complete planned="#1381"}

X1 (planned #1447). Camera and lens are searchable once import records them.

X2 (planned #1288). Recognised text is searchable once text recognition exists.

X3 (planned #988). The location index holds no hidden or trashed asset, so inside those views a location term is evaluated per asset. A place name can be missed there, which is accepted.

:::

## Query Grammar

```text
query     = expr?
expr      = conj
conj      = disj { [ "AND" ] disj }          ; adjacency is AND
disj      = unary { "OR" unary }             ; OR binds tighter than AND
unary     = [ "-" ] atom                     ; "-" negates one atom
atom      = "(" expr ")" | qualified | mention | hashtag | phrase | word
qualified = key ":" value                    ; no space around ":"
mention   = "@" ( phrase | word )
hashtag   = "#" ( phrase | word )
value     = phrase | word | comparison
comparison= ( ">=" | "<=" | ">" | "<" | "=" ) word
phrase    = '"' { char | '\"' } '"'
```

| Syntax                                                                       | Meaning                                   | Compiles to                               |
| ---------------------------------------------------------------------------- | ----------------------------------------- | ----------------------------------------- |
| `word`, `"a phrase"`                                                         | free text                                 | `text` and name terms                     |
| `@name`                                                                      | a person or label                         | `Any` of the terms that resolve           |
| `#name`, `tag:name`, `label:name`                                            | a label at any level                      | `tags_user contains`                      |
| `person:name`                                                                | a named person                            | `people_cluster contains`                 |
| `in:name`, `album:name`                                                      | an album                                  | `album_id contains`                       |
| `from:name`                                                                  | the camera or device it came from         | `Any(camera matches, device_id contains)` |
| `camera:name`, `lens:name`                                                   | make or model                             | `camera matches`, `lens matches`          |
| `before:D`, `after:D`, `on:D`, `during:D`                                    | before D starts; after it ends; within it | `capture_time` range                      |
| `near:place`                                                                 | near a named place                        | `gps near`                                |
| `has:location`, `caption`, `label`, `video`                                  | has one; `video` includes a Live Photo    | `exists` or kind terms                    |
| `is:favorite`                                                                | rating 5; there is no separate flag       | `rating eq 5`                             |
| `is:pick`, `reject`, `raw`, `photo`, `video`, `live`, `screenshot`, `hidden` | that state or kind                        | the matching term                         |
| `rating:>=4`, `iso:>3200`                                                    | a numeric comparison                      | numeric term                              |
| `-x`                                                                         | not x                                     | `Not`                                     |

:::rules[Grammar]{complete planned="#1381"}

Q1. `AND` and `OR` are operators in upper case only: `beach sunset OR sunrise` is `beach` and either. Keys are ASCII, case-insensitive and English only. Chips are localized.

Q2. D is ISO 8601, a year, month or day, and `2024/06/01` is accepted. It names a period, so `after:2024` starts on 2025-01-01. It compares the capture's local wall-clock time. Any other slash date is ambiguous between regions, so it is free text with a hint.

Q3. `is:hidden` works only in the Hidden view. Elsewhere it is a diagnostic that offers to open that view, and never runs a search that could confirm a hidden asset exists.

Q4. Repeats are AND. `in:a in:b` matches nothing, since an asset has one album.

Q5. The parser is total: every input gives a tree and diagnostics, and no syntax fails. An unclosed quote closes at the end, an unknown key is free text, and an unmatched parenthesis is dropped.

Q6. Input is capped at 1 KiB and the tree at the predicate's limits. What passes a cap is dropped with a diagnostic. No operator takes a regular expression, a wildcard or unbounded input.

:::

### What `@` Binds To

:::rules[Mentions and free text]{complete planned="#1381"}

B1. `@` searches what a user would mention, people first and then labels. `#` is labels only, and `person:` people only.

B2. A mention resolves when the query compiles. An exact person and an exact label both match, and the chip shows both. With neither, the best suggestion is offered and never applied silently.

B3. A bare word or phrase matches any name, caption or recognised text that contains it after folding. A word with no match expands through the suggester, and the result header says so.

:::

## Chips and Text

:::rules[Chips]{complete planned="#1381"}

C1. Chips and the text field are two views of one tree. Accepting a suggestion or using a picker makes a chip, and editing a chip edits its node.

C2. The text is canonical: lower-case keys, values quoted only where needed, one space between terms. `parse(print(tree)) == tree` for every tree, and the chips are a function of the tree.

:::

## Compiling to a Predicate

A query compiles in two steps. First everything local is resolved: a mention to its terms, an album name to its id, `near:` to a point and radius, a fuzzy word to the name it matched, a place name to its geometry. Then the resolved tree maps one to one onto the predicate.

:::rules[Compilation and ranking]{complete planned="#1381"}

P1. The live search runs the compiled predicate, so a saved search returns what the live one showed.

P2. A saved predicate never refers to the vocabulary, the suggester, the place-name cache or an embedding. Those differ per device, so what they contributed is frozen into it and shown as chips.

P3. Without free text, results are a set in sort order, newest capture first by default. With it, they are ordered by match class (exact name, name prefix, substring, caption, fuzzy), then by the sort key. Matched people, places, albums and labels are listed above.

:::

## Semantic Search

Semantic search is a ranking mode and not a term ([](/design/ai/#semantic-search)). The first version of search is lexical, structured and typo-tolerant, and works without it.

:::rules[Semantic ranking]{complete planned="#1276"}

Y1. The free text of a query is embedded on the device and matched against the local index, with no network. Structured terms filter both result lists alike. A device without the model runs lexical search and says so.

Y2. The two rankings merge by Ocelia's reciprocal rank fusion, at the constant the pinned release fixes, with ties broken by asset id. A hit that only the embedding found says which scope matched.

Y3. A semantic search cannot be saved as one. Embeddings computed on different platforms are not bit-exact, and they move with every model, so saving keeps the structured and lexical part and says so. Zero-shot AI tags are the savable form.

:::

## Recent Searches

:::rules[Recent searches]{complete planned="#1381"}

H1. At most 20 are kept, on the device only, never synced or backed up. Searches in the Hidden view are never recorded, and clearing removes them from the catalog at once.

:::

## Validation

Nothing is tested. The tests to write: the parser fuzzed and round-tripped, with caps and precedence; every qualifier lowered to its term, and a saved search equal to the live one; an incremental index equal to a rebuild; a corrupt map never mapped; hostile text matched literally; a two-character word found and its scan capped; a distance-0 key that sorts late still first; no result or suggestion revealing a hidden or trashed asset; and the same order on every target.

## Gaps

Lexical search [#1381](https://github.com/Capsulsaurus/Capsule/issues/1381), camera facts [#1447](https://github.com/Capsulsaurus/Capsule/issues/1447), people [#1287](https://github.com/Capsulsaurus/Capsule/issues/1287), text recognition [#1288](https://github.com/Capsulsaurus/Capsule/issues/1288), a real model runner [#1276](https://github.com/Capsulsaurus/Capsule/issues/1276), budgets [#1465](https://github.com/Capsulsaurus/Capsule/issues/1465).
