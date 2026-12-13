# ADR-0046 — placewise, with a Rust core, is the offline geocoder; names are local-language first

- **Status:** accepted
- **Date:** 2026-12-11
- **Supersedes:** [ADR-0021](0021-reverse-geocoding-is-an-external-offline-project-and-clgeocoder-is-dropped.md)
- **Superseded by:** —
- **Contract:** [Places — Place Names](../capsule-docs/src/content/docs/design/places.md#place-names), [Places — The Geocoder](../capsule-docs/src/content/docs/design/places.md#the-geocoder)
- **Issues:** #989, #1650, amolvenkataraman/placewise#19, justin13888/geocoordinates-rs#385, justin13888/geocoordinates-rs#386

## Context

ADR-0021 made reverse geocoding an external offline project that did not exist yet, cached names per
grid cell, and dropped `CLGeocoder`. It named placewise (`amolvenkataraman/placewise`) as prior art
and rejected it in its form then: Python only, English names only, packs only as GitHub release
assets, and an auto mode that told the host which country was looked up.

An audit on 2026-12-11 ran placewise (data 2026.11.1, five packs) and geocoordinates' bundled
`Gazetteer` (`223a944`) over the same hard points:

| Point                 | `Gazetteer`                    | placewise           |
| --------------------- | ------------------------------ | ------------------- |
| Las Vegas Strip       | Paradise                       | Las Vegas           |
| Toronto Pearson       | Eringate-Centennial-West Deane | Mississauga         |
| Treasure Island, SF   | Chinatown, 4.5 km away         | San Francisco       |
| Lake Ontario offshore | Hamlin NY, 33 km away          | On Lake Ontario     |

A nearest-town answer names a *different* place, so it cannot be the small bundled tier of
[Places N4](../capsule-docs/src/content/docs/design/places.md#place-names), which may show only a broader name. placewise answers from boundaries and
reports how it found each field. But it ran in NumPy, was not bit-identical across platforms, took
4.35 s to its first lookup and peaked at 2.5 GB of memory, and had English names only.

Since ADR-0021 its default download mode became manual and its code became `Apache-2.0 OR MIT`.
Its maintainer has given write access, and the work to give it a Rust core is filed upstream.

## Decision

The geocoder is placewise, with a Rust core (`placewise-pack`, `placewise-engine`, `placewise-search`,
`placewise-store`) that its Python package also runs on. Capsule links the crates and exposes them
through its own FFI. geocoordinates stops doing reverse geocoding.

Names are in the place's local language first. The engine resolves each name along the app's
language chain, then the languages of the place's region from a curated policy (`zh-Hans` in
mainland China, `zh-Hant-HK` and `en` in Hong Kong, `zh-Hant-MO` and `pt` in Macau), then English.

Capsule fetches data packs with its own fetcher over the mirror list in placewise's index:
GitHub releases, a Hugging Face dataset and a Zenodo record. It accepts a pack only under a
hash pinned in the build. Packs are built in public CI from a reviewed lockfile of source
hashes, and carry Sigstore build provenance, so no person holds a signing key.

ADR-0021's other decisions stand:

- per-cell names;
- the cache, never synced or backed up;
- no network on a lookup;
- no `CLGeocoder`;
- a de facto worldview with a neutral label.

## Consequences

- `CLGeocoder` is removed from the Apple client now, with its per-device opt-in and its settings
  keys. No client shows a place name until #989 lands.
- Capsule depends on the placewise epic (amolvenkataraman/placewise#19): the Rust engine and its
  comparison against the Python one, the area lookup, deterministic results on every target,
  multilingual names, the small bundled `world-admin` pack, and mirrored distribution.
- The packs' licences are all attribution-only, but several are not on the
  [Licensing W3](../capsule-docs/src/content/docs/design/licensing.md#model-weights-and-datasets) list yet. #989 admits them and adds an in-app attribution screen.
- `tzf-rs` stays the source of a capture's time zone. The zone is needed at import, before any pack
  is on the device.
- geocoordinates' `reverse` feature never reached a crates.io release, so removing it breaks no one.
  Its CC-BY exception leaves Capsule with the move to 0.15 (#1650).
- Whether a user's own server may mirror packs is left to #989.
