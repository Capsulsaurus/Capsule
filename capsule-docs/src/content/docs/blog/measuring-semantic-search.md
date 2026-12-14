---
title: How we will measure semantic search
description: The query sets, metrics and gates that will choose a search model for thirteen locales, written before any model has been run.
date: 2026-11-29
authors: justin
tags:
  - engineering
  - search
audit: none
# Unpublished: Starlight excludes `draft: true` pages from production builds.
draft: true
---

We have not chosen a model for searching photos by meaning, and we have not measured one. We wrote the
test first. A model that improves the average and makes one language worse does not pass it.

<!-- excerpt -->

This post describes a proposal. The page behind it is marked tentative
([](/design/library/lifecycle/search-quality/)), and every result in it is blank.

## What exists

The path a semantic query takes is in the code: embed the text, refuse a non-canonical runner, query the
vector index. It runs against a fixture runner that hashes its input, so its answers mean nothing, and no
app or command calls it. The runner for real models is planned for after v1
([](/design/ai/#implementation-status)). The lexical search engine is designed and not built
([](/design/search/#gaps)). Neither is the evaluation harness.

## Decisions that shape the measurement

**Everything runs on the device.** The query is embedded locally and the index is local. A device without
the model's weights runs lexical search and says so. It never sends the query elsewhere
([](/design/ai/#semantic-search)). Speed, memory and heat are therefore part of search quality.

**An image is embedded once.** A device that passes a known-answer check publishes the vector, sealed
like a thumbnail, and other devices and album members fetch it
([ADR-0030](https://github.com/Capsulsaurus/Capsule/blob/master/adr/0030-image-embeddings-are-sealed-derivatives-computed-once-and-synced.md)).
Only the text encoder runs on every device, so image indexing and query encoding are priced apart. This
too is designed and not built.

**Semantic search ranks and never filters.** Structured terms narrow the set first. Similarity orders
what is left and merges with the lexical ranking, and it can never become a smart-album rule
([](/design/search/#semantic-search)). Every measure is reported for lexical, semantic and hybrid runs
over the same queries.

**The weights have to be publishable.** Licences and training data are checked before quality
([](/design/licensing/#model-weights-and-datasets)). Several well-known candidates are out for that
reason, and
[ADR-0016](https://github.com/Capsulsaurus/Capsule/blob/master/adr/0016-ml-weights-are-released-through-an-append-only-registry-not-client-builds.md)
names them.

## What will be measured

| Question                                      | Measure                                              | Status |
| --------------------------------------------- | ---------------------------------------------------- | ------ |
| Is the photo in the results?                  | Recall at 1, 10 and 100                              | To run |
| Is it near the top?                           | nDCG at 10, and reciprocal rank of the first hit     | To run |
| Does search admit that there is no answer?    | False-result and zero-result rates                   | To run |
| Is it quick?                                  | Time to first page, cold and warm, p50 and p95       | To run |
| What does the text encoder add?               | Encoder time alone                                   | To run |
| What does it cost to keep?                    | Index bytes, peak memory                             | To run |
| What does it cost to run?                     | Energy per query and per asset, heat over 30 minutes | To run |
| Does hybrid beat the better of its two parts? | Paired difference, per language                      | To run |

The formulas are on the page ([](/design/library/lifecycle/search-quality/)). Device figures come from
real devices, each named in its run. An emulator supplies none.

The latency and size budgets exist as targets and are unmeasured ([](/design/search/#budgets)). There is
no target for recall or nDCG yet. They will be set from the first admitted baseline, because a number
chosen now would be a guess.

## Every language counts once

The required set is the list of languages the apps ship in
([](/design/library/lifecycle/search-quality/#languages)). Results are averaged per query, then per
language, then over languages with equal weight. A pooled mean is never the headline, since it would
mostly describe whichever language has most queries.

Each language also has its own way of failing. Chinese and Japanese have no spaces and have words of one
or two characters. German compounds hide the word being searched for. Korean attaches particles. Arabic
and Hindi have spellings that differ in bytes and not in meaning. The language table states what each one
must pass, so that the harness can check it.

Queries are to be written natively rather than translated. Judgments never depend on the language of a
caption, because a photo without any text has to be findable in every language.

## The judging protocol

1. Pool the top 50 results of every system under test, plus 20 random photos.
2. Two judges grade each result as not, partly or fully relevant, without knowing which system returned
   it. A third settles differences.
3. Report agreement per language. Below a weighted kappa of 0.6, the guideline is revised and the set
   judged again.
4. Count an unjudged result as wrong and report how many there were. Above 5% of the top ten, judge more
   before comparing anything.
5. Keep a random third of the contributed queries sealed until a release decision, and use it once per
   decision.

No user's query, photo, embedding or result is collected. There is no online experiment and no click
data. Contributed photos come with written consent that can be withdrawn. Anyone may run the harness over
their own library, and the results stay on that device
([](/design/library/lifecycle/search-quality/#query-sets-and-judgments)).

The sets do not exist yet. The one public candidate listed, Crossmodal-3600, still needs a licence check
for its images. It has no Traditional Chinese set and one undivided Portuguese set, and its queries are
captions, which overstate quality against the short things people type.

## What can stop a change

A ranking change fails if, in any language, the 95% interval of its paired nDCG@10 or recall@10
difference lies wholly below zero. A model fails if any language has no results or fails that gate, or if
a device measure exceeds its budget ([](/design/library/lifecycle/search-quality/#targets-and-gates)). An
average gain never buys a loss in one language. An accepted loss has to be written down as a decision
record.

An approximate vector index faces the same attitude. Exact scan is the default. An approximate index is
admitted only if exact scan misses its budget after quantisation was tried, and if the index returns at
least 0.99 of the exact top 10 and 0.98 of the exact top 100 in every language
([](/design/library/lifecycle/search-quality/#brute-force-to-approximate)). Those floors are proposals
too.

## Order of work

Every experiment below is **to run**, and each gets a log entry with its hypothesis written first. A run
that failed or lost is kept.

1. Build the metrics, and check them against hand-computed fixtures.
2. Run lexical alone on synthetic text, as the baseline.
3. Compare a multilingual dual encoder with an English encoder given a distilled multilingual text tower.
4. Compare fusion constants, starting from the contract's reciprocal rank fusion with _k_ = 60.
5. Compare vector forms: 32-bit float, 8-bit, binary with rescoring, and shortened vectors.
6. Measure exact scan against library size, and find out where an approximate index is needed, if
   anywhere.

When there are results, they will be in the repository as runs that can be repeated. A post about them
will cite the run ids.
