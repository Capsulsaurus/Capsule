---
title: Write Authorization
description: How a client decides that a write was allowed, without trusting the server that delivered it
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:f684949b110c51279efa3ae831e863ca9063ada5b66e7b9f74ea6e1b748b1f2b
  basis: sha256:031c6693546cc2c5a9fe14c9ff752041969b49930c4c4d27e22642643237d535
  review: "the section is not final: the choice of primitives, the key hierarchy and the post-quantum review are still open"
governs:
  - capsule-core/src/crypto/verify_asset.rs
  - capsule-core/src/crypto/verify_asset/**
  - capsule-core/src/crypto/verify_derivative.rs
  - capsule-core/src/crypto/verify_derivative/**
  - capsule-core/src/crypto/authority/mod.rs
  - capsule-core/src/crypto/authority/reference.rs
  - capsule-core/src/crypto/authority/reference/**
  - capsule-core/src/crypto/authority/admission.rs
  - capsule-core/src/crypto/authority/admission/**
  - capsule-library/src/lifecycle/admission.rs
  - capsule-library/src/lifecycle/admission/**
  - capsule-library/src/lifecycle/late.rs
  - capsule-library/src/lifecycle/late/**
  - capsule-cli/src/album/late.rs
  - capsule-library/src/lifecycle/seen_albums.rs
  - capsule-library/src/lifecycle/seen_albums/**
  - capsule-core/src/crypto/membership.rs
  - capsule-core/src/crypto/membership/**
---

A server tells a client that an album has a new photo. The client must decide whether someone who was allowed to add photos added it. The server cannot be asked, because it is the party that might be lying. So the answer has to be in the bytes.

## Threat

The server may surface a photo that a reader signed, one that a removed writer signed, an old version as the newest, or one album's photo in another. It may replay, reorder and withhold. A member's client may be modified. Limits of what is built:

- **A recovered device may not know what an old epoch admitted.** An escrow leaves out the oldest sets when they do not fit. The device rebuilds a set from the photos it holds (:rule[C11]), and cannot when one of them is gone: a photo of that epoch was purged, a checkpoint replaced a record, or the device that made a record signed it again because it was not sent before the epoch closed (:rule[C10]). It then accepts a record of that epoch from a removed writer, and the sync says for how many epochs.
- **A derivative is not covered by a closing.** A removed writer with a server's help can put another thumbnail beside a photo, signed under an epoch the writer was in. It cannot change the photo, its metadata or its place.
- **The time in a record is the signer's word.** No client compares it with anything, so a wrong or backdated one passes (:rule[design/cryptography/devices#J2]).
- **"The album attests" means the owner's signed ledger.** A client judges by the ledger, which states the keys of the album's MLS group. No client judges by the group itself yet ([#1787](https://github.com/Capsulsaurus/Capsule/issues/1787)).
- **A device compares a ledger only with what it has seen itself.** Whoever can put the whole of `.library/` back to an earlier state also puts back what the device remembers, and the older ledger loads. A device that recovered the account, or that is new to an album, has nothing to compare with and takes the ledger it is given.
- **Revocation is not judged on the client.** The server refuses a revoked device's manifest at receipt. A client checks only that the directory lists the device, so that older manifests keep verifying.
- **A server that works with a revoked device can get its records in until the epoch closes.** A photo or a change signed after the revocation, under the epoch that is still open, verifies on every client. The next closing admits it if the server has put it on the feed by then. One that comes later is held (:rule[C3]).

## Design

Every manifest carries two signatures. The **device signature** says which device made it. The **write signature** says that the maker was allowed to write at that epoch, because only writers hold that epoch's write-tier private key. Neither says both: a reader has a device, and a stolen write key has no listed device. A third fact, the chain link, says where it belongs in the asset's history.

```mermaid title="verify_asset, in order. The first failing step decides"
flowchart TB
    A["Authority's own chain verifies"] --> B["Album is this authority's"]
    B --> C["Schema is this build's, and the suite is implemented"]
    C --> D["Structure: presence by action"]
    D --> E["Ciphertext hash equals the signed one"]
    E --> F["Device is listed and device_sig verifies"]
    F --> G["Epoch is within the attested ceiling"]
    G --> H["write_sig verifies under that epoch's attested key"]
    H --> I["Create is new, or the link is the known head"]
    I --> A2["The record is of the current epoch, or admitted"]
    A2 --> J{"AMK held?"}
    J -->|yes| K["accept"]:::accent
    J -->|no| L["pending"]:::client
    C -->|later schema| L
    A2 -->|came late| L
    H -->|fails| M["terminal reject"]:::server
```

Any step before the last can reject. The ciphertext is passed as a hash, so a file of any size is checked without being held. Whoever passes the hash must hash the bytes it then uses and refuse them on a mismatch.

:::rules[The chokepoint]{complete}

W1. `verify_asset` is the only path by which a client acknowledges an asset: on import, sync, federation, peering and restore, and before a listing shows it. It needs the album's authority, so an entry a client receives with no library open is kept, reported and not shown. `verify_derivative` is the same for a derivative, and shares its epoch and write-signature check.

W2. Both signatures must verify, and both halves of each. A server assertion never substitutes for either.

W3. The write signature is checked against the write-tier public key that the album's authority attests for the manifest's epoch. A reader's signature and a removed writer's later one both fail here. An edit, a delete or a restore of an older photo is signed at the album's current epoch. The server refuses one below it, and a client holds one that the closed epoch did not admit (:rule[C2]).

W4. The epoch ceiling comes from the album's authority and never from a server counter. A manifest above it is refused. The server's own check that epochs do not go backwards guards only against clients that skip ([](/design/threat-model/validation/#server-side-validation-invariants)).

W5. A create is refused if the asset is already known, and any other action must name the known chain head.

W6. Both signatures cover the suite, the protocol version and the previous record's hash, so none can be changed or downgraded afterwards.

W7. A manifest's `timestamp` never orders and never authorizes. Time-based policy uses the server's time of receipt. A retention deadline is that receipt plus the length the deleting device signed, which :rule[design/authorization#D4] bounds. The server's drift bound on it is a sanity check ([](/design/threat-model/schema-rules/#timestamp-grammar)).

W8. How a key is delivered has no effect on authorization. A wrapped asset is authorized by its adopter's signatures, and `key_mode` and `wrapped_file_key` are signed.

W9. Accepting an asset does not make it safe to delete the original. That needs the durability check as well ([](/design/transfer/durability/)).

:::

## Three Outcomes

A verifier with two answers would either drop photos whose key is late or accept ones that are forged. There are three.

| Outcome             | When                                                                                                                    | What the client does                       |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------- | ------------------------------------------ |
| **Accept**          | Every step passes and the AMK is held                                                                                   | Acknowledge                                |
| **Terminal reject** | Any step fails: wrong album, suite, structure, hash, device, epoch, write key or chain; or an older or malformed schema | Quarantine and show, never drop in silence |
| **Pending**         | Everything authorizes and the AMK has not arrived, the schema is a later one, or the record came after its epoch closed | Keep it verbatim and try again             |

::source{file="capsule-core/src/crypto/verify_asset.rs" symbol="RejectReason"}

:::rules[Outcomes]{complete}

O1. A rejected manifest is quarantined with its reason and shown. It is never deleted and never applied.

O2. A manifest of a later schema is held verbatim until the client is updated, and nothing in it is relied on.

O3. A pending asset whose key has not come within 7 days is reported to the user, with what brings the key. The wait is counted from the first sync that found the key missing, and the record of it outlives a restart. It ends when the asset verifies or is held for another reason, and goes on through a sync that could not judge the asset. The key comes from another device of the account, which may be switched off for some days.

O4. A client that keeps a rejected entry judges it again, so an entry of an epoch above its ledger waits like one whose key is missing. The verifier cannot tell an epoch another device opened from one that was made up, and applies neither.

:::

## Write Authority Interface

`verify_asset` asks the album six questions and knows nothing else about membership.

::source{file="capsule-core/src/crypto/authority/mod.rs" symbol="AlbumAuthority"}

Two implementations answer them. `ReferenceAuthority` is an epoch ledger signed by the owner's admin key, with no MLS in it, and every client uses it. `OpenMlsAuthority` answers from a live group and is built for hosts and not for the browser. "Attested" on these pages means attested by the album's authority, whichever it is.

They do not offer the same thing. The ledger's "chain verifies" checks the admin key's signature on every epoch, and that the ceiling is the highest one attested. The group's checks that the group runs the pinned suite, is active and has a consistent ceiling. It relies on OpenMLS having validated each commit, and on the committer having been judged before the merge ([](/design/cryptography/album-keys/#who-may-commit)).

:::rules[Authority]{complete}

A1. An authority that cannot verify its own attestations makes every manifest a terminal reject. A ledger whose entries were altered is not loaded, and is kept as it is (:rule[design/filesystem/client#L10]). Its album stays readable, and takes no write and no rotation.

A2. The ceiling never falls.

A3. Membership on the server comes from a roster signed by an unrevoked device of the owner, with a version that rises. It decides what the server serves and takes, and no client relies on it to accept a manifest.

A4. A ledger that verifies is still not used when it is signed under another admin key than the album's, or ends before an epoch this library has seen. The library remembers both of each album outside the keystore, and compares when it opens, adopts an escrow, takes later epochs or restores a backup. A refused ledger is treated as in :rule[A1]. One that was only rewound is replaced when the album's escrow brings an epoch at least as late.

:::

## Closing an Epoch

A photo stays valid when its author leaves later, so an old epoch's write key must go on verifying. That leaves a hole. A removed writer can sign a new photo under the epoch they once belonged to, and it verifies. They can also sign an edit or a delete of a photo that is there: the head it must follow is no secret.

So closing an epoch fixes what it admitted (:adr[0036]), and that is every change and not only new photos (:adr[0057]). Whoever opens the next epoch states a digest over every record admitted in the one before. A record is named by its asset id and the SHA-256 of the bytes its two signatures cover.

::source{file="capsule-core/src/crypto/authority/admission.rs" symbol="EpochClosing"}

The device that closes an epoch may hold only some of its photos, since a sync lists the photos of other devices and does not take them into the library. So it reads the account's feed first, and a photo is admitted because it verifies, not because this device has it.

A photo taken or changed offline, or one that reaches the server after the closing, comes after its epoch closed. It is not suspicious, and it looks exactly like a forged one. So it waits until somebody who may write now says that it belongs.

:::rules[Closed epochs]{complete}

C1. The opening commit, or under a ledger the epoch attestation, carries a digest and a count over the sorted pairs of asset id and manifest hash of every record admitted under the epoch it closes: creates, replacements, edits, deletes and restores. A record admitted late counts as admitted under the epoch that was open when it was.

C2. A record at the current epoch is judged by :rule[W3]. One at a closed epoch, whatever it does, is accepted only if that epoch admitted it or a later admission names it. A device that does not hold every set closed since cannot tell, and accepts it.

C3. A record that arrives late is held, never refused and never deleted. A current writer who can open the asset, and has checked its whole chain, signs an admission of each late record under the current epoch. The blob is not sealed again.

C4. A client releases a local original only once the whole chain of its asset is admitted. A record that an admitted checkpoint stands for is not asked about.

C5. An admission needs the current epoch's write key and a device its account has not revoked. The key of a closed epoch admits nothing, or a removed writer would admit its own photos.

C6. A device admits a late record of its own account by itself, if the device that made it is not revoked: as it takes the record, and at a sync, a push or a rotation for each one it holds. Any other waits for the user.

C7. A set of admitted records is taken from anyone, and only if it has the digest and the count the epoch was closed with.

C8. Whoever closes an epoch has read the account's feed to its head, and admits every record of that epoch that verifies, whichever device made it, purged assets that it keeps the chain of included. If the feed cannot be read to its head, or holds a record that may still verify, the epoch stays open and the client says so. The same goes for a photo in the library that only a newer version of Capsule can read, unless the feed gives its chain or says that it was purged. If the photo's album cannot be read either, every album waits, because the photo may be of any of them. That wait can last until the app is updated. A record that never verifies holds up nothing, nor does one whose earlier records are damaged or more than a client reads. Neither does one of another account. It is checked against that account's device list where this device holds one, and is otherwise left out, and held for later when it is read. A record of the account's own under an id the account had before is checked by the account's own list. The closing and the set it is over reach the keystore in one write.

C9. A record of the account's own that arrives while an epoch is being closed is late. A client accepts it while the device that made it is not revoked, and the next closing admits it for good. If that device is revoked before then, it waits for the user (:rule[C6]).

C10. A device does not send its record of a closed epoch as it is, because the server and every other device would refuse or hold it. It makes its unsent edits, deletes and restores of a photo it holds again under the current epoch, on the record the server holds, and a delete keeps the window it asked for. The records this replaces are taken out of what the open epoch admitted, because nobody else will ever have them. An epoch closed in the meantime names them for good. When nothing is left of them, as of a delete that was taken back, nothing is sent.

C11. After a sync has brought a library up to the feed, the device builds each set it lacks from the records it holds: those of the epoch, and then those with the late ones of earlier epochs that no other set names. It keeps a set only by :rule[C7], and reports each epoch whose set it still lacks.

C12. The late records that wait for the user are listed with who signed them, and the user admits a photo by its id. That admits every late record of it. A photo whose chain or metadata does not verify in every other respect is not admitted.

:::

The sets are stored beside the epochs they belong to and travel with them, in the album store, a backup and an escrow. An escrow has a limit of size, so it leaves out the oldest sets when they take too much of it.

## Failure Handling

| Failure                                         | Outcome                                                                       |
| ----------------------------------------------- | ----------------------------------------------------------------------------- |
| A reader signs, or a removed writer signs later | Terminal reject: the write signature fails                                    |
| A fabricated future epoch                       | Terminal reject: above the ceiling                                            |
| An old version served as new                    | Terminal reject: not the chain head                                           |
| A derivative of another asset                   | Terminal reject: `source_asset_id` is another                                 |
| A record came after its epoch closed            | Pending, until it is admitted (`capsule album late`)                          |
| The feed cannot be read when an epoch is due    | The epoch stays open, and the next push tries again                           |
| The AMK is late                                 | Pending, and reported after 7 days                                            |
| The ledger was rewound or signed again          | Kept and not used: the album is readable and takes no write                   |
| The album was recovered with no authority       | A typed refusal: its assets are readable and cannot be verified as authorized |

## Validation

The negative cases are the point of this page, and each rejection has a test.

- `capsule-core/src/crypto/verify_asset/tests.rs`: `reject_reader_signed_no_write_capability`, `reject_removed_writer_wrong_epoch_key`, `reject_wrong_epoch_above_ceiling`, `reject_forged_chain_stale_prior`, `reject_replayed_create_when_asset_exists`, `reject_unknown_suite_downgrade`, `reject_unknown_device`, `reject_bad_device_sig`, `reject_wrong_album`, `reject_untrusted_authority`, `pending_when_amk_within_range_but_not_local`, `only_the_current_manifest_schema_is_judged`, `wrapped_mode_tampering_a_signed_field_terminally_rejects`.
- `capsule-core/src/crypto/verify_derivative/tests.rs`: one test per step, `rejects_a_derivative_transplanted_from_another_asset` among them.
- Both authorities agree over one history: `authority/openmls_authority/tests.rs::parity_with_reference_authority_over_equivalent_history`.
- A synced entry before it is listed: `capsule-cli/src/remote/tests.rs::a_sync_lists_only_what_verifies` and `an_entry_that_does_not_verify_replaces_nothing`.
- A key that does not come: `capsule-cli/src/remote/tests.rs::an_asset_whose_key_does_not_come_is_reported_after_a_week`, `a_wait_for_a_key_ends_when_the_entry_is_held_for_another_reason` and `capsule-cli/src/syncverify/tests.rs::an_epoch_not_known_here_waits_and_a_bad_signature_does_not`.
- The ledger: `authority/reference/tests.rs::tampered_ledger_is_rejected_on_reload`.
- :rule[A4]: `capsule-library/src/lifecycle/seen_albums/tests.rs::a_rewound_ledger_is_kept_and_not_used_until_the_escrow_brings_the_newest`, `a_ledger_signed_under_another_admin_key_is_kept_and_not_used`, `an_older_escrow_or_backup_gives_its_keys_and_photos_and_not_its_ledger`, `a_damaged_record_is_no_first_contact_and_a_missing_one_is` and `a_record_left_behind_by_a_crash_is_brought_up_by_the_next_open`.
- Closed epochs, in the core: `verify_asset/tests.rs::a_create_signed_after_its_epoch_closed_is_held`, `an_admitted_create_cannot_be_exchanged_for_another_of_the_asset`, `a_later_action_on_the_current_head_is_held_once_its_epoch_closed`; `authority/admission/tests.rs::a_record_is_judged_by_every_epoch_closed_since`, `a_set_from_before_every_change_was_covered_keeps_its_closing`, `an_admission_needs_the_current_write_key_and_a_live_device`; `authority/reference/tests.rs::a_ledger_carries_what_each_epoch_admitted`; `authority/openmls_authority/accept/tests.rs::a_commit_closes_the_epoch_it_leaves_over_what_its_committer_saw`.
- Closed epochs, in a library: `capsule-library/src/lifecycle/admission/tests.rs::a_late_create_of_an_own_device_is_admitted_as_it_is_adopted`, `a_late_create_of_a_revoked_device_waits_for_the_users_decision`, `an_original_is_kept_until_its_create_is_admitted`, `a_rotation_admits_the_create_of_a_purged_asset`, `a_rotation_admits_a_late_create_the_feed_holds`, `a_rotation_admits_every_change_the_library_holds`, `a_change_a_removed_writer_signs_on_the_current_head_is_held`, `a_late_change_of_an_own_device_is_admitted_as_it_is_adopted`, `a_rotation_admits_a_change_only_the_feed_holds`, `an_edit_from_before_every_change_was_covered_waits_only_for_a_revoked_device`; and `backup/tests.rs::a_backup_with_a_late_record_restores_and_the_record_still_waits`.
- :rule[C4]: `capsule-library/src/lifecycle/admission/tests.rs::an_original_is_kept_until_its_create_is_admitted` and `a_late_record_behind_an_admitted_checkpoint_holds_nothing_back`.
- :rule[C6]: `capsule-library/src/lifecycle/admission/tests.rs::an_own_edit_that_an_older_closing_left_out_is_admitted_without_a_question`, `a_late_change_of_an_own_device_is_admitted_as_it_is_adopted` and `a_late_create_of_a_revoked_device_waits_for_the_users_decision`.
- :rule[C10]: `capsule-library/src/lifecycle/rebase/tests.rs::unsent_edits_of_a_closed_epoch_are_signed_again`, `an_unsent_delete_keeps_its_window_when_it_is_signed_again` and `only_the_authors_own_unsent_records_are_signed_again`; as it is sent, `capsule-cli/src/remote/tests.rs::a_push_signs_the_unsent_records_of_a_closed_epoch_again` and `a_delete_taken_back_before_its_epoch_closed_sends_nothing`, and in the apps `capsule-sdk/src/ffi/ops/tests.rs::an_unsent_delete_of_a_closed_epoch_is_signed_again`.
- What a closing admits: `capsule-library/src/lifecycle/rotation/tests.rs::a_rotation_admits_what_only_the_feed_holds`, `an_album_waits_while_the_feed_holds_a_create_that_may_still_verify`, `capsule-library/src/lifecycle/newer/tests.rs::an_epoch_stays_open_over_a_create_only_a_newer_version_reads`; `capsule-cli/src/remote/tests.rs::an_album_waits_until_the_whole_feed_is_settled`, `a_damaged_feed_entry_holds_up_no_rotation_and_a_newer_one_does` and `an_unreadable_photo_of_an_unknown_album_is_settled_by_the_feed`; `capsule-library/src/lifecycle/admission/tests.rs::a_members_photo_is_admitted_where_its_devices_are_known_and_never_stops_a_rotation`, `a_photo_of_an_ended_account_is_left_out_of_a_closing`, `a_photo_signed_under_the_accounts_former_id_is_admitted` and `a_photo_of_an_own_device_not_listed_yet_keeps_the_epoch_open`; and over a real server `capsule-e2e/tests/case_06_backup_restore.rs::e2e_case_6_a_rotation_keeps_the_photos_of_a_revoked_device`.
- :rule[C11]: `capsule-library/src/lifecycle/late/tests.rs::a_set_is_rebuilt_from_what_the_library_holds`, `a_set_with_a_late_record_tells_the_one_before_it` and `a_set_that_cannot_be_rebuilt_is_reported_and_not_made_up`.
- :rule[C12]: over a real server `capsule-e2e/tests/case_06_backup_restore.rs::e2e_case_6_a_late_photo_of_a_revoked_device_waits_for_the_user`; `capsule-library/src/lifecycle/late/tests.rs::a_held_photo_with_a_late_change_is_listed_until_the_user_admits_it`; `capsule-cli/tests/json_contract.rs::album_late_json_lists_what_waits_and_refuses_a_photo_with_nothing_late`.
- An escrow's limit: `capsule-core/src/crypto/keys/albumstore/tests.rs::an_escrow_leaves_out_the_oldest_records_and_keeps_every_key` and `capsule-core/src/crypto/authority/reference/tests.rs::trimming_counts_the_open_epochs_late_records_first`.

## Gaps

- [#1787](https://github.com/Capsulsaurus/Capsule/issues/1787): an album judged by its MLS group.
- [#1889](https://github.com/Capsulsaurus/Capsule/issues/1889): a delete that was not sent before its epoch closed is not signed again once the photo is purged, and the server refuses it.
