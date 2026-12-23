# ADR-0049 — A rule keeps its label

- **Status:** accepted
- **Date:** 2026-12-22
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Developer docs](../capsule-docs/src/content/docs/design/developer-docs.md)
- **Issues:** —

## Context

[ADR-0041](0041-pages-argue-then-bind-in-rule-blocks.md) numbered rules from 1 without gaps in reading order. So adding a
rule in the middle of a block, removing one, or reordering them renumbered the rest. A link to the old number still
resolved, to a different rule, and every check passed. A rule could also change its meaning with nobody looking at the
pages and the code that relied on it. About 180 citations were plain text that no check could see.

## Decision

A label is permanent. A new rule takes the next free number, and a removed one leaves a retired label that is never used
again. `capsule-docs/rule-lock.tsv` records a digest of every rule. A rule whose text differs from it fails
`check-docs-truth`, which lists everything that cites the rule, until someone accepts the change. A renumbered or reused
label cannot be accepted. A citation is written `:rule[…]` or `:adr[…]`, so all of them can be found. This amends
ADR-0041: numbers no longer follow reading order.

## Consequences

- Labels in a block can read out of order. A page is ordered for its reader, and the number is only a name.
- Fixing a typo in a rule needs an acceptance too. A digest cannot tell a typo from a change of meaning.
- The lock proves that someone was shown the citations. It does not prove they read them.
- Two branches that each add a rule to one block can pick the same number. The lock file conflicts, which is the
  intended signal: the second to merge takes the next number.
- `rule-ledger.tsv` stays as the record of the labels that existed before ADR-0041, and is no longer added to.
