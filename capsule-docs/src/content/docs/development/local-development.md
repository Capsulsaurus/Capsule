---
title: Local Development
description: The mise task graph, the services a local server needs, and which gates actually run on a developer machine.
audit:
  commit: 8cac2c71a7a135d66ea6f01aa4b10a42717b3719
  date: 2026-12-23
  digest: sha256:188e2b1ec5fe0f57f3892d56b3c7a7322a760a994779f53853910de1d1f8834f
governs:
  - mise.toml
  - mise-tasks/**
  - hk.pkl
  - capsule-server/src/cli.rs
  - capsule-server/.env.example
---

Every command runs through **mise**. `mise.toml` pins the toolchain and defines the task graph, with
long tasks in `mise-tasks/`, and `mise tasks` lists everything. A bare task **fixes**; its `-check`
variant **verifies only**. CI runs the `check-*` tasks; the
Kotlin and Swift jobs are disabled while the apps are deferred. Rust floats on the latest stable (`rust-toolchain.toml` names the `stable`
channel), with the latest nightly for rustfmt and cargo-fuzz only (`cargo +nightly`); Swift
tooling is pinned in `capsule-swift/mise.toml`.

## First-time setup

Install these first. `mise.toml` does not:

- [mise](https://mise.jdx.dev) and [rustup](https://rustup.rs).
- [bun](https://bun.sh) 1.4.3, the version CI uses. A newer one rewrites the lock files.
- CMake and a C++17 compiler, for the image codecs the CLI builds.

```bash
mise install           # pinned tools (hk, convco, cargo-nextest, shellcheck, actionlint, zizmor, ...)
mise run setup         # bun install in capsule-web + capsule-docs
mise run hooks-install # git hooks (hk)
rustup toolchain install nightly --profile minimal --component rustfmt # rustfmt, cargo-fuzz
rustup target add wasm32-unknown-unknown # check-rust and test-web build for it
```

## Gates

| Task                        | Scope                                                                                                                                                                                              |
| --------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `mise run check`            | `format-check`, then `lint-check`, then `test`. Less than CI runs ([CONTRIBUTING](https://github.com/Capsulsaurus/Capsule/blob/master/CONTRIBUTING.md))                                            |
| `mise run check-rust`       | Rust format, clippy, docs, codegen drift (`i18n`, OpenAPI), architecture, lock file and licence checks, builds and bindings; sequential under one `target/` lock                                   |
| `mise run check-web`        | Web format, lint, type check, test, build                                                                                                                                                          |
| `mise run check-docs`       | Docs format, lint, Astro build (a broken internal link fails it)                                                                                                                                   |
| `mise run check-md`         | markdownlint over every `.md`                                                                                                                                                                      |
| `mise run check-kotlin`     | Kotlin format and lint                                                                                                                                                                             |
| `mise run lint-check-shell` | shellcheck over the shell scripts in `mise-tasks/`, `scripts/` and every `*.sh`, then actionlint over `.github/workflows/` and zizmor (offline) over `.github/`; part of `lint-check` and pre-push |

Frequently used tasks:

- `audit-workflows`: zizmor over `.github/` with its online audits; needs `GH_TOKEN`. CI runs it when
  the workflows change and nightly.
- `test-rust`: nextest over the workspace, then `capsule-sdk --features ffi`.
- `build-desktop`, `lint-check-desktop`, `doc-check-desktop` and `test-desktop`: the Linux app with its
  widgets, which the workspace tasks leave out. They need the GTK 4 and libadwaita development packages
  ([capsule-desktop](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-desktop/README.md)), and
  CI runs them in its `desktop` job.
- `install-cli` and `install-desktop`: a release build of the CLI in cargo's `bin` directory, and of the
  Linux app in `~/.local` with its launcher entry and icon.
- `profile-build`: what makes a release build slow ([](#profiling-the-compiler)).
- `rehearse-import`: a whole import of generated files with the release build of the CLI, killed on the way and
  compared byte for byte ([](/development/performance/#validation)). Run it by hand; no gate does.
- `test-rust-release`: the `#[cfg(not(debug_assertions))]` tests in `RELEASE_TEST_CRATES`.
- `test-rust-containers`: see [](#the-container-tiers).
- `test-web`: builds the WASM glue, the KAT fixtures and `build-wasm-kat` first: a second module that takes a fixed nonce, which the shipped one cannot. Then `build-wasm-decode`, the still decoder a worker loads and no page does.
- `i18n` and `openapi-kynos`.
- `crypto-vectors`: writes `capsule-core/tests/vectors/vectors.json` with its Python generator. Needs `uv`. Change the
  generator when the design changes, never to match what the Rust code computes.
- `dev-docs` (alias `start-docs`), `preview-docs`, `build-docs` and `test-docs`: the
  `capsule-docs` scripts, run from the root. `astro-docs -- <args>...` runs the Astro CLI.
- `audit-docs -- <page.md>...`: stamps docs pages as audited at HEAD, or with `--review "<why>"` as read and not yet approved
  ([](/design/principles/#audit-status)).
- For FFI, `targets-add`, then `build-ffi` and `gen-bindings`. On macOS, `setup-swift` builds the
  xcframework and the Xcode workspace.
- `check-targets`: `cargo check` of the FFI for every Tier-1 and Tier-2 cross target (Apple,
  Android, Windows, aarch64 Linux) from a macOS or Linux host. The C that build scripts compile goes through
  `zig cc` (`scripts/cross/zig-cc`), so no Xcode, NDK or MSVC is needed. Narrow it with
  `--target TRIPLE`, `--tier 1|2` or `--apple`. The `build-apple`, `build-android`,
  `build-windows` and `build-linux-cross` tasks produce real linked artifacts, so they need each
  platform's native toolchain. Off macOS, `build-apple` falls back to `check-targets --apple`.
- `build-image` builds the server container image with podman or docker, and `test-image` proves it
  keeps its contract ([](/guides/self-hosting/#container-image)) against a PostgreSQL container.
  `lint-check-deploy` checks `deploy/`; it needs podman and fetches the Kubernetes schemas.

## Running a server locally

`cargo run -p capsule-server -- --help` lists the subcommands.

Settings come from flag, then environment, then default. `capsule-server/.env.example` is a
starting template, and `Config::load` in `capsule-server/src/config.rs` reads the full set. There is
no configuration file (`--config` is refused). Every configuration fault is reported in **one**
message with exit code 2.

### The development profile

```bash
mise run serve-memory
```

It binds `127.0.0.1`, prints its address and answers every operation with real Argon2id sign-in.
Blobs go to a real filesystem store under `target/capsule-server-blobs`; everything else is
in-process and lost on exit. After a restart `scrub` therefore reports every blob as an orphan, and
`gc` can only mark, never sweep.

It signs tokens with the published example key unless `JWT_ED25519_DER` is set. Those tokens are
forgeable, which is why it is loopback-only.

```bash
JWT_ED25519_DER="$(openssl genpkey -algorithm ed25519 -outform DER | base64 | tr -d '\n')" \
  mise run serve-memory
```

### A configured server

```bash
cp capsule-server/.env.example capsule-server/.env   # then edit it
mise run serve-deps                                  # Postgres, on loopback
mise run serve
```

The three keys, `JWT_ED25519_DER`, `ATTESTATION_KEY_SEED` and `ACCOUNT_SECRET_KEY`, ship commented out, so an unedited copy
refuses to start; uncomment each and supply your own. `ATTESTATION_KEY_SEED` and `ACCOUNT_SECRET_KEY` MUST be
independent of the token key ([](/design/transfer/durability/#custody-receipts)). Values are literal, with no shell
expressions, because podman, compose and systemd read the file too.

`serve` checks `DATABASE_URL`'s schema against its migrations and refuses if it is behind, naming
`capsule-server-migration up`. A missing or unreachable database is a refusal, never a silent
fall-back to in-memory adapters. `serve-deps` is separate on purpose; stop it with
`podman compose -f capsule-server/compose.yaml down`. TLS is terminated by the ingress, not the
server.

### Logs

Logs go to **stderr** and stdout is data: `serve` prints `listening on <url>` and operator commands
print their report. `LOG_FORMAT` is `pretty` in debug builds and `json` in release. `RUST_LOG`
filters. Without it a debug build logs at `debug` and a release build at `info`, because the log is the
record of what the server did. That is the server. A client logs each run to a file instead, and shows it on stderr with
`--verbose` or `RUST_LOG` ([](/design/apps/shared/client-logs/)).

### The operator commands

`gc`, `purge` and `scrub` are the jobs in [](/design/filesystem/maintenance/). They take a blob root
and **no token-signing key**. Two also need `ATTESTATION_KEY_SEED`. `purge --apply` signs each
purge into the owner ledger ([](/design/filesystem/server/#the-owner-ledger)) first and refuses to
apply without it. `gc` verifies those ledgers and collects no blob beside a signed one it cannot check. Without `--memory` they read Postgres (index, marks and, for `scrub`, live
upload sessions). `gc` and `purge` dry-run unless `--apply`. `scrub` exits
non-zero on a non-empty report. `doctor` runs the cheap checks of all of them and changes nothing.

### Without running anything

```bash
cargo nextest run -p capsule-server   # in-process, via kynos::test::TestClient
mise run openapi-kynos                # regenerate capsule-server/openapi.json
mise run screenshot-cli                # redraw the TUI screenshots in the CLI reference (clean tree)
```

### The container tiers

`test-rust` needs no podman. Cases needing Postgres are gated on `CAPSULE_TEST_POSTGRES=1`, and
otherwise print a skip line and pass. `test-rust-containers` enables it and runs every gated case one container at a time, **failing on
any skip line**. CI runs it as the blocking `rust-containers` job. Each case starts its container
with the `docker` CLI, or the one `CAPSULE_TEST_CONTAINER_CLI` names. Locally, with rootless
podman:

```bash
export CAPSULE_TEST_CONTAINER_CLI=podman
export CAPSULE_TEST_CONTAINER_USERNS=keep-id
mise run test-rust-containers
```

## Profiling a build

The `profiling` Cargo profile is `release` plus line tables. The same LTO and codegen units mean the
samples describe the code that ships, and the line tables let a profiler map them to `file:line`,
including inlined frames.

```bash
cargo build --profile profiling -p capsule-server
```

The binary lands in `target/profiling/`, and any sampler that reads DWARF works on it. Neither samply
nor `perf` is a mise tool, so install one yourself. Run samply the way `serve-memory` runs, with a
fresh key and bound to loopback:

```bash
JWT_ED25519_DER="$(openssl genpkey -algorithm ed25519 -outform DER | base64 | tr -d '\n')" \
BLOB_ROOT=./target/capsule-server-blobs \
  samply record target/profiling/capsule-server serve --memory --listen 127.0.0.1:3000
```

`perf record --call-graph dwarf` works on the same binary.

## Profiling the compiler

```bash
mise run profile-build          # the Linux app, as install-desktop builds it
mise run profile-build cli      # or server
```

It builds the program from nothing with the `release` profile, in `target/profile-build`, so it takes as long as a
first release build and leaves `target/release` alone. Then it prints the slowest crates and build scripts, and the
slowest compiler phases of the final binary. There, `LLVM_thinlto` is the optimization across all crates, which is not
the cost of the binary's own code. `LLVM_passes` is the code generated in the binary's crate, and that includes generic
and async code of the libraries that is first used there. The `start` column shows what waited:
crates of this repository that start one after another are a chain that more processors do not shorten. The path
printed at the end is cargo's own chart of the build.

## Git hooks

`mise run hooks-install` installs hk from `hk.pkl`, and each step delegates to a mise task.
`mise run hooks-uninstall` removes them.

- **pre-commit** runs auto-fixing formatters and linters on staged files and re-stages the fixes.
- **pre-push** runs read-only checks, tests and `check-commits` (convco). When a Rust file changed, that
  includes `doc-check-rust`, so a documentation link that does not resolve stops the push. When one of `capsule-core` or
  `capsule-wasm` changed, it includes `build-check-wasm`, which needs the `wasm32-unknown-unknown` target of the
  toolchain in use. When a file that
  this site is built from changed, it includes `build-docs`, as the docs job on GitHub does.
