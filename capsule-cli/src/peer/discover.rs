//! Finding a peer and being found (design/peering § Discovery).
//!
//! `capsule peer discover` lists who advertises. It dials nobody: a hello names this device to
//! whoever answers, so which address to dial is the user's to say. A listening command advertises
//! while it listens.

use std::net::SocketAddr;
use std::time::Duration;

use capsule_sdk::peering::{
    DiscoveredPeer, Discovery, MdnsDiscovery, SERVICE_TYPE, keep_advertised, new_boot_id,
};
use serde::Serialize;

use super::PeerError;

/// How long `capsule peer discover` looks unless told otherwise, in seconds.
pub const DEFAULT_WINDOW_SECS: u64 = 3;

/// The longest it can be told to look, in seconds.
pub const MAX_WINDOW_SECS: u64 = 60;

/// A listening peer, as the report lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    /// Its name, which says nothing about whose it is and changes each day.
    pub name: String,
    /// What `--peer` takes.
    pub address: SocketAddr,
}

/// The document `capsule peer discover --json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoverReport {
    /// The DNS-SD service type looked for.
    pub service_type: &'static str,
    /// How long it looked, in seconds.
    pub window_seconds: u64,
    /// Every peer that answered, by name.
    pub peers: Vec<Found>,
}

impl DiscoverReport {
    fn new(window: Duration, peers: Vec<DiscoveredPeer>) -> Self {
        let mut peers: Vec<Found> = peers
            .into_iter()
            .map(|peer| Found {
                name: peer.instance_name,
                address: peer.addr,
            })
            .collect();
        peers.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            service_type: SERVICE_TYPE,
            window_seconds: window.as_secs(),
            peers,
        }
    }

    /// The same as lines.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        if self.peers.is_empty() {
            return vec![format!(
                "No device answered within {} s. Is 'capsule peer accept --listen' or 'capsule \
                 peer pull --listen' running on the other one?",
                self.window_seconds
            )];
        }
        let found = self
            .peers
            .iter()
            .map(|peer| format!("  {}  {}", peer.address, peer.name));
        let note = "Any device on this network can answer. Pass the address the other device \
                    printed to --peer; the channel then verifies that it is yours.";
        std::iter::once(format!("{} device(s) answered:", self.peers.len()))
            .chain(found)
            .chain([note.to_owned()])
            .collect()
    }
}

/// Look for `window`. It blocks.
///
/// # Errors
///
/// The network cannot be browsed.
pub fn discover(window: Duration) -> Result<DiscoverReport, PeerError> {
    let peers = MdnsDiscovery::start(window)?.browse()?;
    tracing::info!(peers = peers.len(), "peer discovery: window closed");
    Ok(DiscoverReport::new(window, peers))
}

/// An advertisement that lasts until this is dropped.
#[derive(Debug)]
pub(super) struct Advertising(tokio::task::JoinHandle<()>);

impl Advertising {
    /// Advertise the listener at `addr`. The secret and the boot number are drawn for this one run
    /// and never kept, so two runs cannot be linked. A failure is said and changes nothing else.
    pub(super) fn start(addr: SocketAddr) -> Self {
        Self(tokio::spawn(async move {
            let error = match MdnsDiscovery::start(Duration::ZERO) {
                Ok(discovery) => {
                    let seed = capsule_core::crypto::rng::random_array::<32>();
                    let now = || jiff::Timestamp::now().as_second();
                    keep_advertised(&discovery, &seed, new_boot_id(), addr, now).await
                }
                Err(error) => error,
            };
            tracing::warn!(%error, "peer discovery: not advertised");
            eprintln!("This device cannot be found on the network, only dialed: {error}");
        }))
    }
}

impl Drop for Advertising {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests;
