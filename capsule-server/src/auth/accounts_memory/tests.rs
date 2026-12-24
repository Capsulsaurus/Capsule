use jiff::Timestamp;

use super::{Credentials, InMemoryAccounts};
use crate::auth::directory::{AccountDirectory, Authentication};
use crate::auth::profile::{AccountProfiles, PasswordChange, PasswordChanged, ProfileUpdate};
use crate::auth::registry::{AccountRegistry, Registration};
use crate::store::UserId;

const EMAIL: &str = "somebody@example.test";
const PASSWORD: &str = "correct horse battery staple";

fn user() -> UserId {
    UserId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e6f")
}

/// A directory with one registered account.
async fn seeded() -> InMemoryAccounts {
    let accounts =
        InMemoryAccounts::new(Credentials::with_reduced_cost().expect("the platform hashes"));
    assert_eq!(
        accounts
            .create(EMAIL, PASSWORD, &user(), b"key", Timestamp::UNIX_EPOCH)
            .await
            .expect("it writes"),
        Registration::Created(user())
    );
    accounts
}

#[tokio::test]
async fn registering_then_signing_in_works() {
    // The whole reason this adapter exists rather than a fail-closed stub.
    let accounts = seeded().await;
    assert_eq!(
        accounts
            .authenticate(EMAIL, PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Granted(user())
    );
}

#[tokio::test]
async fn no_plaintext_password_is_retained() {
    // The property the port is built on: the credential never rises above the adapter, and
    // it is not sitting in the adapter either.
    let accounts = seeded().await;
    let held = accounts
        .held()
        .by_email_mut(EMAIL)
        .cloned()
        .expect("it is held");
    let stored = held.stored.expect("a password account holds a credential");
    assert!(stored.starts_with("$argon2id$"), "{stored}");
    assert!(!stored.contains(PASSWORD));
}

#[tokio::test]
async fn a_taken_address_is_reported_and_nothing_is_written() {
    let accounts = seeded().await;
    let other = UserId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e70");
    assert_eq!(
        accounts
            .create(
                EMAIL,
                "a different password entirely",
                &other,
                b"key",
                Timestamp::UNIX_EPOCH
            )
            .await
            .expect("it answers"),
        Registration::AlreadyExists
    );
    // The first account's credential still works, so nothing was overwritten.
    assert_eq!(
        accounts
            .authenticate(EMAIL, PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Granted(user())
    );
}

#[tokio::test]
async fn an_unknown_address_and_a_wrong_password_are_one_answer() {
    // The port collapses them into one variant on purpose, so no caller's answer can differ;
    // only the wrong password names an account, for that account's activity log.
    let accounts = seeded().await;
    assert_eq!(
        accounts
            .authenticate("nobody@example.test", PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Refused(None)
    );
    assert_eq!(
        accounts
            .authenticate(EMAIL, "the wrong password")
            .await
            .expect("it answers"),
        Authentication::Refused(Some(user()))
    );
}

#[tokio::test]
async fn a_password_change_replaces_the_credential() {
    let accounts = seeded().await;
    assert_eq!(
        accounts
            .set_password(&user(), "a brand new password", Timestamp::UNIX_EPOCH)
            .await
            .expect("it writes"),
        PasswordChanged::Yes
    );
    assert_eq!(
        accounts
            .authenticate(EMAIL, "a brand new password")
            .await
            .expect("it answers"),
        Authentication::Granted(user())
    );
    assert_eq!(
        accounts
            .authenticate(EMAIL, PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Refused(Some(user()))
    );
}

#[tokio::test]
async fn re_authentication_takes_the_account_from_the_credential_and_not_the_request() {
    let accounts = seeded().await;
    assert_eq!(
        accounts
            .authenticate_user(&user(), PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Granted(user())
    );
    let stranger = UserId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e71");
    assert_eq!(
        accounts
            .authenticate_user(&stranger, PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Refused(None)
    );
}

#[tokio::test]
async fn changing_a_password_for_an_absent_account_writes_nothing() {
    let accounts = seeded().await;
    let stranger = UserId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e72");
    assert_eq!(
        accounts
            .set_password(&stranger, "irrelevant", Timestamp::UNIX_EPOCH)
            .await
            .expect("it answers"),
        PasswordChanged::NoSuchAccount
    );
}

#[tokio::test]
async fn a_profile_reads_back_what_registration_wrote_and_takes_an_edit() {
    let accounts = seeded().await;
    let profile = accounts
        .read(&user())
        .await
        .expect("it answers")
        .expect("the account exists");
    assert_eq!(profile.email.as_deref(), Some(EMAIL));
    assert_eq!(profile.display_name, None);
    assert_eq!(profile.created_at, Timestamp::UNIX_EPOCH);

    let updated = accounts
        .update(
            &user(),
            &ProfileUpdate {
                display_name: Some(Some("Ada Lovelace".to_owned())),
            },
        )
        .await
        .expect("it answers")
        .expect("the account exists");
    assert_eq!(updated.display_name.as_deref(), Some("Ada Lovelace"));

    // An absent field leaves the name alone; `Some(None)` clears it.
    let untouched = accounts
        .update(&user(), &ProfileUpdate::default())
        .await
        .expect("it answers")
        .expect("the account exists");
    assert_eq!(untouched.display_name.as_deref(), Some("Ada Lovelace"));

    let cleared = accounts
        .update(
            &user(),
            &ProfileUpdate {
                display_name: Some(None),
            },
        )
        .await
        .expect("it answers")
        .expect("the account exists");
    assert_eq!(cleared.display_name, None);
}

#[tokio::test]
async fn a_profile_for_an_absent_account_is_absent_and_not_an_error() {
    // Reachable with a perfectly valid credential: a session outlives the account row it
    // names if the account is deleted while a token is live.
    let accounts = seeded().await;
    let stranger = UserId::new("018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e73");
    assert!(
        accounts
            .read(&stranger)
            .await
            .expect("it answers")
            .is_none()
    );
    assert!(
        accounts
            .update(&stranger, &ProfileUpdate::default())
            .await
            .expect("it answers")
            .is_none()
    );
}

#[tokio::test]
async fn addresses_are_compared_verbatim() {
    // Recorded as a test rather than left implicit: case folding is a normalization policy
    // this port does not describe, and #402's adapter has to make the same choice.
    let accounts = seeded().await;
    assert_eq!(
        accounts
            .authenticate("Somebody@Example.test", PASSWORD)
            .await
            .expect("it answers"),
        Authentication::Refused(None)
    );
}
