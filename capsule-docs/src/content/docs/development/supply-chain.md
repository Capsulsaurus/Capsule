---
title: Supply Chain
description: How third-party code gets in, what CI checks about it today, and what it does not
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:033da159a80bcbf11f266958afdaf89badaa88e1e7d1323a132847d68dd12083
governs:
  - deny.toml
  - .github/dependabot.yml
  - .github/workflows/ci.yml
  - .github/workflows/release.yml
  - .github/workflows/pre-release.yml
  - gradle/libs.versions.toml
  - gradle/verification-metadata.xml
  - scripts/locked-cargo-check.sh
  - mise-tasks/audit-deps
  - scripts/release-assets.sh
  - scripts/cli-archive.sh
---

A dependency runs with the same access to plaintext and keys as Capsule's own code. This page says how one is admitted
and what is checked afterwards. Licences are in [](/design/licensing/).

## Threat

A vulnerable version, a hijacked package or build action, a moved tag, or a build input nobody verified. Review of the
source of each dependency is not among the defences: nobody here does it
([#1490](https://github.com/Capsulsaurus/Capsule/issues/1490)).

## Design

`cargo-deny` checks the Rust graph. It refuses a licence that is not allowed, a banned crate, a source other than
crates.io or a named git repository, and any RustSec advisory that is not ignored by id with a reason. The advisory check
runs on every change whether or not it touched a dependency, since an advisory is published against a lockfile nobody
edited. `mise run audit-deps` asks the same question of the web, docs, Gradle and Swift dependencies, also on every
change. Dependabot proposes updates in every ecosystem, and an update passes the same gates.

## Rules

:::rules[Admission]{complete}

A1. A dependency removes code and tests that Capsule would otherwise own, and costs no required performance or capability.
The pull request names what was refused, writing it in-tree included. A crate already in the lockfile is preferred.

A2. No open advisory names the admitted version.

A3. Its licence is allowed, it is not banned, and it comes from crates.io or a reviewed source in `deny.toml`.

A4. The pull request names who publishes it, how recently, and how many people can release it.

A5. Default features are off wherever they enable something unused.

A6. A comment beside the pin says why this package, its scope and what was refused.

A7. A bump that adds a package to the lockfile admits that package.

:::

:::rules[Enforced today]{complete}

E1. Advisories, bans, sources and licences of the Rust graph fail CI.

E2. Every action is pinned to a full commit, and workflows start from read-only permissions.

E3. Container base images of the server are pinned by digest, and the release attests provenance and an SBOM for the
image.

E4. An ignored advisory has its id, the path that brings it in, what blocks the fix and why the exposure is acceptable. An
entry with a tracking issue goes when the issue closes.

E5. Every manifest root has one Dependabot entry that points at a manifest.

N2. Every `cargo` call in CI, the release, the task runner and the build scripts uses `--locked`, so a build that would
need a different lockfile fails instead of writing one. `cargo fuzz` has no such flag, so `cargo fetch --locked` runs
before it.

N3. Gradle verifies a SHA-256 checksum for every artifact it resolves, plugins included, and the wrapper verifies the
Gradle distribution. An artifact with no checksum fails the build. The first checksum is of what was downloaded that day:
it proves that nothing changed since, not that it was good.

N1. Advisories in the web, docs, Gradle and Swift dependencies fail CI, and a check that could not answer fails too. The
npm trees are checked whole, build tools included. Of Gradle and Swift, what a manifest declares with a version is
checked, so a Gradle version stands in the version catalog and never in a build script.

N4. A release publishes a checksum and signed build provenance for each of its files, and an SBOM for each archive that
holds a binary. The SBOM is read out of the binaries, each of which carries the list of crates it was built from. The job
that signs builds nothing, so no dependency's build script can reach the signing identity.

:::

:::rules[Not enforced yet]{complete}

N5 (planned #1490). Review of third-party code is recorded.

:::

## Validation

The `rust`, `rust-advisories` and `dependency-advisories` jobs of `ci.yml`, and `zizmor` over the workflows. The accepted
advisories and their reasons are in [`deny.toml`](https://github.com/Capsulsaurus/Capsule/blob/master/deny.toml) for Rust
and in `mise-tasks/audit-deps` for the rest. Several of the Rust ones are in the
cryptography stack and are listed on [](/design/cryptography/).

`scripts/locked-cargo-check.sh`, part of `mise run lint-check-shell`, refuses a `cargo` call without `--locked`. Every
Gradle command verifies against `gradle/verification-metadata.xml`. After a change to a Gradle dependency,
`mise run gradle-checksums` adds what is missing, and the added lines are reviewed like any other change.

`scripts/release-assets.sh` completes a release's files, and refuses an archive without its licence texts or a binary
that does not name its crates. A pre-release of the command line goes through the same script, after
`scripts/cli-archive.sh` has packed the binary and run it. The release workflow has not run since it gained these steps,
and no run of the pre-release workflow is recorded here.

## Gaps

- The Gradle plugins, the Compose libraries and what a Gradle library brings in are not checked for advisories
  ([#1744](https://github.com/Capsulsaurus/Capsule/issues/1744)).
- Ten npm advisories in build tools are ignored until a dependent accepts the fix
  ([#1743](https://github.com/Capsulsaurus/Capsule/issues/1743)).
- The Rust toolchain follows `stable` and is not pinned.
- The Quadlet example names PostgreSQL by tag, not by digest.
