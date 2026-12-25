//! The live [`Discovery`]: a DNS-SD responder and browser over `mdns-sd`.
//!
//! What an advertisement says is the opaque instance name, a host of the same opaque name, the
//! port and the addresses this device has on that link. The machine's own name is never said, and
//! there is no TXT record.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mdns_sd::{
    IfKind, IfPredicate, RecvTimeoutError, ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent,
    ServiceInfo,
};

use super::{DiscoveredPeer, Discovery, OPAQUE_BYTES, OpaqueAdvertisement, SERVICE_TYPE};
use crate::peering::{PeeringError, is_lan};

/// The most peers one browse returns: anyone on the link can advertise any number.
const MOST_PEERS: usize = 64;

/// How long a withdrawal may take before the responder is stopped regardless.
const GOODBYE: Duration = Duration::from_millis(500);

/// The live responder and browser. What it advertises is withdrawn when it is dropped.
pub struct MdnsDiscovery {
    daemon: ServiceDaemon,
    window: Duration,
    /// The full name now advertised.
    advertised: Mutex<Option<String>>,
}

impl std::fmt::Debug for MdnsDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdnsDiscovery")
            .field("window", &self.window)
            .finish_non_exhaustive()
    }
}

fn failed(error: impl std::fmt::Display) -> PeeringError {
    PeeringError::Discovery(error.to_string())
}

impl MdnsDiscovery {
    /// Start the responder. A [browse](Discovery::browse) takes `window`.
    ///
    /// # Errors
    ///
    /// [`PeeringError::Discovery`] when the multicast sockets cannot be opened.
    pub fn start(window: Duration) -> Result<Self, PeeringError> {
        ServiceDaemon::new()
            .map(|daemon| Self::over(daemon, window))
            .map_err(failed)
    }

    fn over(daemon: ServiceDaemon, window: Duration) -> Self {
        Self {
            daemon,
            window,
            advertised: Mutex::new(None),
        }
    }

    /// Say goodbye for `fullname`, so that browsers forget it now and not when it expires.
    fn withdraw(&self, fullname: &str) {
        let done = self.daemon.unregister(fullname);
        if let Err(error) = done.map(|answer| answer.recv_timeout(GOODBYE)) {
            tracing::debug!(%error, "peer discovery: withdrawing an advertisement failed");
        }
    }
}

/// What is said about `advert`, for a listener bound to `addr`.
fn record(advert: &OpaqueAdvertisement, addr: SocketAddr) -> Result<ServiceInfo, PeeringError> {
    let name = advert.advertised_name();
    let host = format!("{name}.local.");
    let port = advert.port();
    let on_lan = IfKind::Predicate(IfPredicate::new(|interface| is_lan(interface.ip())));
    let ip = addr.ip();
    let mut info = if ip.is_unspecified() {
        ServiceInfo::new(SERVICE_TYPE, name, &host, "", port, None)
            .map_err(failed)?
            .enable_addr_auto()
    } else {
        ServiceInfo::new(SERVICE_TYPE, name, &host, ip, port, None).map_err(failed)?
    };
    info.set_interfaces(vec![on_lan]);
    Ok(info)
}

/// The peer an answer describes, if it can be one: a name of the shape Capsule makes, which is all
/// that is ever shown of it, and an address peering dials.
fn peer(
    fullname: &str,
    port: u16,
    addresses: impl Iterator<Item = IpAddr>,
) -> Option<DiscoveredPeer> {
    let name = fullname.strip_suffix(SERVICE_TYPE)?.strip_suffix('.')?;
    let opaque = name.len() == 2 * OPAQUE_BYTES
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    // A link-local IPv6 address names no interface without its scope, which an address and a port
    // do not carry.
    let dialable =
        |ip: &IpAddr| is_lan(*ip) && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local());
    let ip = addresses.filter(dialable).min()?;
    (opaque && port != 0).then(|| DiscoveredPeer {
        instance_name: name.to_owned(),
        addr: SocketAddr::new(ip, port),
    })
}

fn resolved(service: &ResolvedService) -> Option<DiscoveredPeer> {
    let addresses = service.addresses.iter().map(ScopedIp::to_ip_addr);
    peer(&service.fullname, service.port, addresses)
}

impl Discovery for MdnsDiscovery {
    fn advertise(
        &self,
        advert: &OpaqueAdvertisement,
        addr: SocketAddr,
    ) -> Result<(), PeeringError> {
        let info = record(advert, addr)?;
        let fullname = info.get_fullname().to_owned();
        let mut advertised = self.advertised.lock().map_err(failed)?;
        if advertised.as_ref() == Some(&fullname) {
            return Ok(());
        }
        if let Some(old) = advertised.take() {
            self.withdraw(&old);
        }
        self.daemon.register(info).map_err(failed)?;
        tracing::info!(
            name = advert.advertised_name(),
            port = advert.port(),
            "peer discovery: advertising"
        );
        *advertised = Some(fullname);
        Ok(())
    }

    fn browse(&self) -> Result<Vec<DiscoveredPeer>, PeeringError> {
        let own = self.advertised.lock().map_err(failed)?.clone();
        let events = self.daemon.browse(SERVICE_TYPE).map_err(failed)?;
        let deadline = Instant::now() + self.window;
        let mut found: BTreeMap<String, DiscoveredPeer> = BTreeMap::new();
        loop {
            match events.recv_deadline(deadline) {
                Ok(ServiceEvent::ServiceResolved(service))
                    if own.as_ref() != Some(&service.fullname) =>
                {
                    if let Some(peer) = resolved(&service)
                        && (found.len() < MOST_PEERS || found.contains_key(&service.fullname))
                    {
                        tracing::debug!(name = %peer.instance_name, addr = %peer.addr, "peer discovery: found");
                        found.insert(service.fullname.clone(), peer);
                    }
                }
                Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                    found.remove(&fullname);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(error @ RecvTimeoutError::Disconnected) => return Err(failed(error)),
            }
        }
        if let Err(error) = self.daemon.stop_browse(SERVICE_TYPE) {
            tracing::debug!(%error, "peer discovery: stopping the browse failed");
        }
        Ok(found.into_values().collect())
    }
}

impl Drop for MdnsDiscovery {
    fn drop(&mut self) {
        let advertised = self.advertised.get_mut();
        if let Some(fullname) = advertised.ok().and_then(Option::take) {
            self.withdraw(&fullname);
        }
        if let Err(error) = self.daemon.shutdown() {
            tracing::debug!(%error, "peer discovery: stopping the responder failed");
        }
    }
}

#[cfg(test)]
mod tests;
