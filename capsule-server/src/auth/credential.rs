//! [`Credentials`] — the one place this server hashes and checks a password.
//!
//! # Why a helper and not a method on each adapter
//!
//! Three ports oblige their adapter to own credential verification end to end:
//! [`AccountDirectory`](super::AccountDirectory) verifies,
//! [`AccountRegistry`](super::AccountRegistry) hashes, and
//! [`PasswordChange`](super::PasswordChange) re-hashes. Their docs say why — a password hash
//! that crossed the port boundary would be a secret in a type that does not know it is one, and
//! it would put Argon2id's parameters in the routing layer, where a second call site can get
//! them subtly wrong.
//!
//! What that leaves is an obligation each *adapter* has to discharge identically. The in-memory
//! adapter beside this file discharges it, and the Postgres adapter (#402) discharges the same
//! one; written twice they would be two answers to a question with one right answer, and the
//! first divergence would be a parameter set — the thing that is invisible until somebody's
//! password is cheap to crack. So the algorithm is here, once, and an adapter owns *where the
//! hash is kept* rather than *what a hash is*.
//!
//! # Argon2id, at the crate's own defaults
//!
//! `Argon2::default()` is Argon2id, version 0x13, m=19456 KiB, t=2, p=1 — the parameter set the
//! RustCrypto crate publishes as its recommendation. Not the tiered parameters
//! [`capsule_core::crypto::pwkdf`] uses: those describe a *key derivation* that has to run on
//! the weakest device that will ever unwrap the blob, and this is a server-side verification
//! whose cost is paid on the server. The two are deliberately unrelated numbers, and the
//! parameters ride inside every PHC string this writes, so raising them is not a flag day.
//!
//! # The timing-equalized miss
//!
//! [`AccountDirectory`](super::AccountDirectory)'s contract is that no caller can tell an
//! unknown account from a wrong password. Returning early for an unknown address would leak
//! that difference in the response *time* whatever the body said, so an adapter must still do
//! the work — [`Credentials::absorb_miss`] is that work, verifying against a decoy hash
//! computed once at construction and discarding the answer.
//!
//! # Off the async runtime
//!
//! Every Argon2id computation a request pays for runs on Tokio's blocking pool
//! (`spawn_blocking`), never on an async worker (#510). A hash costs tens of milliseconds of pure
//! CPU, and a worker spent on one is a worker every other request on it waits behind — a handful
//! of concurrent sign-ins would stall the whole server, health checks included. So the three
//! request-path operations ([`Credentials::hash`], [`Credentials::verify`],
//! [`Credentials::absorb_miss`]) are `async` and the synchronous primitives under them are
//! private: there is no way left to call Argon2id inline from a handler by accident.
//!
//! # A bounded number at once
//!
//! Each computation takes 19 MiB and tens of milliseconds of one core, and an unknown address pays
//! it like a known one, so a sign-in flood could take the server's memory and every blocking
//! thread the file store needs. [`CONCURRENT_HASHES`] run at once and [`WAITING_HASHES`] more may
//! wait for one of them. The next is refused at once with [`CredentialError::Busy`], which a route
//! answers as `503` with `Retry-After`. The place is held by the computation and not by the
//! request, so disconnecting frees nothing early. The refusal is the same for a known and an
//! unknown address, because both ask for a place.
//!
//! [`Credentials::new`] is the one exception, deliberately: it runs once at startup, before the
//! server accepts anything, and a composition root that cannot hash should fail there.

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use argon2::{Argon2, PasswordHash, PasswordHasher as _, PasswordVerifier as _};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How many Argon2id computations run at once: 76 MiB and four cores at the default parameters.
pub const CONCURRENT_HASHES: usize = 4;

/// How many more may wait for a place. At tens of milliseconds each the last one waits a fraction
/// of a second, so a household signing in together is never refused.
pub const WAITING_HASHES: usize = 16;

/// How many bytes of salt every hash carries.
///
/// Sixteen, which is what the PHC specification recommends and what `Argon2::default()` would
/// have generated. Longer buys nothing: the salt is a uniqueness device, not a secret.
const SALT_LEN: usize = 16;

/// The password the decoy hash is built over.
///
/// A constant, and it does not matter what it is: [`Credentials::absorb_miss`] never compares
/// against it successfully, and the only property required of the decoy is that verifying
/// against it costs what verifying against a real hash costs.
const DECOY_PASSWORD: &[u8] = b"capsule/decoy/there-is-no-such-account";

/// Something went wrong hashing or reading a credential.
///
/// Never carries the password, the hash, or any part of either: this error is logged, and a
/// library that put a PHC string in a log line would put every account's salt there with it.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// The hash could not be computed or read.
    #[error("a stored credential could not be processed: {detail}")]
    Unprocessable {
        /// The algorithm's own description of the failure.
        detail: String,
    },

    /// Every place to compute one is taken, and so is every place to wait. Nothing was computed.
    #[error("too many password checks are running")]
    Busy,
}

impl CredentialError {
    fn unprocessable(detail: impl Into<String>) -> Self {
        Self::Unprocessable {
            detail: detail.into(),
        }
    }
}

/// The places Argon2id computations take; see the module docs.
#[derive(Debug)]
struct HashPool {
    /// One permit per computation running or waiting.
    admitted: Arc<Semaphore>,
    /// One permit per computation running.
    running: Arc<Semaphore>,
}

impl Default for HashPool {
    fn default() -> Self {
        Self {
            admitted: Arc::new(Semaphore::new(CONCURRENT_HASHES + WAITING_HASHES)),
            running: Arc::new(Semaphore::new(CONCURRENT_HASHES)),
        }
    }
}

impl HashPool {
    /// Wait for a place, or refuse at once when nobody else may wait.
    async fn enter(
        &self,
        operation: &'static str,
    ) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), CredentialError> {
        let Ok(admitted) = Arc::clone(&self.admitted).try_acquire_owned() else {
            tracing::warn!(
                operation,
                running = CONCURRENT_HASHES,
                waiting = WAITING_HASHES,
                "a password check was refused: every place to run or wait is taken"
            );
            return Err(CredentialError::Busy);
        };
        let running = Arc::clone(&self.running)
            .acquire_owned()
            .await
            .map_err(|error| CredentialError::unprocessable(error.to_string()))?;
        Ok((admitted, running))
    }
}

/// Hashing and checking passwords, at one parameter set.
///
/// `Debug` is hand-written and names the algorithm rather than the state, because the state
/// includes a hash.
#[derive(Clone)]
pub struct Credentials {
    argon: Argon2<'static>,
    /// A real Argon2id hash of a password nobody has, so a lookup that found nothing can cost
    /// what a lookup that found something costs.
    decoy: String,
    /// The places every clone shares.
    pool: Arc<HashPool>,
    /// What [`Credentials::hold_verification`] holds closed. Shared by every clone, so a test
    /// holding the verifier it handed an adapter holds the adapter's verifications too.
    #[cfg(test)]
    gate: std::sync::Arc<tokio::sync::RwLock<()>>,
}

/// While alive, every [`Credentials::verify`] on the verifier it came from (and its clones)
/// waits before it starts, so its future stays pending until this is dropped.
///
/// Built only by `Credentials::hold_verification`, which exists only in test builds. It is a
/// test's way to keep an attempt *verifying* for as long as it likes: the reduced-cost hash
/// finishes in microseconds on the blocking pool, so a test that only hopes the verification is
/// still running when it looks can lose that race on a busy host (#1322). Outside a test build
/// it is uninhabited: the type exists only so [`crate::auth::conformance::Harness`], which a
/// production build compiles, can name it.
#[derive(Debug)]
pub struct VerificationHold {
    #[cfg(test)]
    _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
    #[cfg(not(test))]
    _unconstructible: std::convert::Infallible,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("algorithm", &"argon2id")
            .finish_non_exhaustive()
    }
}

impl Credentials {
    /// A verifier at the crate's default Argon2id parameters.
    ///
    /// Pays for one hash — the decoy — so that no request ever has to.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] if the platform cannot produce a hash at all, which is a
    /// startup failure rather than a request failure: a server that cannot hash a password
    /// cannot authenticate anybody and must refuse to start.
    pub fn new() -> Result<Self, CredentialError> {
        let argon = Argon2::default();
        let decoy = hash_with(&argon, DECOY_PASSWORD)?;
        Ok(Self {
            argon,
            decoy,
            pool: Arc::default(),
            #[cfg(test)]
            gate: std::sync::Arc::default(),
        })
    }

    /// A verifier at the smallest Argon2id cost the crate accepts (8 KiB, one pass), for tests.
    ///
    /// `#[cfg(test)]`, so it does not exist in a production build and [`crate::boot`] cannot
    /// reach it: the one constructor a running server uses is [`Credentials::new`]. The suites
    /// that exercise an account store hash hundreds of passwords, and at production cost that is
    /// minutes of CPU that proves nothing about the store.
    #[cfg(test)]
    pub(crate) fn with_reduced_cost() -> Result<Self, CredentialError> {
        use argon2::{Algorithm, Params, Version};

        let params = Params::new(8, 1, 1, None)
            .map_err(|error| CredentialError::unprocessable(error.to_string()))?;
        let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        let decoy = hash_with(&argon, DECOY_PASSWORD)?;
        Ok(Self {
            argon,
            decoy,
            pool: Arc::default(),
            gate: std::sync::Arc::default(),
        })
    }

    /// Hold every verification on this verifier and its clones until the hold is dropped.
    ///
    /// Test-only, like the gate it closes. A verification that starts while the hold is alive
    /// waits before it reaches the blocking pool, so the attempt that called it is pending —
    /// charged and verifying, from the adapter's side — for exactly as long as the test keeps
    /// the hold. Hashing and the timing-equalized miss are not held.
    ///
    /// # Panics
    ///
    /// If a hold on this verifier is already alive: two holds at once would be a test that does
    /// not know which one releases its attempt.
    #[cfg(test)]
    pub(crate) fn hold_verification(&self) -> VerificationHold {
        VerificationHold {
            _guard: std::sync::Arc::clone(&self.gate)
                .try_write_owned()
                .expect("one verification hold at a time"),
        }
    }

    /// The PHC string to store for `password`.
    ///
    /// A fresh random salt every time, so two accounts with the same password have different
    /// stored hashes and a stolen table cannot be attacked once for both.
    ///
    /// Runs on the blocking pool; see the module docs.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] if the hash cannot be computed.
    pub async fn hash(&self, password: &str) -> Result<String, CredentialError> {
        let argon = self.argon.clone();
        let password = password.to_owned();
        self.off_runtime("hash", move || hash_with(&argon, password.as_bytes()))
            .await
    }

    /// Whether `password` is the one `stored` was made from.
    ///
    /// A wrong password is `Ok(false)`, not an error: a refused credential is a normal answer to
    /// a normal question, and modelling it as a failure is what leads to a `?` that turns a
    /// sign-in rejection into a 500. Runs on the blocking pool; see the module docs.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError`] only when `stored` is not a PHC string this server can read —
    /// a corrupted row, not a wrong password — or when the blocking task could not finish.
    pub async fn verify(&self, password: &str, stored: &str) -> Result<bool, CredentialError> {
        // A test's [`Self::hold_verification`] keeps this pending here; released at once, so
        // a hold taken after this point does not reach a verification already under way.
        #[cfg(test)]
        drop(self.gate.read().await);
        let this = self.clone();
        let password = password.to_owned();
        let stored = stored.to_owned();
        self.off_runtime("verify", move || this.verify_now(&password, &stored))
            .await
    }

    /// Spend what a verification costs, having found no account to verify against.
    ///
    /// The timing-equalized miss; see the module docs. The result is deliberately discarded —
    /// there is nothing to learn from it, and a caller that branched on it would be branching
    /// on whether a decoy password happens to be somebody's. Runs on the blocking pool, like the
    /// verification it stands in for, so the two cost the same *where* they are paid as well.
    ///
    /// # Errors
    ///
    /// [`CredentialError::Busy`] exactly when [`Self::verify`] would have answered it. A caller
    /// must pass it on: a miss that answered while a known address was refused would say which
    /// was which.
    pub async fn absorb_miss(&self, password: &str) -> Result<(), CredentialError> {
        let this = self.clone();
        let password = password.to_owned();
        match self
            .off_runtime("absorb_miss", move || {
                this.verify_now(&password, &this.decoy)
            })
            .await
        {
            Err(CredentialError::Busy) => Err(CredentialError::Busy),
            Ok(_) | Err(CredentialError::Unprocessable { .. }) => Ok(()),
        }
    }

    /// [`Self::verify`], on the calling thread.
    fn verify_now(&self, password: &str, stored: &str) -> Result<bool, CredentialError> {
        let parsed = PasswordHash::new(stored).map_err(|error| {
            CredentialError::unprocessable(format!(
                "the stored hash is not a readable PHC string ({error})"
            ))
        })?;
        match self.argon.verify_password(password.as_bytes(), &parsed) {
            Ok(()) => Ok(true),
            Err(argon2::password_hash::Error::PasswordInvalid) => Ok(false),
            Err(error) => Err(CredentialError::unprocessable(error.to_string())),
        }
    }

    /// Run one Argon2id computation on Tokio's blocking pool, in a place of its own, and wait for
    /// it.
    ///
    /// `operation` names it in the trace line, which carries the time it took — the number an
    /// operator reads when sign-in latency moves. A task that panicked or was cancelled is a
    /// [`CredentialError`], so a caller reaches no decision rather than a wrong one.
    async fn off_runtime<T, F>(
        &self,
        operation: &'static str,
        work: F,
    ) -> Result<T, CredentialError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, CredentialError> + Send + 'static,
    {
        let place = self.pool.enter(operation).await?;
        let started = Instant::now();
        let outcome = tokio::task::spawn_blocking(move || {
            // The computation holds its place until it ends, whether or not anybody still waits.
            let _place = place;
            work()
        })
        .await
        .map_err(|error| {
            CredentialError::unprocessable(format!("the credential task did not finish ({error})"))
        })?;
        tracing::trace!(
            operation,
            elapsed_ms = started.elapsed().as_millis(),
            ok = outcome.is_ok(),
            "an Argon2id computation finished on the blocking pool"
        );
        outcome
    }

    /// Take every place, so the next computation is refused until the hold is dropped.
    #[cfg(test)]
    pub(crate) fn fill_pool(&self) -> OwnedSemaphorePermit {
        let all = u32::try_from(CONCURRENT_HASHES + WAITING_HASHES).expect("it is small");
        Arc::clone(&self.pool.admitted)
            .try_acquire_many_owned(all)
            .expect("nothing is running")
    }
}

/// Hash `password` under `argon` with a fresh salt.
fn hash_with(argon: &Argon2<'static>, password: &[u8]) -> Result<String, CredentialError> {
    let mut bytes = [0u8; SALT_LEN];
    // `ring`'s CSPRNG rather than `password_hash`'s optional `rand` feature: it is already this
    // crate's source of randomness and its key generator, so one binary has one CSPRNG.
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).map_err(
        |error| {
            CredentialError::unprocessable(format!(
                "the platform could not produce a salt ({error})"
            ))
        },
    )?;
    // The PHC string carries the salt B64-encoded, so raw bytes in give the same stored form the
    // `SaltString` path produced before password-hash 0.6.
    Ok(argon
        .hash_password_with_salt(password, &bytes)
        .map_err(|error| CredentialError::unprocessable(error.to_string()))?
        .to_string())
}

#[cfg(test)]
mod tests;
