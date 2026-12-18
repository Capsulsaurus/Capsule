# Security Policy

Capsule is in alpha. It has had no independent security audit, and nothing has been released. Do not rely on it to
protect real data yet.

## Reporting a vulnerability

Report it privately through a
[GitHub security advisory](https://github.com/Capsulsaurus/Capsule/security/advisories/new), never in a public issue.
Include the commit, what an attacker needs, and the smallest reproduction you have. A report against a design rule
with no code behind it yet is welcome too.

One person maintains the project, so there is no guaranteed response time. Please agree a publication date in the
advisory before you publish details. You are credited there unless you ask not to be.

## Scope

In scope: anything that discloses plaintext or keys to the server or the network, forges provenance or authorization,
loses or corrupts an original, or lets a version mismatch do so; and the server's availability and account security.

Read first, since these are known and stated:

- [What the threat model does not defend](https://capsule.justinchung.net/design/threat-model/), including a
  compromised device and plaintext at rest on your own devices.
- [Open risks](https://capsule.justinchung.net/design/threat-model/risks/), and every rule marked planned.
- [Accepted dependency advisories](deny.toml), each with its reason.

Out of scope: the deferred native apps, and denial of service that needs more resources than the server it stops.

## Supported versions

Fixes land on `master`. Once releases begin, the latest release receives them.
