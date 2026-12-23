# ADR-0036 — Closing an epoch fixes what it admitted, and the group commits to its key history

- **Status:** accepted
- **Date:** 2026-11-30
- **Supersedes:** —
- **Superseded by:** —
- **Contract:** [Cryptography — Write Authorization](../capsule-docs/src/content/docs/design/cryptography/write-authorization.md)
- **Issues:** #1505, #1359, #1360, #1476

## Context

A manifest is authorized by the write-tier key of the epoch it names, and a replace or a lifecycle
action must also follow the asset's chain head. A create has no head. Its epoch is bounded above by
the group's and below by nothing, so two creates signed under the same earlier epoch verify alike,
whether one was uploaded before that epoch closed or written long after it. Accepting every earlier
create is deliberate: a photo is valid when it was written, even if its writer later leaves.

A joiner also receives earlier epochs' AMKs and write-tier public keys in a history bundle. The
sender rule of ADR-0027 limits who may send it. Nothing the group agreed on says what it must hold.

## Decision

**1. Closing.** The commit that opens epoch *n + 1* carries, in its authenticated data, a digest over
the sorted `(asset_id, create manifest hash)` pairs admitted under epoch *n*, and their count. The
committer has read the feed to its head. Members keep the pairs; a device that lacks them obtains
them from a member and checks the digest. Under `ReferenceAuthority` the epoch attestation
carries the digest instead.

**2. Judging.** A create at the current epoch is judged as today. A create at a closed epoch is
accepted only if that epoch admitted it, or a later **admission** names it.

**3. Late creates.** An upload made offline, or not yet visible to the committer, arrives after its
epoch closed. It is **held**, never refused or deleted. A current writer that can open it and has
checked it signs an admission: `(asset_id, create manifest hash)` under the current epoch's
write-tier key and its device key. The blob is not re-encrypted. The author's own client does this
by itself while the author is still a writer; for anyone else it is the admitting user's explicit
decision. A client releases a local original only once its create is admitted.

**4. Key history.** The group context carries
`H(n) = SHA-256("capsule key history v1" || H(n-1) || album_id || n || write_tier_pub || amk_commitment)`,
extended by every commit. A history bundle holds every earlier epoch's public values, and the secret
ones its policy allows. A joiner recomputes the chain to the value in the GroupInfo its Welcome
carries and refuses the bundle on a mismatch. A delivered AMK must match its commitment.

## Consequences

- Signed and stored bytes change: commit authenticated data, the epoch attestation, the admission
  record, the group context and the history bundle. It is cheap before the freeze and not after.
- A server that hides a create from the committer delays it. It cannot lose it: the create is held,
  the author still has the original, and an admission restores it.
- The release gate gains a condition, and a removed writer's unseen uploads need someone's decision.
- The digest is over a set, so its cost is one hash per create per epoch, and one pass at closing.
- A committer that forks the group for a joiner alone is out of scope: the joiner's epoch secrets
  then match no other member's.

Roads not taken:

- **Refuse every create below the ceiling.** Simple, and it drops valid photos uploaded late.
- **Check the signer's revocation.** A revoked device's earlier photos must keep verifying.
- **Trust the server's receipt time.** The server is not trusted for authorization.
- **Re-encrypt late uploads.** It costs a re-upload for a question of authority.
