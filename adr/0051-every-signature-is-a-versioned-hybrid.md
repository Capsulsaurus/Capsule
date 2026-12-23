# ADR-0051 — Every signature is a hybrid under a versioned suite

- **Status:** accepted
- **Date:** 2026-12-23
- **Supersedes:** —
- **Superseded by:** —
- **Issues:** #1711, #1532, #1505

## Context

Signatures that must hold for decades are Ed25519 or P-256 together with ML-DSA-65, and both must
verify. Signatures that live for minutes or days, and MLS leaves, are Ed25519 alone.

Two things weaken that split. NIST said on 3 December 2026 that it will publish a faster schedule for
retiring classical public-key algorithms
([statement](https://www.nist.gov/pqc/nist-statement-implications-recent-research-cryptographic-security)).
And an MLS leaf is not as well covered as it was thought to be: the hybrid binding signs the leaf's
signature key and not the encryption keys in its KeyPackage. Whoever breaks Ed25519 can reuse a
genuine binding with encryption keys of their own, and receive the album's next keys.

## Decision

Every signature Capsule makes is a hybrid of Ed25519 (or P-256 in hardware) and ML-DSA-65, valid only
if both halves are. This includes MLS KeyPackages and leaves, access tokens, and federation requests
and capabilities. The suite identifier names the pair, the verifier states which suites it accepts,
and a replacement is a new identifier (rules S1 to S3 of `design/cryptography/primitives`).

A hybrid is chosen over ML-DSA alone. The implementations in use have had no independent audit, so for
now the older half protects against a mistake in the newer one.

## Consequences

- A hybrid signature is about 3.4 KB. Each access token and each federated request grows by that
  much, and header limits must allow it.
- Published ML-DSA composites (RFC 10073) are not used for stored records: they would be a third
  encoding of what the current format already holds. Tokens may use one if a library offers it.
- Production albums on MLS (#1359) wait for this decision.

Settled on acceptance:

- **MLS keeps suite `0x004D`, and the device's hybrid key signs each whole KeyPackage and leaf node**,
  encryption keys included. A verifier checks that signature before it uses any key in them. Both
  halves then protect secrecy and membership alike. A suite with ML-DSA-65 leaves and ML-KEM-768
  alone, such as `0x0021`, was refused: it drops the classical half of both, on implementations
  nobody has audited. When a published suite joins X-Wing with a hybrid signature, moving to it is a
  new suite identifier.

Roads not taken:

- **Classical signatures wherever they are short-lived.** Nothing recorded today can be forged later,
  so this is safe until the day it is not, and that day needs a flag-day upgrade of every server.
