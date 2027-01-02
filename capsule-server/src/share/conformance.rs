//! The one suite every [`ShareStore`] adapter must pass.
//!
//! # The rules the suite exists to protect
//!
//! - **A link serves only what it enumerates.** The serve set reads back exactly as issued — no
//!   address added, none dropped — because that set is the enforceable half of the privacy
//!   strip.
//! - **Resolve does not pre-collapse.** A revoked or expired link still resolves, with its state
//!   on the record; collapsing the refusals into one answer is the route's job, and the owner's
//!   listing needs the revoked link.
//! - **Revocation is the owner's, once.** Only the owner revokes; a second revocation, another
//!   account's, or one of an unknown id changes nothing and answers `false`.
//! - **A held id is never re-issued.** Issuing under an id already held is
//!   [`IssueOutcome::Conflict`] — from another account and from the owner alike, live or
//!   revoked — and the held record, serve set included, reads back unchanged (#553).
//! - **The opaque bytes are opaque.** A wrapped secret reads back byte for byte.
//! - **Instants are not moved.** `expires_at` and `revoked_at` may lose sub-microsecond
//!   precision and nothing more — an expiry that moved later is a link live past its owner's
//!   choice.
//! - **Only a live link holds its record from the collector.** `holds_record` answers for a live
//!   link's metadata record and for nothing else it serves, and a revoked or expired link holds
//!   nothing (#653, #1372).
//! - **The owner's list is the owner's, and only what is live.** `live_of` pages through every live
//!   link of one account with the files it names, and through no other account's (#2164).
//!
//! # Reusing a harness
//!
//! Every case scopes its own opaque ids, so cases may share one store and [`run_all`] does.

use std::collections::BTreeSet;

use capsule_core::sharing::ShareScope;
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{
    IssueOutcome, LIVE_PAGE_ADDRESSES, LIVE_PAGE_LINKS, LiveShare, ShareRecord, ShareStore,
};
use crate::blob::ContentAddress;
use crate::store::{StoreError, UserId};

/// The store under test.
pub trait Harness: Send + Sync {
    /// The share store under test.
    fn shares(&self) -> &dyn ShareStore;
}

/// Unwrap a store result, failing with the operation that was expected to work.
#[track_caller]
fn ok<T>(result: Result<T, StoreError>, doing: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming share store must succeed at {doing}: {error}"),
    }
}

/// A 32-hex opaque id unique to `case` and `n`.
fn opaque(case: &str, n: u8) -> String {
    let digest = capsule_core::crypto::hash::hash_bytes(format!("{case}/{n}").as_bytes());
    digest.to_hex()[..super::OPAQUE_ID_HEX_LEN].to_owned()
}

/// A content address derived from `seed`.
fn address(seed: &str) -> ContentAddress {
    ContentAddress::parse(&capsule_core::crypto::hash::hash_bytes(seed.as_bytes()).to_hex())
        .expect("a BLAKE3 digest is an address")
}

/// `case`'s account `name`.
fn user(case: &str, name: &str) -> UserId {
    UserId::new(format!("{case}-{name}"))
}

/// A whole-second instant `secs` after a fixed base, so equality is exact on every adapter.
fn at(secs: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + SignedDuration::from_secs(1_700_000_000 + secs)
}

/// A fully-populated link for `case` owned by `owner`.
fn link(case: &str, n: u8, owner: &UserId) -> ShareRecord {
    let metadata = address(&format!("{case}/{n}/metadata"));
    let serves: BTreeSet<ContentAddress> = [
        metadata.clone(),
        address(&format!("{case}/{n}/original")),
        address(&format!("{case}/{n}/thumbnail")),
    ]
    .into_iter()
    .collect();
    ShareRecord {
        opaque_id: opaque(case, n),
        owner_id: owner.clone(),
        scope: ShareScope::Album(Uuid::from_u128(0xA1B2_0000 + u128::from(n))),
        serves,
        metadata,
        wrapped_secret: Some(vec![0, 1, 2, 0xff, 0]),
        expires_at: Some(at(3_600)),
        revoked_at: None,
    }
}

/// Issue `record`, expecting it to be recorded.
async fn issue(h: &dyn Harness, record: ShareRecord) {
    assert_eq!(
        ok(h.shares().issue(record).await, "issue a share link"),
        IssueOutcome::Issued,
        "a link under a fresh opaque id must be issued"
    );
}

/// Issue `record` under an id already held, expecting the refusal.
async fn issue_refused(h: &dyn Harness, record: ShareRecord) {
    assert_eq!(
        ok(h.shares().issue(record).await, "issue a share link"),
        IssueOutcome::Conflict,
        "issuing under an opaque id already held must be refused"
    );
}

/// What `opaque_id` resolves to.
async fn resolve(h: &dyn Harness, opaque_id: &str) -> Option<ShareRecord> {
    ok(h.shares().resolve(opaque_id).await, "resolve a share link")
}

/// Revoke `opaque_id` as `owner` at `when`.
async fn revoke(h: &dyn Harness, owner: &UserId, opaque_id: &str, when: Timestamp) -> bool {
    ok(
        h.shares().revoke(owner, opaque_id, when).await,
        "revoke a share link",
    )
}

// ===========================================================================================
// Issuing and resolving
// ===========================================================================================

/// An id nothing issued resolves to `None`.
pub async fn an_unknown_link_resolves_to_none(h: &dyn Harness) {
    assert_eq!(resolve(h, &opaque("unknown", 0)).await, None);
}

/// An issued link resolves to the record that was issued, every field included.
pub async fn an_issued_link_resolves_to_its_whole_record(h: &dyn Harness) {
    let case = "whole";
    let record = link(case, 1, &user(case, "alice"));
    issue(h, record.clone()).await;
    assert_eq!(resolve(h, &record.opaque_id).await, Some(record));
}

/// A link with no secret and no expiry reads back with neither, and an asset scope survives.
pub async fn the_optional_fields_read_back_absent(h: &dyn Harness) {
    let case = "bare";
    let mut record = link(case, 1, &user(case, "alice"));
    record.wrapped_secret = None;
    record.expires_at = None;
    record.scope = ShareScope::Asset(Uuid::from_u128(0xF00D));
    issue(h, record.clone()).await;
    assert_eq!(resolve(h, &record.opaque_id).await, Some(record));
}

/// The serve set is exactly the enumerated one: one address, or many, never another link's.
pub async fn a_link_serves_exactly_what_it_enumerates(h: &dyn Harness) {
    let case = "serves";
    let alice = user(case, "alice");
    let mut only_metadata = link(case, 1, &alice);
    only_metadata.serves = std::iter::once(only_metadata.metadata.clone()).collect();
    let wide = link(case, 2, &alice);
    issue(h, only_metadata.clone()).await;
    issue(h, wide.clone()).await;

    let narrow = resolve(h, &only_metadata.opaque_id).await.expect("issued");
    assert_eq!(narrow.serves, only_metadata.serves);
    for other in &wide.serves {
        assert!(
            !narrow.serves(other),
            "a link must never serve an address another link enumerates"
        );
    }
    assert_eq!(
        resolve(h, &wide.opaque_id).await.expect("issued").serves,
        wide.serves
    );
}

/// A wrapped secret is handed back byte for byte, whatever it holds.
pub async fn the_wrapped_secret_is_returned_byte_for_byte(h: &dyn Harness) {
    let case = "secret";
    let mut record = link(case, 1, &user(case, "alice"));
    let mut noise: Vec<u8> = (0..=255_u8).collect();
    noise.extend([0, 0]);
    record.wrapped_secret = Some(noise);
    issue(h, record.clone()).await;
    assert_eq!(
        resolve(h, &record.opaque_id)
            .await
            .expect("issued")
            .wrapped_secret,
        record.wrapped_secret
    );
}

/// Instants lose at most sub-microsecond precision and are never moved later.
pub async fn instants_read_back_at_microsecond_precision(h: &dyn Harness) {
    let case = "precise";
    let alice = user(case, "alice");
    let mut record = link(case, 1, &alice);
    let expiry = Timestamp::from_nanosecond(1_700_003_600_123_456_789).expect("an instant");
    record.expires_at = Some(expiry);
    issue(h, record.clone()).await;
    let revoked = Timestamp::from_nanosecond(1_700_000_010_987_654_321).expect("an instant");
    assert!(revoke(h, &alice, &record.opaque_id, revoked).await);

    let held = resolve(h, &record.opaque_id).await.expect("issued");
    for (written, read) in [(expiry, held.expires_at), (revoked, held.revoked_at)] {
        let read = read.expect("present");
        assert!(read <= written, "{read} is later than {written}");
        assert!(
            written.duration_since(read) < SignedDuration::from_micros(1),
            "{read} lost more than sub-microsecond precision from {written}"
        );
    }
}

/// Issuing under an opaque id another account holds is refused, and the held record — owner,
/// serve set and every other field — reads back unchanged: no address the refused issue
/// enumerated becomes servable.
pub async fn issuing_a_held_id_is_refused_and_the_link_is_unchanged(h: &dyn Harness) {
    let case = "reissue";
    let alice = user(case, "alice");
    let mallory = user(case, "mallory");
    let first = link(case, 1, &alice);
    issue(h, first.clone()).await;

    let mut second = link(&format!("{case}/again"), 2, &mallory);
    second.opaque_id = first.opaque_id.clone();
    second.wrapped_secret = None;
    second.expires_at = None;
    second.scope = ShareScope::Asset(Uuid::from_u128(0xBEEF));
    assert!(
        first.serves.is_disjoint(&second.serves),
        "the case needs two disjoint serve sets"
    );
    issue_refused(h, second.clone()).await;

    let held = resolve(h, &first.opaque_id).await.expect("issued");
    for new in &second.serves {
        assert!(
            !held.serves(new),
            "a refused issue must not make any address it enumerated servable"
        );
    }
    assert_eq!(held, first);
}

/// The owner cannot re-issue its own id either, and a revoked link stays revoked: a re-issue
/// carrying `revoked_at: None` would otherwise un-revoke it.
pub async fn the_owner_cannot_reissue_or_unrevoke_a_held_id(h: &dyn Harness) {
    let case = "unrevoke";
    let alice = user(case, "alice");
    let first = link(case, 1, &alice);
    issue(h, first.clone()).await;
    issue_refused(h, first.clone()).await;
    assert_eq!(resolve(h, &first.opaque_id).await, Some(first.clone()));

    assert!(revoke(h, &alice, &first.opaque_id, at(10)).await);
    issue_refused(h, first.clone()).await;
    assert_eq!(
        resolve(h, &first.opaque_id)
            .await
            .expect("issued")
            .revoked_at,
        Some(at(10)),
        "a refused re-issue must not un-revoke the link"
    );
}

// ===========================================================================================
// Revoking
// ===========================================================================================

/// The owner revokes once: `true`, and the link still resolves, carrying when.
pub async fn the_owner_revokes_and_the_link_still_resolves_revoked(h: &dyn Harness) {
    let case = "revoke";
    let alice = user(case, "alice");
    let record = link(case, 1, &alice);
    issue(h, record.clone()).await;
    assert!(revoke(h, &alice, &record.opaque_id, at(10)).await);

    let held = resolve(h, &record.opaque_id)
        .await
        .expect("a revoked link still resolves");
    assert_eq!(held.revoked_at, Some(at(10)));
    assert!(!held.is_live_at(at(11)));
    assert_eq!(
        ShareRecord {
            revoked_at: None,
            ..held
        },
        record,
        "revocation changes nothing but `revoked_at`"
    );
}

/// A second revocation answers `false` and keeps the first instant.
pub async fn a_second_revocation_changes_nothing(h: &dyn Harness) {
    let case = "twice";
    let alice = user(case, "alice");
    let record = link(case, 1, &alice);
    issue(h, record.clone()).await;
    assert!(revoke(h, &alice, &record.opaque_id, at(10)).await);
    assert!(!revoke(h, &alice, &record.opaque_id, at(20)).await);
    assert_eq!(
        resolve(h, &record.opaque_id)
            .await
            .expect("issued")
            .revoked_at,
        Some(at(10))
    );
}

/// Another account cannot revoke a link, and an unknown id revokes nothing.
pub async fn only_the_owner_can_revoke(h: &dyn Harness) {
    let case = "stranger";
    let alice = user(case, "alice");
    let mallory = user(case, "mallory");
    let record = link(case, 1, &alice);
    issue(h, record.clone()).await;
    assert!(!revoke(h, &mallory, &record.opaque_id, at(10)).await);
    assert_eq!(resolve(h, &record.opaque_id).await, Some(record));
    assert!(!revoke(h, &alice, &opaque(case, 9), at(10)).await);
    assert_eq!(resolve(h, &opaque(case, 9)).await, None);
}

/// Revoking one link leaves the owner's other links live.
pub async fn revocation_does_not_leak_between_links(h: &dyn Harness) {
    let case = "isolated";
    let alice = user(case, "alice");
    let first = link(case, 1, &alice);
    let second = link(case, 2, &alice);
    issue(h, first.clone()).await;
    issue(h, second.clone()).await;
    assert!(revoke(h, &alice, &first.opaque_id, at(10)).await);
    assert_eq!(resolve(h, &second.opaque_id).await, Some(second));
}

// ===========================================================================================
// What the collector asks (#653)
// ===========================================================================================

/// Whether `address` is the record of a link that is live at `when`.
async fn holds_record(h: &dyn Harness, address: &ContentAddress, when: Timestamp) -> bool {
    ok(
        h.shares().holds_record(address, when).await,
        "ask whether an address is a live link's record",
    )
}

/// A live link holds its own record, and none of the assets' blobs it serves beside it (#1372).
pub async fn a_live_link_holds_its_record_and_nothing_else(h: &dyn Harness) {
    let case = "names";
    let record = link(case, 1, &user(case, "alice"));
    issue(h, record.clone()).await;
    assert!(record.serves.len() > 1, "the link serves assets' blobs too");
    for address in &record.serves {
        assert_eq!(
            holds_record(h, address, at(10)).await,
            *address == record.metadata,
            "a link must hold its record, and leave an asset's blob to the asset"
        );
    }
}

/// A revoked link holds nothing, and neither does one past its expiry.
pub async fn a_revoked_or_expired_link_holds_nothing(h: &dyn Harness) {
    let case = "unnamed";
    let alice = user(case, "alice");
    let revoked = link(case, 1, &alice);
    issue(h, revoked.clone()).await;
    assert!(revoke(h, &alice, &revoked.opaque_id, at(10)).await);
    assert!(
        !holds_record(h, &revoked.metadata, at(11)).await,
        "a revoked link holds nothing for the collector"
    );

    let expiring = link(case, 2, &alice);
    issue(h, expiring.clone()).await;
    assert!(holds_record(h, &expiring.metadata, at(3_599)).await);
    assert!(
        !holds_record(h, &expiring.metadata, at(3_600)).await,
        "a link is not live at its own expiry instant, so it holds nothing from then on"
    );
}

/// A record two links share stays held while either is live.
pub async fn a_shared_record_is_held_while_any_of_its_links_is_live(h: &dyn Harness) {
    let case = "overlap";
    let alice = user(case, "alice");
    let common = address(&format!("{case}/common"));
    let mut first = link(case, 1, &alice);
    let mut second = link(case, 2, &alice);
    for link in [&mut first, &mut second] {
        link.serves.insert(common.clone());
        link.metadata = common.clone();
    }
    second.expires_at = None;
    issue(h, first.clone()).await;
    issue(h, second.clone()).await;
    assert!(revoke(h, &alice, &first.opaque_id, at(10)).await);
    assert!(
        holds_record(h, &common, at(11)).await,
        "the second link is still live and it is still its record"
    );
    assert!(revoke(h, &alice, &second.opaque_id, at(12)).await);
    assert!(!holds_record(h, &common, at(13)).await);
}

// ===========================================================================================
// What the owner is told (#2164)
// ===========================================================================================

/// Every page of `owner`'s live links at `when`, in order.
async fn live_pages(h: &dyn Harness, owner: &UserId, when: Timestamp) -> Vec<Vec<LiveShare>> {
    let mut pages = Vec::new();
    let mut after = None;
    loop {
        let page = ok(
            h.shares().live_of(owner, when, after.as_deref()).await,
            "list an account's live links",
        );
        pages.push(page.links);
        after = page.next;
        if after.is_none() {
            return pages;
        }
    }
}

/// The list entry `record` is to have.
fn listed(record: &ShareRecord) -> LiveShare {
    let mut files = record.serves.clone();
    files.remove(&record.metadata);
    LiveShare {
        opaque_id: record.opaque_id.clone(),
        files,
        is_passphrase_protected: record.wrapped_secret.is_some(),
        expires_at: record.expires_at,
    }
}

/// The list holds each live link with the files it names and without its own record, and no link
/// of another account, no revoked one and no expired one.
pub async fn an_owner_lists_its_own_live_links_only(h: &dyn Harness) {
    let case = "listed";
    let (alice, mallory) = (user(case, "alice"), user(case, "mallory"));
    assert_eq!(live_pages(h, &alice, at(0)).await, [vec![]]);

    let (first, revoked) = (link(case, 1, &alice), link(case, 2, &alice));
    let mut open = link(case, 3, &alice);
    open.expires_at = None;
    open.wrapped_secret = None;
    let mut empty = link(case, 4, &alice);
    empty.serves = BTreeSet::from([empty.metadata.clone()]);
    empty.expires_at = None;
    for record in [&first, &revoked, &open, &empty, &link(case, 5, &mallory)] {
        issue(h, record.clone()).await;
    }
    assert!(revoke(h, &alice, &revoked.opaque_id, at(10)).await);

    let in_order = |records: &[&ShareRecord]| {
        let mut links: Vec<LiveShare> = records.iter().map(|record| listed(record)).collect();
        links.sort_by(|a, b| a.opaque_id.cmp(&b.opaque_id));
        links
    };
    let before = live_pages(h, &alice, at(3_599)).await;
    assert_eq!(before, [in_order(&[&first, &open, &empty])]);
    // A link is not live at its own expiry instant.
    let after = live_pages(h, &alice, at(3_600)).await;
    assert_eq!(after, [in_order(&[&open, &empty])]);
}

/// Pages hold every link once, whole, and stop at a number of links and at a number of addresses.
pub async fn the_list_is_paged_by_links_and_by_addresses(h: &dyn Harness) {
    let case = "paged";
    let many = user(case, "many");
    let count = LIVE_PAGE_LINKS + 1;
    let mut ids = BTreeSet::new();
    for n in 0..count {
        let mut record = link(&format!("{case}/{n}"), 0, &many);
        record.serves = BTreeSet::from([record.metadata.clone()]);
        ids.insert(record.opaque_id.clone());
        issue(h, record).await;
    }
    let pages = live_pages(h, &many, at(0)).await;
    let sizes: Vec<usize> = pages.iter().map(Vec::len).collect();
    assert_eq!(sizes, [LIVE_PAGE_LINKS, 1]);
    let listed_ids: Vec<String> = pages.concat().into_iter().map(|l| l.opaque_id).collect();
    assert_eq!(listed_ids, ids.into_iter().collect::<Vec<_>>());

    // Three links, each of more than half the addresses a page holds, and one of more than all.
    let large = user(case, "large");
    let mut records = Vec::new();
    for (n, files) in [
        (1, 11_000),
        (2, 11_000),
        (3, 11_000),
        (4, LIVE_PAGE_ADDRESSES + 1),
    ] {
        let mut record = link(case, n, &large);
        record.serves = (0..files)
            .map(|file| address(&format!("{case}/{n}/{file}")))
            .chain([record.metadata.clone()])
            .collect();
        issue(h, record.clone()).await;
        records.push(listed(&record));
    }
    records.sort_by(|a, b| a.opaque_id.cmp(&b.opaque_id));
    let pages = live_pages(h, &large, at(0)).await;
    assert!(pages.iter().all(|page| page.len() == 1), "one to a page");
    assert_eq!(pages.concat(), records);
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Run every case above against one harness, in order.
pub async fn run_all(h: &dyn Harness) {
    an_unknown_link_resolves_to_none(h).await;
    an_issued_link_resolves_to_its_whole_record(h).await;
    the_optional_fields_read_back_absent(h).await;
    a_link_serves_exactly_what_it_enumerates(h).await;
    the_wrapped_secret_is_returned_byte_for_byte(h).await;
    instants_read_back_at_microsecond_precision(h).await;
    issuing_a_held_id_is_refused_and_the_link_is_unchanged(h).await;
    the_owner_cannot_reissue_or_unrevoke_a_held_id(h).await;

    the_owner_revokes_and_the_link_still_resolves_revoked(h).await;
    a_second_revocation_changes_nothing(h).await;
    only_the_owner_can_revoke(h).await;
    revocation_does_not_leak_between_links(h).await;

    a_live_link_holds_its_record_and_nothing_else(h).await;
    a_revoked_or_expired_link_holds_nothing(h).await;
    a_shared_record_is_held_while_any_of_its_links_is_live(h).await;

    an_owner_lists_its_own_live_links_only(h).await;
    the_list_is_paged_by_links_and_by_addresses(h).await;
}

#[cfg(test)]
mod tests;
