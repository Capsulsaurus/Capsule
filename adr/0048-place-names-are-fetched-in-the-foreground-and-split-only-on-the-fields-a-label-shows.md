# ADR-0048 — Place-name data is fetched in the foreground from public mirrors, and only the fields a label shows split a cell

- **Status:** accepted
- **Date:** 2026-12-20
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Places — Place Names](../capsule-docs/src/content/docs/design/places.md#place-names), [Licensing — Model Weights and Datasets](../capsule-docs/src/content/docs/design/licensing.md#model-weights-and-datasets)
- **Issues:** #989, #1381

## Context

[ADR-0046](0046-placewise-with-a-rust-core-is-the-offline-geocoder.md) chose placewise and left several points to
the work of #989. With its area lookup and data packs available, each could be settled on evidence:

- The area lookup reports about fifteen fields that may differ inside a cell. Most cells of a city straddle on
  something, such as a postcode or a nearby airport, that no label shows.
- The bundled `world-admin` pack has simplified outlines. placewise proves its answers equal to the full pack's
  except within 39.9 m of an outline, so "never a different place" was not quite true.
- The packs use twelve licences, public-domain ones included, and some packs are share-alike (`ODbL-1.0`).
- placewise's index lists mirrors. A user's own Capsule server could be one more.
- Place search needs the query grammar of #1381, which does not exist yet.

## Decision

Only country, first-level region, city, locality and water decide whether a cell straddles. The bundled pack's
40 m tolerance is accepted and stated. Attribution-only packs are admitted by name of licence, and share-alike packs
are refused. Packs are fetched in the foreground, after a confirmation on a metered link, with no credential, and
only from the mirrors in placewise's index. The CLI takes `--language`, and uses `en` when none is given. Place
search moves to #1381.

## Consequences

- Most cells resolve at level 16, so a large library needs few lookups.
- A photo taken within 40 m of a border can show the neighbour's name until the fuller data is installed.
- Where the only fine boundaries are share-alike (China, India, Russia, Algeria and nine more), names stop at what
  the attribution-only packs hold.
- A user's own server learns nothing about regions, and cannot serve someone who reaches no public mirror. Adding it
  later needs a design that hides the choice.
- A large fetch needs the app open. Background transfers can come later without changing the cache.
- Showing names on Android, the attribution screens and the on-device checks are separate work.
