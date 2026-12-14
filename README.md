<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="images/logo-dark.svg">
    <img src="images/logo-light.svg" alt="Capsule" width="280">
  </picture>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-AGPL--3.0-blue" alt="Licence: AGPL-3.0"></a>
  <a href="https://github.com/Capsulsaurus/Capsule/actions/workflows/ci.yml"><img src="https://github.com/Capsulsaurus/Capsule/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
</p>

**Capsule** is an end-to-end encrypted photo library and server, written in Rust. The server stores
ciphertext and holds no key that opens it.

> [!WARNING]
> **Pre-alpha. Do not keep your photos here yet.** Nothing is released, and stored formats will still change.
> Work is limited to the cryptography and storage core until it survives repeated adversarial testing, upgrades
> included. The native apps, image rendering and AI features are designed, partly built, and wait behind it.
> Capsule has had no independent security audit.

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

## What works today

The [design docs](https://capsule.justinchung.net/design/) state each contract as numbered rules, and mark every rule
that is not built with the issue that tracks it. The table is generated from those marks. A rule is marked
built by whoever wrote its page, and no check proves it: attacking those marks is what the current phase is for.

<!-- status:begin -->

| Part | Rules built | Rules planned |
| --- | ---: | ---: |
| Cryptography | 156 | 142 |
| Metadata | 48 | 65 |
| Media | 20 | 40 |
| Intelligence & Alerts | 27 | 40 |
| API & Networking | 57 | 23 |
| Identity | 82 | 70 |
| Transfer & Sync | 174 | 113 |
| Sharing | 42 | 20 |
| Federation | 60 | 7 |
| Local Storage | 33 | 28 |
| Import & Export | 40 | 58 |
| Organization & Recovery | 91 | 166 |
| Server Storage | 85 | 41 |
| Server Access | 48 | 26 |
| Moderation | 18 | 9 |
| Server Runtime | 0 | 7 |
| Network Path | 9 | 2 |
| Peering | 44 | 10 |

<!-- status:end -->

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

One person decides the design; LLM agents do most of the implementation, testing and review. That only works if the
evidence does not depend on trusting either of them, so the project runs as a
[cycle](https://capsule.justinchung.net/development/cycle/): refine the design, implement it with tests, then have
agents use the real CLI and server as people would, and attack them, in a
[sandbox](https://capsule.justinchung.net/development/sandbox/) of virtual machines with no real data in it.
The sandbox is specified and not yet built. [AI.md](AI.md) states who answers for what.

## Find your way

| Path | What it is |
| --- | --- |
| `capsule-core` | Stateless shared code: cryptography, formats, metadata, media |
| `capsule-library` | The local library: catalog, import, organization, backup |
| `capsule-sdk` | The network path: transfer, sync, peering, app bindings |
| `capsule-server` | The server: REST API, blob store, PostgreSQL |
| `capsule-cli` | The `capsule` command line and terminal UI, the reference client |
| `capsule-e2e` | End-to-end and kill-anywhere tests over the real binaries |
| `capsule-swift`, `capsule-android`, `capsule-web` | Clients, deferred |
| `capsule-docs`, `adr` | The documentation site, and the decisions behind it |

Start with the [roadmap](ROADMAP.md), [local development](https://capsule.justinchung.net/development/local-development/)
and [CONTRIBUTING.md](CONTRIBUTING.md). Report a vulnerability as [SECURITY.md](SECURITY.md) describes.

## Licence

Capsule is published under [AGPL-3.0-only](LICENSE); third-party notices are in [NOTICE](NOTICE). The copyright
holder, Justin Chung, may also offer it under separate terms, such as those app stores require. Contributions need a
signed [CLA](CLA.md), and any version you receive under the AGPL stays yours under the AGPL.
