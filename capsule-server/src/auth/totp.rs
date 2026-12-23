//! The second factor — enrolling a TOTP authenticator, and demanding one at
//! sign-in.
//!
//! # The defect this change fixes, stated plainly
//!
//! The retired Salvo tree had all four TOTP operations and **never asked for a code**. Its login
//! handler called `authenticate_user`, which returns a token pair unconditionally; the
//! `generate_mfa_token` that would have issued a challenge had no caller outside its own tests.
//! So an account could enroll a second factor, see it confirmed, and still be signed into with a
//! password alone — a security control that reported success and did nothing, which is worse
//! than not offering one. design/authentication.md names password + TOTP as a **first-class**
//! local auth path, so the answer is to make the path real rather than to withdraw it.
//!
//! # Where the algorithm lives, and why it is not behind the port
//!
//! [`TotpCodes`] is a concrete type, for exactly the reason
//! [`SessionTokens`](super::SessionTokens) is one: verifying a code is a pure function of a
//! secret and a clock, with no state and nothing to reach. Putting it behind the port would push
//! RFC 6238's parameters — the digit count, the step, the drift window — into whatever adapter
//! happens to be loaded, and the only adapter this crate has is a test double. The algorithm
//! would then live in the suite, which is the one place it must not.
//!
//! What *is* behind [`TotpStore`] is the enrollment record: a secret, whether it has been
//! confirmed, and the last step a code was accepted at.
//!
//! # Replay is a store operation, not a check
//!
//! RFC 6238 §5.2 requires that a code be accepted at most once. A code is valid for a whole step
//! and, with drift, for three — so "somebody shoulder-surfed the six digits and typed them in
//! twelve seconds later" is a real attack that verification alone cannot see. The defence is a
//! **compare-and-set** on the highest step this account has already used, and it is
//! [`TotpStore::consume`] rather than a read followed by a write, because two sign-ins racing on
//! the same code is precisely the case a read-then-write loses.
//!
//! # Disabling needs a code, not just a session
//!
//! [`TotpStore::disable`] is reached only after a live code verifies. A stolen access token
//! would otherwise turn off the control that exists to make a stolen access token insufficient.
//! The retired surface got this right and it is preserved deliberately.
//!
//! # The one adapter that belongs in `src/`
//!
//! [`InMemoryTotp`] is here, and the account ports' "a double in `src/` is a fake credential
//! store shipped inside the server binary" reasoning does not reach it. A TOTP secret is
//! **server-generated**: nothing a caller presents is ever stored, so there is no credential to
//! be permissive about, and the three properties the port promises — the check-and-write in
//! [`TotpStore::begin`], the pending-only [`TotpStore::activate`], and the compare-and-set in
//! [`TotpStore::consume`] — are all expressible over a map without fudging any of them. What it
//! is missing is durability, which is what makes it the development profile
//! ([`Backends::Memory`](crate::config::Backends)) rather than a deployment.
//!
//! The durable adapter is [`postgres::PostgresTotp`], one row per account in which each of the
//! three properties is a single statement; [`conformance`] is the suite both adapters pass.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp};
use subtle::ConstantTimeEq as _;
use totp_rs::{Algorithm, Builder, Secret, Totp};

use super::directory::DirectoryFuture;
use crate::store::UserId;

/// The time step every Capsule TOTP runs on, in seconds.
///
/// Thirty, which is what every authenticator app defaults to and what RFC 6238 recommends. Not
/// configurable: a deployment that chose forty would issue provisioning URIs that a client
/// honouring the default silently mis-generates for, and the failure looks like a broken app.
pub const STEP_SECONDS: u64 = 30;

/// How many digits a code carries.
pub const DIGITS: usize = 6;

/// How many steps either side of the current one a code is still accepted at.
///
/// One, so the accepted window is ninety seconds wide. Zero would refuse a correct code from a
/// phone whose clock is two seconds slow; more than one widens the guessing surface for no
/// usability gain, and every step of drift is a step a replay can hide in.
pub const DRIFT_STEPS: u64 = 1;

/// How long a second-factor challenge is good for.
///
/// Five minutes. Long enough to open an authenticator app and read a code, short enough that a
/// challenge intercepted in transit is worthless by the time it is used. It is deliberately much
/// shorter than an access token's lifetime: this credential proves *one* factor, and a long-lived
/// half-authentication is a password that never expires.
pub const CHALLENGE_TTL: SignedDuration = SignedDuration::from_mins(5);

/// A TOTP shared secret, base32 as the provisioning URI carries it.
///
/// `Debug` is hand-written and prints nothing. This value is a credential in exactly the sense a
/// password is — anyone holding it can mint codes forever — and a derived `Debug` would publish
/// it to any `tracing` field or panic message that formatted the record it sits in.
#[derive(Clone, PartialEq, Eq)]
pub struct TotpSecret(String);

impl TotpSecret {
    /// Wrap a base32 secret.
    pub fn new(base32: impl Into<String>) -> Self {
        Self(base32.into())
    }

    /// The base32 form, for an adapter that has to persist it.
    ///
    /// Named to be conspicuous at a call site: every use of this is a use of a shared secret.
    pub fn expose_base32(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for TotpSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TotpSecret(<redacted>)")
    }
}

/// Whether an enrollment has been confirmed with a live code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentState {
    /// A secret has been issued and no code has confirmed it. Sign-in is **not** gated.
    Pending,
    /// A code confirmed the secret. Sign-in demands one.
    Active,
}

/// One account's second factor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TotpEnrollment {
    /// The account it belongs to.
    pub user_id: UserId,
    /// The shared secret.
    pub secret: TotpSecret,
    /// Whether a code has confirmed it.
    pub state: EnrollmentState,
    /// The highest step a code has already been accepted at, if any.
    ///
    /// The replay defence's whole state. `None` on a fresh enrollment, which is why the first
    /// code ever accepted is the confirming one.
    pub last_step: Option<u64>,
    /// When the secret was issued.
    pub enrolled_at: Timestamp,
    /// When a code first confirmed it.
    pub activated_at: Option<Timestamp>,
}

/// What starting an enrollment did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginOutcome {
    /// A secret was issued and is waiting for a code to confirm it.
    Started,
    /// This account already has a **confirmed** second factor, and nothing was written.
    ///
    /// The one refusal this operation makes, and it exists because the alternative is worse: an
    /// enroll that overwrote an active secret would let a stolen session silently replace the
    /// factor with one the attacker holds, without ever presenting a code.
    AlreadyActive,
}

/// What confirming an enrollment did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivateOutcome {
    /// The enrollment is now active.
    Activated,
    /// There was no pending enrollment to confirm.
    NotPending,
}

/// What a code's step did against the replay ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeOutcome {
    /// The step is new, and is now recorded as used.
    Fresh,
    /// The step is at or below one already used. The code is a replay.
    Replayed,
    /// There is no enrollment to consume against.
    NotEnrolled,
}

/// Where second-factor enrollments live.
pub trait TotpStore: fmt::Debug + Send + Sync {
    /// Record `record` as this account's pending enrollment, unless one is already **active**.
    ///
    /// **The check and the write are one operation**, as
    /// [`AccountRegistry::create`](super::AccountRegistry::create) is: a caller that read, saw
    /// no active enrollment and then wrote has a window in which a confirmation lands, and the
    /// confirmed factor is then silently replaced.
    ///
    /// A *pending* enrollment is replaced without ceremony — somebody who abandoned a QR code
    /// and started again is the ordinary case, and nothing is protecting an unconfirmed secret.
    fn begin(&self, record: TotpEnrollment) -> DirectoryFuture<'_, BeginOutcome>;

    /// This account's enrollment, or `None`.
    fn read<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<TotpEnrollment>>;

    /// Promote a pending enrollment to active, recording `step` as used and `at` as the moment.
    ///
    /// One operation, and it carries the replay ledger's first entry: the code that confirmed an
    /// enrollment must not also be the code that completes a sign-in a moment later.
    fn activate<'a>(
        &'a self,
        user: &'a UserId,
        step: u64,
        at: Timestamp,
    ) -> DirectoryFuture<'a, ActivateOutcome>;

    /// Record `step` as used, if it is higher than every step used before.
    ///
    /// Compare-and-set, not read-then-write; see the module docs.
    fn consume<'a>(&'a self, user: &'a UserId, step: u64) -> DirectoryFuture<'a, ConsumeOutcome>;

    /// Remove this account's enrollment. Reports whether there was one.
    fn disable<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, bool>;
}

/// An account's second factor, as an operator removes it for somebody who lost their
/// authenticator.
///
/// Apart from [`TotpStore`] because the operator's commands hold no key: this reads whether a
/// factor exists and never its secret.
pub trait SecondFactorRemoval: fmt::Debug + Send + Sync {
    /// The state of `user`'s enrolment, or `None`.
    fn state<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<EnrollmentState>>;

    /// Remove it. Reports whether there was one.
    fn remove<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, bool>;
}

impl<T: TotpStore> SecondFactorRemoval for T {
    fn state<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<EnrollmentState>> {
        Box::pin(async move { Ok(self.read(user).await?.map(|held| held.state)) })
    }

    fn remove<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, bool> {
        self.disable(user)
    }
}

/// RFC 6238 codes, over one issuer name.
///
/// A concrete type rather than a port; see the module docs. Holds no secret — every operation
/// takes the one it is working with.
#[derive(Debug, Clone)]
pub struct TotpCodes {
    issuer: String,
}

/// A secret could not be turned into a usable authenticator.
///
/// A server fault rather than a caller's: it means the secret this server generated or stored is
/// not one RFC 6238 admits, which is a corrupted record or a bad generator.
#[derive(Debug, thiserror::Error)]
#[error("the stored second-factor secret is unusable: {detail}")]
pub struct UnusableSecret {
    /// What was wrong with it. Never the secret.
    pub detail: String,
}

impl TotpCodes {
    /// Codes issued under `issuer`, which is the name an authenticator app shows.
    pub fn new(issuer: impl Into<String>) -> Self {
        Self {
            issuer: issuer.into(),
        }
    }

    /// A fresh, RFC-compliant shared secret.
    #[must_use]
    pub fn generate_secret() -> TotpSecret {
        TotpSecret::new(Secret::generate().to_base32())
    }

    /// The step `at` falls in.
    #[must_use]
    pub fn step_at(at: Timestamp) -> u64 {
        // A pre-epoch instant is not a time any TOTP is generated at; treating it as step zero
        // keeps this total rather than introducing a failure mode nothing can act on.
        u64::try_from(at.as_second()).unwrap_or(0) / STEP_SECONDS
    }

    /// The `otpauth://` URI an authenticator app scans.
    ///
    /// # Errors
    ///
    /// Returns [`UnusableSecret`] if the secret is not one RFC 6238 admits.
    pub fn provisioning_uri(
        &self,
        secret: &TotpSecret,
        account: &str,
    ) -> Result<String, UnusableSecret> {
        self.authenticator(secret, account)?
            .to_url()
            .map_err(|error| UnusableSecret {
                detail: error.to_string(),
            })
    }

    /// Check `code` against `secret` at `at`, and report the step it matched.
    ///
    /// The **step** rather than a bool, because the caller has to record it: a code accepted
    /// without its step recorded is a code that can be presented again inside the same window.
    ///
    /// Candidate steps are walked from the newest backwards, so a code that matches two steps —
    /// which a 30-second step and a six-digit code make possible, if unlikely — records the
    /// higher one and closes the wider window.
    ///
    /// # Errors
    ///
    /// Returns [`UnusableSecret`] if the secret is not one RFC 6238 admits.
    pub fn verify(
        &self,
        secret: &TotpSecret,
        code: &str,
        at: Timestamp,
    ) -> Result<Option<u64>, UnusableSecret> {
        // Cheap structural rejection first, so a body of arbitrary length never reaches the HMAC
        // loop. It is not a security property — the comparison below is constant-time — it is a
        // refusal to do work on something that cannot be a code.
        if code.len() != DIGITS || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(None);
        }

        // No account name is needed to *generate*, and passing one here would make the answer
        // depend on a value the caller might get wrong.
        let authenticator = self.authenticator(secret, "")?;
        let current = Self::step_at(at);
        for offset in 0..=(DRIFT_STEPS * 2) {
            // Saturating, because the first `DRIFT_STEPS` of the Unix epoch have no earlier step
            // to look back at. That window is not reachable in production and *is* reachable in
            // a test whose clock starts at zero, which is exactly the kind of arithmetic that
            // panics in the one place nobody exercised.
            let Some(step) = current.saturating_add(DRIFT_STEPS).checked_sub(offset) else {
                continue;
            };
            // `Token` compares in constant time only against another `Token`, and totp-rs keeps
            // parsing one from a string private; its own `check` walks the window oldest-first,
            // which would record the lower of two matching steps. So the digits are compared here.
            let expected = authenticator.generate(step * STEP_SECONDS).to_string();
            // Constant-time. A byte-wise `==` on a code leaks, through timing, how many leading
            // digits were right — which turns one guess against a million into six against ten.
            // `subtle` rather than a hand-rolled fold, because a fold is what the optimizer is
            // free to short-circuit and the resulting code looks correct forever.
            if bool::from(expected.as_bytes().ct_eq(code.as_bytes())) {
                return Ok(Some(step));
            }
        }
        Ok(None)
    }

    /// The `totp-rs` authenticator for one secret.
    fn authenticator(&self, secret: &TotpSecret, account: &str) -> Result<Totp, UnusableSecret> {
        let secret =
            Secret::try_from_base32(secret.expose_base32()).map_err(|error| UnusableSecret {
                detail: error.to_string(),
            })?;
        // Skew is zero here on purpose: the drift window is walked by `verify`, newest step
        // first, so that a code matching two steps records the higher one; `Totp::check` walks
        // its window oldest-first.
        Builder::new()
            .with_algorithm(Algorithm::SHA1)
            .with_digits(DIGITS as u8)
            .with_skew(0)
            .with_step_duration(STEP_SECONDS)
            .with_secret(secret)
            .with_issuer(Some(self.issuer.as_str()))
            .with_account_name(account)
            .build()
            .map_err(|error| UnusableSecret {
                detail: error.to_string(),
            })
    }
}

/// The second factor's collaborators.
#[derive(Debug, Clone)]
pub struct TotpContext {
    enrollments: Arc<dyn TotpStore>,
    codes: Arc<TotpCodes>,
}

impl TotpContext {
    /// Assembles the module.
    pub fn new(enrollments: Arc<dyn TotpStore>, codes: Arc<TotpCodes>) -> Self {
        Self { enrollments, codes }
    }

    /// Where enrollments live.
    pub fn enrollments(&self) -> &dyn TotpStore {
        self.enrollments.as_ref()
    }

    /// The code generator and verifier.
    pub fn codes(&self) -> &TotpCodes {
        self.codes.as_ref()
    }
}

/// The second-factor enrollments this process holds.
///
/// A real implementation of the port's contract rather than a stub; see the module docs for why
/// this one belongs in `src/` when the account ports' adapters do not.
#[derive(Debug, Default)]
pub struct InMemoryTotp {
    held: Mutex<BTreeMap<UserId, TotpEnrollment>>,
}

impl InMemoryTotp {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take the lock, recovering rather than propagating a poisoned one.
    ///
    /// The same choice [`crate::store::memory`] makes: a panic in one request must not turn
    /// every later second-factor check into a second panic.
    fn enrollments(&self) -> MutexGuard<'_, BTreeMap<UserId, TotpEnrollment>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl TotpStore for InMemoryTotp {
    fn begin(&self, record: TotpEnrollment) -> DirectoryFuture<'_, BeginOutcome> {
        Box::pin(async move {
            // One critical section, as the port requires: a caller that read, saw no active
            // enrollment and then wrote has a window in which a confirmation lands, and the
            // confirmed factor is then silently replaced.
            let mut held = self.enrollments();
            if held
                .get(&record.user_id)
                .is_some_and(|existing| existing.state == EnrollmentState::Active)
            {
                return Ok(BeginOutcome::AlreadyActive);
            }
            // A *pending* enrollment is replaced without ceremony: somebody who abandoned a QR
            // code and started again is the ordinary case, and nothing is protecting an
            // unconfirmed secret.
            held.insert(record.user_id.clone(), record);
            Ok(BeginOutcome::Started)
        })
    }

    fn read<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, Option<TotpEnrollment>> {
        Box::pin(async move { Ok(self.enrollments().get(user).cloned()) })
    }

    fn activate<'a>(
        &'a self,
        user: &'a UserId,
        step: u64,
        at: Timestamp,
    ) -> DirectoryFuture<'a, ActivateOutcome> {
        Box::pin(async move {
            let mut held = self.enrollments();
            let Some(record) = held.get_mut(user) else {
                return Ok(ActivateOutcome::NotPending);
            };
            if record.state != EnrollmentState::Pending {
                return Ok(ActivateOutcome::NotPending);
            }
            record.state = EnrollmentState::Active;
            record.activated_at = Some(at);
            // The confirming code is spent, so it cannot also complete a sign-in.
            record.last_step = Some(step);
            Ok(ActivateOutcome::Activated)
        })
    }

    fn consume<'a>(&'a self, user: &'a UserId, step: u64) -> DirectoryFuture<'a, ConsumeOutcome> {
        Box::pin(async move {
            // Compare-and-set inside one critical section, not a read followed by a write: two
            // sign-ins racing on the same six digits is exactly the case a read-then-write
            // loses, and losing it accepts a replay.
            let mut held = self.enrollments();
            let Some(record) = held.get_mut(user) else {
                return Ok(ConsumeOutcome::NotEnrolled);
            };
            if record.last_step.is_some_and(|last| step <= last) {
                return Ok(ConsumeOutcome::Replayed);
            }
            record.last_step = Some(step);
            Ok(ConsumeOutcome::Fresh)
        })
    }

    fn disable<'a>(&'a self, user: &'a UserId) -> DirectoryFuture<'a, bool> {
        Box::pin(async move { Ok(self.enrollments().remove(user).is_some()) })
    }
}

pub mod conformance;
pub mod postgres;

pub use self::postgres::PostgresTotp;

#[cfg(test)]
mod memory_tests;
#[cfg(test)]
mod tests;
