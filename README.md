<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/logo-dark.svg">
    <img src="images/logo-light.svg" alt="Capsule" width="280">
  </picture>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-AGPL--3.0-blue" alt="Licence: AGPL-3.0"></a>
  <a href="https://github.com/Capsulsaurus/Capsule/actions/workflows/ci.yml"><img src="https://github.com/Capsulsaurus/Capsule/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://haiscale.amolven.com/M2/"><img src="https://haiscale.amolven.com/badge/M2.svg" alt="HAI Scale: M2 — Mixed, even split" height="20"></a>
</p>

**Capsule** is an end-to-end encrypted photo library and server, written in Rust. The server stores
ciphertext and holds no key that opens it.

> [!WARNING]
> **Alpha. Do not keep your photos here yet.** There is no stable release, and stored formats may still
> change incompatibly, except those of a
> [local library](https://capsule.justinchung.net/guides/local-library/) from version 4 on.
> Work is limited to the cryptography and storage core until it survives repeated adversarial testing, upgrades
> included. The Apple, Android and web apps and AI features are designed, partly built, and wait behind it.
> An app for Linux imports, shows and culls photos in a local library, and is built from source. Capsule has had no independent security audit.

## What is being built

Photo services usually offer either features computed from your library or privacy from whoever runs the server.
Capsule moves the features to your devices so the server does not need to read anything. The hard parts are the
ones being worked on now:

- **Keys.** Every asset has its own key under an album key, with hybrid classical and post-quantum signatures and
  key agreement ([cryptography](https://capsule.justinchung.net/design/cryptography/)).
- **Durability.** A client is to delete its copy of a photo only once the server has proven that it holds the bytes
  ([durability](https://capsule.justinchung.net/design/transfer/durability/)).
- **Provenance.** Each asset carries a signed history of who imported it and who changed it
  ([provenance](https://capsule.justinchung.net/design/cryptography/provenance/)).
- **Upgrades.** A version mismatch may refuse a write. It must never lose or corrupt data
  ([versioning](https://capsule.justinchung.net/design/versioning/)).

## Security model in brief

- The server sees ciphertext, sizes, timing, account and album identifiers, and signed manifests in the clear.
- Originals and their metadata are **plaintext on your own devices**. Protecting a lost or compromised device is left
  to the operating system's disk encryption.
- A server can withhold data. Clients are designed to detect tampering, rollback of state they have seen and
  substitution, not to force a server to answer.
- Post-quantum primitives come from young implementations that have not been independently audited. The
  [cryptography overview](https://capsule.justinchung.net/design/cryptography/) lists each one.
- What is not defended, and every defence that is designed but missing, is in the
  [threat model](https://capsule.justinchung.net/design/threat-model/).

## How it is built

Capsule has one maintainer, who decides what the system promises, its threat model, its formats and which risks to
accept, and answers for what is merged. Those decisions are recorded in [adr/](adr/README.md). LLM agents write most of
the code and tests, under that direction, and nothing counts as done because its author says so:

- **Contracts come first.** The [design docs](https://capsule.justinchung.net/design/) state what must hold as numbered
  rules, settled before the code. A rule known to be unbuilt says so and names the issue that tracks it.
- **Claims are cross-examined.** Design and code are reviewed against each other, and what does not hold is corrected in
  the open. [One such review](https://github.com/Capsulsaurus/Capsule/pull/1640) traced about 620 rules marked as built
  into the code, corrected the roughly 90 that were false or partial, and filed 13 issues.
- **Tests have to be able to fail.** Unit and property tests, golden vectors and seeded kills of the real client and
  server gate changes to the Rust code. Fuzzing and mutation testing run nightly
  ([testing](https://capsule.justinchung.net/development/testing/)).
- **Attack is the next step.** The [cycle](https://capsule.justinchung.net/development/cycle/) sets agents to use and
  attack the real system in a [sandbox](https://capsule.justinchung.net/development/sandbox/) holding only synthetic
  data, with a program rather than an agent as the judge. It is specified and not yet running.

None of this replaces an independent audit. [AI.md](AI.md) states who answers for what, and what these checks do not
establish.

## Find your way

| Path | What it is |
| --- | --- |
| `capsule-core` | Stateless shared code: cryptography, formats, metadata, media |
| `capsule-library` | The local library: catalog, import, organization, backup |
| `capsule-sdk` | The network path: transfer, sync, peering, app bindings |
| `capsule-app` | What the Rust clients share without a screen: opening, listing, previews, culling |
| `capsule-server` | The server: REST API, blob store, PostgreSQL |
| `capsule-cli` | The `capsule` command line and terminal UI, the reference client |
| `capsule-desktop` | The Linux app, on GTK 4 and libadwaita |
| `capsule-e2e` | End-to-end and kill-anywhere tests over the real binaries |
| `capsule-swift`, `capsule-android`, `capsule-web` | Clients, deferred |
| `capsule-docs`, `adr` | The documentation site, and the decisions behind it |

Start with the [roadmap](ROADMAP.md), [local development](https://capsule.justinchung.net/development/local-development/)
and [CONTRIBUTING.md](CONTRIBUTING.md). Report a vulnerability as [SECURITY.md](SECURITY.md) describes.

## Licence

Capsule is published under [AGPL-3.0-only](LICENSE); third-party notices are in [NOTICE](NOTICE). The copyright
holder, Justin Chung, may also offer it under separate terms, such as those app stores require. Contributions need a
signed [CLA](CLA.md), and any version you receive under the AGPL stays yours under the AGPL.
