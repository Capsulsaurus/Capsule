---
title: Implementation Risk Register
description: Implementation faults that pass every structural check and can still lose, corrupt or disclose data, each with its severity and the independent test that must catch it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:51afe6457dbf7b2815207df3fa59dbb31aaadbb99290e6e1e677a29f4075073d
  basis: sha256:c49a5959325206139e149e7fed37d2fe2a1c6063e85f7bbe69bfa72ded156c71
governs:
  - capsule-core/src/crypto/**
  - capsule-core/src/cbor/**
  - capsule-core/src/metadata/crdt/**
  - capsule-library/src/utils/**
  - capsule-server/src/gc/**
  - capsule-server/src/blob/**
  - xtask/src/drop_kat.rs
---

The rest of the threat model bounds what a faulty or hostile **client** can do to the server and to other clients. This
page bounds a different fault: **Capsule's own code computing the wrong value, consistently**. A wrong value that the
client and the server compute the same way passes every server check, every custody receipt and every durability gate,
because those gates check that the server holds what the client described, not that the description is right
(:rule[design/threat-model#A7]).

Each section is a class of fault and not a known bug, unless its status says so. The register is open: it holds the
classes found so far.

## Severity

| Severity | Meaning                                                                           |
| -------- | --------------------------------------------------------------------------------- |
| Critical | Silent and irreparable loss, or disclosure of plaintext or keys                   |
| High     | A wrong write accepted, a defense bypassed, or loss that someone can still notice |
| Medium   | Transient harm: a quarantine, a refusal, a cost or a crash                        |
| Low      | Degraded behavior with nothing lost                                               |

Severity is what happens if the fault exists. It says nothing about how likely that is, which nobody has measured.

| Severity | Risks                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| -------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Critical | :rule[R1] Wrong content address<br/>:rule[R2] Sealed bytes that do not open<br/>:rule[R3] Wrong STREAM geometry<br/>:rule[R4] Nonce prefix reuse<br/>:rule[R9] Server clock jumps<br/>:rule[R10] What fsync means<br/>:rule[R11] Garbage collection deletes attested bytes<br/>:rule[R19] `verify_asset` fails open<br/>:rule[R20] The plaintext library in OS backups                                                                                                                     |
| High     | :rule[R5] Key derivation that differs between implementations<br/>:rule[R6] Two plaintext dedup hashes<br/>:rule[R7] Serialization drift<br/>:rule[R12] Registers ordered by self-asserted time<br/>:rule[R17] Archives a user's tool cannot read<br/>:rule[R21] Trusted-contact release before the notice period ends<br/>:rule[R22] An MLS receiver that admits an unverified leaf<br/>:rule[R23] Unaudited primitives and in-tree combiners<br/>:rule[R24] Signatures without a context |
| Medium   | :rule[R8] The protocol date is restated<br/>:rule[R13] Metadata sealing order<br/>:rule[R14] The network path is never reported<br/>:rule[R15] Decompression bombs and hostile sizes                                                                                                                                                                                                                                                                                                       |
| Low      | :rule[R16] Search index corruption<br/>:rule[R18] Hand-off judged on device clocks                                                                                                                                                                                                                                                                                                                                                                                                         |

## Rules

:::rules[One value, one implementation, independent evidence]{complete}

L1 (planned #1746). Each value is computed once. The content address, the STREAM geometry, the blob header and commitment,
every key derivation and canonical CBOR are computed only by `capsule-core`, and reached from Swift, Kotlin and the
browser through a binding. A second implementation exists only in tests, where it must be independent. The Swift
import's hasher, and the hash the Apple app takes of a provenance record, are the exceptions today.

L2. A vector generated by the code under test proves determinism and not correctness. A fixture that two sides of a
boundary consume is checked by the side that consumes it, the server route included.

L3. Agreement between client and server is not evidence. Wherever the server re-checks a client value with the same
crate, this register names an independent check.

L4. A risk is closed only when its mitigation runs in CI. A scheduled run does not close one unless a surviving failure
fails a gate.

L5. A new mechanism whose correctness rests on two pieces of code agreeing adds a section here.

:::

The guest-drop fixture is why :rule[L2] exists. It was produced by Rust and reproduced by the same Rust compiled to wasm, so it
pinned a passphrase proof in an encoding that the server refuses for every honest guest.

## Required Test Infrastructure

The mitigations name these by label.

:::rules[Test infrastructure]{complete}

T1. Independent golden vectors: known answers made by an implementation that shares no code with Capsule, committed,
never regenerated by the code under test, and run in CI against every implementation that produces or consumes the
value. They cover the hash; the content address of whole blobs, header included; STREAM ciphertext for an empty
plaintext, one byte either side of a chunk boundary and several chunks; the header and the key commitment; the chunk
root; every HKDF-SHA512 label and the salt layout of each album-key derivation and master-key seal; and canonical CBOR.

T2. Differential hashing: generated inputs go through every way of hashing (one-shot, a reader of arbitrary read
sizes, incremental, incremental while sealing, the server's windows), and each result is compared with a hash from a
different crate.

T3. Open after seal: the sealing pass decrypts every chunk it has just produced, with the header as
associated data and at the offsets a reader will use, and compares the plaintext digest with the source's before the
manifest is signed. A failure aborts the write. With the address and the deep verify, this proves the server holds bytes
that open to the original, which no server-side check can show.

T4 (planned #1747). Property, fuzz and mutation tests ([](/development/testing/)): every round trip and geometry formula has
a seeded property test, every decoder and every file a client maps has a fuzz target, and the code a risk names is
mutation-tested. Many exist; not every risk that cites :rule[T4] has its own.

T5. Fault and interleaving tests: faults injected through the storage and clock ports (an `fsync` or a rename that
returns an I/O error, a clock stepped back) and forced interleavings at named points, in the server's conformance
suites. The suites supply the means and the cases that hold today: each durable step of a blob operation failing in
turn, the collector on a stepped clock, on a failing disk and against a late claim, and the counters on a stepped
clock. A risk that needs a case of its own names it.

:::

## Register

### Wrong content address

**Critical.** A blob is hashed over the wrong bytes, or by a hasher that mishandles a partial final block. The wrong input is harmless: finalization refuses it. A hasher fault both sides share is not. The server stores and receipts an address that is not the SHA-256 of its bytes, every independent reader calls the blob corrupt, and the original was already released.

**Why the checks miss it.** Finalization recomputes the address with the client's own hasher (invariant 14), and the deep verify and the scrub reuse it. Custody proves the server holds the address the client computed, not that the address is right. **What would show it:** another implementation reports a blob with a valid receipt as corrupt. That is reported as an address disagreement, never discarded.

:::rules[Mitigation]{complete}

R1. Whole-blob addresses are covered by :rule[T1] and every hashing path by :rule[T2], and one function in the core computes an address.

:::

**Status.** Closed: `capsule-core/src/crypto/encryption/stream/tests.rs::known_answer_vectors` for whole blobs, `capsule-core/src/crypto/hash/tests.rs::every_hashing_path_agrees_with_another_implementation` for the client's paths and `capsule-server/src/hashing/tests.rs::the_recomputed_address_agrees_with_another_implementation` for the server's. **Owner:** [](/design/cryptography/encryption/#content-address).

### Sealed bytes that do not open

**Critical.** The writer emits ciphertext under the wrong key, associated data or nonce, so every tag fails. Address, receipt, deep verify and `verify_asset` all pass, so the original is released and nothing can open the copy.

**Why the checks miss it.** Every custody check is over ciphertext identity and signatures. The server holds no key. **What would show it:** The first read, after the release.

:::rules[Mitigation]{complete}

R2. The sealing pass passes :rule[T3] before signing, and a release rests on a :rule[T3] record for the exact bytes the receipt names.

:::

**Status.** Closed for what a device seals: `capsule-core/src/crypto/encryption/stream/tests.rs::a_chunk_that_does_not_open_stops_the_write` damages each chunk in turn. The check and the seal share one AES-GCM, so the vectors of :rule[T1] stand beside it. **Owner:** [](/design/cryptography/encryption/#encryption-workflow).

### Wrong STREAM geometry

**Critical.** The ciphertext stride is used as the plaintext stride or the reverse, or the header offset is left out, in a reader, a ranged fetch or an upload. A symmetric fault round-trips on its own implementation and fails on every other.

**Why the checks miss it.** Round trips inside one implementation accept any self-consistent geometry. The fixed vectors cover whole blobs and not ranges. **What would show it:** Tag failures on ranged reads of blobs whose whole-blob check passes.

:::rules[Mitigation]{complete}

R3 (planned #1388). :rule[T1] covers ranged offsets and boundary plaintexts, :rule[T4] proves stitched ranges equal sequential decryption, and one function in the core computes the geometry.

:::

**Status.** Partly: `capsule-core/src/crypto/encryption/stream/tests.rs::ranged_read_matches_sequential` holds, and one set of functions in the core computes the offsets. **Owner:** [](/design/cryptography/encryption/#encryption-workflow).

### Nonce prefix reuse

**Critical.** The random generator repeats (a forked process, a restored VM snapshot, a misconfigured wasm build), or a changed source is re-sealed under a held prefix. Two plaintexts under one key and nonce leak the keystream and the authentication key.

**Why the checks miss it.** Random nonces never collide in tests. A writer's own refusal of a prefix it has emitted is per device. **What would show it:** The server can see one `(asset_id, amk_version, nonce_prefix)` under two ciphertext hashes without a key.

:::rules[Mitigation]{complete}

R4. The server refuses a manifest that repeats a prior one's `(asset_id, amk_version, nonce_prefix)` with a different ciphertext hash, and logs it at `ERROR`. An identical hash is a deterministic re-seal and passes. Prefixes come only from the OS generator, and a test pins the source.

:::

**Status.** Closed for originals: `capsule-server/tests/replace.rs::a_replace_that_reuses_a_nonce_prefix_is_refused`. The generator: `xtask/tests/randomness.rs::clients_draw_randomness_from_the_operating_system_only`. The writer's own refusal is :rule[design/cryptography/encryption#W1], for derivatives too. **Owner:** [](/design/cryptography/encryption/#asset-key-derivation).

### Key derivation that differs between implementations

**High.** A different hash, label, salt layout or output length. Blobs one implementation sealed are _wrong key_ on another, and a divergence may start a needless re-keying.

**Why the checks miss it.** Almost every derivation is in Rust alone. The native software signers repeat one of them, and nothing compares the results. **What would show it:** persistent _wrong key_ for blobs from one platform.

:::rules[Mitigation]{complete}

R5. Every label is in one closed registry in the core, which the documentation shows as it is in the code, and a check fails on a label written anywhere else, in Rust, Swift or Kotlin (:rule[design/cryptography/primitives#D4]).

R5.1. :rule[T1] covers every HKDF-SHA512 label, and a label without a vector fails a test.

:::

**Status.** In part: `capsule-core/src/crypto/kdf/tests.rs::every_label_matches_the_independent_vectors`, `keys/album/tests.rs::every_scoped_key_matches_the_independent_vectors` and `keys/master/tests.rs::every_purpose_opens_the_independent_vectors` cover the core. Nothing compares the native software signers with it. **Owner:** [](/design/cryptography/primitives/#key-derivation).

### Two plaintext dedup hashes

**High.** The Swift import hashes the original with its own hasher over a buffer in memory, while Rust streams it through the core. A catalog column renamed without a version bump may still hold digests of another algorithm. A missed duplicate imports twice; a false one skips a file the library does not hold.

**Why the checks miss it.** Each platform tests only its own hasher, and two digests of different algorithms are both 64 hex characters. **What would show it:** a shared corpus whose digests disagree across platforms; a catalog digest that never matches a re-hash of its file.

:::rules[Mitigation]{complete}

R6 (planned #1746). Swift takes the dedup digest from the core. Until it does, :rule[T1] pins both on one corpus (empty, one byte, 1 MiB and one either side, a sparse file of several GiB). Stored digests name their algorithm, untagged ones are re-hashed or quarantined, and a zero-length read of a source with a size is an error.

:::

**Status.** Open. **Owner:** [](/design/import/pipeline/).

### Serialization drift

**High.** Canonical CBOR differs between encoders; the peering channel's JSON is whatever Rust types serialize to; a value one crate encodes another decodes differently. Valid assets are quarantined, peering stops, or an honest guest is refused.

**Why the checks miss it.** Same-language round trips accept any self-consistent encoding, and a changed derive reads as a refactor. **What would show it:** quarantines on one platform only.

:::rules[Mitigation]{complete}

R7. :rule[T1] covers the canonical encoding every signed record uses, the peering channel has golden fixtures (:rule[design/peering#W8]), and one committed vector pins the drop passphrase proof the browser makes and the real server route admits.

:::

**Status.** Mitigated. The encoding has its vectors (`capsule-core/src/cbor/tests.rs::canonical_bytes_match_the_independent_vectors`). **Owner:** [](/design/metadata/#canonical-cbor-encoding).

### The protocol date is restated

**Medium.** A client types the date, or an API takes it as an argument. One binary can then send two dates (system invariant 8): one ahead claims semantics the build lacks, one behind is refused.

**Why the checks miss it.** Each copy is right when typed and drifts on the next bump. **What would show it:** The CI gate of the rule.

:::rules[Mitigation]{complete}

R8. The constant is exported over UniFFI and wasm, every literal is deleted, and a gate and per-client header assertions keep it so.

:::

**Status.** Mitigated. Every client reads the constant, no API takes a date, and `mise run architecture-check` refuses a typed one. The Swift and Kotlin sides are compiled by their own CI jobs alone. **Owner:** [](/design/versioning/#protocol-version-source).

### Server clock jumps

**Critical.** A restored VM snapshot or a broken time source steps the clock. Ahead, trash is purged before its retention ends, which is irreparable. Behind, sessions, links and counters outlive their bounds.

**Why the checks miss it.** Retention is judged on the wall clock, and one reading of a clock ahead looks like a server that was stopped. **What shows it:** The purge compares the wall-clock time elapsed since its previous run with the time the host counted since boot.

:::rules[Mitigation]{complete}

R9. A purge pass does not run when the two disagree by more than one minute: it logs `ERROR` and waits for an operator or for agreement (:rule[design/filesystem/operations#CK6]).

:::

**Status.** Partly: a clock behind is refused at boot (:rule[design/filesystem/operations#CK3]), and a purge refuses a clock that jumped since the last one (`capsule-server/src/gc/tests.rs::a_clock_that_jumped_past_the_retention_floor_purges_nothing`). The first purge after a boot has nothing to compare with and runs with a warning (:rule[design/filesystem/operations#CK7]), and no fault test steps a real clock yet (:rule[T5]). **Owner:** [](/design/filesystem/operations/#server-clock).

### What fsync means

**Critical.** A volatile write cache acknowledges flushes, an `EIO` is retried and then reports success, or a rename is not followed by a directory sync. A receipt names bytes that never reached the disk, and the original is released.

**Why the checks miss it.** A deep verify made right after the write can be served from the page cache, so it proves only that memory holds the bytes. **What would show it:** The scrub's rolling re-read, and the operator's power-cut drill.

:::rules[Mitigation]{complete}

R10 (planned #1598). :rule[T5] covers every `fsync` and rename site, and the deep read for a release bypasses or drops the page cache for that blob first.

:::

**Status.** Open. Whether dropping the cache works on ZFS and btrfs is unknown. **Owner:** [](/design/transfer/#failure-model).

### Garbage collection deletes attested bytes

**Critical.** A sweep that has confirmed zero references unlinks a blob as a finalization commits onto it, or the reference check misses a holder. A fresh index row and receipt then name nothing.

**Why the checks miss it.** Nothing re-reads the bytes at the moment of the sweep, and five separate stores can hold a reference. **What would show it:** The scrub's row-to-blob check; a verify that answers not stored after a receipt.

:::rules[Mitigation]{complete}

R11. A lock per address orders the sweep and the commit (:rule[design/filesystem/server#GC5]), and the kill-anywhere suite collects without a grace window beside every phase. A schema test fails on any column holding a content address that the reference check does not read and that is not exempt with a reason.

:::

**Status.** Mitigated. **Owner:** [](/design/filesystem/server/#deletion-and-garbage-collection).

### Registers ordered by self-asserted time

**High.** If registers ordered writes by `(ts, device)`, a device whose clock reads 2099 would win every later edit to the register it touched, and nobody could override it. That would be a silent overwrite of what a user meant.

**Why the checks miss it.** Merge tests use honest timestamps. **What would show it:** a register whose winner is not the write at the head of the chain.

:::rules[Mitigation]{complete}

R12. A far-future `ts` wins nothing. Writes are ordered by their position in signed history instead, and a write that claims a deeper position than its carrier is refused ([](/design/metadata/merge/#register-order)).

:::

**Status.** Mitigated. **Owner:** [](/design/metadata/merge/#register-order).

### Metadata sealing order

**Medium.** A sidecar references the manifest that seals it, or a bundle becomes visible before its metadata and provenance blobs finalize. A circular or dangling binding is quarantined on every reader.

**Why the checks miss it.** An older sidecar still carries a good signature by the right device, so only its chain link gives it away. **What would show it:** an old sidecar put back over a newer one.

:::rules[Mitigation]{complete}

R13. Every reader checks that the sidecar's `provenance_chain_hash` equals the sealing manifest's prior hash, and refuses a divergence. A bundle stays invisible until its metadata and provenance blobs are finalized.

:::

**Status.** Mitigated; generated edit sequences are not tested yet (:rule[T4]). **Owner:** [](/design/metadata/#provenance-binding-and-sealing-order).

### The network path is never reported

**Medium.** No app calls the SDK's path setter. A session starts metered, so a phone sends no preview or original by itself, on Wi-Fi either. Before that it started unmetered, and phones uploaded in bulk over cellular.

**Why the checks miss it.** Desktop and CLI tests have an honest path. **What would show it:** a smoke test per platform.

:::rules[Mitigation]{complete}

R14. An unreported path is treated as metered.

:::

**Status.** Mitigated for cost; the apps' reports are not built ([#1799](https://github.com/Capsulsaurus/Capsule/issues/1799)). **Owner:** [](/design/networking/).

### Decompression bombs and hostile sizes

**Medium.** A small compressed body inflates without bound, or a stated length sizes an allocation. The client runs out of memory mid-operation.

**Why the checks miss it.** Tests send well-formed bodies of ordinary size. **What would show it:** :rule[T4], with bombs and oversized lengths at every decoder.

:::rules[Mitigation]{complete}

R15. Every decoded body is capped per operation before it is parsed.

:::

**Status.** Partly: a bomb is cut (`capsule-sdk/src/net/ceiling/tests.rs::a_small_body_that_decodes_past_the_cap_is_cut`), and nothing fuzzes the decoders with stated lengths. **Owner:** [](/design/networking/#compression).

### Search index corruption

**Low.** A truncated file is memory-mapped and the app crash-loops, or damaged full-text tables omit results and smart-album members without a word.

**Why the checks miss it.** It takes a crash or a disk fault at the wrong moment. **What would show it:** a checksum before mapping; an integrity check after an unclean shutdown.

:::rules[Mitigation]{complete}

R16. The suggestion map is read whole and its checksum verified before use, rebuilt when it is bad and never rewritten in place. Opening a library brings the search index in line with the sidecars, and a test holds an incremental index equal to a fresh rebuild.

:::

**Status.** Not built. **Owner:** [](/design/search/).

### Archives a user's tool cannot read

**High.** A reader mishandles data descriptors, ZIP64 fields or very many entries. A user who exports and then deletes the library holds an archive they cannot open.

**Why the checks miss it.** Writing and reading back with the same library passes. **What would show it:** a compatibility matrix.

:::rules[Mitigation]{complete}

R17 (planned #1812). The matrix runs in CI, and every finished part is read back by a different library and checked against its checksums before it is reported finished.

:::

**Status.** Partly: Info-ZIP, 7-Zip and Python read an archive with ZIP64 fields when run by hand. The CI matrix and the read-back are not built ([#1812](https://github.com/Capsulsaurus/Capsule/issues/1812)), and Windows Explorer and macOS Archive Utility are untested. **Owner:** [](/design/export/).

### Hand-off judged on device clocks

**Low.** Where the server does not answer, the origin still judges a hand-off by the last deadline it was given, on its own monotonic clock. It may then upload beside a courier that is still at work. Nothing is lost: the origin releases only on its own receipt.

**Why the checks miss it.** Device clocks agree in tests. **What would show it:** a hand-off overdue on the origin.

:::rules[Mitigation]{complete}

R18. Deadlines are the server's, judged on its clock and sent as durations ([](/design/peering-delegation/)).

:::

**Status.** Built: `capsule-e2e/tests/case_15_upload_delegation.rs` refuses a courier that comes back late. **Owner:** [](/design/peering-delegation/#hand-off-registration).

### `verify_asset` fails open

**Critical.** One function decides acceptance on every client. A fault in it accepts a forged or unauthorized manifest everywhere at once.

**Why the checks miss it.** Positive fixtures pass a function that accepts too much. **What would show it:** negative fixtures.

:::rules[Mitigation]{complete}

R19. There is a negative fixture for each terminal reject reason, and mutation testing covers the function: a surviving mutant fails the nightly run.

:::

**Status.** Partly. The fixtures run on every pull request (`capsule-core/src/crypto/verify_asset/tests.rs::reject_reader_signed_no_write_capability` and its neighbours). The mutation run is nightly and blocks no merge ([#1747](https://github.com/Capsulsaurus/Capsule/issues/1747)), so by :rule[L4] the risk stays open. **Owner:** [](/design/cryptography/write-authorization/).

### The plaintext library in OS backups

**Critical.** The Apple library root is not excluded from system backup, so plaintext originals and the index can reach a provider's cloud. On Android the library is in the app's no-backup directory, and the manifest excludes everything else the app stores.

**Why the checks miss it.** No test reads the Apple platforms' backup configuration. **What would show it:** a build check.

:::rules[Mitigation]{complete}

R20 (planned #1380). The library root is excluded on each platform, and a build test asserts it.

:::

**Status.** Open on Apple platforms. On Android :rule[design/platform-integrations#B6] does it. **Owner:** [](/design/platform-integrations/#the-plaintext-boundary).

### Trusted-contact release before the notice period ends

**High.** The server compares the claim's start with a wall clock that stepped forward, or a veto written at the same moment is lost. A contact recovers the master key before the owner had the full window to block it.

**Why the checks miss it.** The release is a server-side time comparison no client re-checks, and the veto and the release are separate writes. **What would show it:** The release is logged with the claim's start, its time and the vetoes seen, and an owner device that did not expect it alerts.

:::rules[Mitigation]{complete}

R21 (planned #1296). The notice period is measured in database time in the transaction that checks for a veto and releases, and :rule[T5] steps the clock and interleaves the two.

:::

**Status.** Not built. **Owner:** [](/design/backup-recovery/#opt-in-trusted-contact-recovery).

### An MLS receiver that admits an unverified leaf

**High.** A leaf is tied to its device by the device's hybrid signature over the whole leaf. The device that adds a member checks it. A member that processes someone else's commit, or a device that joins by a welcome, would admit the leaf on Ed25519 alone if it did not check too, and post-quantum authentication of membership rests on that.

**Why the checks miss it.** A test that drives the ceremony through an honest committer passes for everyone, because the committer's own check does. **What would show it:** a group whose leaf does not resolve in its user's signed device directory.

:::rules[Mitigation]{complete}

R22. Processing a commit and joining by a welcome verify the device signature over every new leaf, and refuse the commit or the welcome when one does not verify. A test presents each with a leaf whose signature is absent, forged or for another device.

:::

**Status.** Closed: `capsule-core/src/crypto/authority/openmls_authority/tests.rs::a_member_refuses_a_commit_that_adds_an_unverified_leaf`, `a_joiner_refuses_a_welcome_into_a_group_with_an_unverified_leaf` and `a_leaf_without_a_binding_is_refused_on_both_paths`. **Owner:** [](/design/cryptography/mls/).

### Unaudited primitives and in-tree combiners

**High.** `ml-kem` and `ml-dsa` state that they have never been independently audited, and so does `p256`. The hybrid key encapsulations that wrap file and device secrets are composed in this repository. A fault in one of these is a fault in every copy of Capsule.

**Why the checks miss it.** Known answers prove agreement with the standard on the inputs chosen, and nothing about side channels or the inputs not chosen. **What would show it:** upstream advisories, and an independent review.

:::rules[Mitigation]{complete}

R23 (planned #1490). Every primitive, its crate, whether it has been audited, its accepted advisories and what Capsule composes itself are listed in one place. Each accepted advisory names the issue that removes it. An independent review of the combiners comes before v1.

:::

**Status.** Open. The list is in the cryptography overview, and no advisory against a crate on it is accepted. **Owner:** [](/design/cryptography/).

### Signatures without a context

**High.** A device key signs several kinds of object. If the bytes of one kind can be read as another, a signature given for one purpose authorizes another.

**Why the checks miss it.** Each kind is tested against its own verifier, and the decoders differ enough that no known pair collides. **What would show it:** nothing at run time.

:::rules[Mitigation]{complete}

R24. Every kind of object a hybrid key signs has its own signature context, in both halves, and a test proves that no signature verifies under another kind's context (:rule[design/core/crypto/signature-coverage#N7]).

:::

**Status.** Built. **Owner:** [](/design/cryptography/primitives/#signature-scheme).

## Validation

Each risk's status says what runs today. Nothing proves that the register is complete: a class of fault nobody has
thought of has no section.

- :rule[R9]: `capsule-server/src/gc/tests.rs::a_clock_that_jumped_past_the_retention_floor_purges_nothing`, and through the binary `capsule-server/tests/binary.rs::a_purge_refuses_a_clock_that_jumped_since_the_last_one`.

## Gaps

Every open mitigation links its issue in its label.
