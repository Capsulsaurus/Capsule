# ADR-0045 — Sponsored accounts hand over keys only over an authenticated channel

- **Status:** accepted
- **Date:** 2026-12-01
- **Supersedes:** —
- **Superseded by:** [ADR-0054](0054-a-sponsored-account-belongs-to-its-sponsor.md), in part: how an account leaves its sponsor
- **Contract:** [Sponsored accounts](../capsule-docs/src/content/docs/design/protocol/identity/sponsored-accounts.md)
- **Issues:** #1538, #1386

## Context

A sponsor can provision an account whose keys it holds. The draft had four flaws: the claim carried the account's key,
graduation did not bind the new identity, lifecycle changes were unsigned, and the sponsor keeps keys of albums others
shared with the sponsoree.

## Decision

A claim carries no key; the key crosses the device enrollment channel after a safety-code comparison. A graduation
request is signed by the new identity key and by a hardware-held device key, and the sponsor's release signs its hash;
without hardware, graduation needs the release. Every lifecycle change is a numbered, chained record signed by the
sponsor's identity key, and purging needs a signed close whose window has passed. Graduation replaces the sponsoree's
devices in joined albums and states that earlier epochs stay readable to the sponsor.

## Consequences

- It depends on the enrollment channel's key agreement ([#1514](https://github.com/Capsulsaurus/Capsule/issues/1514)) and on
  device revocation.
- A sponsor must have a device online for the first enrollment.
- A sponsoree without hardware keys cannot graduate against its sponsor's will.
