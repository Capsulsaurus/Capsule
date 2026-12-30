---
title: Backup and Recovery
description: The single root of recovery, the escrows that hang from it, the portable backup artifact, and the paths back from each loss
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:05bb53a1ecb3896c3381ca60c759ca30969960b659f062b3c843da450d56a7ef
  basis: sha256:839da627eceb573ef7bbc7a641d72c23b90a1e59060d648d3f83af86bc852dd6
governs:
  - capsule-core/src/backup
  - capsule-core/src/crypto/pwkdf.rs
  - capsule-core/src/crypto/keys/albumstore.rs
  - capsule-server/src/escrow
  - capsule-server/src/routes/escrow.rs
  - capsule-sdk/src/recovery
  - capsule-library/src/lifecycle/backup.rs
  - capsule-library/src/album_store.rs
  - capsule-library/src/lifecycle/recovery_copy.rs
  - capsule-cli/src/remote/recovery_kit.rs
  - capsule-cli/src/backup.rs
---

End-to-end encryption moves the risk of loss onto the user: no one can reset a key nobody else holds. Recovery therefore has one shape. **A single secret, held by the user, opens everything, and nothing else does.** Holding it restores every asset the server holds and every asset in a backup artifact, even after every device is lost.

## Single-Root Invariant

```mermaid title="Everything hangs from one secret"
flowchart TB
    secret["Recovery secret<br/>(held by the user)"]:::accent
    secret --> escrow["Master-key escrow<br/>(on the server)"]:::server
    secret --> artifact["Backup artifact<br/>wrap key"]:::store
    secret -. "shares" .-> shamir["Shamir shares (opt-in)"]:::client
    escrow --> master["Account master key"]:::accent
    master --> identity["Sealed identity"]:::server
    master --> albums["Album key escrows"]:::server
    albums --> photos["Every album's<br/>past and present keys"]:::client
```

Two secrets would be two things to lose and two things to steal. A second path that skipped the master key would be a backdoor however well it was meant.

:::rules[One root]{complete}

I1. Every recovery path ends at the one account master key, and the recovery secret, or a quorum of its shares, is the only user-held secret class. No feature adds a second escrowed secret class or a path around the master key.

I2. The escrow, the artifact's wrap key and the shares derive from that secret. Album key escrows, drop-key escrows and the sealed identity are wraps reachable from the master key, not roots.

I3. The server never holds an asset whose album key it does not also hold in escrow. An asset held back for that reason exists only on its device and is shown as not yet recoverable.

I4. An artifact stays bound to the secret in force when it was exported, so rotating the secret ends with guidance to re-export or destroy old artifacts.

I5. An export takes only the recovery secret in force, and proves it by opening the account's escrow with it before it writes anything. Under any other passphrase every album key in the file could be guessed offline. The client asks the server which escrow is in force. When the server cannot be asked, this device's copy decides (:rule[V1]) and the client says so, because a lost server is when an export matters most.

:::

## Threat

A server that keeps the escrow and attacks it offline. A stolen session, or a stolen device, that overwrites it. A thief with a backup file. A revoked device that forges an old backup. A contact, or a server, that tries to recover an account whose owner is alive.

What is not defended today, first:

- **The server can still lose or withhold the escrow**, or serve an old one. No signature stops that. A device that saw a newer one reports it (:rule[E7]) and can store it again (:rule[V1]); a new machine that recovers cannot tell, unless the user has a kit.
- **A lost escrow comes back only from a copy.** The 7 days protect an escrow that is in place. Once the server lost it, nothing there tells an old escrow from a new secret, since the identity key signed both. So the server takes neither (:rule[V6]), and somebody with a fresh sign-in, an old escrow they saved and no key cannot keep the owner's copy out. The cost falls on an account no device of which kept the current escrow: it can set up recovery on that server no more. A recovery kit still opens it on a new device, but does not refill the slot. While a device or a kit is left, its owner moves the photos to a new account.
- **An older slot under a replaced secret can still be in the way.** A server may hold the escrow from before the secret was replaced. When its directory went back too, as after a restore of its whole database, the device refuses that directory (:rule[design/cryptography/devices#D4]) and stores nothing. When the server has the directory that names the new key, a copy one generation above it follows it, at once or after the wait. `--restore` says how long the wait is, and running it again does not start it again. A copy further above is refused, and `--restore` says so, until the operator restores a later backup.
- **Album slots are as strong as the weakest device.** A stolen device that is not revoked can store an album escrow that opens nothing. Another device that holds the album stores it again at its next push, and until then a recovery misses that album.
- **A password yields everything but the secret.** Fetching the escrow needs only a session, because recovery runs on a device that holds nothing else. The secret's entropy is the whole defence.
- **Whoever has the secret has the library**, and the same secret opens every artifact exported under it.

## Master-Key Escrow

The account master key is stored on the server wrapped under a key derived from the recovery secret by Argon2id. The wrapped blob can be attacked offline for ever, so the derivation's cost is only a constant factor and the secret must carry the strength itself. A short PIN is safe only behind hardware that limits guesses, which Capsule does not have; a server's rate limit is no substitute, since the blob can simply be downloaded.

:::rules[Master-key escrow]{complete}

E1. The recovery secret carries at least 128 bits. Capsule mints 256, shows them once, and stores nothing until the user has typed them back. There is no PIN.

E2. An account has one escrow. Replacing it deletes the old blob, and setup refuses to replace one unless told to.

E3. Setup makes the library and the signed-in account name one id before it stores anything ([](/design/authentication/#adopting-a-librarys-id)), and makes its device a member of the account's published directory first. A refusal writes nothing.

E4. A session cannot change a slot. Every store carries a signature over the account, the slot, the hash of what it holds and a generation one above the stored one. An empty slot is the exception (:rule[V6]). The server checks it against keys it already holds, and refuses one that is unsigned, signed by another key or stale. A captured request therefore stores nothing twice.

E5. The escrow holds the wrapped master key, the sealed identity and the recovery key's public half, and is replaced as one record. It follows the recovery key's change rule (:rule[design/cryptography/keys#Z4]): at once when the current recovery key signs, and otherwise after 7 days, in which it is announced and can be cancelled. The new recovery key signs too, so an escrow never names a secret its maker did not have.

E6. An album slot is signed by an unrevoked device of the published directory. It cannot wait on the recovery secret, because every push writes it.

E7. Each device remembers the generation and hash it last checked against the account's keys, never only a number the server named. A sync and `capsule auth recovery` report a change this device did not make, a change that waits, an older escrow brought back and one that is gone. The server records every replacement, and every change that starts to wait or is cancelled, in the [](/design/activity-log/).

E8. Storing the escrow also needs a fresh credential (:rule[design/authorization#F3]).

E9. Every fetch of the escrow is recorded in the activity log.

:::

### Album Key Escrow

The master key opens the account, but not its photos: an album's keys are exported from its group state and then only stored, so nothing can derive them again. Each album's keys are therefore escrowed beside the master key, sealed under it.

::source{file="capsule-server/src/escrow/mod.rs" symbol="MAX_ALBUM_KEY_ESCROW_BYTES"}

:::rules[Album key escrow]{complete}

K1. One blob per album holds every epoch's key, the write and admin seeds, and the album's signed ledger, sealed under the master key and bound to the album's id. A recovered device can read and write as the one that escrowed it. The album's MLS group is not in it, nor in a backup (:rule[design/cryptography/album-keys#A5]).

K2. Every push first lists the escrows and stores each album the server lacks or that this device strictly extends, before it sends any asset.

K3. An asset whose album is not covered is held back (`album_keys_not_escrowed`), never sent unrecoverable.

K4. An escrow is replaced only by one holding every epoch it holds, under the same keys. A slot is never deleted. The pushing client enforces both, because the server cannot see inside. The server takes only the generation after the one it holds, so of two devices that push at once the second reads again before it stores. A slot it lost may start at any generation up to 2^32, and a device starts it above the one in its copy.

K5. An account's slots are bounded in size, number and total. A store past a bound is refused and writes nothing.

K6. Recovery fetches the escrows first and adopts every album before anything creates one, so a recovered library cannot mint fresh keys under an album its other devices already use.

K8. A seed or an authority that this build refuses costs that album its writes and nothing else. The album is recovered with its content keys, the refused bytes are kept (:rule[design/filesystem/client#L10]), and they never replace a copy the server holds.

K7. An escrow that opens but is inconsistent refuses the recovery and the new library is removed. One that does not open under this master key is skipped: it belongs to an earlier library, and refusing it would lock the account out for good.

:::

Two devices that rotate the same album independently each hold an epoch the other lacks. Neither may replace the other's escrow, so the second device's new assets are held back until they are reconciled, which waits for group membership ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)).

### Recovery Kit

A server that breaks, closes or loses the escrow would leave the account to whichever devices are left. Once the root keys leave the devices (:adr[0050]), no device could make a new copy. So the sealed bytes are also kept on every device, and the user can keep a copy that depends on neither. The root keys are still on every device today ([#1710](https://github.com/Capsulsaurus/Capsule/issues/1710)).

:::rules[Offline copies of the escrow]{complete}

V1. Every device keeps the current sealed escrow, the sealed identity and the album escrows as the server holds them, from the moment it stores them itself or its next sync. It keeps only an escrow whose recovery key its account's directory names. Under the key the copy has too, that is none older than the copy; under another, it replaces the copy, whose secret is no longer the account's. It keeps an album escrow only if it opens and holds no older epochs than the copy does. The generation the server gives an album is nobody's signed word, and decides only between two of one epoch. An album the server no longer lists stays. When the server has lost the escrow or went back to an older one, the device says so and stores its copy again on request. It does the same for every album the server lost, whether or not it holds the album itself. A backup the account's keys do not vouch for is fetched once and not again, so it does not use up the fetches a recovery needs.

V2. After setup the client offers a recovery kit: a file with those same sealed bytes, and a printable part with the wrapped master key and the sealed identity. Every printed line has a number and a check, so a typing mistake is named by its line.

V3. The kit is useless without the recovery secret, and says so. It never contains the secret, and the client advises keeping the two apart.

V4. Recovery accepts the kit in place of a server. The printed part alone restores the account's identity. The album keys come from the file, or from the server and whatever a device stores there again.

V5. The client remembers the kit it wrote last. The recovery check says when that one is out of date, because an album or an epoch was added since or the recovery secret changed.

V6. A server that has no escrow for an account takes one of any generation up to 2^32, if the recovery key the account's directory names signed it. While the directory names one, no other escrow fills the slot, not even one the identity key signed: it may be an old one that somebody saved. An account whose directory names none is at its first setup, and the identity key is enough. It also takes such a copy over an older escrow under the same key, which a server restored from its own backup has. Any other store over an escrow must be the next generation. The bound keeps a hostile client from using up the numbers, and a copy never takes the place of a later escrow or of one under another key.

:::

## Recovery Paths

| #   | Path                                                                  | Survives                            | Status                                                                   |
| --- | --------------------------------------------------------------------- | ----------------------------------- | ------------------------------------------------------------------------ |
| 1   | Recovery secret → master key → album escrows ([](#master-key-escrow)) | Loss of every device                | Built                                                                    |
| 2   | Another device ([](/design/device-enrollment/))                       | Loss of some devices                | Built in the command line                                                |
| 3   | Another owner of the album                                            | Lost membership                     | Not in v1                                                                |
| 4   | Backup artifact ([](#backup-artifact))                                | Loss of the server or the account   | Built in the command line                                                |
| 5   | Rebuild from sidecars ([](/design/filesystem/maintenance/#repair))    | A lost or damaged index             | Built                                                                    |
| 6   | Copies on other devices or peers (ciphertext, not keys)               | Loss at one server                  | Built: `capsule push` sends again what the server lost                   |
| 7   | Trash ([](/design/organization/#recycling))                           | A mistaken delete                   | Built                                                                    |
| 8   | Trusted contacts ([](#opt-in-trusted-contact-recovery))               | The owner can no longer act         | Not built ([#1296](https://github.com/Capsulsaurus/Capsule/issues/1296)) |
| 9   | Recovery kit ([](#recovery-kit))                                      | Loss of the server and every device | Built in the command line                                                |

Every failure must recover through at least one. A share-link guest has no library to recover.

## Backup Artifact

The artifact is a portable, encrypted, signed copy of a library that only Capsule restores. It is not the plaintext copy a user takes out ([](/design/export/)), nor the bundle one device hands another to upload ([](/design/peering/#delegation)).

### Container Format

```text
backup.tar                                  # uncompressed, sorted, normalized headers
├── VERSION                                 # plaintext: format, suite, wrap salt and cost
├── MANIFEST.cbor                           # entries, hashes, exporter; HMAC and hybrid signature
├── keys/amk-ledger.cbor                    # every needed album key, sealed
├── library/attestation-keys.cbor           # pinned server keys, verbatim (optional)
├── blobs/{hash}                            # ciphertext
├── meta/{blob_id}                          # sealed metadata
├── create-meta/{asset_id}                  # the create's own metadata blob, if edited since (optional)
├── provenance/{asset_id}                   # full chains
├── receipts/{asset_id}                     # custody receipts, verbatim (optional)
├── attestations/{asset_id}                 # signed verdicts, verbatim (optional)
├── authority/{album_id}                    # admin key and signed epoch ledger
└── docs/{album|stack}/{id}                 # sealed label records (optional)
```

:::rules[Container]{complete}

C1. The artifact depends on no device key, server or group ratchet state: the secret alone decrypts every blob in it. It restores everywhere, whatever exported it.

C2. The secret's derived wrap key is only expanded, never used directly. The album-key ledger and the MANIFEST use separate subkeys, and every export draws a fresh salt and nonce.

C3. It streams on export, with no central directory, and the MANIFEST precedes every blob.

C4. Restore streams too, and never holds a whole original: it verifies the artifact in one pass and commits in a second. Nothing is written before the first pass ends, and the second checks every entry it reads again, so an artifact that changes between the two is refused rather than trusted.

C5. Export is deterministic once opened: sorted entries and normalized headers, differing only in the salt, the sealed ledger and the MANIFEST over it.

C6. Only format 3 is read. Any other is refused by name, and an unknown suite is refused. Optional entries are additive: a reader that does not know one verifies and skips it.

C7. The authority entry is public and grants nothing: an album new to the library restores read-only. Its ledger's signature chain is re-verified, and it never replaces an authority the library already has. An older ledger than the library has seen gives the album's keys and photos and is not put in force (:rule[design/cryptography/write-authorization#A4]). An MLS album exports none.

C8. Receipts, attestations and key pins are restored byte for byte, so a restored library keeps its evidence and does not trust whatever key the server next publishes. Pinned histories that each hold a key the other lacks refuse the restore before anything is written.

C9. The metadata blob a `create` was signed over travels when an edit has replaced it, so an asset never uploaded can still upload its create. A carried blob that does not answer the create's hash is dropped with a warning.

C10. Label records travel sealed under their album's key, and restore merges them.

C11. An export is written under a temporary name and renamed once its last entry is flushed. A failed export leaves the previous one untouched.

:::

### Command Line

:::rules[Commands]{complete}

L1. `capsule backup export`, `verify` and `restore` read the secret from a prompt or standard input, never from an argument. Restore is a dry run unless given `--commit`.

L2. An export checks first and fails before it writes anything. It names each photo whose original is not on the device.

:::

## Backup Verification

Restore must not let a backup overwrite something newer, or admit a photo its owner never made. Trust is per asset: the artifact's own signature proves nothing about any photo inside it.

:::rules[Restoring]{complete}

B1. The MANIFEST's HMAC, then the exporter's hybrid signature, then every entry's hash are checked before anything the keys open is used. An original is hashed and decrypted in the same read, and its plaintext is discarded in that pass. The HMAC finds damage; the signature stops a holder of the secret who rewrites the MANIFEST. A file the manifest does not name is dropped, evidence logs included.

B2. An export is refused unless every key its assets need is in the artifact's own ledger. A restore treats an asset whose key is missing as failed (:rule[B5]).

B3. The exporter's key comes from the account's pinned directory, never from the caller, and an exporter absent from its history is refused.

B4. A revoked exporter is accepted and reported. No time is compared, so backdating gains nothing: opening an artifact needs the secret, and every asset in it is judged on its own.

B5. Each asset's ciphertext is hashed and decrypted, and every record of its chain verifies in order against the account's device directory and the album's authority. An asset that fails is named, not written, and never stops the others. A peer's artifact is held to the same. For an album the library has never seen, the only authority is the one the artifact carries, so there the device signatures are the independent proof.

B6. An earlier record of an epoch whose key is not held stands once its signatures and place verify. A record that came after its epoch closed (:rule[design/cryptography/write-authorization#C3]) is restored when a device that is not revoked made the file, because that device showed the photo with it, and it still waits for the user. A record pending for any other reason refuses the asset. Without the account's directory every asset is refused.

B7. A dry run makes every check the restore makes and writes nothing. Its report gives each asset one outcome, the same one the restore then gives it.

B8. A restore never overwrites newer local state. An identical head is a no-op, any other held head is left alone, and only an absent asset is applied, with its chain. A restore of an asset that fails removes only the files it wrote, so an original that was already in place stays. A file that has the name of the original and is another or a damaged one goes to quarantine (:rule[design/filesystem/client#L17]), and the restore goes on.

B9. An asset the library knows with another head is set aside and named, never left out silently. The report says whether the copy in the file is older, newer or divergent, or whether the library purged the asset.

B10. The MANIFEST records the exporter, the source version and every chain head. Its export time is audit-only.

B11. An added asset takes over its sealed metadata, captions, labels, rating and capture date included, and is filed under that date. The metadata has to be the blob the asset's chain commits to, open under the album's key, and verify under the device that signed the record. If it does not, the original is still worth restoring: the asset gets a stand-in made from its signed history, and the report counts it and names it. Metadata a newer version of Capsule wrote refuses the asset instead, because a stand-in would be signed over what this version cannot read.

B12 (planned #1614). The dry run also decodes each asset, in the sandboxed decoder ([](/design/clients/#sandboxed-decoder)).

B13 (planned #1868). The version in the file of an asset that was set aside is offered read-only.

:::

## Recovery Mechanisms

### Default Mechanisms

The recovery secret shown at setup, and a surviving signed-in device ([](/design/device-enrollment/#cross-device-add)).

### Opt-in: Shamir Secret Sharing

The secret can be split into shares, any two of three by default, so that losing one loses nothing and finding one reveals nothing. The arithmetic is built and tested; no command or app offers it yet.

:::rules[Shares]{complete}

S1. Fewer than the threshold of shares reveal nothing. Reconstruction happens on a client only.

S2 (planned #1612). Each share is wrapped under its own passphrase, and the server never sees more than one share or the seed.

:::

#### Share Wire Format

:::rules[Share format]{complete}

W1. A share is one nonzero byte `x`, then one GF(256) byte per seed byte over the polynomial `0x11d`, with uniformly random coefficients.

W2. A malformed, zero-`x` or repeated-`x` share is a typed error, never a panic.

W3. Shares from the retired `sharks` crate (RUSTSEC-2024-0398, which leaks about 0.18 bits each) use this encoding and stay recoverable.

:::

### Opt-in: Trusted-Contact Recovery

People named by the owner can recover the account when the owner cannot, after a notice period the owner can stop. One limit is fundamental: the notice period is the server's to enforce, because nothing in a share holds time. **A server that colludes with enough contacts, or with whoever holds the printed cards, can skip it.** Someone who cannot accept that names no contacts.

:::rules[Trusted contacts]{complete planned="#1296"}

T1. The seed is sealed under a random key split in two. The server stores one half beside the sealed seed; the other is split among the contacts, each share sealed to that contact's identity. Either side alone learns nothing, and the sealed seed is a wrap of the same seed (:rule[I1]).

T2. A signed claim starts the notice period the owner chose: 7, 14 or 30 days. Every owner device raises a local alert on its next sync.

T3. Any owner device, or the recovery secret, blocks the claim with a signed refusal.

T4. After an unblocked notice period the server releases its half, and enough contact shares recover the master key on a new device.

T5. Printed cards may stand in for contacts. Each carries a claim key that signs claims and nothing else, under the same notice period.

T6. Removing a contact, or rotating the recovery secret, re-issues every share and deletes the old server half, which makes old shares inert.

:::

## Recovery Verification Cadence

A secret written down once and never checked is often wrong when it is needed. The check must never become a lock-out or a way to test guesses. The command line runs it (`capsule auth recovery --check`), and a sync says when a check is due. The apps do not yet (:rule[Q2]).

### Local Verification

:::rules[Checking the secret]{complete}

O1. The check is local: it unwraps a cached copy of the escrow and compares a derived tag with the device's, never raw key bytes. It needs no server, and no failure locks anything.

O2. A stale cache is refreshed before a failure is recorded, once, and before comparing when a newer one is known to exist.

O3. Online, the same device also compares the server's generation and hash with its record (:rule[E7]). A mismatch is an alert, never a failed check.

:::

### Schedule and Triggers

:::rules[Schedule]{complete}

Q1. A check is due 7 days after setup, then at 90 days, backing off to 180 after two successes in a row. It can be snoozed, at most three times running.

Q2 (planned #913). An app runs this schedule, and delivers it as the pre-armed recovery alert ([](/design/notifications/#alert-classes)).

Q3. The schedule starts when a device first sees the escrow, and again with every other escrow.

Q4. The command line follows this schedule: `capsule sync` and `capsule status` say when a check is due.

:::

### On Repeated Failure: Guided Re-Wrap

:::rules[Re-wrap]{complete}

R1. After three failures across at least two sessions, or an explicit "I lost it", a fresh secret wraps the same master key. No photo is re-encrypted and no address changes.

R2. Without the old secret the replacement waits out the time lock, and the old escrow stays in force until it takes effect.

R3. The user types the new secret back, shares are re-issued if enrolled, and the guidance on old artifacts is shown. Rotating the master key itself is the compromise procedure ([](/design/cryptography/keys/)).

:::

## Failure Modes

| Failure                                     | Detected or contained by                                                             | Recovery                                                        |
| ------------------------------------------- | ------------------------------------------------------------------------------------ | --------------------------------------------------------------- |
| Every device lost                           | The user                                                                             | Path 1                                                          |
| Recovery secret lost                        | The verification check                                                               | [](#on-repeated-failure-guided-re-wrap), while a device remains |
| Artifact missing an album key               | Refused at export (:rule[B2]); a restore names the assets it cannot open (:rule[B5]) | Export again                                                    |
| Escrow overwritten through a stolen session | :rule[E4] refuses it                                                                 | None needed                                                     |
| An old escrow sent into a lost slot         | :rule[V6] refuses it                                                                 | None needed                                                     |
| Escrow or album slot lost by the server     | A sync; :rule[V1]                                                                    | `capsule auth recovery --restore` on a device with a copy       |
| Escrow replaced by a compromised device     | :rule[E5] delays and announces it                                                    | Cancel with the recovery secret                                 |
| Album slot replaced by a compromised device | Nothing at the store; the next push finds it short (:rule[K2])                       | Escrow again from a device holding the album                    |
| Only backup made by a since-revoked device  | :rule[B5], per asset                                                                 | Restores                                                        |
| A contact claims while the owner is fine    | Unbuilt; :rule[T2]                                                                   | Block the claim                                                 |

## Validation

- Escrow: `capsule-core/src/backup/tests.rs::master_key_escrow_round_trip`, `capsule-server/tests/escrow.rs::a_session_without_the_accounts_keys_stores_nothing`, `capsule-server/tests/escrow.rs::a_stale_session_cannot_overwrite_the_recovery_path`, `capsule-server/tests/escrow.rs::album_key_escrows_are_scoped_to_their_account_and_refused_with_codes`, `capsule-server/tests/escrow.rs::a_new_secret_the_old_one_did_not_sign_waits_and_can_be_stopped`, `capsule-core/src/crypto/escrow_write/tests.rs`.
- Artifact: `capsule-core/src/backup/artifact/tests.rs::exports_of_the_same_input_are_equal_once_opened`, `capsule-core/src/backup/artifact/tests.rs::tampering_an_entry_is_detected`, `capsule-core/src/backup/artifact/tests.rs::wrong_exporter_key_is_rejected`, `capsule-library/src/lifecycle/backup/tests.rs::an_exporter_outside_the_directory_is_refused_and_a_revoked_one_reported`, `capsule-core/src/backup/artifact/tests.rs::another_artifact_format_is_refused_by_name`, `capsule-core/src/backup/artifact/tests.rs::an_unknown_crypto_suite_is_refused_by_name`, `capsule-core/src/backup/artifact/tests.rs::the_ledger_and_the_manifest_are_keyed_apart`.
- Restore: `capsule-core/src/backup/artifact/tests.rs::restore_reconciliation_matrix`, `capsule-library/src/lifecycle/backup/tests.rs::an_asset_its_own_provenance_refuses_is_not_restored`, `capsule-library/src/lifecycle/backup/tests.rs::an_earlier_record_with_a_bad_device_signature_refuses_the_asset`.
- Streaming restore: `capsule-core/src/backup/artifact/tests.rs::an_original_is_streamed_once_to_verify_and_once_to_commit`, `capsule-core/src/backup/artifact/tests.rs::an_artifact_that_changes_between_the_passes_is_caught`, `capsule-library/src/lifecycle/backup/tests.rs::import_backup_holds_a_chunk_not_the_original`, `capsule-library/src/lifecycle/backup/tests.rs::an_archive_altered_between_the_passes_writes_nothing`.
- Commands: `capsule-cli/tests/with_server/backup.rs::a_backup_is_written_checked_and_restored`, `capsule-library/src/lifecycle/backup/tests.rs::an_export_takes_only_the_recovery_secret_in_force`, `capsule-library/src/lifecycle/backup/tests.rs::a_check_counts_what_a_restore_would_add_and_adds_nothing`.
- :rule[B6]: `capsule-library/src/lifecycle/backup/tests.rs::a_backup_with_a_late_record_restores_and_the_record_still_waits`.
- :rule[B8]: `capsule-library/src/lifecycle/backup/tests.rs::a_failed_restore_leaves_an_original_that_was_in_place`, `capsule-library/src/lifecycle/backup/tests.rs::a_restore_sets_a_damaged_original_without_a_chain_aside_and_goes_on`.
- :rule[B7]: `capsule-library/src/lifecycle/backup/tests.rs::an_asset_its_own_provenance_refuses_is_not_restored`, `capsule-library/src/lifecycle/backup/tests.rs::a_photo_whose_metadata_does_not_stand_is_restored_and_named`.
- :rule[B9]: `capsule-library/src/lifecycle/backup/tests.rs::a_photo_set_aside_is_named_with_how_its_history_differs`, `capsule-library/src/lifecycle/backup/tests.rs::a_checkpoint_past_the_other_head_is_later_and_no_conflict`.
- :rule[B11]: `capsule-library/src/lifecycle/backup/tests.rs::a_restored_photo_keeps_its_metadata_and_its_folder`, `capsule-library/src/lifecycle/backup/tests.rs::a_photo_whose_metadata_does_not_stand_is_restored_and_named`, `capsule-library/src/lifecycle/backup/tests.rs::a_photo_whose_metadata_a_newer_version_wrote_is_refused`, `capsule-cli/tests/with_server/backup.rs::a_photo_restored_without_its_metadata_is_named_and_is_a_failure`.
- :rule[Q4]: `capsule-cli/tests/with_server/alerts.rs::status_raises_each_condition_and_exits_nine`.
- Shares: `capsule-core/src/backup/tests.rs::shamir_recovers_shares_issued_by_sharks`, `capsule-core/src/backup/tests.rs::shamir_single_share_does_not_reconstruct`.
- Check and re-wrap: `capsule-sdk/src/recovery/tests.rs::verify_refreshes_stale_cache_then_passes`, `capsule-sdk/src/recovery/tests.rs::guided_rewrap_keeps_master_key_and_blob_hashes`, `capsule-sdk/src/recovery/tests.rs::a_mistyped_new_secret_leaves_the_old_escrow_alone`, `capsule-sdk/src/recovery/cadence/tests.rs::no_state_ever_blocks`.
- Recovery kit and copies: `capsule-core/src/backup/kit/tests.rs`, `capsule-library/src/lifecycle/recovery_copy/tests.rs`, `capsule-server/src/escrow/authority/tests.rs::a_lost_escrow_is_taken_back_from_a_copy_and_only_moves_forward`, `capsule-server/src/escrow/authority/tests.rs::a_lost_slot_takes_no_escrow_under_a_key_the_directory_does_not_name`, `capsule-server/tests/escrow.rs::an_old_escrow_does_not_fill_a_slot_the_server_lost`, `capsule-server/tests/escrow.rs::a_server_that_lost_the_account_takes_its_directory_and_then_its_escrow`, `capsule-cli/tests/with_server/older_backup.rs`, `capsule-e2e/tests/case_21_recovery_kit.rs`.
- End to end, in `capsule-e2e/tests`: a backup restored onto a fresh device, a server restored from its own backup, and every original compared byte for byte.
- Not tested: an artifact larger than memory, and a real person typing a secret written down months ago.

## Gaps

Root keys leaving the devices [#1710](https://github.com/Capsulsaurus/Capsule/issues/1710), and trusted contacts [#1296](https://github.com/Capsulsaurus/Capsule/issues/1296).
