---
title: Testing and Validation
description: The chain of evidence that Capsule keeps an original safe, what each layer proves, and what still proves nothing.
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:0bfebfb05bea2854792d7a852a7811ae8b0e496a3620041efe6b51e082516674
governs:
  - capsule-e2e/**
  - capsule-sdk/tests/**
  - capsule-sdk/src/testmock.rs
  - capsule-core/tests/**
  - capsule-core/fuzz/**
  - capsule-server/fuzz/**
  - capsule-cli/**
  - capsule-test-postgres/**
  - xtask/src/test_layout.rs
  - xtask/src/test_layout/**
  - xtask/test-clock-allowlist.tsv
  - .config/nextest.toml
---

Capsule is trusted with originals that cannot be recreated, and most of its code is written by agents. So the tests have
to be able to say no to whoever wrote the code. Each layer below catches what the one before it cannot.

## Design

```mermaid title="The chain of evidence"
flowchart LR
  unit[Unit and property]:::client --> fuzz[Fuzzing]:::client
  fuzz --> fault[Fault schedules]:::accent
  fault --> kill[Kill anywhere]:::danger
  kill --> drill[Restore drills]:::store
  drill --> cycle[The cycle]:::external
```

**Unit and property tests** state what must always hold: canonical CBOR round-trips, unknown fields survive a re-sign, a
merge is commutative, associative and idempotent. **Fuzzing** feeds hostile bytes to the decoders listed in
`capsule-core/fuzz` and `capsule-server/fuzz`; the rest have no fuzz target. **Fault schedules** are generated
sequences of server misbehaviour that an upload has to survive:

::source{file="capsule-sdk/tests/upload_fault_schedules.rs" symbol="Fault"}

**Kill anywhere** runs the real `capsule` and `capsule-server`, kills one at a seeded point of an import, a push or a
restore, and requires that rerunning converges. **Restore drills** take a server and a library apart and require every
original back, byte for byte. **The cycle** ([](/development/cycle/)) is what none of these are: somebody trying.

## Rules

:::rules[What a test must be]{complete}

T1. Randomized tests are seeded and print their seed, and the seed replays the same inputs. A kill point is a fraction of a
measured run, so replaying its seed repeats the schedule and not the exact instruction.

T2. No unit or property test depends on the wall clock, the network or the order of tests. A test takes its time from a
constant or an injected clock. Each use of the clock that remains in a unit test is listed with its reason in
`xtask/test-clock-allowlist.tsv`. `mise run test-layout-check` refuses a use that is not listed, and a count higher than
what it finds, so the list only shrinks.

T3. A property is tested as a property wherever one can be stated. An example shows that one case works.

T4. Every port has a conformance suite that every adapter passes, the in-memory one included.

T5. Unit tests live beside their module in its own `tests.rs`, and `<crate>/tests/` uses the public API alone.
`mise run test-layout-check` refuses anything else.

T6. A skipped test is not a pass. Runs that need a container go through the task that fails on a skip line.

T7. Whether a test constrains behaviour is shown by mutation testing, run nightly on the CRDT, transfer, provenance
and acceptance code. Coverage is not a target.

T8. A fixed bug leaves behind the test that would have caught it, at the lowest layer that can express it.

:::

:::rules[Compatibility]{complete}

C1. Golden fixtures of each protocol version are recorded once from the real server and library, and are not edited after
a release speaks that version.

C2. A later server answers each recorded request as recorded, or refuses the first write with `426`.

C3. Every signed record in the fixtures decodes, verifies and re-emits byte for byte.

C4. After the first release, the previous release's CLI runs against the new server, and the reverse.

:::

## Tiers

A test's tier is decided by what is real in it, not by the directory it is in.

:::rules[Tiers]{complete}

T9. A unit test runs one module in one process, and what is not that module's own (a server, another device, the clock)
is a stand-in. Files in a scratch directory, SQLite and loopback sockets are real, because they are fast and give the
same answer each time.

T10. A container test runs an adapter, or the server's own process, against the service it uses in production, such as
PostgreSQL. It may live under `src/`, beside the unit tests, and :rule[T6] applies to it.

T11. A smoke test takes one path through a boundary that no other test of the module crosses, in the form an app meets
it: the generated Kotlin and Swift bindings over the built library, or a key held by a real TPM. It shows that the
boundary holds, and proves nothing about the behaviour behind it.

T12. An end-to-end test runs the real client, library and server together. Its cases are bounded by the index in
[`capsule-e2e`](https://github.com/Capsulsaurus/Capsule/blob/master/capsule-e2e/src/lib.rs), which a test compares with
the files both ways. A new case says there why no lower tier can show it. Wanting more of them is a sign of unwanted
coupling.

:::

## What each layer proves

| Layer            | Proves                                                                                           |
| ---------------- | ------------------------------------------------------------------------------------------------ |
| `capsule-core`   | Formats, merges and signatures hold over generated input, and cryptography matches known answers |
| `capsule-sdk`    | Upload, fetch and restore reach the right end state under the fault schedules above              |
| `capsule-server` | Every adapter passes its port's suite, and a killed server loses nothing that it acknowledged    |
| `capsule-cli`    | JSON documents and exit codes are snapshots of the real binary                                   |
| TUI              | Reducer states and rendered frames                                                               |
| `capsule-e2e`    | The real client and server converge after an interruption                                        |
| Federation       | Two in-process servers with distinct keys pull over a real TLS handshake, with test-only routing |

## Validation

`mise run check-rust`, `test-rust`, `test-rust-containers` and the kill-anywhere job gate every change to Rust code.
Fuzzing, mutation testing and the long soaks run nightly and gate nothing.

- :rule[T2], for the clock: `xtask/src/test_layout/clock/tests.rs::a_count_that_is_not_exact_fails_both_ways`,
  `xtask/src/test_layout/clock/tests.rs::every_clock_read_is_counted_called_or_named`,
  `xtask/src/test_layout/clock/tests.rs::every_sleep_is_counted_qualified_or_imported`. The check reads what a test file
  itself writes; a clock that product code reads for the test is not seen.
- :rule[T12], for the index: `capsule-e2e/src/tests.rs::the_case_index_and_the_test_files_agree`,
  `capsule-e2e/src/tests.rs::a_file_or_an_entry_without_the_other_is_reported`.
- Not tested: :rule[T9], :rule[T10], :rule[T11], because they say what a kind of test is, and no program can tell from a
  test what it stands in for.

## Gaps

- The fault schedules have no truncated or reordered transfer.
- Sync, peering, sharing, garbage collection, migration and backup are outside the kill schedules.
- Nothing that CI runs loses power, moves a clock or damages a disk. The sandbox does ([](/development/sandbox/)), and
  needs KVM. `capsule-sandbox/tests/machines.rs::a_power_cut_during_a_relocating_import_loses_no_original` and
  `capsule-sandbox/tests/machines.rs::a_power_cut_during_a_copying_import_loses_no_original` cut the power of an import,
  on ext4 only. [Performance](/development/performance/) has what a longer run by hand found. ZFS, disks that lie about
  flushes and large libraries are open: [#2045](https://github.com/Capsulsaurus/Capsule/issues/2045).
- What must pass before real data goes in: [#687](https://github.com/Capsulsaurus/Capsule/issues/687).
