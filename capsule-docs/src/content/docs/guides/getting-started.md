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
Capsule is closed for internal testing for the coming months. Nothing is released, stored formats may change
incompatibly until they are frozen, and recovery is not complete. Do not import anything you would mind losing, and do not run a server for
other people. This page changes when the testing ends.
:::

You can look around with throwaway data. Build from source ([](/development/local-development/)), then:

```sh
# An offline tour: seals, restores and verifies one generated image in a temporary directory.
cargo run -p capsule-cli -- demo

# A local library of copies. The first command that opens it sets its passphrase.
cargo run -p capsule-cli -- library init /tmp/capsule-try --name Try
cargo run -p capsule-cli -- import ./copies-of-photos --library /tmp/capsule-try
cargo run -p capsule-cli -- library list --library /tmp/capsule-try
```

This library stays local: one that already holds photos cannot be backed up to a server later. To try a server, follow
the order in [](/guides/user-guide/#set-up).

A library keeps your originals and their metadata **in plaintext on your own disk**, so that it stays readable without
Capsule ([](/design/filesystem/client/)). Encryption protects what leaves the device. Use your operating system's disk
encryption for the rest.

Next: the everyday commands ([](/guides/user-guide/)), every option ([](/reference/cli/)), or the design and what it
does not defend ([](/design/threat-model/)).
