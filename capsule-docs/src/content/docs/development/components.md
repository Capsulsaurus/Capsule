---
title: Component Map
description: How the components of the Capsule monorepo depend on each other, from the shared Rust core out to each app and the server
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:a6f142a6432ad9ba017baba81cabfe11e7a1ac0fb20bba4c1d300953f417e017
governs:
  - Cargo.toml
  - capsule-*/Cargo.toml
  - ptpip-rs/Cargo.toml
  - xtask/Cargo.toml
---

Capsule is one repository. A Rust core holds the logic every client shares, each app reaches it
through a binding for its platform, and the server is a separate Rust binary that speaks to clients
only over its REST contract ([](/design/api-surfaces/)).

The failure this shape answers is two implementations of one value. A hash, a seal or a signed encoding computed twice
will one day disagree, and a disagreement between two clients looks to each like corruption
([](/design/threat-model/risks/)). So the values are computed in one crate, and everything else reaches them through a
binding.

## Dependencies

```mermaid title="Components and what each depends on; select one to open its index page"
flowchart TB
  swift[capsule-swift]:::client
  android[capsule-android]:::client
  cli[capsule-cli]:::client
  desktop[capsule-desktop]:::client
  web[capsule-web]:::client
  ffi[capsule-core-ffi]:::accent
  kotlin[capsule-core-kotlin]:::accent
  wasm[capsule-wasm]:::accent
  app[capsule-app]
  sdk[capsule-sdk]
  library[capsule-library]
  core[capsule-core]
  i18n[capsule-i18n]
  ptpip[ptpip-rs]
  server[capsule-server]:::server
  pg[(Postgres)]:::store
  blobs[(Blob store)]:::store
  rawshift[Rawshift]:::external

  swift --> ffi
  android --> kotlin
  web --> wasm
  cli --> app
  desktop --> cli
  app --> sdk
  ffi --> sdk
  kotlin --> sdk
  wasm --> core
  sdk --> library
  sdk --> i18n
  library --> core
  library --> ptpip
  core --> rawshift
  sdk -. REST .-> server
  wasm -. REST .-> server
  server --> core
  server --> i18n
  server --> pg
  server --> blobs

  click swift "/design/apps/"
  click android "/design/apps/"
  click cli "/design/apps/"
  click desktop "/design/apps/"
  click web "/design/apps/"
  click app "/design/apps/"
  click sdk "/design/sdk/"
  click library "/design/library/"
  click ptpip "/design/library/"
  click core "/design/core/"
  click i18n "/design/i18n/"
  click server "/design/server/"
```

An arrow points from a component to what it depends on. A dependency already implied by a longer
path is not drawn (the CLI also links `capsule-library` directly, for example). A test compares the
arrows between crates with their manifests. The dotted arrow is the wire: the SDK's REST client is
generated from the OpenAPI document the server emits, and neither links the other. What crosses the
wire is [](/design/protocol/).

## Data Flow

```mermaid title="Plaintext stays on the client; the server holds ciphertext and a key-free index"
flowchart TB
  subgraph client [Native client]
    core[capsule-core<br/>plaintext, keys, media policy,<br/>sidecars, provenance]:::client
    rawshift[Rawshift<br/>media processing]:::external
    chromahash[Chromahash<br/>LQIP input]:::external
    sdk[Spargen SDK<br/>ciphertext REST]:::client
    core --> sdk
    rawshift --> core
    chromahash --> core
  end
  subgraph server [Kynos server]
    api[Auth and structural validation]:::server
    machines[Upload and sync<br/>state machines]:::server
    pg[(Postgres<br/>key-free index,<br/>sessions and counters)]:::store
    blobs[(Opaque blob store)]:::store
    api --> machines
    machines --> pg
    machines --> blobs
  end
  sdk -- ciphertext only --> api
```

Timeline and tag queries run against the client's local SQLite catalog, and search, face and memory queries will. The
server stores opaque ciphertext plus the minimum key-free index needed for authorization, ordering,
quota, lifecycle and retrieval.

## Components

| Component                                                                                            | Role                                                                                                                                                                                                              |
| ---------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`capsule-core`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-core)                   | Shared logic: keys and encryption, media policy, sidecars and provenance. It opens no file, database or socket. It draws randomness from the OS, and an open MLS group is state in memory that its caller stores. |
| [`capsule-library`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-library)             | A client's local state over the core: the SQLite catalog, the on-disk library and its lock, import scanning and backup file I/O.                                                                                  |
| [`capsule-sdk`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-sdk)                     | The generated REST client wrapped in Capsule's workflows, and the app-facing uniffi namespace (`capsule_sdk`) through which the apps reach the library and core.                                                  |
| [`capsule-app`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-app)                     | What a client written in Rust does with an open library, without a screen: open it, list it, choose a preview, and cull it while an import runs. The CLI and the Linux app use it.                                |
| [`capsule-i18n`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-i18n)                   | Runtime localization for the Rust surfaces, from the strings in the repository's `locales/`.                                                                                                                      |
| [`ptpip-rs`](https://github.com/Capsulsaurus/Capsule/tree/master/ptpip-rs)                           | A pure-Rust PTP/IP initiator for importing straight from a camera ([](/design/import/camera-import/)).                                                                                                            |
| [`capsule-core-ffi`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-core-ffi)           | The one static library an Apple app links, bundling the SDK's and library's uniffi surface.                                                                                                                       |
| [`capsule-core-kotlin`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-core-kotlin)     | The Android library over the SDK's shared object and its generated Kotlin bindings.                                                                                                                               |
| [`capsule-core-swift`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-core-swift)       | A SwiftPM harness proving the Swift bindings work before the app links them.                                                                                                                                      |
| [`capsule-wasm`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-wasm)                   | The browser surface over the core, for share links and guest uploads, and the web client's generated API client.                                                                                                  |
| [`capsule-swift`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-swift)                 | The SwiftUI app for iPhone, iPad and Mac.                                                                                                                                                                         |
| [`capsule-android`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-android)             | The Jetpack Compose app.                                                                                                                                                                                          |
| [`capsule-desktop`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-desktop)             | The Linux app, on the GTK 4 and libadwaita of the system. Its widgets are behind a feature, so a workspace build needs neither. It links a library to an account with the code of `capsule-cli`.                  |
| [`capsule-web`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-web)                     | The web client: share links, guest upload, and an account's albums and counts. It cannot show a signed-in user's photos yet.                                                                                      |
| [`capsule-cli`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-cli)                     | The `capsule` binary and the reference client: every user flow lands here first, except the Linux app's cull screen (:rule[design/clients#G2]). Every command has `--json` ([](/reference/cli/#in-a-script)).     |
| [`capsule-server`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-server)               | The Kynos REST/OpenAPI server, holding ciphertext and a key-free index ([](#data-flow)).                                                                                                                          |
| [`capsule-e2e`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-e2e)                     | End-to-end cases over the real SDK, library and server, wired together the way they ship ([](/development/testing/)).                                                                                             |
| [`capsule-docs`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-docs)                   | This site, including the reference pages generated from the server's and SDK's surfaces.                                                                                                                          |
| [`capsule-test-postgres`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-test-postgres) | The throwaway PostgreSQL the server and end-to-end tests start.                                                                                                                                                   |
| [`capsule-sandbox`](https://github.com/Capsulsaurus/Capsule/tree/master/capsule-sandbox)             | The test sandbox's tool, images and oracle ([](/development/sandbox/)). It depends on no other crate here.                                                                                                        |
| [`xtask`](https://github.com/Capsulsaurus/Capsule/tree/master/xtask)                                 | Repository maintenance tasks.                                                                                                                                                                                     |

Each app's platform contract is [](/design/clients/), and the rules for what may become a shared
library are under [](#dependency-boundaries).

## Dependency Boundaries

Kynos owns HTTP and the Tokio runtime, Spargen generates the client, Rawshift owns decoding and metadata extraction, and
Chromahash is called directly. Each pin carries its reason as a comment in the manifest that declares it.

:::rules[What stays in Capsule]{complete}

C1. Blob storage, resumable upload, provenance, crypto, CRDTs, asset lifecycle and application-state ports live in this
repository.

C2. Every value both sides must agree on (a content address, a seal, a derived key, a signed encoding) is computed by
`capsule-core` and by nothing else (:rule[design/threat-model/risks#L1]).

C3. Every crate comes from crates.io, except the one named in `deny.toml` `[sources]` and pinned to a commit in the
root `Cargo.toml`: Rawshift, whose codecs are unreleased. It returns to a release once there is one.

C4. No reusable infrastructure library is extracted until a stable, product-neutral contract has at least two real
consumers.

:::

## Validation

`capsule-docs/src/lib/component-index.test.mjs` compares the arrows between crates with their manifests. `mise run
deny-check` refuses a source :rule[C3] does not name. :rule[C1] and :rule[C4] are held by review.

## Gaps

- The Swift import hashes with its own hasher, against :rule[C2] (:rule[design/threat-model/risks#R6]).
