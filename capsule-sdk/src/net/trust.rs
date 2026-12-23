//! Which certificates a server is believed on: the bundled public roots for every server, and a
//! private CA for the one server a user added it for (networking doc, Transport Security).
//!
//! A CA is held under the origin it was added for and joins the roots of that origin's clients
//! alone, over TCP ([`http_client_for`]) and QUIC (`h3::transport`) alike, so it can vouch for
//! no other server. Added anchors are process-wide because the clients are: add them before the
//! first client for that server is built.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;

/// Why a CA file was not added.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TrustError {
    /// The server's address has no origin to trust the CA for.
    #[error("`{0}` is not the address of an https server")]
    NotAServer(String),
    /// The file is not PEM, or holds something no server certificate can chain to.
    #[error("not a PEM certificate bundle: {0}")]
    Malformed(String),
    /// The file holds no certificate.
    #[error("the bundle holds no certificate")]
    Empty,
}

/// One server's extra anchors, and the client built over them.
#[derive(Debug)]
struct Added {
    anchors: Vec<CertificateDer<'static>>,
    /// The shared client of [`shared_client`], built on first use.
    client: OnceLock<reqwest::Client>,
}

/// Every added CA, by the origin it vouches for.
static ADDED: RwLock<BTreeMap<String, Arc<Added>>> = RwLock::new(BTreeMap::new());

/// Trust the certificates in the PEM bundle `pem` for the server at `server_url`, beside the
/// public roots and for no other server. Adding again replaces what was added before. Returns
/// how many certificates the bundle held.
///
/// # Errors
///
/// [`TrustError`] when the address is not an `https` one or the bundle is unusable. Nothing is
/// trusted then.
pub fn trust_ca(server_url: &str, pem: &[u8]) -> Result<usize, TrustError> {
    let origin = reqwest::Url::parse(server_url)
        .ok()
        .filter(|url| url.scheme() == "https")
        .map(|url| url.origin().ascii_serialization())
        .ok_or_else(|| TrustError::NotAServer(server_url.to_owned()))?;
    let anchors = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| TrustError::Malformed(error.to_string()))?;
    if anchors.is_empty() {
        return Err(TrustError::Empty);
    }
    let mut store = rustls::RootCertStore::empty();
    for anchor in &anchors {
        store
            .add(anchor.clone())
            .map_err(|error| TrustError::Malformed(error.to_string()))?;
    }
    let count = anchors.len();
    tracing::info!(%origin, certificates = count, "trusting a private CA for one server");
    ADDED
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            origin,
            Arc::new(Added {
                anchors,
                client: OnceLock::new(),
            }),
        );
    Ok(count)
}

/// What was added for the server at `url`, if anything was.
fn added(url: &str) -> Option<Arc<Added>> {
    let held = ADDED.read().unwrap_or_else(PoisonError::into_inner);
    if held.is_empty() {
        return None;
    }
    let origin = reqwest::Url::parse(url)
        .ok()?
        .origin()
        .ascii_serialization();
    held.get(&origin).cloned()
}

/// The anchors added for the server at `url`: empty for a server believed on the public roots
/// alone.
#[must_use]
pub fn anchors_for(url: &str) -> Vec<CertificateDer<'static>> {
    added(url).map_or_else(Vec::new, |added| added.anchors.clone())
}

/// The SDK client for the server at `server_url`: [`super::http_builder`], built over the
/// public roots and whatever [`trust_ca`] added for that server.
///
/// # Errors
///
/// Whatever `reqwest` refuses to build with.
pub fn http_client_for(server_url: &str) -> reqwest::Result<reqwest::Client> {
    let extra = anchors_for(server_url)
        .iter()
        .map(|der| reqwest::Certificate::from_der(der))
        .collect::<reqwest::Result<Vec<_>>>()?;
    super::http_builder().tls_certs_merge(extra).build()
}

/// The process's one client for the server at `server_url`, and so its one connection pool:
/// every server on the public roots shares a client, and a server with a CA of its own has one
/// of its own.
///
/// # Errors
///
/// Whatever `reqwest` refuses to build with.
pub(crate) fn shared_client(server_url: &str) -> reqwest::Result<reqwest::Client> {
    static PUBLIC: OnceLock<reqwest::Client> = OnceLock::new();
    let added = added(server_url);
    let held = added.as_ref().map_or(&PUBLIC, |added| &added.client);
    if let Some(client) = held.get() {
        return Ok(client.clone());
    }
    let client = http_client_for(server_url)?;
    Ok(held.get_or_init(|| client).clone())
}

/// Whether two addresses name one server: the same scheme, host and port. An address that is not
/// a URL names none.
pub(crate) fn same_origin(one: &str, other: &str) -> bool {
    match (reqwest::Url::parse(one), reqwest::Url::parse(other)) {
        (Ok(one), Ok(other)) => one.origin() == other.origin(),
        _ => false,
    }
}

/// Follow a redirect only within the origin that was asked, at most ten times; hand any other
/// back as the `3xx` it is, which no operation declares, so it is never a success.
///
/// The request carries a credential and the answer's protocol window is latched for the origin
/// that was asked, so an answer from anywhere else is not one the caller can use.
pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let asked = attempt.previous().first().map(reqwest::Url::origin);
        if asked != Some(attempt.url().origin()) {
            tracing::warn!(
                to = %attempt.url().origin().ascii_serialization(),
                "refused a redirect to another origin"
            );
            return attempt.stop();
        }
        if attempt.previous().len() > 10 {
            return attempt.error("too many redirects");
        }
        attempt.follow()
    })
}

#[cfg(test)]
mod tests;
