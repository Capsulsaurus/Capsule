//! The server's operations, one module per surface.

/// Renders a limiter's [`Refusal`](crate::counter::Refusal) as an account-surface rejection.
///
/// The rejection declares `RateLimited { code, retry_after }` (`429`) and `Unavailable { code }`
/// (`503`), and every limited account route answers the three refusals alike.
macro_rules! limited_on_accounts {
    ($rejection:ty) => {
        impl From<crate::counter::Refusal> for $rejection {
            fn from(refusal: crate::counter::Refusal) -> Self {
                use capsule_i18n::error_codes;

                use crate::counter::{Refusal, unix_seconds};
                match refusal {
                    Refusal::Limited { retry_after } => Self::RateLimited {
                        code: error_codes::AUTH_RATE_LIMITED.into(),
                        retry_after: unix_seconds(retry_after),
                    },
                    Refusal::AtCapacity { retry_after } => Self::RateLimited {
                        code: error_codes::AUTH_AT_CAPACITY.into(),
                        retry_after: unix_seconds(retry_after),
                    },
                    Refusal::Unreachable => Self::Unavailable {
                        code: error_codes::AUTH_UNAVAILABLE.into(),
                    },
                }
            }
        }
    };
}
pub(crate) use limited_on_accounts;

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
