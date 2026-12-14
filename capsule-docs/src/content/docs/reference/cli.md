---
title: CLI
description: What the capsule command line is for, how to install it, and what its terminal UI looks like
audit: none
---

`capsule` is the command line for a Capsule library. It performs the whole
data plane end to end: it scans and imports files, seals them locally, opens upload sessions,
drains the sync feed and rebuilds an index from what is on disk. That is why the examples in this
documentation are commands rather than HTTP requests. The server never sees a key, so a request
transcript would show ciphertext going in and coming out; a transcript of `capsule` shows the
operation.

[](/reference/cli/commands/) lists every command, argument and option, generated from the `clap`
definitions the binary parses with and verified in CI.

## Install

<!-- pre-release-only -->

No release has been published yet. From a checkout, `cargo run -p capsule-cli --` runs the binary
against the working tree and `cargo install --path capsule-cli` installs it.

## Documentation for your version

`capsule docs` prints the address of the documentation for the version you run; `--json` prints the
version and the address as one document. It contacts nothing.

## The two things it holds

A `capsule` invocation reads at most two pieces of durable state.

- **A library:** a directory named by `--library`, holding the original files and their sidecar
  metadata in plaintext, and a SQLite index migrated forward in place. `capsule library rebuild` repairs
  it from the sidecars, which restores the asset facts but not index-only state such as cache
  bookkeeping or importer-formed stack placement. Every offline command operates on one.
- **A session:** the token pair `capsule auth login` persists, owner-readable, under the user's
  configuration directory. Every networked command reads it, and `capsule reset` removes it.

A command that unseals a library asks for its passphrase, or reads it as one line from stdin with
`--passphrase-stdin`; [](/reference/cli/commands/) shows which commands take it. `capsule library info` and
`capsule library rebuild` read nothing sealed and need none.

Three things cannot run unattended today: `capsule auth escrow` and `capsule reset`, which ask at the terminal, and a
sign-in that needs an authenticator code. Not every command has `--json`.

## Bare `capsule`

With no command while stdin and stdout are both terminals, `capsule` opens a full-screen TUI
(`q` or Ctrl-C leaves it, `?` lists its keys); anywhere else it prints the help on stderr and exits 2.

<!-- screenshots:start -->
<!-- screenshots:end -->
