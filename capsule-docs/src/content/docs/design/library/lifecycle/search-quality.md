---
title: Search Quality
description: How search is measured across languages, with metrics, query sets, judgments, regression gates and the experiment log
maturity: tentative
audit: none
governs: none # nothing is built; the harness will be an xtask
---

**Nothing on this page is built, no model is chosen, and nothing has been measured** ([#1394](https://github.com/Capsulsaurus/Capsule/issues/1394)). A search model or ranking change is chosen by these measurements, so they are fixed before the first run. Search itself is [](/design/search/), the runtime and weights are [](/design/ai/).

## Risk

A multilingual search can look good on average and be useless in one language. A public caption set flatters a model that real, short queries defeat. And tuning against one set until it passes measures nothing. Every language is therefore measured apart, with native queries, a held-out set and a log that keeps the runs that lost. No user's query or photo is ever collected for it.

## Metrics

Every quality metric is reported for **lexical**, **semantic** and **hybrid** runs, over the same queries.

| Metric             | Definition                                                                                | Cut-off    |
| ------------------ | ----------------------------------------------------------------------------------------- | ---------- |
| Recall@k           | relevant in the top k / all relevant. A grade of 1 or more is relevant                    | 1, 10, 100 |
| nDCG@k             | `DCG@k / IDCG@k`, `DCG@k = Σ (2^grade - 1) / log2(i + 1)`, i from 1                       | 10         |
| MRR                | Mean of 1 / rank of the first relevant result; 0 if none in the top 100                   | 100        |
| Zero-result rate   | Queries returning nothing / queries with at least one relevant asset                      | none       |
| False-result rate  | Queries returning something / queries with no relevant asset                              | none       |
| Latency            | Query committed to first page, cold and warm apart                                        | p50, p95   |
| Encoder latency    | Text embedding alone                                                                      | p50, p95   |
| Index size         | Bytes on disk per 100,000 assets, by FTS, suggester and vectors                           | none       |
| Memory             | Peak resident increase while querying and while indexing                                  | max        |
| Energy             | Joules per 1,000 queries and per 1,000 indexed assets, by the platform's power instrument | mean       |
| Thermal            | Thermal state over 30 minutes of indexing, and throughput lost to throttling              | series     |
| Approximate recall | Share of the exact top k that an approximate index returns                                | 10, 100    |

:::rules[Reporting]{complete planned="#1394"}

M1. A mean is taken per query, then per language, then over languages with equal weight. A pooled mean is never the headline.

M2. The 95% interval is a paired bootstrap over queries, 10,000 resamples, with a recorded seed. Ties break by asset id, and a query with no relevant asset enters only the false-result rate.

M3. Device metrics come from real devices, each named in the run. An emulator supplies none.

:::

## Languages

The required set is `supportedLocales` in `locales/config.json`. Adding a locale adds a row here and a query set.

| Locale            | Script and tokenisation risk                       | Must pass                                           |
| ----------------- | -------------------------------------------------- | --------------------------------------------------- |
| en                | Inflection                                         | Baseline                                            |
| zh-Hans, zh-Hant  | No spaces, 1–2 character words, variant characters | Short fragments; queries across the two scripts     |
| ja                | No spaces, three scripts, width variants           | Kana and kanji spelling pairs                       |
| ko                | Particles on words, composed and decomposed forms  | Particle-bearing queries                            |
| fr, es, it, pt-BR | Diacritics, elision, inflection                    | With and without diacritics                         |
| de                | Compounds, umlauts, `ß`                            | Part of a compound; `ae`, `oe`, `ue`, `ss`          |
| ru                | Inflection, `ё` and `е`                            | Oblique cases                                       |
| hi                | Combining signs, nukta                             | Canonically equivalent spellings                    |
| ar                | Clitics, optional vowel signs, alef forms          | With and without vowel signs; right-to-left display |

| Query mode     | Requirement                                                                                              |
| -------------- | -------------------------------------------------------------------------------------------------------- |
| Lexical        | A query finds text in its own language. Cross-language lexical matches are not required.                 |
| Image          | A query in every locale retrieves images with no text. Judgments never depend on the caption's language. |
| Mixed          | Two languages in one query, such as a name in Latin script inside a Chinese sentence.                    |
| Transliterated | Latin-script spelling of hi, ar, ja, zh and ru words. Reported, not gated.                               |

Default word boundaries (UAX #29) are not adequate for Chinese and Japanese and need a dictionary. FTS5 trigram matches nothing under three characters, which is why [](/design/search/#full-text-fts5-trigram) scans short fragments.

### Candidate Strategies

Each is an experiment. None is chosen.

| Layer             | Candidates                                                                                                                      |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| Normalisation     | NFC; NFKC; case folding; per-script folding (alef, `ё`, kana width, Han variants)                                               |
| Lexical tokens    | Trigram with capped scan (the contract today); added bigram table for CJK; dictionary segmentation; stemming at query time only |
| Query language    | None detected; detected per run of script; the user's app language as prior                                                     |
| Text encoder      | Multilingual dual encoder; English encoder with a distilled multilingual text tower                                             |
| Query translation | On-device translation to the encoder's language. Network translation is inadmissible                                            |
| Fusion            | Reciprocal rank fusion at the contract's _k_; other _k_; per-class weights                                                      |
| Vector form       | `f32`, `int8`, binary with rescoring; shortened vectors                                                                         |

A strategy that changes index bytes or folding must keep suggestions and smart-album membership identical on every device ([](/design/search/#compiling-to-a-predicate)).

## Query Sets and Judgments

| Set            | Content                                                                       | Size target                        | Use         |
| -------------- | ----------------------------------------------------------------------------- | ---------------------------------- | ----------- |
| Public image   | Permissive image-text data, captions as queries                               | All required locales               | Selection   |
| Contributed    | Photos given for this purpose, with queries written natively in each language | 200 queries per locale, to confirm | Selection   |
| Synthetic text | Generated captions, labels, people and places                                 | 500 queries per locale             | Gate in CI  |
| Structured     | Grammar queries with exact expected sets                                      | Every operator                     | Gate in CI  |
| Hard negatives | Near misses and queries with no answer                                        | 20% of each set                    | Selection   |
| Held out       | A random third of the contributed set, sealed until a release decision        | One use per decision               | Final check |

**Protocol.**

1. Queries are written natively, not translated. Each has a language, a mode and an intent: object, scene, person-like, place, text in image, activity, attribute or combination.
2. Candidates are pooled: the top 50 of every system under test, plus 20 random assets.
3. Two judges grade blind to system: 0 no, 1 partial, 2 relevant. A third settles differences.
4. Agreement is reported as weighted kappa per locale. Below 0.6, the guideline is revised and the set is re-judged.
5. An unjudged result counts as 0, and the share of unjudged results in the top 10 is reported. Above 5%, the pool is extended first.

:::rules[Privacy]{complete planned="#1394"}

P1. No user query, photo, embedding or result is ever collected. There is no online experiment and no click data, and the harness opens no network connection.

P2. A contributor consents in writing to a named use and licence, as does every person in a contributed photo. Withdrawal removes the asset from later set versions.

P3. Location and device identity are stripped before a photo enters a set.

P4. A user may run the harness over their own library, and its results stay on that device.

:::

**Datasets.** Admission follows [](/design/licensing/#model-weights-and-datasets). Candidates:

| Dataset                                                      | Covers                                                                                                                         | Licence check                                                                                                                                                                     | State       |
| ------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------- |
| [Crossmodal-3600](https://google.github.io/crossmodal-3600/) | 3,600 images, 36 languages: ar, de, en, es, fr, hi, it, ja, ko, pt, ru and zh-Hans ([paper](https://arxiv.org/abs/2205.12522)) | Annotations CC BY 4.0. Images [CC BY 2.0](https://www.research.google/blog/crossmodal-3600-multilingual-reference-captions-for-geographically-diverse-images/), to check per file | To verify   |
| Contributed set                                              | All locales, with zh-Hant and pt-BR written natively                                                                           | Granted to the project                                                                                                                                                            | To collect  |
| Synthetic text                                               | All locales                                                                                                                    | Project licence                                                                                                                                                                   | To generate |

Crossmodal-3600 has no zh-Hant set and one undivided Portuguese set. Neither locale passes without the contributed set. Captions there are descriptions, so they overstate quality against short real queries.

## Targets and Gates

| Measure                                     | Target                                           | Status     |
| ------------------------------------------- | ------------------------------------------------ | ---------- |
| Structured queries                          | Exact set equality                               | To build   |
| Lexical recall@100, every locale            | 1.0 where the contract says the text matches     | To measure |
| Semantic and hybrid recall@10, nDCG@10, MRR | To measure; set from the first admitted baseline | To measure |
| Worst locale / best locale, nDCG@10         | To measure                                       | To measure |
| Hybrid against the better single mode       | Not worse in any locale                          | To measure |
| Latency, index size, memory                 | [](/design/search/#budgets)                      | To measure |
| Energy, thermal                             | To measure                                       | To measure |

| Gate    | Runs                                                      | Fails when                                                                                                   |
| ------- | --------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| Change  | Every pull request touching search                        | A structured or lexical expectation changes                                                                  |
| Ranking | Any change to fusion, folding or tokenisation             | In any locale, the interval of the paired nDCG@10 or recall@10 difference lies wholly below 0                |
| Model   | Before a weight release ([](/design/ai/#weight-registry)) | Any locale lacks results, fails the ranking gate, or a device metric exceeds its budget on a measured device |
| Device  | Manual, on the bench                                      | p95 exceeds the recorded baseline beyond its run-to-run spread                                               |

:::rules[Gates]{complete planned="#1394"}

G1. An average gain never buys a loss in one locale. An accepted loss is an ADR.

G2. A baseline changes only in a pull request that shows the old and new numbers.

G3. Transliterated queries are reported and not gated.

:::

## Brute Force to Approximate

Exact scan is the default. An approximate index is admitted for a device class only when **all** hold:

1. Exact-scan p95 misses the first-page budget of [](/design/search/#budgets) at a library size that class supports, after vector quantisation was tried.
2. The approximate index meets that budget with approximate recall@10 ≥ 0.99 and recall@100 ≥ 0.98 in **every** locale. Both floors are proposals until something is measured.
3. Filtered queries still rank the exact narrowed set below the crossover size, recorded from the same run ([](/design/ai/#semantic-search)).
4. Build time, size, memory and energy are reported and within budget.
5. Rebuilding is deterministic for the same input order.

The switch size is the smallest measured size where 1 holds. It is recorded per measured device and never guessed. The index stays derived state and is never synced.

## Experiment Log

One JSON document per run, append-only, in the repository. A published comparison cites run ids.

| Field        | Content                                                                        |
| ------------ | ------------------------------------------------------------------------------ |
| `run_id`     | UUIDv7                                                                         |
| `hypothesis` | One sentence, written before the run                                           |
| `code`       | Commit, build flags                                                            |
| `system`     | Mode, strategy, weight record, pipeline version, vector form, fusion constants |
| `data`       | Set name, version, SHA-256, judgment version, licence                          |
| `device`     | Model, OS build, power and thermal state at start, execution provider          |
| `seed`       | Every seed                                                                     |
| `baseline`   | `run_id`                                                                       |
| `results`    | Every metric, by mode and locale, with intervals                               |
| `unjudged`   | Share in the top 10, by locale                                                 |
| `decision`   | Adopt, reject or repeat, with a reason                                         |

A run that failed or lost is kept. A run on the held-out set names the decision it served.

## Validation

Nothing is tested. The tests to write: each formula against hand-computed fixtures, with ties and empty sets; a refusal of a missing locale, an unpinned or unlicensed set or a device mismatch; and a replay that gives identical rankings and metrics, timing apart.

## Open Decisions

Both are decided in [#1394](https://github.com/Capsulsaurus/Capsule/issues/1394):

1. The query count and judge count per locale.
2. Whether a minimum nDCG@10 per locale blocks semantic search from that locale.

## Gaps

The harness and its first baseline [#1394](https://github.com/Capsulsaurus/Capsule/issues/1394), promotion of this page [#1571](https://github.com/Capsulsaurus/Capsule/issues/1571).
