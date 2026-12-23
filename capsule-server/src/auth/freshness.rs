//! When a session's credential was last proved, and whether that is recent enough.
//!
//! A session token alone must not authorize an operation that would let a thief keep the account
//! or destroy its recovery (design/authorization.md, Freshness-Gated Operations). Such an
//! operation reads [`SessionRecord::authenticated_at`](crate::store::SessionRecord) through
//! [`is_fresh`], and every one of them reads the same window.
//!
//! # What a server can know
//!
//! That the account holder proved a credential, and when. Not that a biometric was presented: that
//! half is the client's, asserted and unverifiable.
//!
//! # A provider's answer proves only what it says
//!
//! A provider that holds a live cookie answers a sign-in without asking the person anything, so
//! the moment the callback arrives is not the moment a credential was presented. The ID token's
//! `auth_time` is, and [`provider_instant`] is the one place it is read: a token without it opens
//! a session whose credential instant is [`NEVER_PROVED`], which no window admits.

use jiff::{SignedDuration, Timestamp};

/// How recently the account holder must have proved a credential for a gated operation.
///
/// Five minutes: long enough that signing in and immediately choosing "add a device" works
/// without a second prompt, short enough that a session left open on an unattended desk is not
/// a standing capability. A window, never a flag a client can set.
pub const FRESH_AUTH_WINDOW: SignedDuration = SignedDuration::from_mins(5);

/// The credential instant of a session nobody is known to have presented a credential for.
///
/// The earliest instant there is: older than every window, so the gate needs no special case for
/// it, and no clock reads it.
pub const NEVER_PROVED: Timestamp = Timestamp::MIN;

/// Whether a credential proved at `authenticated_at` still opens a gated operation at `now`.
///
/// Inclusive at the boundary, and true for an instant in the future: clock skew must not close
/// the window on an honest caller.
#[must_use]
pub fn is_fresh(authenticated_at: Timestamp, now: Timestamp) -> bool {
    now.duration_since(authenticated_at) <= FRESH_AUTH_WINDOW
}

/// The credential instant of a session opened by an identity provider's answer at `now`.
///
/// The token's `auth_time`, never later than `now` (a provider whose clock runs ahead must not
/// lengthen the window), and [`NEVER_PROVED`] when the token carries none.
#[must_use]
pub fn provider_instant(auth_time: Option<Timestamp>, now: Timestamp) -> Timestamp {
    auth_time.map_or(NEVER_PROVED, |proved| proved.min(now))
}

#[cfg(test)]
mod tests;
