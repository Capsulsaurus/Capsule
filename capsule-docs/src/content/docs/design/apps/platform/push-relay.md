---
title: Push Relay
description: An optional, contentless wake relay for the published apps, what it may learn, and how clients work without one
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:8f6e957b35024f485743cbcca1056f3be34c1465830d250269d45ab3db78eba8
governs: none # no code exists; the relay comes after v1
---

A sleeping phone learns nothing until it polls. Apple and Google accept a push only from the publisher of the app, so no self-hosted server can wake the published app, however it is configured. A relay run by the publisher can, and the danger is what it would learn. **v1 has no relay and nothing here is built.** :adr[0033] accepts one for after v1. Until then the rules of [](/design/notifications/) hold alone.

## Threats

| Adversary              | Learns or does                                                   | Bound                                                                        |
| ---------------------- | ---------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Curious relay          | Token, server address, wake times. Can link one device's servers | No account and no content. **Not hidden:** that a device uses a given server |
| Relay plus server      | Links an account to a device token                               | **Not defended.** The opt-in text says so                                    |
| Hostile server         | Spends wakes                                                     | A cap per token, shared between servers; a user can turn one server off      |
| Holder of a raw token  | Seals a handle of its own for that device                        | Contentless and capped. Not prevented                                        |
| Leaked server database | Handles                                                          | Useless without the wake key, which is not in the database                   |
| APNs or FCM            | Token, app, timing                                               | No content. Inherent                                                         |
| Publisher              | Pushes any instance of its app, relay or not                     | Inherent. The app renders nothing from a push                                |

## Design

A device seals its push token to the relay's key and gives the sealed handle to its own server. The server cannot read it, and the relay keeps no registry. A wake means one thing: poll.

### Registration

```mermaid title="Wake registration and delivery"
sequenceDiagram
    participant D as Device
    participant S as User's server
    participant R as Relay
    participant P as APNs or FCM
    S-->>D: wake public key, relay policy
    D->>D: seal token to relay key
    D->>S: opaque handle, relay origin
    Note over S: something changed
    S->>R: handle, signature
    R->>R: open, check, rate cap
    R->>P: contentless push
    P-->>D: wake
    D->>S: ordinary poll
```

:::rules[Invariants]{complete planned="#1618"}

A1. A wake carries no library, account, album, asset, actor, count or time. The payload is a constant, and no server or relay composes text a user sees.

A2. Every client reaches the same state with no relay. An absent relay is never an error and costs timeliness only.

A3. The relay learns no account identifier, and the server learns no device token.

A4. The relay is off by default, and opted into by the user per device and by the operator per deployment.

:::

:::rules[The handle]{complete planned="#1618"}

H1. A handle is an HPKE sealing, to a relay key pinned in the app, of a version, the transport, the token, the server's wake key, an expiry of at most 30 days, and padding to one length.

H2. Only the holder of the wake key may use the handle. That key signs wakes and nothing else.

H3. Each server and each rotation gets a fresh seal, so nobody but the relay can link two handles of one device.

H4. Registration never contacts the relay. The server clears the handle with the device's session, and admits only relay origins on its allowlist, which is empty by default, so a handle cannot steer the server's requests.

:::

:::rules[A wake]{complete planned="#1618"}

W1. The server signs the relay's origin, the handle and the time, under the context `capsule/relay-wake/v1`. The relay refuses a bad signature, a stale time and a digest it has already accepted.

W2. Accepted, coalesced and over the cap give one answer, so a sender cannot probe a device.

W3. A retired handle is dropped and the device registers again. A wake is never queued durably, since the next change sends another.

W4. The server coalesces wakes per device behind a floor, with jitter. The relay caps them per token and per sender, its counters expire within a day, and its log counts outcomes only.

:::

### Transports

| Transport              | Needs the publisher | Platforms      | Decision                                                           |
| ---------------------- | ------------------- | -------------- | ------------------------------------------------------------------ |
| None                   | —                   | All            | **Default**                                                        |
| UnifiedPush, Web Push  | No                  | Android, Linux | No relay needed                                                    |
| APNs through the relay | Yes                 | macOS, iOS     | Opt-in                                                             |
| FCM through the relay  | Yes                 | Android        | Opt-in, where the user chose no distributor                        |
| Web client             | —                   | Web            | Never: it needs a service worker ([](/design/clients/#web-client)) |

### Platform Payload and Limits

The APNs body is a background push with no alert, and the FCM body a data message with one constant key, both at the platform's normal priority with a constant collapse key. Both platforms throttle background pushes and guarantee none, so nothing may be specified against a faster bound than "usually within the hour".

### Cost Model

A relay costs one request and one counter per wake, so its cost grows with devices times wakes. The floor of :rule[W4] bounds it.

### Reserved in v1

The optional `wake` member of `server-info`, the device row's wake registration and its two routes are reserved names. v1 stores and serves none of them.

## Failure handling

A lost relay key retires every handle, and devices seal again to the next pinned key. A stolen one opens handles an attacker already holds to their tokens, until they expire.

## Validation

Nothing is built, so nothing is tested. The tests owed are constant payloads, a handle of fixed length with shared vectors, a registration type with no token in it, and convergence with wakes on, dropped and duplicated.

## Gaps

Hosting, and hiding the server's address from the relay, are open ([#1573](https://github.com/Capsulsaurus/Capsule/issues/1573)).
