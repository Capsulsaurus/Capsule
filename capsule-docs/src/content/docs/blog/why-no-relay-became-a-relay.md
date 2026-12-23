---
title: Why no relay became a relay
description: We ruled out a push relay for good, then found two facts the ruling did not survive. What replaced it carries nothing.
date: 2026-11-29
authors: justin
tags:
  - engineering
  - notifications
audit: none
# Unpublished: Starlight excludes `draft: true` pages from production builds.
draft: true
---

Our notifications page says that Capsule will have no Apple or Google push and no relay run by the
project. It calls the consequence for iOS permanent. We have since accepted a decision to run a relay.
Both positions came from the same rule, and only one of them follows from what the rule was protecting.

<!-- excerpt -->

## Status

No wake transport and no relay is built. v1 has local alerts only, composed on the device
([](/design/notifications/#tier-0--local-alerts)).
:adr[0033]
is accepted. The contract page is still tentative, and the older notifications page still states the
older rule and has yet to be changed. The relay would come after v1. Only names are reserved for it
before then.

## The rule

A server that holds only ciphertext can tell a device that something changed and cannot say what. So
Capsule distinguishes two things. An **alert** is text a device composes for its own user. A **wake** is
a nudge from a server, with nothing in it, that makes a device poll.

The rule for wakes was this: a transport must not need a credential that the operator cannot generate
([](/design/notifications/#3-self-hostable-transports-only)). It is a clear rule and easy to check. Web
Push passes, with a key pair the operator makes. UnifiedPush passes, with a distributor the user picks.
Apple's and Google's services fail, because their credentials belong to whoever published the app. So
does a project relay, because it makes every deployment depend on us.

The rule ended in one hard sentence: iOS has no wake tier, permanently. An event from someone else would
appear when the app is next opened.

## Two facts

**No self-hosted server can wake the published iOS app.** The credential belongs to the publisher. No
configuration, however careful, changes that. The rule was not choosing between a dependent design and an
independent one. On that platform it was choosing between a publisher-run sender and none.

**One of the alternatives could not exist.** The transport table offered Web Push to the web client.
Browser push is delivered to a service worker, and the web client has none by a permanent decision
([](/design/clients/#web-client)). That row could never have been built. It leaves the page whatever
happens to the relay.

## What the rule was for

Stated as a property of credentials, the rule had hidden its purpose. :adr[0033] names two:

1. The server depends on nobody.
2. Nobody outside the deployment learns what happens in a library.

A relay breaks the first only if something needs it. It breaks the second only if it carries something.
So the question became whether a relay could be optional and empty, and we think the proposed one is.

It is off by default twice: the operator enables it for the deployment and the user for each device. No
client depends on it for correctness. Every client has to reach the same state with wakes permanently
unavailable, and only later ([](/design/notifications/#2-wake-is-never-a-correctness-dependency)). The
push itself is a constant.

## How it would work

A device seals its push token to the relay's public key, together with the one server key allowed to use
it and an expiry. It gives the result, a handle, to its server and to nobody else. When something
changes, the server sends the handle, signed. The relay opens it, checks it and its rate limits, and
sends an empty push. The device polls as it always would
([](/design/apps/platform/push-relay/#registration)).

Three choices in this matter most.

- **The relay keeps no registry.** Registration never contacts it, so there is no stored list of devices
  and their servers to lose. A registry would have allowed simpler handles.
- **The server never sees the token.** Sending tokens to the server would have been simpler still, but
  every operator would then hold stable identifiers for their users' devices.
- **There is no visible push.** An encrypted message decrypted by an extension would be delivered more
  reliably. It would also let a server decide when an alert appears, and it would put keys in an
  extension.

An operator who signs their own app can run the same relay with their own credentials. Android devices
with a UnifiedPush distributor do not need it. The web client gets no push at all and polls while it is
open ([](/design/apps/platform/push-relay/#transports)).

## What a relay learns

Contentless is not the same as invisible, and the design says so
([](/design/apps/platform/push-relay/#threats)). The relay sees a device token, the address of the server
that sent the handle, and when. It can tell that a device uses a given server, and it can link one
device's servers with each other. A relay and a server acting together can link an account to a token.
Apple or Google sees the token, the app and the timing.

Jitter, a floor between wakes and not logging identifiers reduce this. They do not remove it. :adr[0033]
therefore requires the opt-in text to say what the relay learns, the linking included. Hiding the
server's address behind Oblivious HTTP was considered and is not proposed for the first release.

## What it does not buy

Not instant delivery. Background pushes are budgeted by the platform and are not guaranteed, and nothing
may be specified against a faster bound than "usually within the hour"
([](/design/apps/platform/push-relay/#platform-payload-and-limits)).

It also costs the project something it did not have: a public service, with keys to keep, abuse to handle
and someone on call. If the relay ends one day, users lose timeliness and nothing else. :adr[0033] counts
both sides of that.

## What is to run

- **CPU per wake.** Nothing has been measured ([](/design/apps/platform/push-relay/#cost-model)).
- **Hosting.** Whether the proposed platform can hold the connection Apple requires is unproven. The test
  is to send pushes from it. A small virtual machine is the fallback.
- **Wake latency and delivery rate.** The share of wakes that arrive, and how long after the change, on
  each platform, with the app in the foreground, in the background and not running.
- **What a wake achieves.** How often a delivered wake gets enough background time to complete a poll.
- **Wake limits.** The caps on the page are starting values to tune.
- **Convergence.** Tests with wakes on, dropped and duplicated have to reach the same state.

## What we took from it

The old rule was checkable, and that made it attractive. It was also written about a proxy, who can
generate the credential, rather than about the property we wanted. When a rule ends in a "permanently",
it is worth asking what it protects and whether that can be protected directly. Here the answer was a
narrower promise: optional, empty, without a registry, and open about what is left.
