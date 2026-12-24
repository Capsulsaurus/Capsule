//! [`InMemoryAccounts`] — the deterministic account store the development profile runs on.
//!
//! # Why this exists in `src/` when three port modules say it would not
//!
//! [`directory`](super::directory), [`registry`](super::registry) and
//! [`profile`](super::profile) each record the same reason for having no adapter: *"the real one
//! is Postgres, the test one is a double, and a double in `src/` is a fake credential directory
//! shipped inside the server binary."* That reasoning is about a **double** — specifically
//! `tests/support/mod.rs`'s, which "accepts whatever password it was told to accept" and
//! therefore must never be linkable by a server.
//!
//! This is not that. It verifies with the same Argon2id helper the Postgres adapter will use
//! ([`credential`](super::credential)), it stores PHC strings and no plaintext, it takes the
//! timing-equalized miss. What it is missing
//! is **durability**, which is what makes it a development profile rather than a deployment:
//! every account registered against it is gone when the process exits. `capsule-server serve`
//! reaches it only through `--memory`, which is an explicit operator act
//! ([`Backends::Memory`](crate::config::Backends)).
//!
//! The alternative was a fail-closed stub: four ports that answer `Unavailable`, so
//! `POST /v1/auth/register` and `POST /v1/auth/login` return their declared refusal until #402
//! lands. That was rejected once the cost was measured — `argon2` is already a workspace
//! dependency with a design-doc row, and the credential helper this needs is the one #402
//! reuses, so nothing is written twice — and the gain is large: a `mise run serve-memory` you
//! can actually sign in to is the difference between a server a client developer can point at
//! and a surface they can only read.
//!
//! # Where the hashing happens relative to the lock
//!
//! Argon2id is deliberately expensive — tens of milliseconds — and this adapter holds a
//! `Mutex`. Every operation therefore computes or checks its hash **outside** the critical
//! section and touches the map only to read a snapshot or to write a result. Holding the lock
//! across a hash would serialize every account operation in the process behind the slowest
//! primitive in it.
//!
//! # Federated accounts are rows here too (#460)
//!
//! [`FederatedAccounts`] is implemented on this same object, over the same rows, because that is
//! the shape the Postgres adapter has — one account table — and the development profile is only
//! worth running if it answers like the deployment does. Two consequences follow, both asserted
//! by the shared suite: an OIDC identity asserting a **verified** address a password account
//! registered with is [`FederatedLink::AddressTaken`], and a federated account has a profile row.
//!
//! A federated row holds **no credential**. A presentation against it — by its verified address
//! or by its id — is answered exactly as an unknown account is: refused, after the
//! timing-equalized miss. A password
//! change against it reports no such account. "No password for OIDC accounts" is the absence of
//! a credential, not a check somebody has to remember.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use jiff::Timestamp;

use super::account_id::{AdoptOutcome, RenameAccount};
use super::administration::{
    AccountEntry, AccountLinks, AccountSelector, IssuerRewrite, ProviderIdentity,
};
use super::credential::{CredentialError, Credentials};
use super::directory::{AccountDirectory, Authentication, DirectoryError, DirectoryFuture};
use super::oidc::{FederatedAccounts, FederatedLink, VerifiedIdentity, reserved_address};
use super::profile::{
    AccountProfiles, PasswordChange, PasswordChanged, ProfileRecord, ProfileUpdate,
};
use super::registry::{AccountRegistry, Registration};
use crate::store::UserId;

/// One account, as this adapter holds it.
#[derive(Debug, Clone)]
struct Account {
    /// The address it signs in with, verbatim as it was registered — or, for a federated
    /// account, the address its provider asserted **verified**, if it asserted one.
    email: Option<String>,
    /// The id every session and every manifest names.
    user_id: UserId,
    /// The Argon2id PHC string. Never a password. `None` for a federated account, which no
    /// password can sign in to.
    stored: Option<String>,
    /// The name it chose to be shown as.
    display_name: Option<String>,
    /// The identity key it registered with. `None` for a provider-created account.
    identity_key: Option<Vec<u8>>,
    /// When it was created.
    created_at: Timestamp,
}

impl Account {
    /// The profile view of this account.
    ///
    /// Every account has one. A federated account whose provider asserted no verified address
    /// answers with [`ProfileRecord::email`] `None` — the same answer the Postgres adapter gives
    /// for the same row.
    fn profile(&self) -> ProfileRecord {
        ProfileRecord {
            user_id: self.user_id.clone(),
            email: self.email.clone(),
            display_name: self.display_name.clone(),
            created_at: self.created_at,
        }
    }
}

/// Every account, and the two indexes that find one.
#[derive(Debug, Default)]
struct Held {
    /// Every account, by id.
    accounts: BTreeMap<UserId, Account>,
    /// Address → the account holding it: every password account, and every federated account
    /// whose provider asserted its address verified. Unique, as the Postgres index is.
    addresses: BTreeMap<String, UserId>,
    /// `(issuer, subject)` → the federated account it is.
    links: BTreeMap<(String, String), UserId>,
}

impl Held {
    /// The account holding `email`, if any.
    fn by_email_mut(&mut self, email: &str) -> Option<&mut Account> {
        let user = self.addresses.get(email)?;
        self.accounts.get_mut(user)
    }
}

/// Accounts held in this process: password accounts and federated ones, in one map.
///
/// Addresses are compared **verbatim**, exactly as the suite's double compares them. Case
/// folding would be a normalization policy this port does not describe, and a policy invented
/// here is a policy the Postgres adapter would have to guess at: `Foo@example.test` and
/// `foo@example.test` are two accounts until a slice says otherwise, and saying otherwise is a
/// decision about identity rather than about storage.
#[derive(Debug)]
pub struct InMemoryAccounts {
    credentials: Credentials,
    held: Mutex<Held>,
}

impl InMemoryAccounts {
    /// An empty directory over `credentials`.
    ///
    /// The verifier is passed in rather than constructed here because building one costs an
    /// Argon2id hash (the decoy), and a composition root that builds several adapters should pay
    /// that once.
    pub fn new(credentials: Credentials) -> Self {
        Self {
            credentials,
            held: Mutex::new(Held::default()),
        }
    }

    /// How many accounts are held, password and federated alike, for a caller that logs the
    /// profile it came up on.
    pub fn len(&self) -> usize {
        self.held().accounts.len()
    }

    /// Whether no account has been created yet.
    pub fn is_empty(&self) -> bool {
        self.held().accounts.is_empty()
    }

    /// Take the lock, recovering rather than propagating a poisoned one.
    ///
    /// The same choice [`crate::store::memory`] makes: a panic in one request must not turn
    /// every later account lookup into a second panic. Every write below changes the map and
    /// its indexes inside one critical section with no early return between them, so a
    /// half-finished write is not a state a panic can leave behind.
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A snapshot of the account `user` names, if there is one.
    fn by_id(&self, user: &UserId) -> Option<Account> {
        self.held().accounts.get(user).cloned()
    }

    /// Find the account `key` names and verify `password` against it.
    ///
    /// The shared body of the two [`AccountDirectory`] methods: they differ only in how they
    /// find the account, and that is exactly the difference the port wants them to have.
    ///
    /// A federated account holds no credential, so it is answered as no account at all.
    async fn decide(&self, key: Key<'_>, password: &str) -> Result<Authentication, DirectoryError> {
        // The guard is dropped at the end of the statement, so no lock is held across the hash.
        let found = {
            let mut accounts = self.held();
            let held = match key {
                Key::Email(email) => accounts.by_email_mut(email).map(|held| &*held),
                Key::User(user) => accounts.accounts.get(user),
            };
            held.and_then(|held| Some((held.user_id.clone(), held.stored.clone()?)))
        };
        let Some((user_id, stored)) = found else {
            // The timing-equalized miss. Refusing here without doing the work would leak the
            // difference between an unknown address and a wrong password in the response time,
            // whatever the body said.
            self.credentials
                .absorb_miss(password)
                .await
                .map_err(unavailable)?;
            return Ok(Authentication::Refused(None));
        };
        let granted = self
            .credentials
            .verify(password, &stored)
            .await
            .map_err(unavailable)?;
        Ok(if granted {
            Authentication::Granted(user_id)
        } else {
            Authentication::Refused(Some(user_id))
        })
    }
}

/// How [`InMemoryAccounts::decide`] finds the account.
#[derive(Debug, Clone, Copy)]
enum Key<'a> {
    /// By the address it signs in with.
    Email(&'a str),
    /// By its id, for re-authentication.
    User(&'a UserId),
}

/// A credential fault is a directory fault: no decision was reached.
///
/// It is [`DirectoryError::Unavailable`] rather than a refusal because a stored hash this server
/// cannot read is a broken row, and answering "your password is wrong" would send somebody round
/// a loop that cannot succeed.
fn unavailable(error: CredentialError) -> DirectoryError {
    // A full pool was logged where it refused, and is no fault of the row.
    if !matches!(error, CredentialError::Busy) {
        tracing::error!(%error, "a stored credential could not be processed");
    }
    DirectoryError::Unavailable {
        detail: error.to_string(),
    }
}

impl AccountDirectory for InMemoryAccounts {
    fn authenticate<'a>(
        &'a self,
        email: &'a str,
        password: &'a str,
    ) -> DirectoryFuture<'a, Authentication> {
        Box::pin(async move { self.decide(Key::Email(email), password).await })
    }

    fn authenticate_user<'a>(
        &'a self,
        user: &'a UserId,
        password: &'a str,
    ) -> DirectoryFuture<'a, Authentication> {
        Box::pin(async move { self.decide(Key::User(user), password).await })
    }

    fn account_at<'a>(&'a self, email: &'a str) -> DirectoryFuture<'a, Option<UserId>> {
        Box::pin(async move {
            Ok(self
                .held()
                .by_email_mut(email)
                .map(|held| held.user_id.clone()))
        })
    }
}

impl AccountRegistry for InMemoryAccounts {
    fn create<'a>(
        &'a self,
        email: &'a str,
        password: &'a str,
        user: &'a UserId,
        identity_key: &'a [u8],
        at: Timestamp,
    ) -> DirectoryFuture<'a, Registration> {
        Box::pin(async move {
            // Hashed before the lock, so the check-and-write below is short. The cost of that
            // ordering is a hash computed for an address that turns out to be taken, which is
            // the cheap direction to be wrong in.
            let stored = self.credentials.hash(password).await.map_err(unavailable)?;
            // One critical section, as the port requires: a caller that read, saw nothing and
            // then wrote has a window in which a second registration for the same address
            // lands, and both would believe they own it.
            let mut held = self.held();
            // Against every address the table holds, a federated account's verified one
            // included: an address a provider vouched for is an address somebody owns.
            if held.addresses.contains_key(email) {
                return Ok(Registration::AlreadyExists);
            }
            if held.accounts.contains_key(user) {
                return Err(minted_id_taken(user));
            }
            held.addresses.insert(email.to_owned(), user.clone());
            held.accounts.insert(
                user.clone(),
                Account {
                    email: Some(email.to_owned()),
                    user_id: user.clone(),
                    stored: Some(stored),
                    display_name: None,
                    identity_key: Some(identity_key.to_vec()),
                    created_at: at,
                },
            );
            tracing::info!(%user, "an account was created in the in-memory directory");
            Ok(Registration::Created(user.clone()))
        })
    }

    fn registered_key<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<Vec<u8>>> {
        Box::pin(async move { Ok(self.by_id(user).and_then(|held| held.identity_key)) })
    }
}

/// A freshly minted id that an account already holds.
///
/// Unreachable with ids from `new_user_id` — a UUIDv7 collision — and an error rather than a
/// refusal for the reason the Postgres adapter's primary-key violation is one: it is not a fact
/// about the caller's address, so neither `AlreadyExists` nor `AddressTaken` would be true.
fn minted_id_taken(user: &UserId) -> DirectoryError {
    tracing::error!(%user, "a freshly minted account id is already held");
    DirectoryError::Unavailable {
        detail: "a freshly minted account id is already held".to_owned(),
    }
}

impl RenameAccount for InMemoryAccounts {
    fn rename(&self, from: &UserId, to: &UserId, identity_key: &[u8]) -> AdoptOutcome {
        let mut held = self.held();
        let Some(account) = held.accounts.get(from) else {
            return AdoptOutcome::NoSuchAccount;
        };
        if account
            .identity_key
            .as_deref()
            .is_some_and(|key| key != identity_key)
        {
            return AdoptOutcome::AnotherKey;
        }
        if held.accounts.contains_key(to) {
            return AdoptOutcome::IdUsed;
        }
        let Some(mut account) = held.accounts.remove(from) else {
            return AdoptOutcome::NoSuchAccount;
        };
        account.user_id = to.clone();
        account.identity_key = Some(identity_key.to_vec());
        held.accounts.insert(to.clone(), account);
        let Held {
            addresses, links, ..
        } = &mut *held;
        for user in addresses.values_mut().chain(links.values_mut()) {
            if user == from {
                *user = to.clone();
            }
        }
        AdoptOutcome::Adopted
    }
}

impl FederatedAccounts for InMemoryAccounts {
    fn resolve_or_create<'a>(
        &'a self,
        identity: &'a VerifiedIdentity,
        user: &'a UserId,
        at: Timestamp,
    ) -> DirectoryFuture<'a, FederatedLink> {
        Box::pin(async move {
            // One critical section, as the port requires: the lookup, the address check and the
            // write cannot be separated by a second callback for the same person.
            let mut held = self.held();
            let link = (identity.issuer.clone(), identity.subject.clone());
            if let Some(existing) = held.links.get(&link) {
                tracing::debug!(user = %existing, issuer = %identity.issuer, "a federated identity resolved to its account");
                return Ok(FederatedLink::Linked(existing.clone()));
            }
            // Verified addresses only, both ways: an unverified one neither blocks nor reserves.
            let address = reserved_address(identity).map(str::to_owned);
            if let Some(email) = &address
                && held.addresses.contains_key(email)
            {
                tracing::info!(issuer = %identity.issuer, "a federated sign-in asserted an address another account holds");
                return Ok(FederatedLink::AddressTaken);
            }
            if held.accounts.contains_key(user) {
                return Err(minted_id_taken(user));
            }
            if let Some(email) = &address {
                held.addresses.insert(email.clone(), user.clone());
            }
            held.links.insert(link, user.clone());
            held.accounts.insert(
                user.clone(),
                Account {
                    email: address,
                    user_id: user.clone(),
                    stored: None,
                    display_name: None,
                    identity_key: None,
                    created_at: at,
                },
            );
            tracing::info!(%user, issuer = %identity.issuer, "created an account for a federated identity");
            Ok(FederatedLink::Created(user.clone()))
        })
    }

    fn account_of<'a>(
        &'a self,
        identity: &'a VerifiedIdentity,
    ) -> DirectoryFuture<'a, Option<UserId>> {
        Box::pin(async move {
            let link = (identity.issuer.clone(), identity.subject.clone());
            Ok(self.held().links.get(&link).cloned())
        })
    }
}

impl Held {
    /// The identity that signs in to `user`, if one does.
    fn identity_of(&self, user: &UserId) -> Option<ProviderIdentity> {
        self.links
            .iter()
            .find(|(_, held)| *held == user)
            .map(|((issuer, subject), _)| ProviderIdentity {
                issuer: issuer.clone(),
                subject: subject.clone(),
            })
    }

    /// What moving every link at `from` to `to` would do.
    fn plan_rewrite(&self, from: &str, to: &str) -> IssuerRewrite {
        let mut plan = IssuerRewrite::default();
        for ((issuer, subject), user) in &self.links {
            if issuer != from {
                continue;
            }
            if self
                .links
                .get(&(to.to_owned(), subject.clone()))
                .is_some_and(|holder| holder != user)
            {
                plan.collisions.push(user.clone());
            }
            plan.accounts.push(user.clone());
        }
        plan.accounts.sort();
        plan.collisions.sort();
        plan
    }
}

impl AccountLinks for InMemoryAccounts {
    fn find<'a>(
        &'a self,
        selector: &'a AccountSelector,
    ) -> DirectoryFuture<'a, Option<AccountEntry>> {
        Box::pin(async move {
            let held = self.held();
            let user = match selector {
                AccountSelector::User(user) => held.accounts.contains_key(user).then_some(user),
                AccountSelector::Email(email) => held.addresses.get(email),
            };
            Ok(user.map(|user| AccountEntry {
                user_id: user.clone(),
                identity: held.identity_of(user),
            }))
        })
    }

    fn holder<'a>(&'a self, identity: &'a ProviderIdentity) -> DirectoryFuture<'a, Option<UserId>> {
        Box::pin(async move {
            let key = (identity.issuer.clone(), identity.subject.clone());
            Ok(self.held().links.get(&key).cloned())
        })
    }

    fn link<'a>(
        &'a self,
        user: &'a UserId,
        identity: &'a ProviderIdentity,
        _at: Timestamp,
    ) -> DirectoryFuture<'a, bool> {
        Box::pin(async move {
            let mut held = self.held();
            let key = (identity.issuer.clone(), identity.subject.clone());
            if !held.accounts.contains_key(user)
                || held.links.get(&key).is_some_and(|holder| holder != user)
            {
                return Ok(false);
            }
            held.links.retain(|_, linked| linked != user);
            held.links.insert(key, user.clone());
            Ok(true)
        })
    }

    fn plan_rewrite<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> DirectoryFuture<'a, IssuerRewrite> {
        Box::pin(async move { Ok(self.held().plan_rewrite(from, to)) })
    }

    fn rewrite_issuer<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        _at: Timestamp,
    ) -> DirectoryFuture<'a, IssuerRewrite> {
        Box::pin(async move {
            let mut held = self.held();
            let plan = held.plan_rewrite(from, to);
            if plan.collisions.is_empty() {
                held.links = std::mem::take(&mut held.links)
                    .into_iter()
                    .map(|((issuer, subject), user)| {
                        let issuer = if issuer == from {
                            to.to_owned()
                        } else {
                            issuer
                        };
                        ((issuer, subject), user)
                    })
                    .collect();
            }
            Ok(plan)
        })
    }
}

impl AccountProfiles for InMemoryAccounts {
    fn read<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<ProfileRecord>> {
        Box::pin(async move { Ok(self.by_id(user).as_ref().map(Account::profile)) })
    }

    fn update<'a>(
        &'a self,
        user: &'a UserId,
        update: &'a ProfileUpdate,
    ) -> DirectoryFuture<'a, Option<ProfileRecord>> {
        Box::pin(async move {
            // One critical section, as the port requires: a read-modify-write a caller could
            // interleave is an edit from another device silently clobbered.
            let mut accounts = self.held();
            let Some(held) = accounts.accounts.get_mut(user) else {
                return Ok(None);
            };
            if let Some(display_name) = update.display_name.clone() {
                held.display_name = display_name;
            }
            Ok(Some(held.profile()))
        })
    }
}

impl PasswordChange for InMemoryAccounts {
    fn set_password<'a>(
        &'a self,
        user: &'a UserId,
        password: &'a str,
        _at: Timestamp,
    ) -> DirectoryFuture<'a, PasswordChanged> {
        Box::pin(async move {
            let stored = self.credentials.hash(password).await.map_err(unavailable)?;
            let mut accounts = self.held();
            // A federated account has no password to replace, and gaining one here would be a
            // password nobody chose at the provider — so it is no such account to this port.
            let Some(held) = accounts
                .accounts
                .get_mut(user)
                .filter(|held| held.stored.is_some())
            else {
                return Ok(PasswordChanged::NoSuchAccount);
            };
            held.stored = Some(stored);
            tracing::info!(%user, "an account's password was replaced");
            Ok(PasswordChanged::Yes)
        })
    }
}

#[cfg(test)]
mod tests;
