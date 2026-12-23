---
title: Docs you can audit
description: How Capsule's design pages became numbered rules on a checked map, and why any edit after an audit shows by itself.
date: 2026-11-29
authors: justin
tags:
  - engineering
  - documentation
audit: none
# Unpublished: Starlight excludes `draft: true` pages from production builds.
draft: true
---

Our design pages had grown to about 165,000 words, and a reviewer could not check a rule without reading
the argument for it. So we took the arguments out. A design page is now a list of numbered rules. It has
a declared place in a map, says whether it is settled, and computes whether a person has audited it.

<!-- excerpt -->

## Where the arguments went

The old rule was that every page carries its own rationale. The same argument ended up on several pages,
and a contract sentence looked like any other sentence.
[ADR-0034](https://github.com/Capsulsaurus/Capsule/blob/master/adr/0034-design-pages-state-contracts-and-blog-posts-tell-the-story.md)
splits the work by kind:

| Text         | Holds                                                                                 |
| ------------ | ------------------------------------------------------------------------------------- |
| Design page  | The contract, with at most one sentence of reason where a rule is unusable without it |
| ADR          | The decision and the options rejected                                                 |
| Blog post    | The explanation; never normative and never the only record                            |
| Code comment | Why this implementation                                                               |

Assumptions stay on the design page. If a property depends on storage that honours a flush, that is part
of the contract ([](/design/transfer/#assumptions)). This post, by the same rule, decides nothing. If it
disagrees with a page it links, the page is right.

## Numbered rules

Each normative sentence has an identifier such as **C3** or **R1**, local to its page. A reviewer can say
"C2 does not hold", a status table can say "C1 to C3 are planned", and a test can say which rule it
covers. The encryption page was rewritten first, as the pilot, in commit `9bf538b6`
([](/design/cryptography/encryption/)). Commits `c05f5755`, `ce580d3a`, `878046e7`, `40d4f8ed` and
`a3602ff2` followed for the core, transfer, server, protocol, library, client and threat pages.

A number names one sentence in one page. If two rules disagree, a reviewer can name both, and a page can
say which rules are undecided instead of leaving the reader to choose.

Not every page is converted. Section indexes have no rules to number, several proposed pages use tables
and lists, and the page about developer documentation is still prose.

## Designed is not built

A contract is written in the present tense even when no code exists. That is useful for whoever
implements it and misleading for everyone else, so pages also say per surface whether it is implemented,
planned or blocked ([](/design/principles/#implementation-status)). A module that a page names must exist
or be listed among the planned modules. The check fails otherwise.

What the check proves is limited, and its source says so: names resolve. It does not prove that a page
describes a mechanism correctly. That is what the audit is for.

## Maturity: is the text settled?

Whether code exists is one question. Whether the text is finished is another, and it has its own field
([](/design/principles/#audit-status)):

- **draft**: work in progress, not a contract, nothing may be built on it;
- **tentative**: a proposed contract waiting for a decision;
- absent: stable, and open to audit.

A draft or tentative page shows that in place of an audit status and cannot be stamped as audited. The
tool refuses. The field accepts only its plain spelling and throws on anything YAML might read some other
way, so that a draft is never taken for a stable page.

Much of what we wrote recently is tentative: image latency, search quality, derivative versions and the
push relay among others. Publishing them while they are proposals is deliberate. Reading one as a promise
would be a mistake, and the page says so at the top.

## Audit status is computed

An audited page carries a stamp with the commit that was audited, the date, and a digest of the page
without the stamp. Nobody writes the word "audited". The site compares the digest with the page as it is
now:

- they match: audited as of that commit;
- they differ: it was audited at that commit and requires re-audit;
- the reader left something open: it requires review, and says what;
- no stamp: unaudited, which means nobody has read it.

Any edit after an audit therefore shows at once. There is no flag to flip, so none can be forgotten. The
stamping tool refuses a page that differs from the committed copy, and where the commit is in local
history a test checks that the digest matches it.

As of this post **no design page carries a stamp**. Every one of them says `audit: none`, and the site
shows it. The machinery is built, and the audits have not happened.

## The map

One file declares how the pages relate
([docs-map.mjs](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-docs/src/lib/docs-map.mjs)).
Each design or development page has one row: the subsystem it belongs to, the subjects it owns, and the
pages whose contract it needs. The check refuses a map that contradicts itself or the tree:

- a page without a row, or a row without a page;
- one subject owned by two pages;
- a page that needs a page in a higher component;
- a cycle of needs;
- a module of the code that belongs to no subsystem.

The last one is the link to the code. A new module fails the check until somebody says where it belongs,
even in a change that touches no page.

The sidebar and the table of owners are generated from the map, in commit `e4986adf`. "Required by", and
the pages affected by a change, are functions over the map and are never written down; no page or command
shows them yet. Links between pages are written with empty text and render the title of what they point
at, so a label cannot drift from its target and a dead anchor fails the build.

The map distinguishes a page that needs nothing from a page nobody has read to find out. The first is an
empty list and the second is `null`. Quite a few rows are still `null`, among them the encryption page's.
The two must not look the same, because an audit starts by asking what else has to be true.

## What this does not prove

A numbered rule can be wrong. A map can be consistent and incomplete, because dependencies are declared
by people. A matching digest proves that a page has not changed since somebody looked at it. It does not
measure how well they looked.

Whether any of this helps a reviewer is **to run**. When the audits begin, we would record:

- the time a first audit of a page takes, and the words read, against its older prose version;
- the contradictions found per page, and which of them numbering exposed;
- the share of rules with a test that names them, which is not counted today;
- how many affected pages computed from the map were really affected, and how many were missed;
- the time from a code change that breaks a rule to the page saying so.

To suggest a correction, use the suggestion link on a design page. It opens a form with the page and the
commit already filled in.
