//! The one suite every account adapter must pass.
//!
//! # Why the four ports share one suite
//!
//! [`AccountRegistry`], [`AccountDirectory`], [`AccountProfiles`] and [`PasswordChange`] are
//! four ports because they answer four questions with four *disclosure* contracts — registration
//! must say whether an address is taken, authentication must not — and their own module docs
//! argue at length for keeping them apart. They are not four stores. Every adapter that exists
//! or is planned implements all four over one account row, and most of the properties worth
//! asserting cross them: a password change is only interesting because the *directory* then
//! grants the new password and refuses the old one.
//!
//! So the harness hands out all four, and a case reaches for the ones its property spans.
//!
//! [`FederatedAccounts`] is the fifth, since #460 put federated accounts on the same row: the
//! cases that matter about it — the cross-directory `409`, the profile row, and a null
//! credential that never authenticates — are again properties of one port observed through
//! another.
//!
//! # What this suite cannot assert, stated rather than faked
//!
//! **The timing-equalized miss.** [`AccountDirectory`]'s contract is that no caller can tell an
//! unknown account from a wrong password, and half of that is a *response time*. A timing
//! assertion is flaky by nature and would be a suite
//! claiming to prove a property under conditions it cannot create. What is asserted instead is
//! the consequence a suite *can* see: both answers are the same value, and neither path is
//! distinguishable through the port. The work itself is asserted where it is decidable, in
//! `credential`'s own tests (`absorbing_a_miss_costs_what_a_verification_costs`), and structurally
//! by the fact that the miss path calls the same verifier.
//!
//! **Concurrency.** `create` is required to be one operation against two racing registrations,
//! and a single-process suite cannot exhibit that race. What it asserts is the observable
//! consequence — the second registration is refused and the first account's credential still
//! works — and the structural guarantee stays in the adapter, as one lock here and as a unique
//! index in Postgres.
//!
//! # Reusing a harness
//!
//! Every case scopes its addresses and ids to itself, so cases may share one harness and
//! [`run_all`] does.

use jiff::Timestamp;

use super::administration::{AccountLinks, AccountSelector, IssuerRewrite, ProviderIdentity};
use super::directory::{AccountDirectory, Authentication, DirectoryError};
use super::oidc::{FederatedAccounts, FederatedLink, VerifiedIdentity};
use super::profile::{
    AccountProfiles, PasswordChange, PasswordChanged, ProfileRecord, ProfileUpdate,
};
use super::registry::{AccountRegistry, Registration};
use crate::store::UserId;

/// The account ports under test.
pub trait Harness: Send + Sync {
    /// Where accounts are created.
    fn registry(&self) -> &dyn AccountRegistry;
    /// Who exists, and whether a presented password is theirs.
    fn directory(&self) -> &dyn AccountDirectory;
    /// The facts an account keeps about itself.
    fn profiles(&self) -> &dyn AccountProfiles;
    /// Where a password is replaced.
    fn passwords(&self) -> &dyn PasswordChange;
    /// Which account a verified OpenID Connect identity is (#460) — over the same rows
    /// as the other four, which is what the federated cases below assert.
    fn federated(&self) -> &dyn FederatedAccounts;
    /// The same links as an operator reads and corrects them (#1714).
    fn links(&self) -> &dyn AccountLinks;
}

/// Unwrap a directory result, failing with the operation that was expected to work.
#[track_caller]
fn ok<T>(result: Result<T, DirectoryError>, doing: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming adapter must succeed at {doing}: {error}"),
    }
}

/// Unwrap an expected-present value.
#[track_caller]
fn present<T>(value: Option<T>, what: &str) -> T {
    match value {
        Some(value) => value,
        None => panic!("{what} must be present"),
    }
}

/// The password every case registers with unless it is about passwords.
const PASSWORD: &str = "correct horse battery staple";

/// The identity key every seeded account registers with. Opaque to the ports.
const IDENTITY_KEY: &[u8] = b"an identity key";

/// `case`'s own address, so cases may share a harness.
fn email(case: &str) -> String {
    format!("{case}@example.test")
}

/// `case`'s own account id.
///
/// A UUID-shaped string rather than a bare word, because that is what `new_user_id` mints and
/// an adapter storing it in a typed column would notice the difference.
fn user(case: &str, n: u8) -> UserId {
    UserId::new(format!(
        "018f3f1e-4b7a-7c9d-8e2f-{:012x}",
        u64::from(n) + hash(case)
    ))
}

/// A small stable spread so two cases' ids do not collide.
fn hash(case: &str) -> u64 {
    case.bytes().fold(1_u64, |held, byte| {
        held.wrapping_mul(131).wrapping_add(u64::from(byte)) & 0x0000_ffff_ffff
    }) * 256
}

/// Register `case`'s account and return its id.
async fn seed(h: &dyn Harness, case: &str) -> (String, UserId) {
    let address = email(case);
    let id = user(case, 0);
    assert_eq!(
        ok(
            h.registry()
                .create(&address, PASSWORD, &id, IDENTITY_KEY, Timestamp::UNIX_EPOCH)
                .await,
            "create an account",
        ),
        Registration::Created(id.clone()),
    );
    (address, id)
}

// ===========================================================================================
// Registration and sign-in
// ===========================================================================================

/// The whole point of an account adapter: register, then sign in to what was registered.
pub async fn registering_then_signing_in_works(h: &dyn Harness) {
    let (address, id) = seed(h, "signin").await;
    assert_eq!(
        ok(
            h.directory().authenticate(&address, PASSWORD).await,
            "authenticate",
        ),
        Authentication::Granted(id),
    );
}

/// The anchor is written with the account, a second registration leaves it alone, and an account
/// no key was registered for has none.
pub async fn registration_keeps_the_key_and_a_refused_one_changes_nothing(h: &dyn Harness) {
    let (address, id) = seed(h, "registered-key").await;
    let registered = || async { ok(h.registry().registered_key(&id).await, "read the key") };
    assert_eq!(registered().await.as_deref(), Some(IDENTITY_KEY));

    let refused = h
        .registry()
        .create(
            &address,
            PASSWORD,
            &user("registered-key", 9),
            b"other",
            Timestamp::UNIX_EPOCH,
        )
        .await;
    assert_eq!(ok(refused, "register again"), Registration::AlreadyExists);
    assert_eq!(registered().await.as_deref(), Some(IDENTITY_KEY));

    let identity = identity("registered-key", "federated", None);
    let federated = user("registered-key", 2);
    resolve(h, &identity, &federated).await;
    for keyless in [federated, user("registered-key", 3)] {
        let key = ok(h.registry().registered_key(&keyless).await, "read the key");
        assert_eq!(key, None, "{keyless}");
    }
}

/// A taken address is reported, and the account behind it is untouched.
///
/// The one disclosure this surface makes, and the alternative — answering success and creating
/// nothing — is worse in every way, because a client that believed it would then fail to sign in
/// with no explanation.
pub async fn a_taken_address_is_reported_and_nothing_is_written(h: &dyn Harness) {
    let (address, first) = seed(h, "taken").await;
    let second = user("taken", 1);
    assert_eq!(
        ok(
            h.registry()
                .create(
                    &address,
                    "a different password entirely",
                    &second,
                    b"another key",
                    Timestamp::UNIX_EPOCH,
                )
                .await,
            "create a second account for one address",
        ),
        Registration::AlreadyExists,
    );
    // The first account's credential still works, so nothing was overwritten — which is what
    // makes this a refusal rather than a silent takeover of somebody's address.
    assert_eq!(
        ok(
            h.directory().authenticate(&address, PASSWORD).await,
            "authenticate",
        ),
        Authentication::Granted(first),
    );
}

/// An unknown address and a wrong password are one answer, and only the wrong password names an
/// account.
///
/// The port collapses them into one variant, so the answer a caller gives cannot depend on which
/// it was. What the refusal carries is the account the attempt was charged against, for that
/// account's activity log: the account whose password was wrong, and nobody for an address no
/// account answers to — an unknown address must leave nothing in anybody's log.
pub async fn an_unknown_address_and_a_wrong_password_are_one_answer(h: &dyn Harness) {
    let (address, id) = seed(h, "oracle").await;
    assert_eq!(
        ok(
            h.directory()
                .authenticate("nobody-oracle@example.test", PASSWORD)
                .await,
            "authenticate an unknown address",
        ),
        Authentication::Refused(None),
    );
    assert_eq!(
        ok(
            h.directory()
                .authenticate(&address, "the wrong password")
                .await,
            "authenticate with a wrong password",
        ),
        Authentication::Refused(Some(id)),
    );
}

/// Addresses are compared verbatim.
///
/// Case folding is a normalization policy no port describes, and a policy invented by one
/// adapter is a policy the others have to guess at — so `Foo@example.test` and
/// `foo@example.test` are two accounts until a slice says otherwise. Asserted rather than left
/// implicit because it is exactly the kind of thing a `citext` column or a `lower()` index
/// changes without anyone deciding to.
pub async fn addresses_are_compared_verbatim(h: &dyn Harness) {
    let (address, _) = seed(h, "verbatim").await;
    assert_eq!(
        ok(
            h.directory()
                .authenticate(&address.to_uppercase(), PASSWORD)
                .await,
            "authenticate a differently-cased address",
        ),
        Authentication::Refused(None),
    );
}

/// Re-authentication takes the account from the credential and never from the request.
///
/// An operation that took an address it was handed would be usable to test another account's
/// password from inside any authenticated session.
pub async fn re_authentication_takes_the_account_from_the_credential(h: &dyn Harness) {
    let (_, id) = seed(h, "reauth").await;
    assert_eq!(
        ok(
            h.directory().authenticate_user(&id, PASSWORD).await,
            "re-authenticate",
        ),
        Authentication::Granted(id.clone()),
    );
    let stranger = user("reauth", 9);
    assert_eq!(
        ok(
            h.directory().authenticate_user(&stranger, PASSWORD).await,
            "re-authenticate as a stranger",
        ),
        Authentication::Refused(None),
    );
}

// ===========================================================================================
// Password change
// ===========================================================================================

/// A password change replaces the credential, in both directions.
pub async fn a_password_change_grants_the_new_password_and_refuses_the_old(h: &dyn Harness) {
    let (address, id) = seed(h, "rotate").await;
    assert_eq!(
        ok(
            h.passwords()
                .set_password(&id, "a brand new password", Timestamp::UNIX_EPOCH)
                .await,
            "replace a password",
        ),
        PasswordChanged::Yes,
    );
    assert_eq!(
        ok(
            h.directory()
                .authenticate(&address, "a brand new password")
                .await,
            "authenticate with the new password",
        ),
        Authentication::Granted(id.clone()),
    );
    assert_eq!(
        ok(
            h.directory().authenticate(&address, PASSWORD).await,
            "authenticate with the old password",
        ),
        Authentication::Refused(Some(id)),
    );
}

/// The account holding an address is found by it, and an address nobody holds names nobody.
pub async fn an_address_names_the_account_that_holds_it(h: &dyn Harness) {
    let (address, id) = seed(h, "account-at").await;
    assert_eq!(
        ok(
            h.directory().account_at(&address).await,
            "look an address up"
        ),
        Some(id)
    );
    assert_eq!(
        ok(
            h.directory().account_at(&email("account-at-nobody")).await,
            "look an unknown address up",
        ),
        None
    );
}

/// Changing the password of an account that does not exist writes nothing.
pub async fn changing_a_password_for_an_absent_account_writes_nothing(h: &dyn Harness) {
    let stranger = user("absent", 7);
    assert_eq!(
        ok(
            h.passwords()
                .set_password(&stranger, "irrelevant", Timestamp::UNIX_EPOCH)
                .await,
            "replace a stranger's password",
        ),
        PasswordChanged::NoSuchAccount,
    );
    assert!(
        ok(h.profiles().read(&stranger).await, "read a profile").is_none(),
        "a password change must not create the account it could not find"
    );
}

// ===========================================================================================
// Profiles
// ===========================================================================================

/// A profile reads back what registration wrote, and takes an edit.
pub async fn a_profile_reads_back_what_registration_wrote_and_takes_an_edit(h: &dyn Harness) {
    let (address, id) = seed(h, "profile").await;
    let profile: ProfileRecord = present(
        ok(h.profiles().read(&id).await, "read a profile"),
        "the account's profile",
    );
    assert_eq!(profile.user_id, id);
    assert_eq!(profile.email, Some(address));
    assert_eq!(profile.display_name, None);
    assert_eq!(profile.created_at, Timestamp::UNIX_EPOCH);

    let updated = present(
        ok(
            h.profiles()
                .update(
                    &id,
                    &ProfileUpdate {
                        display_name: Some(Some("Ada Lovelace".to_owned())),
                    },
                )
                .await,
            "update a profile",
        ),
        "the updated profile",
    );
    assert_eq!(updated.display_name.as_deref(), Some("Ada Lovelace"));
}

/// An absent field leaves the name alone; `Some(None)` clears it.
///
/// The whole reason the field is a nested option: a flat one cannot express "leave it alone", so
/// every partial update would clear the name nobody mentioned.
pub async fn an_absent_field_and_a_cleared_one_are_different_updates(h: &dyn Harness) {
    let (_, id) = seed(h, "nested").await;
    let named = present(
        ok(
            h.profiles()
                .update(
                    &id,
                    &ProfileUpdate {
                        display_name: Some(Some("Grace Hopper".to_owned())),
                    },
                )
                .await,
            "set a display name",
        ),
        "the updated profile",
    );
    assert_eq!(named.display_name.as_deref(), Some("Grace Hopper"));

    let untouched = present(
        ok(
            h.profiles().update(&id, &ProfileUpdate::default()).await,
            "apply an empty update",
        ),
        "the profile",
    );
    assert_eq!(untouched.display_name.as_deref(), Some("Grace Hopper"));

    let cleared = present(
        ok(
            h.profiles()
                .update(
                    &id,
                    &ProfileUpdate {
                        display_name: Some(None),
                    },
                )
                .await,
            "clear a display name",
        ),
        "the profile",
    );
    assert_eq!(cleared.display_name, None);
}

/// A profile for an account that does not exist is absent, not an error.
///
/// Reachable with a perfectly valid credential: a session outlives the account row it names if
/// the account is deleted while a token is live. The route answers `404` rather than `500`,
/// because the server is working correctly and the account is gone.
pub async fn a_profile_for_an_absent_account_is_absent_and_not_an_error(h: &dyn Harness) {
    let stranger = user("ghost", 5);
    assert!(
        ok(
            h.profiles().read(&stranger).await,
            "read a stranger's profile"
        )
        .is_none(),
    );
    assert!(
        ok(
            h.profiles()
                .update(&stranger, &ProfileUpdate::default())
                .await,
            "update a stranger's profile",
        )
        .is_none(),
    );
}

// ===========================================================================================
// Federated accounts (#460)
// ===========================================================================================

/// `case`'s own identity provider, so cases sharing a harness never share a link.
fn issuer(case: &str) -> String {
    format!("https://{case}.idp.example.test")
}

/// An identity at `case`'s provider, with a verified address if one is given.
fn identity(case: &str, subject: &str, email: Option<&str>) -> VerifiedIdentity {
    VerifiedIdentity {
        issuer: issuer(case),
        subject: format!("{case}-{subject}"),
        email: email.map(str::to_owned),
        email_verified: true,
        auth_time: None,
    }
}

/// The same identity, its address asserted but **not** verified.
fn unverified(mut identity: VerifiedIdentity) -> VerifiedIdentity {
    identity.email_verified = false;
    identity
}

/// Resolve `identity` under the freshly minted `minted`.
async fn resolve(h: &dyn Harness, identity: &VerifiedIdentity, minted: &UserId) -> FederatedLink {
    ok(
        h.federated()
            .resolve_or_create(identity, minted, Timestamp::UNIX_EPOCH)
            .await,
        "resolve a federated identity",
    )
}

/// The first sign-in creates the account; every later one is the same account.
///
/// A later sign-in's freshly minted id is discarded: the link, not the caller, names the account.
pub async fn a_first_federated_sign_in_creates_and_a_later_one_links(h: &dyn Harness) {
    let case = "fed-link";
    let person = identity(case, "sub", Some(&email(case)));
    assert_eq!(
        resolve(h, &person, &user(case, 0)).await,
        FederatedLink::Created(user(case, 0))
    );
    assert_eq!(
        resolve(h, &person, &user(case, 1)).await,
        FederatedLink::Linked(user(case, 0)),
        "the existing link wins over a new minted id"
    );
}

/// `(issuer, subject)` is the key: the same subject at another provider is another person.
pub async fn the_same_subject_at_another_issuer_is_another_account(h: &dyn Harness) {
    let case = "fed-issuer";
    let here = identity(case, "sub", None);
    let mut elsewhere = here.clone();
    elsewhere.issuer = issuer("fed-issuer-other");
    assert_eq!(
        resolve(h, &here, &user(case, 0)).await,
        FederatedLink::Created(user(case, 0))
    );
    assert_eq!(
        resolve(h, &elsewhere, &user(case, 1)).await,
        FederatedLink::Created(user(case, 1))
    );
}

/// A verified address a **password** account registered with is refused, and nothing is written.
///
/// The cross-directory `409` (decision 11 of #459): the address is a claim the provider controls,
/// so honouring it as a link would hand the password account to whoever set it there. The
/// password account still signs in, and a retry is refused again rather than half-linked.
pub async fn a_verified_address_a_password_account_holds_is_taken(h: &dyn Harness) {
    let (address, owner) = seed(h, "fed-taken").await;
    let claimant = identity("fed-taken", "sub", Some(&address));
    assert_eq!(
        resolve(h, &claimant, &user("fed-taken", 1)).await,
        FederatedLink::AddressTaken
    );
    assert_eq!(
        resolve(h, &claimant, &user("fed-taken", 2)).await,
        FederatedLink::AddressTaken,
        "the refused identity was not half-linked"
    );
    assert!(
        ok(
            h.profiles().read(&user("fed-taken", 1)).await,
            "read the refused id's profile",
        )
        .is_none(),
        "the refused identity created no account"
    );
    assert_eq!(
        ok(
            h.directory().authenticate(&address, PASSWORD).await,
            "authenticate the password account",
        ),
        Authentication::Granted(owner),
    );
}

/// A verified address an earlier **federated** account recorded is refused to a second identity.
pub async fn a_verified_address_a_federated_account_holds_is_taken(h: &dyn Harness) {
    let case = "fed-taken-fed";
    let address = email(case);
    assert_eq!(
        resolve(h, &identity(case, "first", Some(&address)), &user(case, 0)).await,
        FederatedLink::Created(user(case, 0))
    );
    assert_eq!(
        resolve(h, &identity(case, "second", Some(&address)), &user(case, 1)).await,
        FederatedLink::AddressTaken
    );
}

/// Registering with an address a federated account holds is refused, as any taken address is.
pub async fn registering_over_a_federated_address_is_refused(h: &dyn Harness) {
    let case = "fed-register";
    let address = email(case);
    resolve(h, &identity(case, "sub", Some(&address)), &user(case, 0)).await;
    assert_eq!(
        ok(
            h.registry()
                .create(
                    &address,
                    PASSWORD,
                    &user(case, 1),
                    IDENTITY_KEY,
                    Timestamp::UNIX_EPOCH
                )
                .await,
            "register over a federated address",
        ),
        Registration::AlreadyExists,
    );
}

/// An unverified address neither blocks anybody nor is blocked by anybody.
///
/// Reserving it would let a person register somebody else's address, unverified, at the
/// provider and so lock its owner out of signing in here — a targeted denial of service costing
/// one sign-up. Comparing it would refuse the squatter their own account for no reason.
pub async fn an_unverified_address_neither_blocks_nor_reserves(h: &dyn Harness) {
    let case = "fed-unverified";
    let address = email(case);
    let squatter = unverified(identity(case, "squatter", Some(&address)));
    assert_eq!(
        resolve(h, &squatter, &user(case, 0)).await,
        FederatedLink::Created(user(case, 0)),
        "the squatter gets an account of their own"
    );
    assert_eq!(
        ok(
            h.registry()
                .create(
                    &address,
                    PASSWORD,
                    &user(case, 1),
                    IDENTITY_KEY,
                    Timestamp::UNIX_EPOCH
                )
                .await,
            "the owner registers a password account",
        ),
        Registration::Created(user(case, 1)),
        "the unverified claim reserved nothing"
    );
    let another = unverified(identity(case, "another", Some(&address)));
    assert_eq!(
        resolve(h, &another, &user(case, 2)).await,
        FederatedLink::Created(user(case, 2)),
        "an unverified claim is never compared, even against a registered address"
    );
}

/// Two identities with no address do not collide on the absent one.
pub async fn addressless_identities_are_accounts_too(h: &dyn Harness) {
    let case = "fed-addressless";
    assert_eq!(
        resolve(h, &identity(case, "one", None), &user(case, 0)).await,
        FederatedLink::Created(user(case, 0))
    );
    assert_eq!(
        resolve(h, &identity(case, "two", None), &user(case, 1)).await,
        FederatedLink::Created(user(case, 1))
    );
}

/// A federated account's credential is null, and a null credential never authenticates.
///
/// "No password for OIDC accounts" made structural (#460): by its verified address or by its id,
/// every presentation is `Refused` naming no account — the timing-equalized miss an unknown
/// account gets, which leaves nothing in an activity log — and never `Granted`. A password change reports no such account, and leaves nothing behind that a later presentation could
/// match.
pub async fn a_null_credential_never_authenticates(h: &dyn Harness) {
    let case = "fed-null-credential";
    let address = email(case);
    let id = user(case, 0);
    assert_eq!(
        resolve(h, &identity(case, "sub", Some(&address)), &id).await,
        FederatedLink::Created(id.clone())
    );
    for presented in [PASSWORD, "", "null", "*"] {
        assert_eq!(
            ok(
                h.directory().authenticate(&address, presented).await,
                "authenticate a federated account by address",
            ),
            Authentication::Refused(None),
            "{presented:?} by address"
        );
        assert_eq!(
            ok(
                h.directory().authenticate_user(&id, presented).await,
                "authenticate a federated account by id",
            ),
            Authentication::Refused(None),
            "{presented:?} by id"
        );
    }
    assert_eq!(
        ok(
            h.passwords()
                .set_password(&id, PASSWORD, Timestamp::UNIX_EPOCH)
                .await,
            "set a federated account's password",
        ),
        PasswordChanged::NoSuchAccount,
    );
    assert_eq!(
        ok(
            h.directory().authenticate_user(&id, PASSWORD).await,
            "authenticate after the refused change",
        ),
        Authentication::Refused(None),
        "the refused change wrote no credential"
    );
}

/// Every federated account has a profile row and takes an edit, with or without an address.
///
/// One account table: the profile is the same row the link is on. An account whose provider
/// asserted a verified address reads it back; one whose provider asserted an unverified address,
/// or none at all, reads back [`ProfileRecord::email`] `None` — never the unverified claim — and
/// still takes a display name (#603).
pub async fn a_federated_account_has_a_profile_with_or_without_an_address(h: &dyn Harness) {
    let case = "fed-profile";
    let address = email(case);
    let id = user(case, 0);
    resolve(h, &identity(case, "sub", Some(&address)), &id).await;
    let profile = present(
        ok(h.profiles().read(&id).await, "read a federated profile"),
        "a federated account's profile",
    );
    assert_eq!(profile.user_id, id);
    assert_eq!(profile.email, Some(address));
    assert_eq!(profile.display_name, None);
    assert_eq!(profile.created_at, Timestamp::UNIX_EPOCH);
    let named = present(
        ok(
            h.profiles()
                .update(
                    &id,
                    &ProfileUpdate {
                        display_name: Some(Some("Ada Lovelace".to_owned())),
                    },
                )
                .await,
            "name a federated account",
        ),
        "the updated profile",
    );
    assert_eq!(named.display_name.as_deref(), Some("Ada Lovelace"));

    // An unverified claim is never recorded, so it is never served back as the address; an
    // identity that asserted no address at all is the same row.
    let unverified_claim = unverified(identity(case, "unverified", Some(&email("fed-profile-u"))));
    let no_claim = identity(case, "no-address", None);
    for (n, addressless) in [(1, &unverified_claim), (2, &no_claim)] {
        let id = user(case, n);
        resolve(h, addressless, &id).await;
        let profile = present(
            ok(h.profiles().read(&id).await, "read an addressless profile"),
            "an addressless federated account's profile",
        );
        assert_eq!(profile.user_id, id);
        assert_eq!(profile.email, None, "{}", addressless.subject);
        assert_eq!(profile.display_name, None);
        assert_eq!(profile.created_at, Timestamp::UNIX_EPOCH);

        let named = present(
            ok(
                h.profiles()
                    .update(
                        &id,
                        &ProfileUpdate {
                            display_name: Some(Some("Nobody".to_owned())),
                        },
                    )
                    .await,
                "name an addressless account",
            ),
            "the updated addressless profile",
        );
        assert_eq!(named.email, None);
        assert_eq!(named.display_name.as_deref(), Some("Nobody"));
        assert_eq!(
            ok(
                h.profiles().read(&id).await,
                "re-read an addressless profile"
            ),
            Some(named),
            "read and update agree on the addressless profile"
        );
    }
}

/// The identity `subject` at `issuer`, asserting no address.
fn bare(issuer: &str, subject: &str) -> (VerifiedIdentity, ProviderIdentity) {
    (
        VerifiedIdentity {
            issuer: issuer.to_owned(),
            subject: subject.to_owned(),
            email: None,
            email_verified: false,
            auth_time: None,
        },
        ProviderIdentity {
            issuer: issuer.to_owned(),
            subject: subject.to_owned(),
        },
    )
}

/// An operator's link makes an identity sign in to an existing password account, a second one
/// replaces it, and an identity another account holds is never moved.
pub async fn an_operator_links_an_account_and_never_takes_anothers_identity(h: &dyn Harness) {
    const ISSUER: &str = "https://link.example.test";
    let (address, id) = seed(h, "operator-link").await;
    let at = Timestamp::UNIX_EPOCH;
    let (first, first_link) = bare(ISSUER, "operator-link-1");
    let (second, second_link) = bare(ISSUER, "operator-link-2");

    for selector in [
        AccountSelector::User(id.clone()),
        AccountSelector::Email(address.clone()),
    ] {
        let found = present(
            ok(h.links().find(&selector).await, "find an account"),
            "the seeded account",
        );
        assert_eq!((found.user_id, found.identity), (id.clone(), None));
    }
    assert_eq!(
        ok(
            h.links()
                .find(&AccountSelector::Email(email("operator-link-absent")))
                .await,
            "find an absent account",
        ),
        None
    );

    for (identity, link) in [(&first, &first_link), (&second, &second_link)] {
        assert!(ok(h.links().link(&id, link, at).await, "link an account"));
        assert_eq!(
            ok(h.federated().account_of(identity).await, "resolve a link"),
            Some(id.clone())
        );
    }
    assert_eq!(
        ok(h.links().holder(&first_link).await, "read a replaced link"),
        None,
        "the replaced identity signs in to nothing"
    );
    assert_eq!(
        ok(
            h.directory().authenticate(&address, PASSWORD).await,
            "sign in with the password",
        ),
        Authentication::Granted(id.clone()),
        "linking keeps the password"
    );

    let other = user("operator-link", 1);
    assert_eq!(
        ok(
            h.registry()
                .create(
                    &email("operator-link-other"),
                    PASSWORD,
                    &other,
                    IDENTITY_KEY,
                    at
                )
                .await,
            "create an account",
        ),
        Registration::Created(other.clone())
    );
    assert!(!ok(
        h.links().link(&other, &second_link, at).await,
        "refuse a held identity",
    ));
    assert_eq!(
        ok(h.links().holder(&second_link).await, "read a kept link"),
        Some(id)
    );
    assert!(!ok(
        h.links()
            .link(&user("operator-link", 2), &first_link, at)
            .await,
        "refuse an absent account",
    ));
}

/// An issuer rewrite moves every link of the old issuer, or none when one would collide.
pub async fn an_issuer_rewrite_moves_every_link_or_none(h: &dyn Harness) {
    const OLD: &str = "https://old.example.test";
    const NEW: &str = "https://new.example.test";
    let at = Timestamp::UNIX_EPOCH;
    let mut old = Vec::new();
    for (n, subject) in [(0, "rewrite-a"), (1, "rewrite-b")] {
        let (identity, _) = bare(OLD, subject);
        let id = user("rewrite", n);
        ok(
            h.federated().resolve_or_create(&identity, &id, at).await,
            "create a federated account",
        );
        old.push(id);
    }
    let (squatter, squatted) = bare(NEW, "rewrite-b");
    let holder = user("rewrite", 2);
    ok(
        h.federated()
            .resolve_or_create(&squatter, &holder, at)
            .await,
        "create a federated account",
    );
    old.sort();

    let collided = IssuerRewrite {
        accounts: old.clone(),
        collisions: vec![user("rewrite", 1)],
    };
    assert_eq!(
        ok(h.links().plan_rewrite(OLD, NEW).await, "plan a rewrite"),
        collided
    );
    assert_eq!(
        ok(
            h.links().rewrite_issuer(OLD, NEW, at).await,
            "refuse a rewrite",
        ),
        collided
    );
    let (unmoved, _) = bare(OLD, "rewrite-a");
    assert_eq!(
        ok(h.federated().account_of(&unmoved).await, "read a link"),
        Some(user("rewrite", 0)),
        "a refused rewrite moves nothing, the free subject included"
    );

    let (_, aside) = bare(NEW, "rewrite-aside");
    assert!(ok(
        h.links().link(&holder, &aside, at).await,
        "clear the way"
    ));
    assert_eq!(ok(h.links().holder(&squatted).await, "read a link"), None);
    let moved = IssuerRewrite {
        accounts: old,
        collisions: Vec::new(),
    };
    assert_eq!(
        ok(h.links().rewrite_issuer(OLD, NEW, at).await, "rewrite"),
        moved
    );
    for (n, subject) in [(0, "rewrite-a"), (1, "rewrite-b")] {
        assert_eq!(
            ok(
                h.federated().account_of(&bare(NEW, subject).0).await,
                "read a moved link",
            ),
            Some(user("rewrite", n))
        );
        assert_eq!(
            ok(
                h.federated().account_of(&bare(OLD, subject).0).await,
                "read an old link",
            ),
            None
        );
    }
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Run every case above against one harness, in order.
pub async fn run_all(h: &dyn Harness) {
    registering_then_signing_in_works(h).await;
    registration_keeps_the_key_and_a_refused_one_changes_nothing(h).await;
    a_taken_address_is_reported_and_nothing_is_written(h).await;
    an_unknown_address_and_a_wrong_password_are_one_answer(h).await;
    addresses_are_compared_verbatim(h).await;
    re_authentication_takes_the_account_from_the_credential(h).await;

    a_password_change_grants_the_new_password_and_refuses_the_old(h).await;
    an_address_names_the_account_that_holds_it(h).await;
    changing_a_password_for_an_absent_account_writes_nothing(h).await;

    a_profile_reads_back_what_registration_wrote_and_takes_an_edit(h).await;
    an_absent_field_and_a_cleared_one_are_different_updates(h).await;
    a_profile_for_an_absent_account_is_absent_and_not_an_error(h).await;

    a_first_federated_sign_in_creates_and_a_later_one_links(h).await;
    the_same_subject_at_another_issuer_is_another_account(h).await;
    a_verified_address_a_password_account_holds_is_taken(h).await;
    a_verified_address_a_federated_account_holds_is_taken(h).await;
    registering_over_a_federated_address_is_refused(h).await;
    an_unverified_address_neither_blocks_nor_reserves(h).await;
    addressless_identities_are_accounts_too(h).await;
    a_null_credential_never_authenticates(h).await;
    a_federated_account_has_a_profile_with_or_without_an_address(h).await;

    an_operator_links_an_account_and_never_takes_anothers_identity(h).await;
    an_issuer_rewrite_moves_every_link_or_none(h).await;
}

#[cfg(test)]
mod tests;
