# ADR-0052 — An account that holds nothing takes the id of its library, once

- **Status:** accepted
- **Date:** 2026-12-23
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Authentication, Adopting a Library's Id](../capsule-docs/src/content/docs/design/authentication.md#adopting-a-librarys-id)
- **Issues:** #1720

## Context

A library works with no server. It mints its own account id when it is created, and every manifest it
signs names that id. A server mints another id at registration, and admits nothing that names any id
but its own. `capsule auth escrow` gave an empty library the server's id and refused one that held
assets, so a library that began offline could never be backed up. The only way out was to import
everything again, which loses its edits and its provenance.

## Decision

The server gives the account the library's id instead. It does so once, for an account that holds
nothing, when the identity key the account is anchored to signs the change. It never gives out an id
it has used. Nothing the library signed changes.

## Consequences

- An account's id is no longer always one the server minted. An id chosen by a client may be a
  duplicate by malice, so uniqueness is checked where it was once a matter of chance.
- **The server cannot tell whose an id is.** An id is not derived from a key, so the signature
  proves who asks and not that the id was minted for them. Whoever learns the id of a library that
  is not on this server yet can take it here first, with a key of their own. The library's owner is
  then refused at this server, and can use another. The thief gains an account and nothing else:
  what the owner signed does not verify under the thief's key, and no peer that pinned the owner's
  key accepts the thief's.
- One library tied to accounts at two servers has one id at both. Whoever sees both accounts can
  link them.
- An account in use never takes an id, so a user with two libraries still needs two accounts.
- Ids that are left, and those of swept accounts, are kept for good.

Roads not taken:

- **Signing the library again under the server's id.** Every manifest of every asset would change,
  the old chains would no longer verify, and a crash half way would leave two histories.
- **Deriving the account id from the identity key.** It would prove ownership of an id. It would
  also tie the id to one key for good, and an identity can be rotated (ADR-0028).
- **A map from old id to new.** Every verifier would need the server's word for it.
