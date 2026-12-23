# ADR-0050 — The account's root keys leave its devices, and an offline kit backs them up

- **Status:** accepted
- **Date:** 2026-12-23
- **Supersedes:** —
- **Superseded by:** —
- **Issues:** #1710, #1361, #1444, #1583

## Context

Every enrolled device stores the account's master key, wrapped under the library passphrase
(`AccountFile`, `capsule-core/src/crypto/keys/keystore.rs`). The master key opens the identity key,
which signs the list of devices. One compromised device can therefore act as the account, enrol
devices of its own and open every album. Taking the account back means replacing every key (rules C1
and C2 of `design/cryptography/keys`), and none of that is built.

Other end-to-end systems differ on this. Matrix lets a user keep the root of cross-signing off the
device: a master key signs a self-signing key, which signs devices, and its specification says
clients must not store the private part of the master key unless the user asks
([cross-signing](https://spec.matrix.org/latest/client-server-api/#cross-signing)). Signal gives each
linked device the account's identity key, as Capsule does.

## Decision

The master key and the identity key are opened only with the recovery secret, only while an operation
needs them, and are never stored by a device. A device stores its own keys and the album keys it
uses.

- An album escrow is encrypted to a public key derived from the master key. A device can add to an
  escrow and cannot open one.
- Revoking a device takes effect in two steps. The server and peers refuse it at once. Then a
  remaining device opens a new epoch in every album the revoked one could read. No blob is encrypted
  again, and what the device already read is not taken back.
- Every device keeps the sealed escrow, which it cannot open, and can store it again on a server that
  lost it.
- Setup also gives the user a recovery kit: a file, with a part small enough to print. It is useless
  without the recovery secret, and the periodic recovery check covers it.

## Consequences

- A compromised device costs what that device could read and what it signed before its revocation. It
  no longer costs the account.
- Enrolling a device, and replacing the identity, ask for the recovery secret. Today a surviving
  device is enough.
- **A lost recovery secret can no longer be replaced from a surviving device**, because no device can
  open the master key to wrap it again. The remedy becomes a new root: the devices seal the album
  keys they hold to it, and contacts see a new identity. The recovery check matters more, and so do
  shares and trusted contacts.
- Everything sealed under the master key today needs another home: device keys, the album store, drop
  keys and library settings.
- The formats of the account file and the album escrow change.

Settled on acceptance:

- **Any device may suspend another; only the root removes or reinstates one.** A suspension takes
  effect at once at the server and at peers, so an emergency needs no recovery secret. A thief who
  suspends the honest devices has only delayed them: whoever holds the recovery secret undoes it.
- **There is no middle key that signs devices.** It would have to live on a device to be useful, and
  would hand a compromised one the power to enrol others again. Enrolment asks for the recovery
  secret. That also proves, each time, that the user still has it.
- **The order is part of the decision.** The recovery kit, the copies on devices and the periodic
  recovery check ship before the root keys leave any device. Until then a surviving device stays the
  safety net it is today.

Roads not taken:

- **Hardware-bound master key on each device.** It stops a copy of the disk and not malware on an
  unlocked device, which can ask the hardware to open the key.
- **Encrypting every photo again on revocation.** It costs the whole library in transfer and takes
  back nothing the device already read.
