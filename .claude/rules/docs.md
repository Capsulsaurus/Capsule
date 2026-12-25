---
paths:
  - "capsule-docs/**"
  - "adr/**"
  - "ROADMAP.md"
  - "CONTRIBUTING.md"
  - "AGENTS.md"
  - ".claude/rules/**"
---

# Documentation, ADRs and agent rules

## Rules

### What a page is

- A design page argues, then binds. Order: the problem, its threat (an adversary, under `## Threat`) or risk (an accident, under `## Risk`), the design in prose (with a diagram where there is a protocol or lifecycle), the rules, failure handling, validation (named tests, or what is untested), gaps (issue links only). Aim for 60 to 200 lines, and split a page that has two subjects.
- Write for a security-minded reader who has never seen the project. Short sentences, one idea each. A reason sits beside the rule it supports, in a sentence or two; the options rejected go to [`adr/`](../../adr/README.md), the story to a blog post.
- A list is one of three things: a rule block, a procedure in order, or a closed enumeration that says it is closed. Do not append a bullet to a list that says none of these: find the rule or sentence it changes.
- No module lists, copied constants, structs or tables of code values, `file:line` citations, slice ids, issue archaeology, dated status notes or competitor comparisons. Show code with `::source{file="…" symbol="…"}`, data with a generated block, everything else with a link.
- Claim nothing the code does not do. Public copy (README, landing page, guides) claims only what works now, says what does not, and never says a feature "will".

### Rules on a page

```md
:::rules[Album keys]{complete}

K1. One normative, testable statement, and its reason.

K2 (planned #1357). Unbuilt behaviour always carries its issue.

:::
```

- A block is `{complete}` or `{open="what is missing"}`. Labels are one or two letters and a number. A label is permanent: a new rule takes the next free number, wherever it stands in the block, and nothing is renumbered to close a gap or restore an order. A nested `K1.1` is a true sub-case. A blank line surrounds every rule.
- Only a normative, testable statement has a label. Explanation is prose.
- Cite a rule as `:rule[K1]` on its own page and `:rule[design/x#K1]` from another, and a decision record as `:adr[0033]`. Never as a hand-written link or plain text.
- `capsule-docs/rule-lock.tsv` holds what each rule said when it was accepted. After changing one, run `mise run check-docs-truth`, read every page and comment it lists, fix those that no longer hold, then run `mise run rules-accept -- design/x#K1`. For a removed rule add `--retired "<where it went>"`. Never accept without reading.
- Every built rule has an entry in its page's `## Validation`: a list item or table row that cites it as `:rule[K1]` and names a test as `path/to/file.rs::test_name`, or `- Not tested: :rule[K1], because <why no test can reach it>.` Open the test and find the assertion first. `capsule-docs/rule-tests.tsv` lists the rules still without one, and `mise run rule-tests-accept` takes off those that have one by now. Never add a label by hand.
- `invariant N` numbers on Versioning, Transfer and Validation are cited from code and never renumbered.

### Pages and code

- Every design and development page has `governs:` in its frontmatter: the files whose behaviour it binds, or `none # why`. Update it when code moves. `mise run docs-for -- <paths>` and `--diff <base>` print the pages a change answers to: run it before changing code, and again before opening a pull request.
- A change to behaviour changes its page in the same pull request, the planned marks included: when the code lands, the mark goes.
- A standard or term links itself on first mention from `capsule-docs/src/lib/terms.mjs`, and a library from `library-links.mjs`. Add it there, never by hand on a page, unless it is an ordinary word.
- `audit` is the maintainer's: an agent stamps a page only when the maintainer says they read it, and never sets one back to audited. A page split out of an audited one gets `split-from` and the commit it was audited at; other new text is `audit: none`.
- `mise run check-docs-truth` proves names: links, routes, rules, embeds, `governs`. No check proves the prose is right.
- The generated `/reference/` pages are build output of `capsule-docs/scripts/gen-reference.mjs`; edit the committed surface file or the hand-written overview. `/reference/metadata/` comes from the sidecar's Rust types: edit those and run `mise run metadata-schema`.

### Agent rules

- `AGENTS.md` holds only what applies everywhere. A rule that governs one directory goes in a `.claude/rules/<area>.md` whose `paths:` globs scope it.
- A rule file never lists which page covers which module: `docs-for` answers that.
- The `agent-rules` check fails a rule without `paths:`, a glob that matches no tracked file, and a component directory with no rule scoped to `<dir>/**`.

## Docs

Follow:

- [Developer docs](../../capsule-docs/src/content/docs/design/developer-docs.md) — how pages, reference and their gates work.
- [Principles](../../capsule-docs/src/content/docs/design/principles.md).
- [`adr/README.md`](../../adr/README.md) — what goes in an ADR rather than a design doc.

Keep current:

- `capsule-docs/endpoint-census-allowlist.txt` — every row carries its reason; remove rows that no longer apply.
- `capsule-docs/src/lib/docs-map.mjs` — a page added, renamed or re-scoped changes a row here. `UPDATE_MAP=1 bun run test` rewrites what is generated from it.
- `capsule-docs/src/lib/llms-sets.mjs` — when a guide, design doc or reference section is added, renamed or moved.
