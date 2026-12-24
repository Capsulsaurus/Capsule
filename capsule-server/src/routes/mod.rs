//! The server's operations, one module per surface.

/// Renders a limiter's [`Refusal`](crate::counter::Refusal) as an account-surface rejection.
///
/// The rejection declares `RateLimited { code, retry_after }` (`429`) and `Unavailable { code }`
/// (`503`), and every limited account route answers the three refusals alike.
macro_rules! limited_on_accounts {
    ($rejection:ty) => {
        $crate::routes::limited_on_accounts!($rejection, AUTH_RATE_LIMITED, AUTH_AT_CAPACITY);
    };
    // The same table under another surface's two codes.
    ($rejection:ty, $limited:ident, $capacity:ident) => {
        impl From<crate::counter::Refusal> for $rejection {
            fn from(refusal: crate::counter::Refusal) -> Self {
                use capsule_i18n::error_codes;

                use crate::counter::Refusal;
                use crate::problem::RetryAfterHeader;
                match refusal {
                    Refusal::Limited { retry_after, now } => Self::RateLimited {
                        code: error_codes::$limited.into(),
                        retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
                        retry: RetryAfterHeader::until(retry_after, now),
                    },
                    Refusal::AtCapacity { retry_after, now } => Self::RateLimited {
                        code: error_codes::$capacity.into(),
                        retry_after: RetryAfterHeader::until(retry_after, now).retry_after,
                        retry: RetryAfterHeader::until(retry_after, now),
                    },
                    Refusal::Unreachable => Self::Unavailable {
                        retry: RetryAfterHeader::outage(),
                        code: error_codes::AUTH_UNAVAILABLE.into(),
                    },
                }
            }
        }
    };
}
pub(crate) use limited_on_accounts;

pub mod account_id;
pub mod activity;
pub mod albums;
pub mod assets;
pub mod auth;
pub mod blob;
pub mod devices;
pub mod directory;
pub mod drop;
pub mod enroll;
pub mod escrow;
pub mod federation;
pub mod hand_off;
pub mod health;
pub mod hints;
pub mod moderation;
pub mod oidc;
pub mod ops;
pub mod profile;
pub mod quota;
pub mod reannounce;
pub mod receipts;
pub mod roster;
pub mod sessions;
pub mod share;
pub mod storage;
pub mod subscriptions;
pub mod sync;
pub mod totp;
pub mod upgrade;
pub mod upload;
pub mod version;
pub mod well_known;
