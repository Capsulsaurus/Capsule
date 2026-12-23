---
title: Design Overview
description: How Capsule's design docs are organized and where to start
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:2567d12c07d0dae35a5eead90a124d304079fbdc6fffb5458061cf368b5ff05c
governs:
  - capsule-docs/src/lib/docs-map.mjs
---

Capsule is an end-to-end-encrypted personal photo and media store with optional federation. A server keeps the bytes
and cannot read them; the clients hold every key and do every check that matters. These pages say how that holds
together, what it depends on, and where it does not hold yet.

They are the normative specification. A rule marked _planned_ is a contract with no code behind it, and links the
issue that builds it. A page marked tentative or draft is a proposal, not a contract
([](/design/developer-docs/#page-status)).

## The system in one picture

```mermaid title="What each side holds; select a part to open its pages"
flowchart LR
  subgraph client [Client]
    keys[Keys and plaintext]:::client
    verify[Signature and<br/>freshness checks]:::client
  end
  subgraph server [Server]
    gate[Structural checks<br/>without keys]:::server
    index[(Signed records and<br/>key-free facts)]:::store
    blobs[(Sealed blobs)]:::store
  end
  keys -- "sealed blobs, signed records" --> gate
  gate --> index
  gate --> blobs
  index --> verify
  blobs --> verify
  verify --> keys

  click keys "/design/cryptography/"
  click verify "/design/threat-model/validation/"
  click gate "/design/threat-model/validation/"
  click index "/design/filesystem/server/"
  click blobs "/design/filesystem/server/"
```

The server does hold things it can read: accounts and addresses, the signed but unencrypted manifests (ids, sizes,
hashes, times, album membership) and its own logs. [](/design/filesystem/server/#postgresql-what-the-server-knows)
lists them. What it never holds is a key, a photo, a thumbnail or a caption in the clear.

## Where to start

**To review the security.** Read [](/design/threat-model/) for the goals, the adversaries and what is not defended;
[](/design/cryptography/) for the constructions and what they rest on; [](/design/cryptography/keys/) for who holds
which key; [](/design/cryptography/provenance/) for the signed history; then
[](/design/threat-model/validation/) for the checks and [](/design/threat-model/risks/) for the faults those checks
cannot see.

**To review how data is kept safe.** Read [](/design/versioning/) for the nine invariants every version must uphold,
[](/design/transfer/) for what can fail between a device and the server, [](/design/transfer/durability/) for when an
original may be released, and [](/design/backup-recovery/) for what is left after a loss.

**To change the code.** Run `mise run docs-for -- <path>`, which names the pages that govern a file. Read
[](/design/principles/) once, and [](/development/components/) for which crate is which.

**To run a server.** Start at [](/guides/self-hosting/).

## The map

The sidebar groups the pages by the part of the system that implements them. The same map, with the owner of each
subject, is generated into [](/design/principles/#single-source-of-truth).
