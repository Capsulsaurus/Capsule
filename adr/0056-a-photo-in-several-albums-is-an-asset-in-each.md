# ADR-0056 — A photo in several albums is an asset in each

- **Status:** accepted
- **Date:** 2026-12-24
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Several albums](../capsule-docs/src/content/docs/design/organization.md#several-albums)
- **Issues:** #1835, #1620, #1597

## Context

An album is the boundary of access: its key opens what is in it, and its members see its history. An asset is in exactly
one album. People put one photo in several, and a second import stored and charged the bytes again.

## Decision

Each album holds an asset of its own over one stored original. The new asset's `create` carries the original's file key
wrapped under its own album's key, and the signed `sealed_epoch` says which epoch the blob's header names. Metadata,
derivatives, history and trash are the asset's own. Nothing in it names the other album. A client recognizes the entries
of one photo by the plaintext digest, and the server by the content address, within what the caller may write to.

A move is the same entry in the target, followed by a signed departure from the source.

## Consequences

- No byte is sent, stored or charged twice, and any entry can be purged without the others.
- Edits are per album. A caption written in one is not seen in the other, which is what keeps the albums apart.
- A member of both albums can tell that they hold one photo, from the content address. A member of one can tell that the
  original was sealed under another key, and not whose.
- An original that is replaced in one album is replaced there only.

## Roads not taken

- **One asset with a list of albums.** Its record would show each album's members the other albums, and one album's
  writers could delete or edit the photo in all of them.
- **Sealing the original again for each album.** It costs the upload, the space and the quota once per album.
- **A shortcut that points at the other album's asset.** It opens nothing for a member who is not in that album.
