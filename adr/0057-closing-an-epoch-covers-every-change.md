# ADR-0057 — Closing an epoch covers every change, not only creates

- **Status:** accepted
- **Date:** 2026-12-26
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Closing an Epoch](../capsule-docs/src/content/docs/design/cryptography/write-authorization.md#closing-an-epoch)
- **Issues:** #1788, #1784

## Context

ADR-0036 closes an epoch over the creates it admitted. It leaves every later action to the asset's chain: an edit must
follow the head, so the head was thought to hold it in place. It does not. A chain's head is no secret, and a removed
writer keeps the write key of its last epoch. It can sign an edit, a replacement or a delete on the head of today, and
the record verifies for ever. The server refuses a record below the album's newest epoch, and a server that works with
the removed writer would not.

## Decision

This extends ADR-0036. Where it says create, read record.

**1. What a closing is over.** The set of an epoch holds the pair `(asset_id, manifest hash)` of every record signed
under it: creates, replacements, edits, checkpoints, deletes and restores. One asset has as many pairs as it has records
of that epoch. The digest, its label and the encoding of a pair stay as they were.

**2. Judging.** Every record of a closed epoch is judged as ADR-0036 judges a create. One that came late is held. A
device that does not hold every set closed since cannot tell, and accepts it.

**3. Late records.** A live device of the account admits what a live device of the account signed. Anything else waits
for the user, who admits an asset and with it every late record of its chain.

**4. The author signs again.** A device that finds unsent records of its own under a closed epoch makes them again under
the current one, on the record the server holds. The records it replaces leave the open epoch's set.

**5. Sets that are missing.** A device that lacks a set builds it from the records it holds and keeps it only if it has
the digest the epoch was closed with. It asks nobody for it.

## Consequences

- An album closed before this has a set of creates alone. The set still matches its digest, so the album opens. The
  edits made under that epoch are late now. A live device's are admitted without a question at the next sync, push or
  rotation, and those of a device revoked since wait for the user. There is no second rule for old closings: nothing signed tells the two kinds apart,
  so a removed writer could claim the old one.
- The library that holds such an edit keeps it and shows it. A backup made by a live device restores it, still late.
- A set grows with each edit and not only with each photo. An escrow has room for about 5 000 records, and leaves out
  the oldest sets first. A device recovered without a set accepts what it cannot judge until it has rebuilt the set.
- Some sets cannot be rebuilt: a purged photo's records are gone, and so are those a checkpoint replaced. So are records
  that were unsent when their epoch closed and that their author signed again: the closing names them, and nobody holds
  them any more. An epoch
  closed before this, over creates alone, is not rebuilt either once its photos were edited. The sync names how many
  epochs that is, and their records go on being accepted.
- Derivatives stay outside a closing. A removed writer that works with the server can put another thumbnail beside a
  photo, and cannot change the photo.

Roads not taken:

- **Close over each asset's newest record.** It is smaller. A chain read half way, or one that another device made
  longer since, would then match nothing, and no record could be judged on its own.
- **Refuse an edit below the current epoch.** An honest edit that was accepted before the epoch closed would be refused
  too.
- **Hold a live device's late edit until its author signs it again.** The server may have taken the edit in the moment
  before the epoch closed. It cannot be taken out of the chain then, and every other device would wait for ever.
