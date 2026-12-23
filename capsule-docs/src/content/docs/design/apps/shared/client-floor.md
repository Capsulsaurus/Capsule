---
title: Client Floor
description: The OS versions each client supports, the degraded modes, and why no hardware minimum is set before v1 is stable
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:aa8f2922e954de0de017590ea621f072e21e3f62fc20e3df8e1c435b90a3142a
governs:
  - capsule-swift/Project.swift
  - capsule-android/build.gradle.kts
  - mise-tasks/build-android
  - .github/workflows/release.yml
---

A library kept for decades outlives the device it was made on, so what a client needs to run is a promise. Capsule promises an operating-system version and **no minimum hardware**. Hardware floors will be measured once v1 is stable. Until then no page, store listing or gate states one.

## Risk

A weak device tempts a client into cutting corners where it must not: skipping a check to save memory, or releasing an original to save space. The rule here is that weakness costs speed and rendering and nothing else.

## Supported Floor

| Platform    | OS floor                           | Build                                            |
| ----------- | ---------------------------------- | ------------------------------------------------ |
| CLI         | The targets the release publishes  | x86-64 and arm64                                 |
| macOS       | 26.0                               | Apple silicon only (planned #1619)               |
| iOS, iPadOS | 26.0                               | Whatever runs that version                       |
| Android     | API 26 (Android 8.0)               | arm64; x86-64 for emulator tests (planned #1432) |
| Web         | Current and previous major browser | WebAssembly                                      |
| tvOS        | No target in the tree              | —                                                |

:::rules[The floor]{complete}

F1. No page, listing or gate states a hardware minimum before v1 is stable.

F2 (planned #1619). The macOS app supports Apple silicon only.

F3 (planned #1432). Thumbnails also exist as WebP, because Android 8 to 11 has no platform AVIF decoder. The app build makes AVIF alone today, and still builds four Android architectures.

F4 (planned #1619). Native Android libraries are tested at 4 KB and 16 KB pages.

:::

## Degraded Modes

| Trigger                          | Mode                                                                                                        |
| -------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Memory warning                   | Drop decoded frames, then thumbnails; one decode at a time                                                  |
| Pixel budget exceeded            | The best smaller rung, and a note that says so                                                              |
| No decoder for a rung            | The next rung of [](/design/transfer/download/#render-ladder)                                               |
| Low space                        | Stop before the next asset; offer verified release ([](/design/transfer/durability/#verify-before-destroy)) |
| Heat or low power                | The plan of [](/design/networking-admission/#path-snapshot)                                                 |
| Low-memory Android               | No inspection, comparison or models; a notice in settings                                                   |
| Weak GPU or reduced transparency | Opaque surfaces                                                                                             |

:::rules[Degrading]{complete planned="#1619"}

D1. A degraded mode lowers speed or rendering. It never drops a check, skips custody or changes stored bytes.

D2. A mode follows what the device reports at that moment, never its model name.

:::

## Validation

Nothing tests the modes. The Android client reads whether the device is low on memory and uses that only to choose Argon2id parameters.

:::rules[Testing]{complete}

T1. No test needs a particular device, and none is owed before v1 is stable.

T2. An emulator never supplies a performance number, and a device that was not measured is reported as not measured.

:::

## Gaps

WebP thumbnails and one Android architecture [#1432](https://github.com/Capsulsaurus/Capsule/issues/1432). The measured hardware floor waits for v1 ([#1574](https://github.com/Capsulsaurus/Capsule/issues/1574)).
