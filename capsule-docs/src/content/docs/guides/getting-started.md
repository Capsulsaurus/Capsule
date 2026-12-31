---
title: Getting Started
description: Where Capsule stands, and how to try it safely
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:ea751ece7be964bf1052ee3f260e8528cfde904dad2ff2c8f2ec03f549c58a16
---

<!-- pre-release-only -->

:::caution[Not ready for your photos]
Capsule is closed for internal testing for the coming months. There is no stable release, stored formats may change
incompatibly until they are frozen, except those of a local library from version 4 on
([](/design/versioning/#client-library-format)), and recovery is not complete. Do not import anything you would mind losing, and do not run a server for
other people. This page changes when the testing ends.
:::

You can look around with throwaway data. Build from source ([](/development/local-development/)), then:

```sh
# An offline tour: seals, restores and verifies one generated image in a temporary directory.
cargo run -p capsule-cli -- demo

# A local library of copies. The first command that opens it asks you to choose its passphrase.
cargo run -p capsule-cli -- library init /tmp/capsule-try --name Try
cargo run -p capsule-cli -- import ./copies-of-photos --library /tmp/capsule-try
cargo run -p capsule-cli -- library list --library /tmp/capsule-try
```

Each run writes a log file under `~/.local/state/capsule/logs`, which is kept for a year. The terminal shows none of it,
unless you add `--verbose` ([](/guides/troubleshooting/#logs)).

This library is local, and you can back it up to a server later with a new account. To do that, follow steps 2 to 4 of
[](/guides/user-guide/#set-up).

A library keeps your originals and their metadata **in plaintext on your own disk**, so that it stays readable without
Capsule ([](/design/filesystem/client/)). Encryption protects what leaves the device. Use your operating system's disk
encryption for the rest.

To try the command line on copies of your own photos, on a Linux computer and without a server, follow
[](/guides/local-library/).

Next: the everyday commands ([](/guides/user-guide/)), every option ([](/reference/cli/)), or the design and what it
does not defend ([](/design/threat-model/)).
