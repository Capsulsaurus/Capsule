# ADR-0053 — The escrow pins the recovery key, in one record with everything recovery opens

- **Status:** accepted
- **Date:** 2026-12-23
- **Supersedes:** — (amends [ADR-0028](0028-identity-rotation-is-rooted-in-a-recovery-key-with-a-seven-day-lock.md))
- **Superseded by:** —
- **Contract:** [Backup and Recovery, Master-Key Escrow](../capsule-docs/src/content/docs/design/backup-recovery.md#master-key-escrow), [Key Management, Identity Rotation](../capsule-docs/src/content/docs/design/cryptography/keys.md#identity-rotation)
- **Issues:** #1361, #1444, #1583

## Context

ADR-0028 pinned the recovery key with the first directory publish, and stored the escrow and the
sealed identity afterwards in two more writes. Building it showed three problems.

- The first publish happens before the user has seen a recovery secret. It would have pinned a key
  nobody was known to hold, so setup needed a confirmation, a state that lasted until it came, and
  a time limit on that state.
- The recovery key and the escrow come from one secret but changed in two writes. A crash between
  them left an account whose escrow opened under one secret and whose recovery key came from
  another.
- Replacing the master key has to change the wrapped master key and the identity sealed under it
  together, and they were two slots.

## Decision

The escrow is one record: the wrapped master key, the sealed identity and the recovery key's public
half. One statement authorizes it, signed by the recovery key in force or, where there is none, by
the identity key. The new recovery key signs as well. Storing it is what pins the recovery key. The
directory then names the key in force, so that peers can follow it. A client stores the first escrow
only after the secret was typed back, so there is no confirmation and no unconfirmed state to
record. A change that the identity key alone signs waits 7 days in the same slot.

## Consequences

- Escrow, recovery key and sealed identity cannot disagree, whatever crashes.
- A new recovery secret now seals the identity again, which needs a device that holds the master
  key. It always did: only such a device can wrap that key.
- Between the first publish and the first escrow the account has no recovery key, and whoever holds
  the identity key can set one. ADR-0028 had the same window under another name.
- The directory follows the escrow by one write. A device that finds them apart brings the directory
  level, and first checks that the account's own keys signed the escrow. If the device that made the
  change crashed in between, the old key's signature on the change is lost, and peers are warned.
- The server cannot tell whether an album escrow is worse than the one it replaces. A stolen device
  that is not revoked can spoil those slots until another device pushes.

Replacing the keys builds on the one record. The new keys go into the escrow first, and everything
else follows from there. Keeping them sealed under the old master key while the change is under way
would have been simpler to resume without the recovery secret, and it would have handed them to the
thief the change is meant to shut out.

Roads not taken:

- **Letting a session cancel a waiting change.** A thief with the session would cancel the owner's.
  Only the recovery secret in force does.
- **Signing album escrows with the recovery key.** Every push writes them, and the secret is not
  there.
- **Replacing the master key alone.** Its holder has the identity key, and could enroll a device and
  be given the new one.
- **Judging the lock when the change is read by a job.** The time it takes effect is stored with it
  and judged on every read, so no job has to run for the lock to end.
