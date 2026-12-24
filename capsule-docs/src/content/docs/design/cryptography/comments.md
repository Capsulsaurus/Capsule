---
title: Comments and Reactions
description: Encrypted comments and reactions on albums and photos, over the album's group messages
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:c576d49088a2689f2ddb51cf438c83b4af64b26c97bbb314f1289e8796e320d7
  basis: sha256:276f96c255d426391c1617cb33ec7ac2dcbc7048d815df2f384f4e0679d81415
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs: none # nothing is built; the code will be in the MLS authority and the library
---

People who share an album want to talk about the photos in it. A comment says more about a family than most photos do, so the server must learn neither its text nor that it is one. Nothing on this page is built.

## Threat

The server sees and may withhold or reorder messages. A removed member wants to read on. A member may write under another's name, edit another's words, or delete them. An anonymous holder of a share link is not a member. The limits are those of the album: a member can copy what it reads, a removed member keeps what it read, and the server learns the size and time of each sealed record.

## Design

A comment travels twice. As an MLS application message it is authenticated by the group and readable only by the epoch's members. But MLS deletes a message's key once it is used, so a device that joins tomorrow could never read it. The sender therefore also posts the same record sealed under the epoch's AMK, in the metadata-blob format ([](/design/cryptography/encryption/#metadata-blob-wire-format)), and that copy follows the album's history policy.

```mermaid title="One comment, two copies"
sequenceDiagram
    participant A as Alice
    participant S as Server
    participant B as Bob, a member
    participant C as Carol, who joins later
    A->>S: MLS application message
    S->>B: message
    B->>B: the group proves Alice sent it
    A->>S: the same record, sealed under the AMK
    C->>S: fetch activity
    C->>C: open with the AMKs the policy gave her
```

The record names its target (the album or an asset), holds a comment of at most 4,096 bytes or a reaction of one grapheme, and may say which earlier record it replaces or removes. It keeps unknown keys.

## Rules

:::rules[Activity]{complete planned="#1295"}

A1. A comment or reaction is an MLS application message of the current epoch, and any member, reader or writer, may send one.

A2. The sender also posts the record sealed under the epoch's AMK. A joiner reads past activity within the album's `history_policy`. A removed member reads none of a later epoch.

A3. Activity is ordered by epoch, then by the sender's sequence within it, then by its id. An edit or removal is a later record, so replay is idempotent.

A4. Only the original author edits a record. The author or the album's owner removes it, and a removal hides it on every member's device.

A5. A member's device raises a local alert after it syncs new activity ([](/design/notifications/#alert-classes)). No server composes or relays one.

A6. The viewer of a share link reads and writes no activity.

:::

## Failure Handling

Reporting an abusive comment to the operator is [](/design/moderation/). A sealed copy that does not match any message the group authenticated is an open question (below).

## Open Decisions

1. **Who vouches for the sealed copy.** It is under a key every member holds, so any member could post a copy in another's name. A reader who was not a member at the time cannot check it against the group's message. The record needs a signature of its own.
2. Whether the server can tell activity from other sealed records by size or route, and whether that is acceptable.

## Validation

Nothing is tested.

## Gaps

- [#1295](https://github.com/Capsulsaurus/Capsule/issues/1295): comments and reactions.
- [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): they need albums whose groups have members.
