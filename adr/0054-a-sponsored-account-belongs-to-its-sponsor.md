# ADR-0054 — A sponsored account belongs to its sponsor

- **Status:** accepted
- **Date:** 2026-12-24
- **Supersedes:** [ADR-0045](0045-sponsored-accounts-hand-over-keys-only-over-an-authenticated-channel.md), in part: how an account leaves its sponsor
- **Superseded by:** —
- **Contract:** [Sponsored accounts](../capsule-docs/src/content/docs/design/protocol/identity/sponsored-accounts.md)
- **Issues:** #1538, #1386

## Context

ADR-0045 gave a sponsoree a way out against its sponsor's will: a request signed by a hardware-held key took effect after
30 days without an answer, and an account being closed could leave without consent. That treated the account as the
sponsoree's own, held in trust.

It is not. Sponsoring gives other people accounts under one's own quota. The sponsor pays for the storage and answers for
what is in it.

## Decision

A sponsored account belongs to its sponsor. Only a release that the sponsor's identity key signed makes it independent,
and it names the hash of one request, so it binds the keys the sponsoree made. The sponsoree may ask at any time and
never force. It keeps reading, exporting and deleting whatever the sponsor permits, suspends or closes, until the purge
after a close.

The timeout, the hardware-key path and leaving while the account is being closed are gone. The rest of ADR-0045 stands:
a claim carries no key, the key crosses the enrollment channel, and every change is a numbered, chained record.

## Consequences

- No rule asks for a hardware key, so an old laptop is as good a device as any.
- A sponsor who refuses, dies or loses the master key leaves the account where it is. The sponsoree's way out is an
  export and a new account, which loses shared albums and the account's history as others see it.
- An unanswered request means nothing, so a server that hides one gains nothing by it.

## Roads not taken

- **Keep the timeout without hardware keys.** Whoever has the KEK, or a copy of the sponsoree's device, could then take
  the account by waiting.
- **Release at a birthday set in the grant.** The sponsor can sign a release on that day. A date in the grant would let a
  server, whose clock decides, bring it forward.
