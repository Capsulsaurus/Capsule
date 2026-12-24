---
title: Notifications
description: How a device tells its own user things a key-free server cannot know, and why v1 has no push
audit: none
governs:
  - capsule-core/src/notify
  - capsule-sdk/src/ffi/notify.rs
  - capsule-cli/src/alerts.rs
  - capsule-cli/src/alerts
  - capsule-android/src/main/kotlin/com/justin13888/capsule/alerts
  - capsule-swift/Modules/CapsuleAlerts
---

A server that holds only ciphertext can tell a client that something changed, never what. So it cannot write a notification, and every alert a user reads is composed on their own device. The hard case is the alert that matters most: "your photos have not synced for two weeks" is true exactly when the system has given the app no time to say so.

## Risk

A notification written by a server would need plaintext, or leak who did what and when. Push through a platform vendor would tell that vendor when a library changes, and would depend on credentials a self-hosting operator cannot obtain. An alert that needs background time fails silently when there is none.

**Limits.** v1 has no push and no relay. Alerts about server-held conditions, and anything another person did, wait for the next launch. The Android app has no flow yet that records the facts alerts are decided from, and an alarm firing with the app terminated has not been exercised on a device.

## Vocabulary

An **alert** goes from a device to its own user. A **wake** goes from a server to a client and carries nothing. A **hint** goes between servers or peers, is advisory and has no authority ([](/design/federation/pull/#pull-hints), [](/design/peering/#sync)).

## Tier 0 — Local Alerts

This is all of v1.

### Alert Classes

::source{file="capsule-core/src/notify/class.rs" symbol="AlertClass"}

`sync_stale` and `recovery_check_due` have deadlines the device can compute. The `quota_*`, `quarantine_pending` and `drop_pending` conditions live on the server. Thresholds belong to each trigger's owner: [](/design/sync/#notifications), [](/design/backup-recovery/#schedule-and-triggers), [](/design/quota/#thresholds-and-states), [](/design/threat-model/scenarios/#quarantine-surfaces) and [](/design/web-upload/#drop-and-adoption-lifecycle).

:::rules[Alerts]{complete}

A1. No alert text ever originates from a server. Clients render copy from their own catalogs, by class, under `notification.*` ([](/design/i18n/)). Parameters are plain values interpolated into it, never text.

A2. Classes and triggers are one decision function in Rust that every platform calls. The class set is closed, and an unknown name is an error.

A3 (planned #1295). `album_activity` reports comments and reactions, with their `count` and `kind`, only after the device has synced them ([](/design/cryptography/mls/#comments-and-reactions)). No server composes or relays one.

A4 (planned #1296). `recovery_claim` reports a trusted-contact claim and its `days_left` ([](/design/backup-recovery/#opt-in-trusted-contact-recovery)).

A5 (planned #1621). `drop_sensitive` reports the number of flagged drops not yet reviewed ([](/design/ai/#sensitive-content)).

A6. No alert blocks any flow. Disabling a class, or denying permission, degrades it to its in-app badge and changes no behaviour it reports on, with no retry and no nag.

A7. The CLI alerts when it is asked: `capsule status` prints a sentence for each alert, names its class with `--json`, and exits 9 when there is one. It names each class it could not judge, so silence is never taken for "nothing is wrong".

A8 (planned #913). Desktop apps alert while they run.

:::

### The Pre-Arm Rule

:::rules[Pre-arming]{complete}

P1. An alert whose trigger is a deadline the device can compute is armed as a scheduled local notification when that deadline becomes known, and moved or cancelled on every change that moves it. Other classes are not armed and surface at the next launch.

P2. `sync_stale` is armed for two weeks after each completed sync.

P3. After every state change the client runs one idempotent refresh: it reads the facts, takes the badges and the instant of each class from the shared function, and reconciles the system's timers against them. A refused evaluation leaves the timers as they were.

P4. There is one timer per class present, and none for an absent one. The earliest deadline over all classes is never the input, because arming only it loses the later class's alarm.

P5. The copy is fixed when armed, because the app is not running when it fires. `sync_stale` carries its current count and days, `recovery_check_due` whether it is a check or a re-wrap. A tap on a re-wrap opens the guided re-wrap, never the routine check.

P6. Android alarms are inexact, with no special-access grant, and are armed again after a reboot. An inexact alarm is late but never early, so its alert is still true. iOS arms absolute instants.

P7. Permission is requested once, by the first refresh that has a timer to arm, never at first launch.

:::

### Shared Alert Mechanics

:::rules[Snoozing]{complete}

S1. A snooze lasts a day and moves the class's timer to its end. After three in a row the class is only a badge, which never escalates again until its condition clears and restores the budget.

S2. The recovery check is snoozed by its own cadence, which owns its lengths and budget ([](/design/backup-recovery/#schedule-and-triggers)).

:::

## Tier 1 — Wake

Nothing in this section is in v1. :adr[0033], which is accepted for after v1, adds an optional relay so that the published apps can be woken. Its contract is [](/design/apps/platform/push-relay/); the rules here bind any transport.

### 1. A Wake Carries No Payload

:::rules[Wake]{planned="#1618" complete}

W1. A wake names no album, actor, asset, count or time. The client answers with its ordinary poll and composes any alert itself. The poll's response is what a scheduled one would get.

W2. The server coalesces wakes behind a floor interval and jitters them, so that their timing is no clean record of activity. A client ignores wakes above a rate and falls back to its schedule.

W3. Wakes are opt-in for the device and for the deployment, off by default, and revocable. What the server keeps for one is opaque, and is cleared when the device's session is revoked.

:::

### 2. Wake Is Never a Correctness Dependency

:::rules[Independence]{complete}

I1. Every client reaches the same state with wakes permanently unavailable. Only timeliness degrades, and the sync poll is the fallback ([](/design/networking-adverse/#adverse-network-posture)).

:::

### 3. Self-Hostable Transports Only

:::rules[Transports]{complete}

T1. v1 ships no wake transport: no APNs, no FCM and no relay.

T2 (planned #1618). After v1 a deployment still needs no credential its operator cannot generate. UnifiedPush works without the project; the relay, which holds the publisher's credentials, is optional and an operator who signs their own apps can run one. The web client has no push.

:::

Server-composed or rich notifications, email and presence are ruled out, not deferred.

## Validation

- Triggers: `capsule-core/src/notify/evaluate/tests.rs::sync_stale_fires_at_two_weeks_and_not_before`, `capsule-core/src/notify/evaluate/tests.rs::pre_arm_deadlines_arms_each_class_independently`, `capsule-core/src/notify/class/tests.rs::no_alert_blocks_a_critical_flow`.
- Timers on Android: `AlertCoordinatorTest.kt::neverTwoLiveAlarmsPerClassAcrossAMonth`, `AlertCoordinatorTest.kt::theSnoozeIsBoundedThenABadge`, `AlertCoordinatorTest.kt::aRefusalDegradesToBadgesWithoutRetry`. The Apple suite in `AlertCoordinatorTests.swift` asserts the same properties.
- The FFI: `capsule-sdk/src/ffi/notify/tests.rs::the_rewrap_escalation_crosses_the_boundary`.
- The CLI: `capsule-cli/tests/with_server/alerts.rs::status_raises_each_condition_and_exits_nine` raises every class through the real binary.
- Not tested: an alarm firing with the app terminated, its tap, and its survival of a reboot. They are run by hand on a device and have not been.

## Gaps

System adapters on Apple and the terminated-app smoke [#913](https://github.com/Capsulsaurus/Capsule/issues/913), Android facts and routing [#947](https://github.com/Capsulsaurus/Capsule/issues/947), album activity [#1295](https://github.com/Capsulsaurus/Capsule/issues/1295), recovery claims [#1296](https://github.com/Capsulsaurus/Capsule/issues/1296), the relay page [#1573](https://github.com/Capsulsaurus/Capsule/issues/1573).
