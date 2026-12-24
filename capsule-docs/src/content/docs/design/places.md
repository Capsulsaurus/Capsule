---
title: Places
description: The map of a library and the names of its places, computed on the device and never sent anywhere
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:49d9d6b5a66398aac053adbb768a43e7e4c487a0a4fe94669db79dd671585f36
  basis: sha256:0d0484d629bf2cf9f9b993fcb09aea499032916d9a637995bb07ee4f99f50869
governs:
  - capsule-core/src/domain/location.rs
  - capsule-library/src/db/location.rs
  - capsule-library/src/lifecycle/locate.rs
  - capsule-library/src/db/place_name.rs
  - capsule-library/src/lifecycle/places.rs
  - capsule-library/src/places.rs
  - capsule-library/src/places/datasets.rs
  - capsule-sdk/src/places.rs
---

**The location index and the place names are built, and the CLI is the only client that uses all of it**: `library list --near` and `--bbox` read the index, `places names` resolves the names and `show` prints one. From the small bundled dataset a name is a country and its region; `places fetch` gets the larger ones, which add the city. The map is not built ([#988](https://github.com/Capsulsaurus/Capsule/issues/988)): the Apple map shows mock data, and Android has none. The Apple viewer names a photo's place when it is built with the Rust core, from the bundled dataset until the app can fetch more; Android shows no name ([#1703](https://github.com/Capsulsaurus/Capsule/issues/1703)). Places is the map of a library and the names of where its photos were taken. Coordinates are encrypted metadata, so the server cannot compute either, and everything here is derived on the device.

## Threat

Where a person's photos were taken says where they live. The server must learn none of it, and neither must a geocoding service.

**A map discloses something all the same.** Its tiles come from a provider, Apple or Google, which learns the area and zoom the user looks at, with whatever its SDK attaches: on Android the app's API key and the Play services device identity. Zooming into photos of home tells the provider roughly where home is. It never receives a photo's coordinates, a count, a cluster or a name.

## Design

One grid serves everything: Web Mercator (EPSG:3857) tiles, addressed by level and Z-order integer. Every target renderer draws it, so a cell is a fixed number of pixels at every latitude, and all assets in a cell form one integer range.

```mermaid title="From location to map"
flowchart LR
    side["Effective location"]:::store --> idx["Location index,<br/>leaf cell"]:::client
    idx --> pyr["Cell pyramid"]:::client
    pyr --> merge["Merge per block"]:::client
    merge --> draw["Native renderer"]:::accent
    idx --> name["Offline geocoder,<br/>per cell"]:::client
    name --> cache["Place-name cache"]:::store
```

:::rules[Boundaries]{complete planned="#988"}

A1. An index row, a cluster, a cell and a viewport are never synced or sent, and no server endpoint for places exists. The web client clusters in the browser over the locations it decrypts, and shows no map while it holds no keys.

A2. All clients run the same Rust for clusters in a region at a zoom, a cluster's assets and the library's bounds. The CLI has each with `--json` first.

:::

## The Location Index

:::rules[Location index]{complete}

I1. There is one row for each asset that is live, not hidden and has an effective location: its id, the location in WGS-84, whether that is approximate (a GCJ-02 location has no exact inverse), its leaf cell and its effective capture time. Hidden and trashed assets are absent, so a map never shows them. A stored location that is out of range has no row either, because it has no place.

I2. The leaf level is 18, about 153 m at the equator. A location beyond ±85.05112878° latitude takes the edge row and keeps its real coordinate everywhere else. It is never dropped.

I3. Normalization and gridding use pure-Rust `libm`, so every target assigns a location to the same cell bit for bit.

I4. A query reads the cells that can hold a match and then tests each candidate's coordinates, so its answer is exactly what reading every sidecar would give. Longitudes 180 and −180 are one meridian, and a pole is in a box at any longitude.

I5. An index row changes in the transaction that writes the asset's catalog row, and a rebuild reproduces the same rows. When the workspace opens, every row is compared with its sidecar and repaired where they differ, because a crash can fall between writing a sidecar and writing the catalog. That is also how a catalog from before the index gains one.

:::

## Clusters per Zoom

:::rules[Pyramid]{complete planned="#988"}

P1. For each level 0 to 18 the catalog keeps one row per occupied cell: its count, the sum of its assets' unit vectors in fixed point (2⁻³⁰), and its key asset, the newest capture with ties to the lower id. Vector sums are exact, reversible and independent of order, and stay correct at the antimeridian and the poles.

P2. Every change to an asset updates its index row and its cells' rows in the same transaction as the sidecar's projection. A key asset that leaves is replaced by a range scan.

P3. A rebuild reproduces the same rows. On open, the level-0 count is checked against the index, and a mismatch rebuilds.

P4. Up to zoom 16 a query reads the pyramid at zoom + 2, cells of 64 px. Above that it clusters exact coordinates in the viewport on demand.

:::

:::rules[Merging]{complete planned="#988"}

M1. Cells merge only inside their 8 × 8 block. In order of count, then cell id, each unvisited cell absorbs those whose centroid is within 64 px. A block's clusters are therefore a function of that block alone, and panning never moves a pin. Two pins on either side of a block edge stay separate.

M2. A cluster carries its id (the level and its lowest absorbed cell), count, centroid, bounds and key asset, and is approximate if any member is.

M3. A query asks for the blocks that cover the viewport, as two ranges when it crosses the antimeridian, and returns at most 4,096 clusters.

M4. Two devices with the same synced state show the same clusters at the same viewport and zoom, whatever draws them ([](/design/clients/#map-renderer-port)).

M5. A map of an album, a smart album or a search groups the rows of its scope on demand, remembered until the catalog changes. An album's place summary is its top three place names, by asset count.

:::

### Datum and Basemaps

:::rules[Datum]{complete planned="#988"}

U1. Clusters are computed in WGS-84 and placed in the datum the renderer declares. WGS-84 to GCJ-02 is computed forward. A GCJ-02 location on a WGS-84 basemap is marked approximate.

:::

### Budgets

| Measure                                  | Target, 1,000,000 geotagged assets | Measured                                              | Target, 5,000,000 geotagged assets |
| ---------------------------------------- | ---------------------------------- | ----------------------------------------------------- | ---------------------------------- |
| Clusters for any viewport (p95, warm)    | < 16 ms                            | not built                                             | < 100 ms                           |
| Index and pyramid on disk                | < 64 MiB                           | **83 MiB**, the index alone                           | < 320 MiB                          |
| One edit's update                        | < 2 ms                             | 1.5 ms p50, **2.3 ms** p95                            | < 2 ms                             |
| Full rebuild                             | < 60 s                             | 37 s, the index alone                                 | < 5 min                            |
| First full place-name pass, bundled data | < 10 min                           | not measured; 70 s for 48,001 cells at 100,000 assets | < 30 min                           |

Bold is a missed target ([#1819](https://github.com/Capsulsaurus/Capsule/issues/1819)). The harness, build and machine are those of [](/design/search/#budgets). The place-name pass at 1,000,000 assets did not finish: the sidecars held in memory left too little for it, and the system stopped the run.

### Renderers and Basemap Privacy

Native code only draws: MapKit on Apple platforms and, at first, the Google Maps SDK on Android (:adr[0022]). Clusters and pins are local overlays.

:::rules[Basemap privacy]{complete planned="#988"}

T1. Maps are on by default, under a per-device setting that is never synced. Before the first tile is requested on a device, a one-time notice names the provider, says that tiles reveal the area and zoom and never a photo's coordinates, a count or a place name, and links to the setting. Dismissing it loads the map.

T2. With maps off, or no usable renderer, no renderer is created and no tile requested. Places is then a list by name and count, the info page shows the name and coordinates, and clusters, names and search keep working.

T3. A renderer whose tiles are on the device discloses nothing and skips the notice.

:::

## Place Names

A name belongs to a cell of about 600 m and not to an asset, so a library of 100,000 photos needs a few thousand lookups. Names come from an offline geocoder, placewise (:adr[0046], :adr[0048]).

:::rules[Resolving names]{complete}

N1. The geocoder answers a level-16 cell as uniform, one place for the whole cell, or straddling. A straddling cell is resolved again at levels 17 and 18, and a straddling leaf per asset at its exact location, so a border town is named correctly. Only the fields a name is made of decide this: country, first-level region, city, locality and water. A postcode or a park that changes inside a cell does not split it. A cell in the grid's first or last row reaches to the pole (:rule[I2]), so it always counts as straddling. On the water the name is the water's own, with no city.

N2. The job runs over distinct occupied cells, in idempotent batches that resume at the first unresolved one, with typed progress, under the power and thermal gates of AI work ([](/design/ai/#model-batching)). New and moved locations enqueue their cells in the projection's transaction.

N3. A missing dataset leaves a name absent and never guessed. The client shows coordinates, and the job retries when a dataset appears.

N4. Every entry records its dataset version, and an update re-resolves lazily. Devices with one version and language show the same names. A device with only the small bundled dataset shows an ancestor of the full name, with one exception: its outlines are simplified, so within 40 m of a border it can name the neighbour.

N5. Names render in the app's language, falling back along its chain ([](/design/i18n/#language-and-region)), then to the languages of the place's own region in the geocoder's order, then to English. The CLI has no app language: it takes the languages in order as options, and uses English when given none. In mainland China the local name is Simplified Chinese; in Hong Kong it is Traditional Chinese, then English; in Macau Traditional Chinese, then Portuguese.

N6. `CLGeocoder` is not used, since it sends each coordinate to Apple and answers differently on each device. The offline geocoder is the only source of names on every platform.

N7. A lookup never opens a network connection. A dataset is accepted only under a hash pinned in the build, and is fetched whole or as regions the user picks, never in response to a lookup. Only the datasets a name is made from are offered, so no parks, postcodes or landmarks. Capsule fetches it itself, trying the mirrors the geocoder's index lists in order, so no single host is needed.

N8. A fetch runs in the foreground, and on a metered link only after the user confirms it. It carries no session or other credential, because a mirror belongs to someone else. The user's own server is not a mirror: it would learn which regions the user picked, which is close to where they have been.

N9. Every installed dataset's attribution is shown from the dataset itself, so the list is always of what is installed. A share-alike dataset is refused (:rule[design/licensing#W3]).

:::

### The Datasets

One data release is pinned in each build: `capsule-library/src/places/datasets.json` holds every file's size and SHA-256, the mirrors and the credits. `cargo run -p xtask -- place-datasets <index-v3.json>` writes it from the release's own index and leaves out what :rule[N7] and :rule[N9] refuse. Check the release's Sigstore attestation first, because the build trusts these hashes from then on.

The files are kept in the device's data directory, outside every library, so all libraries share them. Each is written to a partial file, resumed after an interruption from any mirror, and renamed into place once its hash matches. When an app update pins a new release, the old files stay in use until the new world dataset is whole, and are then removed. A name's dataset version covers the release, the set of files and the geocoder's version, so fetching another file resolves the names again.

### The Cache

:::rules[Cache]{complete}

C1. Names are in a catalog table keyed by cell, or by asset for a straddling leaf, with the dataset, its version and tier, and the language.

C2. They are never written to a sidecar, since a name is a function of location and dataset and not something the user said. They are never synced, backed up or sent, and dropping the table re-derives them offline.

C3. Hidden and trashed assets are not cached, and a cell's names go with the last visible asset in it, so a place word can miss one inside the Hidden view. This is accepted.

:::

### Place Search

:::rules[Place search]{complete}

H1. `near:` and free-text place words look in the cache, then `near:` in the geocoder's offline forward index, which only a fetched pack has. The place becomes a centre and a radius of 1 km to 500 km from its extent. A place in the cache that no pack finds, or that is larger than such a circle, as a country is, becomes the box around the photos named after it. Search freezes either into the predicate, so a saved search does not depend on the dataset.

:::

## The Geocoder

The geocoder is [placewise](https://github.com/amolvenkataraman/placewise): boundary-based offline naming from open data, with a Rust core that its Python package also runs on ([epic](https://github.com/amolvenkataraman/placewise/issues/19)). Capsule links its crates and reaches them through its own FFI. Its data packs are built in public CI from a reviewed lockfile of source hashes, carry Sigstore provenance, and come from the mirrors its index lists.

What Capsule relies on is :rule[N1], :rule[N4], :rule[N5] and :rule[N7]: an answer for a whole cell or a report that the cell straddles a boundary; a small bundled pack that gives a broader name, right to within 40 m of a border; names in the place's own languages; and lookups with no network.

## Validation

For the location index:

- Cells, pinned and run on x86_64 and arm64: `capsule-core/src/domain/location/tests.rs::location_cells_are_identical_on_every_target`.
- Answers equal to brute force, dense at the antimeridian, the poles and China: `capsule-library/src/lifecycle/locate/tests.rs::the_index_equals_brute_force`.
- Edits, hiding, trash, purge and rebuild: `capsule-library/src/lifecycle/locate/tests.rs::every_edit_keeps_the_index_in_step_and_a_rebuild_reproduces_it`.
- Rows a crash left stale, repaired when the workspace opens: `capsule-library/src/lifecycle/locate/tests.rs::reopening_repairs_rows_that_disagree_with_the_sidecars`.

For the place names:

- Cells, straddling and the edge rows: `capsule-library/src/lifecycle/places/tests.rs::a_straddling_cell_is_descended_to_the_asset`.
- Per-cell names equal to per-asset names, along borders, coasts and the antimeridian: `capsule-library/src/lifecycle/places/tests.rs::per_cell_names_equal_per_asset_names`.
- A pass stopped midway: `capsule-library/src/lifecycle/places/tests.rs::a_pass_stopped_midway_resumes_at_the_first_unresolved_cell`.
- Edits, and hidden and trashed assets: `capsule-library/src/lifecycle/places/tests.rs::an_edit_forgets_the_old_place_and_queues_the_new_one` and `hidden_and_trashed_assets_are_not_cached`.
- No name in a sidecar or a backup: `capsule-library/src/lifecycle/places/tests.rs::a_name_reaches_no_sidecar_and_no_backup`.
- Fetching over a loopback mirror: the resume, a mirror that is down, wrong or without ranges, the metered refusal, and no header that names the user: `capsule-sdk/src/places/tests.rs`.
- What is offered, held, in use and credited: `capsule-library/src/places/datasets/tests.rs`.
- The bindings the apps use, with every refusal an app has to word: `capsule-sdk/src/ffi/places/tests.rs`.
- Place search: `capsule-library/src/lifecycle/search/tests.rs::a_place_word_becomes_the_place`, and against real packs, by hand, `capsule-library/src/places/tests.rs::a_fetched_pack_finds_places_by_name`.
- No network: `capsule-cli/tests/places_offline.rs` runs the CLI under a kernel filter that kills it when it asks for an internet socket. It runs on Linux only.

The rest is untested. The tests to write: the pyramid equal to a rebuild after any sequence of changes; golden clusters at three zooms, and pans that change no kept block; no hidden or trashed asset in a cluster, count or list; and no name in a sync payload.

## Gaps

The pinned release lists one mirror, GitHub, so a fetch depends on that host for now (:rule[N7]). The client already tries several in order.

The CLI cannot tell whether its connection is metered, so it states the size and asks before every fetch (:rule[N8]). A pass runs only when the user starts it from the CLI, which applies no power or thermal gate (:rule[N2]). No client runs one in the background yet: the pass takes a callback where one would, and the bindings do one batch per call. Over the bindings the app reports the link and whether it is in the foreground, and a fetch is refused from that report.

Clusters [#988](https://github.com/Capsulsaurus/Capsule/issues/988), showing names in the apps [#1703](https://github.com/Capsulsaurus/Capsule/issues/1703), missed budgets [#1819](https://github.com/Capsulsaurus/Capsule/issues/1819).
