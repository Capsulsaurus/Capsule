//! What bounds guessing a password, now that no account is ever locked (ADR-0024).
//!
//! | Counter | Bounds | Charged by |
//! | ------- | ------ | ---------- |
//! | [`CounterKey::SignInSource`] | one source address, whatever it guesses at | every route that checks a password |
//! | [`CounterKey::SignInAddress`] | guesses at one address from everywhere, with a growing wait | sign-in without a device token |
//! | [`CounterKey::SignInDevice`] | guesses by one device that has signed in before | sign-in with its token |
//! | [`CounterKey::SessionReauth`] | guesses on one session | re-authentication and password change |
//!
//! Each is charged before the password is checked, and the last three are cleared when it turns
//! out to be right. So a parallel burst cannot pass a limit, and dropping a request is not a free
//! guess.
//!
//! **An outage is not a wrong password.** When the check ends with no decision, because every
//! place to run one is taken or the directory cannot answer, [`undecided`] takes that one charge
//! back from the last three. The caller learned nothing about the password, so nothing was
//! guessed for free, and the failures before it stay. The source keeps its charge, which bounds
//! requests and not guesses.
//!
//! **Nothing here asks whether the address exists.** The run is kept on a keyed hash of what was
//! presented, so an address nobody registered is slowed exactly like one somebody did.

use jiff::Timestamp;

use super::account_key::{AccountKey, AddressHash};
use crate::counter::{Charged, CounterContext, CounterKey, Refusal, budgets};
use crate::store::SessionId;

/// One admitted password check: what it was charged to, and the runs its success ends.
///
/// Settled with [`succeeded`] or [`undecided`], or dropped when the password was wrong, which
/// leaves the charge standing.
#[derive(Debug)]
#[must_use]
pub struct Attempt {
    charged: Charged,
    /// Runs this attempt was not charged to and still ends.
    also_ends: Vec<CounterKey>,
}

impl Attempt {
    fn new(charged: Charged) -> Self {
        Self {
            charged,
            also_ends: Vec::new(),
        }
    }

    /// End the run at `address` too if this attempt succeeds.
    pub fn also_ends(&mut self, address: &AddressHash) {
        self.also_ends
            .push(CounterKey::SignInAddress(address.as_str().to_owned()));
    }
}

/// Charge one presented password to the source address it came from.
///
/// # Errors
///
/// The [`Refusal`] to answer with.
pub async fn charge_source(counters: &CounterContext, source: String) -> Result<(), Refusal> {
    counters
        .admit(&CounterKey::SignInSource(source), budgets::SIGN_IN_SOURCE)
        .await
}

/// Charge one sign-in at `address` to the device presenting `device_token`, or to the address
/// when there is no token this server minted for it.
///
/// A token that does not verify is ignored and not refused: the attempt is then an ordinary one,
/// and saying which it was would tell a caller whether its token is good for an address.
///
/// # Errors
///
/// The [`Refusal`] to answer with.
pub async fn charge_address(
    counters: &CounterContext,
    keys: &AccountKey,
    address: &AddressHash,
    device_token: Option<&str>,
    now: Timestamp,
) -> Result<Attempt, Refusal> {
    let device = device_token.and_then(|token| keys.read_device_token(token, address, now));
    if device.is_none() && device_token.is_some() {
        tracing::debug!("a sign-in device token was ignored: it is not good for this address");
    }
    let Some(device) = device else {
        let run = CounterKey::SignInAddress(address.as_str().to_owned());
        let charged = counters.back_off(run, budgets::SIGN_IN_ADDRESS).await?;
        return Ok(Attempt::new(charged));
    };
    let charged = counters
        .admit_refundable(CounterKey::SignInDevice(device), budgets::SIGN_IN_DEVICE)
        .await?;
    let mut attempt = Attempt::new(charged);
    attempt.also_ends(address);
    Ok(attempt)
}

/// Charge one password presented on `session`, by the session's own holder.
///
/// # Errors
///
/// The [`Refusal`] to answer with.
pub async fn charge_session(
    counters: &CounterContext,
    session: &SessionId,
) -> Result<Attempt, Refusal> {
    let key = CounterKey::SessionReauth(session.as_str().to_owned());
    let charged = counters
        .admit_refundable(key, budgets::SESSION_REAUTH)
        .await?;
    Ok(Attempt::new(charged))
}

/// End the runs of `attempt`: the password was right.
///
/// A run that cannot be cleared is logged and left. The sign-in stands, and the worst it costs is
/// a wait the run would have earned anyway.
pub async fn succeeded(counters: &CounterContext, attempt: Attempt) {
    for key in std::iter::once(&attempt.charged.key).chain(&attempt.also_ends) {
        if let Err(error) = counters.reset(key).await {
            tracing::warn!(%error, counter = key.as_str(), "a run of failures could not be cleared");
        }
    }
}

/// Take back what `attempt` was charged: nobody decided whether the password was right.
///
/// Only for a check that ended in an error, and never once there is a decision, right or wrong.
/// A charge that cannot be taken back is logged and stands.
pub async fn undecided(counters: &CounterContext, attempt: Attempt) {
    let counter = attempt.charged.key.as_str();
    match counters.refund(&attempt.charged).await {
        Ok(refunded) => {
            tracing::info!(
                counter,
                refunded,
                "a password check reached no decision and is not a failure"
            );
        }
        Err(error) => {
            tracing::warn!(%error, counter, "a password check that reached no decision stays charged");
        }
    }
}

#[cfg(test)]
mod tests;
