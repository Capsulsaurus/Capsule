//! `GET /livez` and `GET /readyz` — what an orchestrator asks.
//!
//! Outside `/v1` and outside the protocol gate, so a probe depends on no protocol version. No
//! credential, and no detail in either answer: a stranger learns only whether the server serves.
//! [`crate::health`] bounds what asking can cost.

use capsule_i18n::error_codes;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use crate::health::HealthContext;
use crate::problem::RetryAfterHeader;

/// What a probe reads when the answer is yes.
#[derive(Schema, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HealthResponse {
    /// Always `ok`.
    pub status: String,
}

impl HealthResponse {
    /// The one answer there is.
    fn ok() -> Self {
        Self {
            status: "ok".to_owned(),
        }
    }
}

/// Why this server should not be sent requests.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ReadinessRejection {
    /// Something the server needs to serve is unavailable. The log says what.
    #[error("the server is not ready to serve")]
    #[problem(status = 503, title = "Not ready")]
    NotReady {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Reports that the process is serving, and checks nothing else.
#[kynos::get("/livez")]
pub async fn livez() -> Json<HealthResponse> {
    Json(HealthResponse::ok())
}

/// Reports whether the server can serve: the database answers with a schema this build serves,
/// and the blob root is writable.
#[kynos::get("/readyz")]
pub async fn readyz(
    Inject(health): Inject<HealthContext>,
) -> Result<Json<HealthResponse>, ReadinessRejection> {
    if health.ready().await {
        Ok(Json(HealthResponse::ok()))
    } else {
        Err(ReadinessRejection::NotReady {
            retry: RetryAfterHeader::outage(),
            code: error_codes::STORAGE_UNAVAILABLE.into(),
        })
    }
}
