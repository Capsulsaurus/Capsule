//! [`AccountDirectory`] — the one question login asks about a person.
//!
//! # Why this is a port and not a function
//!
//! Answering "is this person who they say they are" needs the account row and the stored password
//! hash, both of which live in Postgres. Nothing else in the three
//! ported auth operations touches a database, so this is the whole of the server's dependency
//! on one — and keeping it behind a trait is what lets the surface be tested without a
//! container, exactly as [`AuthStateStore`](crate::store::AuthStateStore) does for session
//! state.
//!
//! # Why the outcome is two values and not a hash
//!
//! The obvious shape returns the stored password hash and verifies above the port. It was
//! rejected: a password hash that crosses this boundary is a secret in a type that does not
//! know it is one, printable by any `Debug`, and it puts the verification algorithm — Argon2id
//! parameters included — in the routing layer, where a second call site can get it subtly
//! wrong. Here the credential never rises above the adapter, and what comes back is the
//! decision:
//!
//! - [`Authentication::Granted`] — the password matched.
//! - [`Authentication::Refused`] — no such account, **or** the wrong password.
//!
//! The last one is deliberately a single variant. The Salvo tree already went to the trouble of
//! verifying a dummy hash for an unknown email so the two paths take the same time; collapsing
//! them into one outcome means the *answer* a caller gives cannot depend on which it was.
//!
//! # The refused account, named for the owner's log only
//!
//! A refusal carries the account it was charged against — `Some` for a wrong password, `None`
//! for an address no credential answers to. It exists for one reader: the account activity log
//! (design/activity-log.md), which records a refused sign-in against the account it was attempted
//! on. It is **not** an input to the response. A route maps `Refused(_)` onto one answer whatever it holds, and records the event
//! off the response path, so neither the body nor the time it takes says whether an address
//! exists. A route that branched its answer on the id would be the enumeration oracle this port
//! was shaped to prevent; the HTTP tests compare a wrong password and an unknown address
//! byte for byte.
//!
//! # What is deliberately absent
//!
//! **No attempt counter.** Nothing here counts, slows or locks: no account is ever locked
//! (ADR-0024). What bounds guessing is charged by the route before it asks, keyed on what was
//! presented and never on whether it exists ([`super::sign_in`]).

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::store::UserId;

/// The future every directory operation returns.
///
/// Spelled out rather than `async fn` in trait position for the same reason the state ports
/// are ([`crate::store`]): it keeps the trait dyn-compatible, so the application context can
/// hold an `Arc<dyn AccountDirectory>` without the whole server becoming generic over it.
pub type DirectoryFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, DirectoryError>> + Send + 'a>>;

/// What the directory decided about a presented credential.
///
/// Not a `Result`: neither is an error. A refused password is a normal answer to a
/// normal question, and modelling it as a failure is what leads to a `?` that turns a
/// credential rejection into a 500.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authentication {
    /// The credential matched this account.
    Granted(UserId),
    /// No such account, or the wrong password. One variant on purpose — see the module docs.
    ///
    /// `Some` names the account whose password was wrong, `None` an address no credential
    /// answers to. For the activity log only: a caller's answer must not depend on which.
    Refused(Option<UserId>),
}

/// What can go wrong reaching the account directory.
///
/// Narrow, and an operator diagnostic rather than a user-facing surface: mapping a failure onto
/// a status and an `error.*` code belongs to the route that could not finish, which knows what
/// the caller was trying to do.
///
/// `#[non_exhaustive]` because the Postgres adapter this change does not write may need a
/// variant, and a route matching on it must keep compiling when one lands.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DirectoryError {
    /// The directory could not be reached, or refused to answer. No decision was reached, which
    /// is the only thing a caller can act on — whether the backend was down or merely angry
    /// changes nothing about the response.
    #[error("the account directory is unavailable: {detail}")]
    Unavailable {
        /// The backend's own description of the failure, for the log line.
        detail: String,
    },
}

/// Who exists, and whether a presented password is theirs.
///
/// One question. A directory that also listed accounts, created them or changed passwords
/// would be the grab-bag state trait rebuilt one method at a time; registration and
/// password change are their own surfaces and will bring their own contracts.
pub trait AccountDirectory: fmt::Debug + Send + Sync {
    /// Decide whether `password` authenticates the account named by `email`.
    ///
    /// The adapter owns credential verification end to end: the lookup, the constant-time
    /// comparison and the timing-equalized miss. `password` is borrowed and must not be
    /// retained, logged, or included in any error this returns.
    ///
    /// The hash must not run on an async worker: [`Credentials`](super::credential::Credentials)
    /// moves it to the blocking pool.
    fn authenticate<'a>(
        &'a self,
        email: &'a str,
        password: &'a str,
    ) -> DirectoryFuture<'a, Authentication>;

    /// The same decision, for an account already identified.
    ///
    /// Re-authentication happens on a session that already names its account, so the account
    /// comes from the credential and never from the request. That distinction is the whole
    /// reason this is a second method rather than the caller passing an email it was handed: an
    /// operation that took one would be usable to test another account's password from inside
    /// any authenticated session.
    ///
    /// Every other obligation of [`Self::authenticate`] applies unchanged — constant-time
    /// comparison, timing-equalized miss — because a caller who can
    /// guess here has exactly what a caller who can guess at sign-in has.
    fn authenticate_user<'a>(
        &'a self,
        user: &'a UserId,
        password: &'a str,
    ) -> DirectoryFuture<'a, Authentication>;

    /// Which account holds the address `email`, if any.
    ///
    /// For the activity log only: a sign-in refused before its password was checked is recorded
    /// against the account it was aimed at. **An answer to a caller must never depend on it**, in
    /// its body or in its time.
    fn account_at<'a>(&'a self, email: &'a str) -> DirectoryFuture<'a, Option<UserId>>;
}
