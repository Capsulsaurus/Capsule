//! What every [`AccountIds`] adapter owes, run against each.

use jiff::Timestamp;

use super::{AccountIds, AdoptOutcome, Adoption};
use crate::auth::{AccountRegistry, Registration, TotpEnrollment, TotpSecret, TotpStore};
use crate::directory::{DeviceDirectoryStore, PublishOutcome, PublishedDirectory};
use crate::escrow::{AlbumKeyRecord, EscrowStore, RootRecord};
use crate::store::{AlbumId, UserId};

/// The ports one account's id is spread over.
pub trait Harness: Send + Sync {
    /// The port under test.
    fn ids(&self) -> &dyn AccountIds;
    /// Where accounts are created.
    fn registry(&self) -> &dyn AccountRegistry;
    /// Their device directories.
    fn directories(&self) -> &dyn DeviceDirectoryStore;
    /// Their escrows.
    fn escrows(&self) -> &dyn EscrowStore;
    /// Their second factors.
    fn totp(&self) -> &dyn TotpStore;
}

const KEY: &[u8] = b"an identity key";

fn id(n: u32) -> UserId {
    UserId::new(format!("018f3f1e-4b7a-7c9d-8e2f-{n:012x}"))
}

async fn account(h: &dyn Harness, n: u32) -> UserId {
    let user = id(n);
    let created = h
        .registry()
        .create(
            &format!("ids-{n}@example.test"),
            "correct horse battery staple",
            &user,
            KEY,
            Timestamp::UNIX_EPOCH,
        )
        .await
        .expect("registers");
    assert_eq!(created, Registration::Created(user.clone()));
    user
}

async fn adopt(h: &dyn Harness, from: &UserId, to: &UserId, key: &[u8]) -> AdoptOutcome {
    h.ids()
        .adopt(&Adoption {
            from: from.clone(),
            to: to.clone(),
            identity_key: key.to_vec(),
            at: Timestamp::UNIX_EPOCH,
        })
        .await
        .expect("answers")
}

pub(super) async fn publish(h: &dyn Harness, user: &UserId) {
    let outcome = h
        .directories()
        .publish(
            PublishedDirectory {
                revoked: None,
                user_id: user.clone(),
                directory_version: 1,
                document: b"signed".to_vec(),
                identity_key: KEY.to_vec(),
                published_at: Timestamp::UNIX_EPOCH,
            },
            None,
        )
        .await
        .expect("publishes");
    assert!(matches!(outcome, PublishOutcome::Published { .. }));
}

/// An empty account moves once, and its second factor goes with it. The id it left is never
/// anybody's again.
pub async fn an_empty_account_moves_once(h: &dyn Harness) {
    let from = account(h, 1).await;
    let to = id(0x101);
    let secret = TotpSecret::new("JBSWY3DPEHPK3PXP");
    h.totp()
        .begin(TotpEnrollment {
            user_id: from.clone(),
            secret: secret.clone(),
            state: crate::auth::EnrollmentState::Pending,
            last_step: None,
            enrolled_at: Timestamp::UNIX_EPOCH,
            activated_at: None,
        })
        .await
        .expect("enrols");
    h.totp()
        .activate(&from, 7, Timestamp::UNIX_EPOCH)
        .await
        .expect("activates");

    assert_eq!(adopt(h, &from, &to, KEY).await, AdoptOutcome::Adopted);
    let key = h.registry().registered_key(&to).await.expect("answers");
    assert_eq!(key.as_deref(), Some(KEY));
    let moved = h.totp().read(&to).await.expect("answers").expect("moved");
    assert_eq!(moved.secret.expose_base32(), secret.expose_base32());
    assert_eq!(moved.last_step, Some(7));
    assert!(h.totp().read(&from).await.expect("answers").is_none());

    assert_eq!(
        adopt(h, &from, &id(0x102), KEY).await,
        AdoptOutcome::NoSuchAccount
    );
    assert_eq!(
        adopt(h, &to, &id(0x102), KEY).await,
        AdoptOutcome::NotEmpty,
        "a second move is refused"
    );
    let other = account(h, 2).await;
    assert_eq!(adopt(h, &other, &from, KEY).await, AdoptOutcome::IdUsed);
    assert_eq!(adopt(h, &other, &to, KEY).await, AdoptOutcome::IdUsed);
    assert_eq!(
        adopt(h, &other, &id(0x103), KEY).await,
        AdoptOutcome::Adopted,
        "a refusal leaves the account able to move"
    );
}

/// The key an account registered with is the only one that may move it.
pub async fn another_key_moves_nothing(h: &dyn Harness) {
    let from = account(h, 3).await;
    assert_eq!(
        adopt(h, &from, &id(0x104), b"another key").await,
        AdoptOutcome::AnotherKey
    );
    let key = h.registry().registered_key(&from).await.expect("answers");
    assert_eq!(key.as_deref(), Some(KEY));
}

/// An account that published, or that holds any escrow, stays where it is.
pub async fn an_account_that_holds_something_does_not_move(h: &dyn Harness) {
    for n in 4..7 {
        let from = account(h, n).await;
        match n {
            4 => publish(h, &from).await,
            5 => {
                let record = RootRecord {
                    user_id: from.clone(),
                    escrow: vec![1],
                    generation: 1,
                    stored_at: Timestamp::UNIX_EPOCH,
                };
                h.escrows()
                    .store_root(record, None, Timestamp::UNIX_EPOCH, None)
                    .await
                    .expect("stores");
            }
            _ => {
                h.escrows()
                    .store_album_keys(AlbumKeyRecord {
                        user_id: from.clone(),
                        album_id: AlbumId::new("018f3f1e-4b7a-7c9d-8e2f-00000000a1b1"),
                        blob: vec![1],
                        generation: 1,
                        stored_at: Timestamp::UNIX_EPOCH,
                    })
                    .await
                    .expect("stores");
            }
        }
        assert_eq!(
            adopt(h, &from, &id(0x110 + n), KEY).await,
            AdoptOutcome::NotEmpty,
            "case {n}"
        );
    }
}

/// Run every case.
pub async fn run_all(h: &dyn Harness) {
    an_empty_account_moves_once(h).await;
    another_key_moves_nothing(h).await;
    an_account_that_holds_something_does_not_move(h).await;
}
