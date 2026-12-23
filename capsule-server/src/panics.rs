//! [`CatchPanics`] — a panic beneath the router's own interceptors is answered `500`.
//!
//! Without it a panicking handler unwinds through the connection's task: the client sees the
//! connection die, not an answer, and every other request on that connection dies with it.
//!
//! # What the answer says
//!
//! Nothing about the panic. The body is a bare RFC 9457 problem that [`crate::problem`] codes
//! `error.request.failed` and [`crate::request_span`] stamps with the request id; the payload,
//! which can name internals, goes to the log line the same id finds.
//!
//! # Why it is not Kynos's own recovery
//!
//! `Router::catch_panics` recovers **outside** the interceptor chain, so its `500` would leave
//! without the code, the request id and the protocol window every other answer carries. It also
//! writes a `500` onto every operation in the contract. A panic is a defect in this server, not
//! an answer a client is asked to handle, so it is deliberately not declared; a client treats an
//! undeclared `500` as the unexpected failure it is.
//!
//! # State
//!
//! The request's future is dropped as an aborted connection drops it, so whatever that drop
//! does not put right is put right by what already covers a client that hangs up: a session's
//! chunk lease lapses, a claimed finalization runs in its own task, and an unfinished one is
//! recovered at boot.

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::task::Poll;

use kynos::http::{Request, Response, StatusCode};
use kynos::middleware::{Continued, Interceptor, Next};
use kynos::prelude::*;
use kynos::response::{IntoResponse, Responses, ShortCircuit};
use kynos::schema::registry::Registry;

/// Answers a panic in anything below it with a `500` problem. See the module docs.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatchPanics;

impl CatchPanics {
    /// The interceptor.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// The answer to a request whose handler panicked.
#[derive(Debug, Clone, Copy)]
pub struct Panicked;

impl IntoResponse for Panicked {
    fn into_response(self) -> Response {
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR).into_response()
    }
}

/// Declares nothing: a panic is not part of the contract (module docs).
impl Responses for Panicked {
    fn responses(_registry: &mut Registry) -> kynos::openapi::Responses {
        kynos::openapi::Responses::new()
    }
}

impl ShortCircuit for Panicked {
    const STATUSES: &'static [u16] = &[];
}

impl<C: Sync + 'static> Interceptor<C> for CatchPanics {
    type Reads = ();
    type Adds = ();
    type Short = Panicked;

    async fn intercept(
        &self,
        request: Request,
        (): (),
        _context: &C,
        next: Next<'_, C>,
    ) -> Result<Continued<()>, Panicked> {
        let method = request.method().clone();
        // Run inside the guarded future, so a panic before the chain's first poll is caught too.
        // Unwind-safe by assertion: the future is dropped after it unwinds and never polled
        // again, and what it shares with other requests are the stores, which already have to
        // survive a request dropped at any await point.
        let mut guarded = Box::pin(async move { next.run(request).await });
        let outcome = std::future::poll_fn(|cx| {
            match std::panic::catch_unwind(AssertUnwindSafe(|| guarded.as_mut().poll(cx))) {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(continued)) => Poll::Ready(Ok(continued)),
                Err(payload) => Poll::Ready(Err(payload)),
            }
        })
        .await;
        outcome.map_err(|payload| {
            tracing::error!(
                %method,
                panic = message(payload.as_ref()),
                "a request handler panicked; answered 500"
            );
            Panicked
        })
    }
}

/// What a panic's payload says, where it says anything.
fn message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a panic with no message")
}

#[cfg(test)]
mod tests;
