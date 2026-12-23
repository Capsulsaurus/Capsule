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
//! **Nothing here asks whether the address exists.** The run is kept on a keyed hash of what was
//! presented, so an address nobody registered is slowed exactly like one somebody did.

use jiff::Timestamp;

use super::account_key::{AccountKey, AddressHash};
use crate::counter::{CounterContext, CounterKey, Refusal, budgets};
use crate::store::SessionId;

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
/// Returns what [`succeeded`] clears.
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
) -> Result<Vec<CounterKey>, Refusal> {
    let run = CounterKey::SignInAddress(address.as_str().to_owned());
    let device = device_token.and_then(|token| keys.read_device_token(token, address, now));
    if device.is_none() && device_token.is_some() {
        tracing::debug!("a sign-in device token was ignored: it is not good for this address");
    }
    let Some(device) = device else {
        counters.back_off(&run, budgets::SIGN_IN_ADDRESS).await?;
        return Ok(vec![run]);
    };
    let device = CounterKey::SignInDevice(device);
    counters.admit(&device, budgets::SIGN_IN_DEVICE).await?;
    Ok(vec![device, run])
}

/// Charge one password presented on `session`, by the session's own holder.
///
/// Returns what [`succeeded`] clears.
///
/// # Errors
///
/// The [`Refusal`] to answer with.
pub async fn charge_session(
    counters: &CounterContext,
    session: &SessionId,
) -> Result<Vec<CounterKey>, Refusal> {
    let key = CounterKey::SessionReauth(session.as_str().to_owned());
    counters.admit(&key, budgets::SESSION_REAUTH).await?;
    Ok(vec![key])
}

/// End the runs in `charged`: the password was right.
///
/// A run that cannot be cleared is logged and left. The sign-in stands, and the worst it costs is
/// a wait the run would have earned anyway.
pub async fn succeeded(counters: &CounterContext, charged: &[CounterKey]) {
    for key in charged {
        if let Err(error) = counters.reset(key).await {
            tracing::warn!(%error, counter = key.as_str(), "a run of failures could not be cleared");
        }
    }
}

#[cfg(test)]
mod tests;
