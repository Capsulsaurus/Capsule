---
title: Developer Documentation
description: How a design page is written, checked and audited, and how Capsule's developer surfaces become published reference pages
audit:
  commit: 8cac2c71a7a135d66ea6f01aa4b10a42717b3719
  date: 2026-12-23
  digest: sha256:b4f5070650b486e02a3d0731cebf1bf0b0328d61bd508d7cd57604c9275140ea
governs:
  - capsule-docs/scripts/**
  - capsule-docs/src/lib/**
  - capsule-docs/functions/**
  - capsule-docs/astro.config.mjs
  - capsule-docs/src/content.config.ts
---

Capsule publishes one docs site, built from `capsule-docs/` with Starlight. Two kinds of page live on it. Design pages
are written by hand and bind the code. Reference pages are generated from the code and describe it. This page owns how
each is made. Which developer surfaces exist is [](/design/api-surfaces/#surfaces); the rules server code follows are
[](/development/api-practices/).

## Risk

A stale page is worse than a missing one, because it is confidently wrong and a reader has no way to tell. A design
page goes stale when it copies the code, when it says a planned thing in the present tense, or when an edit slips past
the person who last read it. A reference page goes stale when a person maintains it. Every rule below removes one of
those ways.

## Writing a Page

A design page argues, then binds: the problem, the threat (an adversary) or risk (an accident) it answers, the design with a diagram where there
is a protocol or lifecycle, the rules, failure handling, validation, and gaps. The decision behind a rule goes to
[`adr/`](https://github.com/Capsulsaurus/Capsule/blob/master/adr/README.md) and the story to a blog post, so a page
gives a reason in a sentence or two and moves on.

:::rules[What a page says]{complete}

D1. A page states the contract, not the code. It holds no module list, no copied constant and no line number; code is
shown by embedding the item from its source.

D2. A normative, testable statement is a labelled rule in a rule block. Everything else is prose. A block says whether
it is the whole of its subject.

D3. A rule with no code behind it is marked planned, with the issue that builds it. A page never states a duty for
unbuilt behaviour without that mark.

D4. A page's `governs` frontmatter lists the files whose behaviour it binds, or says why there are none. Module layout
is the code's to decide.

D5. The last section of a page lists its gaps, each a link to an issue.

D6. Every built rule has an entry in the page's Validation section. The entry cites the rule and names a test that
exercises it, or says that the rule is not tested and why no test can reach it. The rules that still have neither are
listed for each page by label, and no label is ever added.

:::

### Code on a Page

| Written                            | Shown                                                           |
| ---------------------------------- | --------------------------------------------------------------- |
| `::source{file="…" symbol="Name"}` | The item as it is in the code, folded, on a line of its own     |
| `:source[Name]{file="…"}`          | The name in a sentence, opening the item on hover, click or tap |
| `<path>.rs::<test_name>`           | The test's name, linked to its line                             |
| `:::background[Title]`             | A folded box marked "?", for what a reader may already know     |

The first three are resolved against the code, so a renamed item or a deleted test fails `check-docs-truth` and the
build. A test's path may be cut to its end while only one file fits.

### Rules and Their Tests

A rule that names no test looks exactly like one that is proven. The Validation section is therefore read by entries,
where an entry is one list item or one table row:

```md
- :rule[K1]: what the test proves. `capsule-core/src/x/tests.rs::the_test`.
- Not tested: :rule[K2], because no test can cut the power.
```

`check-docs-truth` compares the built rules of each page that no entry accounts for with those listed in
`capsule-docs/rule-tests.tsv`. The list has labels and not a count, since a count would let a new rule without a test
take the place of one that got its test. It names a rule that is not on the list. When one on the list has its entry,
`mise run rule-tests-accept` takes it off. The check also refuses a rule declared not tested without a reason, or while another entry names its test.
It proves that a test is named, and never that the test proves the rule: whoever writes the entry reads the assertion.

### Rules and References

A rule is cited by its label, from other pages and from code. So a label has to mean the same thing for as long as
anything cites it, and whoever changes a rule has to see who relies on it.

A page cites a rule as `:rule[design/x#K1]`, or `:rule[K1]` on its own page, and a decision record as `:adr[0033]`. Each
renders as a badge that names its target and shows its text on hover. `capsule-docs/rule-lock.tsv` holds a digest of
every rule, and of every numbered invariant, as it was last accepted.

:::rules[References]{complete}

L1. A label is permanent. A new rule takes the next free number wherever it stands in its block, and a removed rule's
label is retired and never used again.

L2. A rule whose text differs from the lock fails `check-docs-truth`, which lists every page and every code comment that
cites it. `mise run rules-accept -- <page>#K1` records the new text once each of them has been read.

L3. A renumbered or reused label cannot be accepted. The page has to change.

L4. A citation whose target does not exist fails the build, and so does a rule or a decision record cited as plain text
or by a hand-written link.

L5. A rule's planned mark, its line breaks and its place on the page are not part of its digest: none of them changes
what it asks for.

:::

:rule[L2] proves that the citations were shown, not that they were read.

### Implementation Status

Status belongs to a rule, because one page usually holds built and unbuilt rules side by side. A rule with no mark is
built. A rule marked _planned_ is not, and links its issue. The number of built rules on a page is computed from those
marks and never written down.

### Page Status

Maturity says whether the text is settled. It is independent of whether the code exists.

| `maturity`  | Meaning                                                              | Audit                 |
| ----------- | -------------------------------------------------------------------- | --------------------- |
| `draft`     | Work in progress. Not a contract; nothing may be built on it.        | Must be `audit: none` |
| `tentative` | A proposed contract waiting for the owner's decision. It may change. | Must be `audit: none` |
| _(absent)_  | Stable: the contract, open to audit.                                 | Computed as below     |

### Audit Status

An audit is a person reading a page and deciding whether to stand behind it. What is recorded is which text they read
(the commit, the date and a digest of the page) and, when they did not approve it, what is still open. The status a
reader sees is computed by comparing that digest with the page as it is now, so an edit after an audit shows at once
and nobody has to remember to flip a flag.

| Status            | What it says                                                                                      | Recorded as                           |
| ----------------- | ------------------------------------------------------------------------------------------------- | ------------------------------------- |
| Audited           | Read and approved, and nothing has changed since.                                                 | A stamp                               |
| Requires re-audit | The text was approved, but not as it stands: it changed, or it was split out of an approved page. | A stamp, or `split-from`              |
| Requires review   | Read, and approval withheld: something changed or is undecided, and it needs another pass.        | A stamp with `review`, which says why |
| Unaudited         | Nobody has read it.                                                                               | `audit: none`                         |

Requires review is not Tentative. Tentative describes the text: it is a proposal. Requires review describes the
reading: the page is the contract, and the reader is not satisfied with it yet.

A stamp also pins a **basis**, a digest of the rules on the pages this one needs. A rule that changes there asks for a
re-audit here. A sentence reworded there does not.

:::rules[Audits]{complete}

A1. Every authored page carries `audit`: `none`, which says it has never been read, a stamp, or the audited page it was
split from. A splash page may leave it out, and a generated page carries none because it tracks its artifact.

A2. A page with a `maturity` shows that instead of an audit status and is left out of every audit count.

A3. A stamp is the auditor's, written with `mise run audit-docs -- <page>` after reading the page as committed, and with
`--review "<what is open>"` when they do not approve it. The tool refuses a page that differs from HEAD, so the pinned
commit always holds the text that was read.

A4. `test-docs` fails on a missing or malformed field. Where the commit is in local history, it checks a stamp's digest
against that commit's copy, and that a split page came from a page audited there.

A5. Every page that is not audited is published and badged in the navigation ([](/development/visual-language/#docs-site)).

A6. Whoever splits an audited page gives each new page `split-from`, naming the old page and a commit at which it was
audited. New text that was in no audited page is `audit: none`.

:::

## Rules

These govern the reference pages. The important one is the first: it keeps the docs build free of every other
toolchain, and so free of their failures.

:::rules[Generated reference]{complete}

R1. Artifacts cross the boundary, not toolchains. The CI `docs` job installs bun alone, and reads small committed,
machine-readable artifacts that each surface's own gate emits. It never runs cargo, uniffi or wasm-bindgen. The `docs`
path filter lists every artifact the build reads.

R2. Reference pages are generated, never written. Under `/reference/` the only hand-written prose is one overview per
section. A wrong page is fixed at its source (a doc comment, a `clap` `about`, a schema description) and regenerated.

R3. Every artifact has a check that fails on drift, run in the required CI gate of the toolchain that owns it, never
in the docs gate. A local docs run warns about a stale artifact and never fails for one.

R4. [](/reference/metadata/) is generated from the sidecar's Rust types and their doc comments. The artifact carries
the SHA-256 of every file it came from, and the docs build refuses one older than the code.

R5. A generator that emits Starlight pages is used over a renderer that mounts its own app, which would escape search,
the link validator and the theme. Generated pages never decide navigation order.

R6. The server holds no key, so there is no try-it panel: one would teach that the API accepts plaintext. Executable
examples live where sealing happens, in SDK doctests and CLI transcripts.

:::

## Surfaces

| Surface          | Artifact                                     | Drift gate                         | Pages                                                    |
| ---------------- | -------------------------------------------- | ---------------------------------- | -------------------------------------------------------- |
| REST             | `capsule-server/openapi.json` (OpenAPI 3.2)  | `openapi-check-kynos`              | [](/reference/api/)                                      |
| CLI              | `capsule-cli/cli-surface.json`               | `cli-surface-check`                | [](/reference/cli/)                                      |
| Swift and Kotlin | `capsule-sdk/bindings-surface.json`          | `gen-bindings --check` (Rust gate) | [](/reference/sdk/swift/), [](/reference/sdk/kotlin/)    |
| Browser          | `capsule-wasm/wasm-surface.d.ts`             | `wasm-surface-check` (web gate)    | [](/reference/sdk/wasm/)                                 |
| Sidecar schema   | `capsule-core/metadata-schema.json`          | `metadata-schema-check`            | [](/reference/metadata/)                                 |
| Rust crates      | rustdoc, rendered from master, not committed | `doc-check-rust`                   | [rustdoc](/rustdoc/), mapped by [](/reference/sdk/rust/) |

The binding dump is this repository's own format, because uniffi offers no stable description of a namespace. It
also carries each language's hand-written platform adapters, and fails when one is missing. The browser digest is the
caller-facing half of the file wasm-bindgen emits. Rustdoc is the one exception to :rule[R5]: the workspace is
`publish = false`, so docs.rs never builds it, and it is published to GitHub Pages on each push to `master`. The
generated REST client (`capsule_sdk::rest`) is not a reference surface: REST is documented once, as its OpenAPI pages.

## Information Architecture

- `/reference/`: one row per surface, with its artifact and drift gate.
- `/reference/api/`: the REST overview, the generated conventions page (the document's own
  description), then one generated page per endpoint family.
- `/reference/cli/`: `capsule(1)`.
- `/reference/sdk/`: the Rust page (hand-written, linking into rustdoc), then the generated Swift,
  Kotlin and browser pages.
- `/llms.txt`: the [llms.txt](https://llmstxt.org) entry point for LLM agents, linking plain-text
  bundles of the same pages: `/llms-full.txt`, `/llms-small.txt`, and one `/_llms-txt/<set>.txt`
  per topic set curated in `capsule-docs/src/lib/llms-sets.mjs`. Generated from the pages at
  build time, in every version.

## Hosting and Versions

- **One domain.** Cloudflare Pages builds every push through its Git integration, so no deploy
  credential lives in the repository. `master` is the production deployment.
- **The root is the newest release.** An unversioned page redirects, temporarily, to the newest
  release that has it, else to `master`'s copy, so a link with no version in it never dies. Until
  there is a release, `master` itself is served at `/`.

  | URL                              | Before a release | After                               |
  | -------------------------------- | ---------------- | ----------------------------------- |
  | `/…`                             | `master`         | the newest release, else `/v/dev/…` |
  | `/v/X.Y/…`                       | `/…`             | release X.Y                         |
  | `/v/X.Y.Z/…`                     | `/…`             | `/v/X.Y/…`                          |
  | `/v/latest/…`                    | `/…`             | the newest release                  |
  | `/v/dev/…`                       | `/…`             | `master`, labelled Unreleased       |
  | a version newer than any release | `/…`             | `/v/dev/…`                          |

- **Rustdoc** is too large for Pages (22k files, one over 25 MiB), so GitHub Pages hosts it,
  from `master` only. Production serves it under `/rustdoc/` through a Pages Function.
- **One deployment per release.** A release freezes its docs as the branch `docs/vX.Y`, built
  with base `/v/X.Y/` and served by production under that path. A patch release moves the same
  branch forward; nothing older is rebuilt, so each build is one version's size. The branch is
  written only by the release workflow: the next patch's tree replaces any other commit's changes.
  A pre-release freezes nothing.
- **A frozen copy stays in its version.** Its links are rebased, its repository links name the
  release's tag (the roadmap excepted), and it offers no edit link. The blog is not versioned and
  is always `master`'s. A page that says nothing is released marks that paragraph
  `pre-release-only`, and `check-docs-truth` refuses a release while a marker is left.
- **A release appears when it is deployed.** `versions.json` records a release before its docs
  exist, so `/versions.json` serves only the recorded versions whose deployment answers, and until
  then the version's URLs show `master`'s docs. The release workflow fails if it never answers.
- **The switcher and the banner** read `/versions.json` from production at runtime, so an old
  version lists the releases after it and says it is old. Switching keeps the page when it exists
  in the target version.
- **`capsule docs`** and the release notes link the exact version.
- **Search engines** index the newest release; every older one and `/v/dev/` are `noindex`.
- **What is published is verified.** Production builds only `master`, which takes only commits
  whose `CI / required` passed, so every artifact a published page reads has passed its gate.

The URL layout is `capsule-docs/src/lib/docs-version.mjs`; `capsule-docs/src/lib/docs-router.mjs`
carries it out.

## Why Not Dokka

The Kotlin page is laid out after Dokka (summary tables, member rows that link to
themselves, the documented types a signature names) but rendered by the generator, for four
reasons:

- **Toolchain.** Dokka reads the sources against a resolved Gradle classpath. The bindings are
  gitignored uniffi output, so the docs build would need Gradle, a JDK, cargo and uniffi, which
  breaks the first rule.
- **Chrome.** Its HTML is a site of its own, outside search, the link validator, the theme and
  the version switcher. Its own templates can be overridden, but it stays a second site. Its
  Markdown and Javadoc outputs are still alpha.
- **Noise.** It documents every public declaration in the generated file, uniffi's converters
  and buffers included, and `@suppress` cannot be added to a file nobody writes.
- **No gain in prose.** uniffi copies Rust doc comments verbatim, so Dokka would publish the
  same rustdoc paths (`Self::open`, `crate::ffi::…`). The generator resolves them to entries
  on the page instead.

The toolchain and chrome reasons hold for DocC and the Swift page too.

## Failure handling

A reference artifact older than the code fails its owner's gate, so it cannot merge. A page whose metadata tables are
older than the types stops the docs build. A release whose docs never answer fails the release workflow. A page that is
wrong in prose fails nothing: that is what the audit is for.

## Validation

- Rule syntax: `capsule-docs/scripts/rules.test.mjs`. The rule lock: `capsule-docs/scripts/rule-lock.test.mjs`.
  Citations: `capsule-docs/src/lib/remark-references.test.mjs`. Code on a page: `capsule-docs/src/lib/remark-code.test.mjs`. Audit stamps: `capsule-docs/scripts/page-audit.test.mjs`.
- The entries of a Validation section and the list of rules without one: `capsule-docs/scripts/rule-tests.test.mjs`. An entry names a Rust,
  Swift or Kotlin test, so the rules of this page, which are tested in JavaScript, are still listed.
- `mise run check-docs-truth` proves every linked file, anchor, route, rule, embed and `governs` entry exists.
- `mise run check-docs` formats, lints, tests and builds the site.
- Version routing: `capsule-docs/src/lib/docs-router.test.mjs`. Generation: `capsule-docs/scripts/gen-reference.test.mjs`.
- No check proves the prose is right.

## Gaps

Per-endpoint lifecycle metadata in the OpenAPI document (stability, permission, changelog) is not designed. The docs
are English only until v1
(:adr[0040]).
