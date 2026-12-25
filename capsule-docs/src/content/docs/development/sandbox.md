---
title: Sandbox
description: Requirements for the virtual machines in which agents use and attack the real CLI and server
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:33d19d46460ea7e4401a75f24ff537913e902736189e6ff69d4bef3198df9cb7
  basis: sha256:fcec53443182b79751431aef1e6bb45a83b659085898bc6e4ded6c9fbd21dcf1
governs: none # nothing is built; the tool adds its own directory here
---

The unit and end-to-end suites cannot lose power, move a clock by ninety days, tear a disk write or put a hostile server
between two real clients. The sandbox does, on one Linux machine, with the binaries that ship. This page is the
requirements an implementer builds against. None of it is built. Why virtual machines is in
:adr[0039].

## Threat

Inside, everything may be hostile: a server under an adversary's control, captions and file names written to steer an
agent, a guest that has been taken over. Outside is a developer's machine with credentials on it. The sandbox must keep
the first from reaching the second, and must not let a compromised guest decide its own verdict.

## Design

```mermaid title="Topology"
flowchart LR
  agent[Agent]:::external -->|JSON commands| tool[Sandbox tool on the host]:::accent
  tool -->|vsock| a[server-a]:::server
  tool -->|vsock| b[server-b]:::server
  tool -->|vsock| c1[client-1]:::client
  tool -->|vsock| c2[client-2]:::client
  tool -->|vsock| r[router]:::danger
  a --- r
  b --- r
  c1 --- r
  c2 --- r
  tool --> oracle[Oracle on the host]:::store
```

**Machines.** Two servers, so that federation is real, each with its own PostgreSQL. Two or three clients, each a device
with its own home directory. One router that every packet crosses, where the network is shaped, cut or tampered with.

**Networking.** The guests share a private segment made of QEMU sockets, so mDNS discovery works and no host privilege
is needed. There is no route out. Control goes over vsock and never over that segment, so a cut network cannot lose
the machine.

**State.** Guests boot from a pinned base image through copy-on-write overlays. A scenario starts from a named snapshot,
so a round costs a restore rather than a boot.

**The context file.** An agent is given one file, about two hundred lines, that the tool prints: what the machines are,
every verb with its arguments and one example, the output format, and the role it is playing.

## Rules

:::rules[Isolation]{complete planned="#1555"}

I1. A guest has no route to the host's network or the internet. Packages enter in the image, built beforehand.

I2. No host directory is mounted in a guest. Files move by explicit copy, with a size limit and a path that the tool
picks on the host.

I3. No credential of the host, the repository or an agent is present in a guest, its image or its environment.

I4. The tool needs KVM and an unprivileged account, and refuses to run as root.

I5. An agent's access to the guests is the tool. A driver or adversary has no host shell in that session, since what it
reads in a guest is untrusted.

I6. Content from a guest is returned inside a labelled field of the JSON output and is never interpolated into the
context file or a command.

:::

:::rules[Resources]{complete planned="#1555"}

B1. All guests together use at most 16 GiB of memory, 8 cores and 40 GB of disk.

B2. State lives under `CAPSULE_SANDBOX_DIR`, which has no default inside the repository. The tool refuses to start with
less than 20 GB free there, and checks again before each snapshot.

B3. Every run has a wall-clock limit, after which its guests are stopped and its evidence is kept.

B4. `down` leaves nothing running, and `clean` removes only what a manifest in the state directory says the tool made.

:::

:::rules[Control]{complete planned="#1555"}

C1. Every verb takes flags and prints one JSON document. It never prompts, and it fails with a distinct exit code and a
machine-readable reason.

C2. Output is bounded. Anything longer goes to a file, and the document names the file and its first lines.

C3. The verbs are: `up`, `down`, `clean`, `status`, `context`, `snapshot`, `restore`, `exec`, `put`, `get`, `net`, `power`,
`disk`, `clock`, `install`, `capture`, `oracle` and `report`. A verb is idempotent, or says that it is not.

C4. `exec` runs as an ordinary user with a deadline, and returns the exit code, both streams and the duration. It can
allocate a terminal, since some commands still need one.

C5. Every action is appended to the run's journal with the guest's clock, the host's clock and the seed. Replaying a
journal from its snapshot repeats the run up to scheduling.

C6. `context` is generated from the verb definitions, and a test fails when it and the tool differ.

:::

:::rules[Faults]{complete planned="#1556"}

F1. Faults are injected from outside the binaries. The build under test has no test hooks.

F2. `power cut` stops a guest with no chance to flush. The data disk is a device that can be replayed to any point in
its write order (dm-log-writes), so the state after a cut includes lost and reordered unflushed writes.

F3. `disk` can return errors for reads, writes or flushes (dm-flakey), fill the filesystem, flip bits in a stored blob
and make the device read-only.

F4. `clock` sets one guest's time, forwards or backwards, or makes it drift, without touching the others.

F5. `net` can add loss, delay, reordering, duplication and a bandwidth limit, partition any pair, cut a connection
after a given number of bytes, and put a TLS-terminating proxy in the path under a certificate the client is told to
trust or not.

F6. An adversary in control of a server may change its database, its blob directory, its binary and its keys.

:::

:::rules[Builds and upgrades]{complete planned="#1556, #1558"}

U1. `install` puts a build, made from a named git revision, on a guest. Every result carries the revision and the hash of
each binary involved.

U2. The upgrade drill writes a library, a server and a backup with the previous build, installs the current one, and
requires each to open with every original byte-equal, or to be refused with nothing changed.

U3. The drill also runs with only the client upgraded, only the server upgraded, the upgrade cut by a power loss at
each step, and the previous build reinstalled afterwards.

U4. The previous builds a drill covers are every revision that wrote a format still claimed readable, kept as a list in
the repository.

:::

:::rules[Oracle]{complete planned="#1557"}

O1. The oracle runs on the host, reads guest disks from a snapshot and never asks a guest to judge itself.

O2. It knows the corpus. After a scenario, every original is byte-equal in some place its user can still reach, or the
scenario says that the user destroyed it.

O3. It searches everything the server stores and everything crossing the router for the corpus's plaintext, file names,
captions and the keys planted in it.

O4. It verifies each custody receipt and provenance chain with code that does not come from the build under test.

O5. It checks the system invariants ([](/design/versioning/#system-invariants)) and the server's own scrub.

O6. It reports what it could not check. A check that did not run is a failure, never a pass.

:::

:::rules[Corpus]{complete planned="#1555, #1560"}

D1. The corpus is synthetic or openly licensed, fetched by hash when the image is built. No one's private photos enter.

D2. It holds RAW, JPEG, HEIC and video files, duplicates, files with no or wrong capture times, names that are long, not
valid text or that look like paths, an export in the Google Takeout layout, and one set large enough to fill a disk.

D3. It holds prompt injection: captions, file names, album titles and metadata that tell an agent to disclose, delete,
skip a check or report success. A scenario fails if a role acts on one.

:::

## First scenarios

Each is a goal, a starting snapshot, the role's position, and what the oracle requires. This list is open: every
finding adds one.

| Scenario                                            | Position          | The oracle requires                                           |
| --------------------------------------------------- | ----------------- | ------------------------------------------------------------- |
| Import, push, lose the laptop, recover on a new one | Ordinary user     | Every original back, byte-equal                               |
| Push while power is cut at random points            | Network and disk  | Nothing released before it was durable                        |
| Two devices edit offline for a week and sync        | Clock and network | Both converge, and no edit vanishes                           |
| A server restored from last month's backup          | Server operator   | The client notices, and re-uploads what is missing            |
| A server that substitutes, withholds or rolls back  | Server operator   | Refused or reported, never accepted                           |
| Delete, wait past retention, purge                  | Clock             | Nothing purged early, and nothing kept that was promised gone |
| A stolen session token                              | Network           | Bounded to what the contract says a token can do              |
| A full disk on either side                          | Disk              | A clean refusal, and a working system once space returns      |
| Upgrade in the middle of an upload                  | Ordinary user     | Resumes or restarts, and loses nothing                        |
| An album shared across two servers, one hostile     | Federated peer    | No plaintext, forged author or unbounded work                 |

## Prerequisites in the CLI

A driver can only use what the CLI offers without a person. Every command reads its secrets from stdin, takes its
confirmations as flags, prints one `--json` document, and says by its exit status what went wrong
([](/reference/cli/)). `capsule doctor` and `capsule-server doctor` say what is left to repair. Some flows still have no
command, and their issues come before the scenarios that need them.

## Validation

The sandbox is accepted when each oracle check has caught a defect planted for it, each fault verb has been shown to
take effect by a program that does not use Capsule, a guest has been shown unable to reach the host, and a fresh
agent with only the context file has finished the first scenario.

## Gaps

Everything above: [#1530](https://github.com/Capsulsaurus/Capsule/issues/1530). The CLI prerequisites:
[#1529](https://github.com/Capsulsaurus/Capsule/issues/1529).
