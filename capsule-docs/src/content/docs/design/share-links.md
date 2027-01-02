---
title: Share Links
description: View-only links for people without an account, their keys, and how the server serves them
audit:
  commit: 525767c41c831d1e3887d651514000393cb84a9b
  date: 2026-12-23
  digest: sha256:e247a1be3574138716ca7cf5ccba1fb7f1ca251696293ed35c2fe16a370eec17
  basis: sha256:70e6ebddbcfa67b9cf41e7e100093ec998ba8e4e9b161d70f1f868a8d878d211
governs:
  - capsule-core/src/sharing
  - capsule-server/src/share
  - capsule-server/src/routes/share.rs
  - capsule-sdk/src/share
  - capsule-library/src/lifecycle/sharing.rs
  - capsule-web/src/lib/share-open.ts
  - scripts/web-bundle.sh
---

A user wants to show an asset or an album to someone who has no account. That person has no keys and no identity, so the link itself has to carry the right to read. A share link is view-only, optionally protected by a passphrase, optionally expiring, and revocable.

## Threat

The server serves the link to anyone who asks and must learn neither the content nor what is shared. Strangers may guess addresses, guess passphrases or use a public link to burn bandwidth. A viewer may keep what it saw.

**The limit that decides whether to use this feature:** a browser viewer runs code the server serves, and that code reads the secret in the address. "The server never sees the secret" holds against a server that serves honest code. It does not hold against one that serves code to send the secret away. Subresource integrity does not close this, because the server also serves the page that names the hashes. Published hashes of the web client narrow it (:rule[L2]). A client that is installed and opens the link itself does not depend on it (:rule[L1]). The command line does, and the apps do not yet ([#1780](https://github.com/Capsulsaurus/Capsule/issues/1780)).

More limits apply today:

- **A link issued before links were signed carries more than it should.** An album link of that time holds the album's keys, which open every asset written under them, later ones included. No current viewer opens such a link, but whoever kept its address and its record still has those keys. Revoke it, and issue a new one.
- A link says nothing about who issued it. Its signature shows that the record is the one the issuer published with that address, not whose it is.
- A shared file is sent as it is, with whatever its camera wrote into it. Only the sidecar is stripped ([](/design/metadata/privacy/)).
- A viewer who also has an account on the server can end a link, by uploading the link's record as a photo. From then on the record is that photo's blob (:rule[S8]), and the issuer has to make a new link.
- What a viewer has fetched cannot be recalled. Revocation stops the next request.

## Design

The address is `https://server.tld/s/{opaque_id}#{fragment}`. Browsers do not send the fragment after `#`. It holds a **secret** and the hash of a public key. Two keys are derived from the secret and bound to this one opaque id. The first opens a **record** that tells the viewer which blobs to fetch and how. The second opens the **scope**, one file key for each asset. With a passphrase, the scope is sealed a second time under it and served apart, so the fragment alone never opens what the passphrase guards.

Everyone who can open a link has its secret, and with the secret alone could seal another record in its place. So the issuer also makes a signing key for this one link, signs the record with it, and throws it away. The address names that key by its hash, and a viewer accepts no record it did not sign. The key is fresh each time so that it identifies nobody: a signature by the issuer's device would tell every viewer which device and account shared the link, and a viewer has no way to check a device's key.

```mermaid title="Opening a link"
sequenceDiagram
    participant V as Viewer
    participant S as Home server
    V->>S: GET /s/{opaque_id}
    S->>S: charge source, charge link, resolve, check live
    S-->>V: record's address, whether a passphrase is needed
    V->>S: fetch record
    V->>V: open it with the fragment, check its signature
    opt passphrase
        V->>S: fetch wrapped scope
        V->>V: check it is the one the record names
        V->>V: unwrap with Argon2id, locally
    end
    V->>S: fetch each blob the record names
    V->>V: decrypt
```

Writable links are out of scope, because a guest holds no write key. [](/design/web-upload/) is the separate feature for contributions. So are statistics per recipient: the server knows that a link was used and not by whom.

## Security Contract

:::rules[Keys and secrecy]{complete}

K1. The secret is 256 random bits and travels only in the fragment. No request carries it, or the rest of the fragment.

K2. A link carries file keys and no other key. An asset link carries that asset's key.

K3. An album link carries one file key per asset it covers and never an album key, so a viewer can decrypt exactly what the record enumerates.

K4. An album link covers the album's assets at issue, without those in the trash, and never grows. Assets added later need a new link. It leaves out hidden assets (:rule[design/organization#H5]), with the files attached to them, and says how many photos, unless the issuer includes them for that one link. A hidden asset named by its id is shared.

K5. The passphrase is never sent. The server stores only the wrapped scope, and the viewer unwraps it with the password-based KDF ([](/design/cryptography/primitives/#password-based-kdf)). Rate limits and the cost of Argon2id are what stand against guessing.

K6. A hybrid key made for the one link signs the record under a context of its own, and the fragment carries the SHA-256 of its public half. The private half is discarded once the record is signed. The record holds the scope or the hash of the wrapped one, so the one signature covers both. It names no account and no device.

K7. A viewer refuses a record that the fragment's key did not sign, and a wrapped scope that the record does not name. It refuses the scope before it derives a key from the passphrase.

:::

:::rules[What the server may reveal]{complete}

S1. The opaque id is 128 random bits and never a structured or sequential id. It carries no scope, which is resolved from the server's record.

S2. A missing, revoked or expired link, a malformed id, a missing wrapped scope and a blob the link does not name are one `404`, never `410`. The public path discloses no owner, album, scope or expiry.

S3. A link serves only the content addresses its record enumerates. The server has no path from an opaque id to an album's other blobs.

S4. Serving is charged per source and then per link, before the link is resolved, on every public operation ([](/design/rate-limits/)). The source comes first, so one spent source cannot drain a link's budget. A failing limiter refuses. Either refusal carries a retry instant.

S5 (planned #1442). A response that carries bytes is also charged its length, per source and then per link, in one charge before the body is sent. A response that does not fit is refused whole and never truncated.

S6. Liveness, revocation and expiry are read from the database on every request, so revocation takes effect on the next one. A store that cannot answer is an error, never "live" and never the `404`.

S7. Ciphertext is served as `private`, so no shared cache holds it.

S8. A link reaches a blob through its issuer. A blob is served only while the issuer could read it through an asset that is under no serving hold ([](/design/moderation/#takedown)) and is live, or in the trash inside its window. Otherwise the answer is the `404`. So a takedown and a lost membership both reach the links that exist, and a purge does not undo either. The one blob served with no asset behind it is the link's own record, and an address that is or ever was a blob of an asset is no link's record. The server remembers every address an asset lets go of, in the write that drops it, because the issuing client chooses what it calls its record and could name a photo.

S9. Only the server that issued a link serves it, and the link names that server. Any other server answers the `404` of a link that never existed. It cannot point to the right one, because no server knows another's links, and a client follows no answer to another server.

S10. A suspended account, or one past its grace period, cannot issue links, and an opaque id already held cannot be issued again by anyone. Reissuing would let a person who has the address take the link over.

S11. The list of an account's links is for that account alone: a request names no account, and the store selects by the owner. It holds the live links, each with the addresses of the files it names, whether it needs a passphrase, and its expiry. It holds neither the wrapped scope nor anything of the fragment, so it opens no link. It comes in pages of whole links, and a page is bounded in links and in addresses.

:::

:::rules[Privacy]{complete}

P1. The issuing client strips every covered sidecar before sealing it ([](/design/metadata/)). Only it can, because the server cannot read the record.

P2. The default strips every row. An exception is chosen for one link and never stored, so the next link is strict again.

P3. Capture metadata travels only in the stripped sidecar inside the record. A field that would add capture metadata anywhere else is added already stripped.

:::

:::rules[Clients that do not trust served code]{complete}

L1. A native client that opens a share link opens it itself, with every check the browser viewer makes, and never by showing the server's page. It needs no account, and its requests carry no credential, so the server cannot tell which account opened the link.

L2. Each release publishes the web client and the hash of each of its files, from a build anyone can repeat, so a third party can check what a server serves. `scripts/web-bundle.sh check` compares a server with that list. It proves what the server sent to whoever asked, at that moment: a server can still send one visitor other code. An operator who changes the client publishes their own list or fails the check.

:::

### Finding links with hidden photos

A link never shrinks. A photo that is hidden after its link was made stays in it, and so does one that an earlier Capsule put there. The issuer keeps no record of its links, and a record would not know the links made before it existed or on another device. The server knows every link, and which files each one names, but not which photo a file is or that it is hidden (:rule[S1]). So the client asks for the list and makes the comparison.

:::rules[Hidden photos in links]{complete}

F1. A client names the live links that have a hidden photo in them, by comparing the addresses in the server's list (:rule[S11]) with every address its hidden photos were ever signed under. A hidden stack counts as one photo, with its attached files. A photo in the trash counts until it can no longer be restored, because a link serves it until then (:rule[S8]). The list is shown behind the check in front of the hidden photos (:rule[design/organization#H1]).

F2. Hiding says which live links still have what was hidden. The photos are hidden first, and a server that refuses, is too old or is out of reach undoes nothing: the command succeeds and says that the links were not checked, and why. The command-line client does this (`capsule stack hide`).

F3. A client never presents the list as complete beyond what it can know. It says that only the account's links on that one server were checked, for the photos this library has and knows to be hidden. A list that arrived in part is an error and not a shorter list.

:::

A photo has one address in every album it is in. So a photo that is hidden in one album and shown in another is reported for a link to either, because the server cannot tell them apart and the link does show it. Taking a photo out of a link takes a new link, with the old one revoked. Whoever fetched the photo keeps it.

### The share metadata record

The record is canonical CBOR. It is sealed with its signature and the link's public key, under a key derived from the secret, the opaque id and the label `share-metadata/v2`.

::source{file="capsule-core/src/sharing/record.rs" symbol="ShareMetadata"}

::source{file="capsule-core/src/sharing/record.rs" symbol="ScopeSource"}

::source{file="capsule-core/src/sharing/record.rs" symbol="SharedAsset"}

:::rules[Record]{complete}

R1. A reader refuses any version but the one it knows. The expiry in the record is for display, and the server enforces its own.

R2. The scope is in the record if and only if the link has no passphrase. A passphrase link's scope never appears there, and its hash does. A viewer asks for a passphrase because the record says so, whatever the server says.

R3. A sidecar in the record is the stripped copy and is unsigned once anything was removed, because the library's signature covered what is gone. A reader refuses one that does not decode or names another asset.

R4. A record that does not open is shown as unavailable, like a missing link. A URL or a record that the reader does not understand, because it was cut off or another version made it, is shown as a link that cannot be opened, with the advice to ask for a new one, because trying again cannot help.

:::

### Storing the record

The server cannot read the record and still has to store it before the link works. It travels with the request that issues the link. The order of steps is the rule: no viewer may resolve a link whose record is not servable, and no unpaid bytes may reach the store.

:::rules[Issuing]{complete}

I1. The record is refused unless it is base64, at most 8 MiB and hashes to the address the request names. The wrapped scope has the same limit.

I2. A link is admitted as metadata growth, then the record is charged, then stored, and only then is the link recorded.

I3. The collector treats a live link's own record as referenced. When the last such link is revoked or expires, the record becomes an ordinary orphan. A link keeps no other blob: an asset's blobs are the asset's to keep, so a purge frees them whatever links name them.

I4. The client builds the record from each asset's head manifest, mints id, secret and scope itself, and recovers each file key the way the manifest says, derived or unwrapped. If one key cannot be recovered it issues no link, rather than one with an asset missing.

I5. The record always travels with the request, and one that is or ever was a blob of an asset is refused. Naming an address alone would publish bytes that the store holds for somebody else, such as a guest's waiting upload. The same bytes can become an asset's after the link exists, so this is an early answer and :rule[S8] is the guard.

:::

#### Quota

:::rules[Charging the record]{complete}

Q1. The record counts against the issuing account, once per content address, so sharing the same record again is free.

Q2. Charge and store run to completion even if the request is cancelled, and a failed store returns the charge. A crash between them leaves an uncredited charge, which is accepted because the hard limit bounds it.

:::

## Failure handling

| Failure                            | Answer                                               |
| ---------------------------------- | ---------------------------------------------------- |
| Enumeration                        | 128-bit ids, budgets, one `404`                      |
| Passphrase guessing                | Argon2id at the viewer, budgets on the wrapped scope |
| Store cannot answer                | An error, never live and never `404`                 |
| Limiter partition full             | `429` with a retry time                              |
| Viewer keeps keys after revocation | Bounded to what the scope holds (:rule[K3])          |

## Validation

Core: `sharing/tests.rs::opaque_id_entropy`, `sharing/tests.rs::a_fragment_reads_back_and_nothing_else_reads`, `sharing/record/tests.rs::a_record_or_scope_the_links_key_did_not_sign_is_refused`, `sharing/tests.rs::passphrase_unwrap_is_client_side`, `sharing/record/tests.rs::share_metadata_opens_only_under_its_own_url`, `sharing/record/tests.rs::the_metadata_key_is_not_the_scope_wrap_key` and `sharing/record/tests.rs::a_record_that_breaks_a_rule_is_malformed`. Server: `share.rs::every_refusal_on_the_public_path_is_one_answer`, `share.rs::a_link_cannot_be_walked_into_a_blob_it_does_not_name`, `share.rs::the_public_path_is_rate_limited_per_source_independently_of_the_link`, `share.rs::revocation_takes_effect_immediately_and_is_only_the_owners`, `share.rs::an_unreachable_store_refuses_rather_than_answering_not_found`, `share.rs::a_held_opaque_id_cannot_be_reissued_and_the_refusal_is_one_answer`, `share.rs::a_metadata_record_that_would_cross_the_hard_limit_is_refused`, `share.rs::a_cancelled_issue_still_releases_the_charge_a_failed_store_owes` and `share.rs::the_collector_keeps_a_live_links_record_and_reclaims_a_revoked_ones`. Privacy: `sharing/tests.rs::the_retention_opt_in_applies_to_one_link_only`. `capsule-e2e/tests/case_14_share_link.rs` runs a link end to end.

`sharing/tests.rs::an_album_link_does_not_open_an_asset_added_later` holds :rule[K3] and, with `sharing/tests.rs::an_album_link_leaves_hidden_photos_out_unless_asked`, :rule[K4]. `blob.rs::a_share_link_serves_no_held_blob_and_answers_as_if_it_never_existed`, `blob.rs::a_share_link_stops_when_its_asset_leaves_the_trash`, `blob.rs::a_share_link_does_not_serve_a_purged_asset_again`, `blob.rs::a_photo_named_as_a_links_own_record_ends_with_the_photo` and `blob.rs::a_share_link_reaches_no_further_than_its_issuer` hold :rule[S8]. `gc/conformance.rs::a_link_neither_serves_nor_keeps_purged_bytes` holds it with :rule[I3] in every order of issue, upload and purge, over the in-memory stores and over PostgreSQL, and `share.rs::a_record_that_is_not_the_links_own_is_refused_at_issue` holds :rule[I5]. `capsule-web/src/lib/share-open.test.ts` holds the browser's half of :rule[K7], :rule[S9] and :rule[R4]. `capsule-sdk/src/share/open/tests.rs` holds :rule[L1], and :rule[K1] for a native client. Nothing tests :rule[S5]. For :rule[L2], `xtask/tests/repo_scripts.rs` tests the comparison. That two builds give the same bytes was tried by hand, in two directories with separate package caches, and no gate repeats it.

- :rule[S11]: `capsule-server/tests/share.rs::the_owner_alone_lists_the_live_links_and_the_files_each_names`, and for the pages `capsule-server/src/share/conformance.rs::the_list_is_paged_by_links_and_by_addresses`, over the in-memory store and over PostgreSQL.
- :rule[F1]: `capsule-library/src/lifecycle/sharing/tests.rs::the_addresses_of_hidden_photos_are_those_an_earlier_link_names`, `a_hidden_photo_with_a_replaced_original_has_the_addresses_of_both` beside it, `capsule-cli/src/unlock/tests.rs::share_hidden_of_a_remembered_library_needs_the_passphrase` and `capsule-cli/tests/json_contract.rs::stack_hide_and_share_hidden_json_name_the_links_that_still_show_the_photo`.
- :rule[F2]: `capsule-cli/tests/json_contract.rs::stack_hide_json_without_a_server_hides_and_says_the_links_were_not_checked`, and `capsule-cli/src/share/tests.rs::a_server_that_never_answers_leaves_the_links_unchecked`.
- :rule[F3]: `capsule-cli/src/share/tests.rs::the_list_says_what_it_cannot_know` and `capsule-sdk/src/share/tests.rs::a_list_that_cannot_be_read_whole_is_refused`.

## Gaps

The planned rules above, and [#1780](https://github.com/Capsulsaurus/Capsule/issues/1780) for the apps.
