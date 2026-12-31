# Contributing to Capsule

Capsule is in alpha and its formats still change, so open an issue or a discussion before a large change. The order
of work is in [ROADMAP.md](ROADMAP.md).

## Contribution workflow

1. Branch from `master` and keep each commit to one logical change.
2. State the contract first: the design page, its rules, then tests that fail without your change.
   `mise run docs-for -- <path>` prints the pages that govern a file.
3. Open a pull request against `master` that says what changed, why, what you tested and what you did not.

## Local setup

[mise](https://mise.jdx.dev) pins the tools, runs the tasks and installs the [hk](https://hk.jdx.dev) git hooks. The
full setup is in [local development](capsule-docs/src/content/docs/development/local-development.md).

To run what CI runs, use the per-toolchain entrypoints (the Kotlin and Swift jobs are
disabled in CI while the apps are deferred):

```sh
mise run check-rust        # fmt, clippy, i18n, boundaries, licences, builds, bindings
mise run test-rust         # the test job — blocking, and not part of check-rust
mise run test-rust-release # the test job's release-profile step (cfg(not(debug_assertions)) tests)
mise run check-web         # format, lint, tsc, bun test, bundle
mise run check-docs        # format, lint, test, build
mise run check-docs-truth  # every name the docs claim resolves in the tree
mise run check-kotlin      # ktlint + detekt
mise run check-swift       # format, lint, unit tests, iPhone UI sweep (macOS only)
mise run check-md          # markdownlint
mise run lint-check-shell  # shellcheck over the shell scripts, actionlint and zizmor over the workflows
```

CI also runs jobs that need a network, containers or a long build. Run the one your change touches:

```sh
mise run deny-check           # advisories, bans and sources of the Rust graph
mise run test-rust-containers # the PostgreSQL tier, and Dex for single sign-on
mise run check-targets        # the FFI for every cross target
mise run lint-check-desktop   # the Linux app, with doc-check-, build- and test-desktop; needs GTK 4
mise run test-image           # the server's container image
mise run lint-check-deploy    # the Kubernetes and Quadlet examples
```

## Baseline for Ownership & Provenance

Merge commits are signed, and pull requests land as merge commits, never squashed or rebased. Sign your own commits
if you can.

## Coding Standards

* Linting: If you have LSPs configured in your editor for the various languages in your repo, it should lint using the appropriate tool with correct versions by default.
* Tests: Rust tests run on [nextest](https://nexte.st) (`mise run test-rust`). Note nextest does **not** run doctests: `test-rust` runs them in a separate `cargo test --doc` step, so a crate that adds one is added to that step.
* Commit messaging: **Semantic Commits** (e.g., `feat:`, `fix:`, `docs:`, `test:`) are **required** — they drive version bumps and the changelog, and are enforced by `convco` on commit, push, and in CI.
* Development Patterns: Refer to [Development](capsule-docs/src/content/docs/development/).
* AI usage: Refer to [AI.md](./AI.md).

### Contributor Checklist

* [ ] I have [signed](.github/cla/signatures.md) the [Contributor License Agreement](CLA.md).
* [ ] My code follows the project's style guidelines.

### Contributor License Agreement

Capsule is copyright Justin Chung, who is its sole copyright holder. Before your
first contribution is merged, sign the [Individual CLA](CLA.md): add one dated line
to the [signature file](.github/cla/signatures.md), in a small pull request of its
own. That file has the steps, all of which work in the browser. The `CLA` check on
each of your pull requests passes once your signature is on `master`.

The CLA lets the copyright holder distribute Capsule under terms other than the
AGPL, which is what makes app-store distribution possible at all: the App Store's
terms of service are incompatible with the AGPL, so a shipped iOS or Mac App Store
build cannot be an AGPL distribution. In exchange, [CLA §4(b)](CLA.md) commits the
project to keeping every public source release under an OSI-approved licence.

Contributing on behalf of a company? Have an authorized signatory execute the
[Corporate CLA](CCLA.md) instead.

## Translations

You can translate Capsule **without touching application code**. All user-facing strings live
in the canonical [`locales/`](locales/README.md) catalogs (ICU MessageFormat JSON); a build step
compiles them into every platform's native format.

1. Add your locale to `locales/config.json` and copy `en.json` to `<locale>.json`, translating
   each `message` (keep the keys identical).
2. Run `mise run i18n` to regenerate the per-platform files, then `mise run i18n-check` to confirm
   there is no drift.
3. Open a PR following the workflow above.

Not ready to open a PR? Use an issue template instead:

* [Translation Error](https://github.com/Capsulsaurus/Capsule/issues/new?template=translation-error.md)
  — a wrong, awkward, or missing translation. Include your proposed fix in at least one language
  you speak natively; maintainers backfill the rest.
* [Language Request](https://github.com/Capsulsaurus/Capsule/issues/new?template=language-request.md)
  — a language Capsule does not ship yet.

See [`locales/README.md`](locales/README.md) for the catalog format and the
[i18n design doc](capsule-docs/src/content/docs/design/i18n.md) for the overall design.
The README and the docs site are English only until v1.

## Releasing

Releases are automated from Conventional Commits; one version is kept in sync across every
package (`mise run set-version` / the `xtask` crate).

1. **Prepare** — run the **Prepare release** workflow (`workflow_dispatch`). It computes the
   next version with `convco` (or takes an explicit one), writes it into every package,
   regenerates `CHANGELOG.md`, and opens a `release/vX.Y.Z` PR.
2. **Review** — review/edit the CHANGELOG and version bumps. A GitHub App opens the PR, so CI
   runs on it. The full CI gate must pass
   ("all checks before release").
3. **Merge** — merging the PR lands `chore(release): vX.Y.Z` on `master`, which triggers
   **release.yml**: it builds the `capsule` CLI binaries (Linux/macOS, Windows best-effort)
   and the server image, publishes a GitHub Release (the tag is created as part of this), tags
   the image on GHCR, then freezes that release's docs as the `docs/vX.Y` branch.

### A pre-release of the command line

**pre-release.yml** publishes the `capsule` CLI for Linux and nothing else: an archive for x86_64 and one for aarch64,
their SBOMs, the checksums and the attestation. The release is marked as a pre-release and never as the latest one. A
tag starts it, and only the maintainer pushes one:

1. Take a commit of `master` whose CI passed. The tag is a pre-release of the version in `Cargo.toml`, which stays as it
   is: `v0.1.0-alpha.1` for `0.1.0`. The workflow refuses any other tag, and a commit that is not on `master`.
2. Try the archive first. This builds it from a checkout without changes, and runs the binary in it:

   ```bash
   cargo build --locked --release -p capsule-cli
   scripts/cli-archive.sh target/release/capsule v0.1.0-alpha.1 x86_64-unknown-linux-gnu dist
   ```

   Then follow [the guide](https://capsule.justinchung.net/guides/local-library/) with it, on generated files.
3. Push the tag: `git tag -m v0.1.0-alpha.1 v0.1.0-alpha.1 <commit>`, then `git push origin v0.1.0-alpha.1`.
4. Follow the guide again on the published archive. If it fails, delete the release and publish the next number: a tag
   that people may have fetched is not moved.

The text of the release is `.github/pre-release-notes.md`.
