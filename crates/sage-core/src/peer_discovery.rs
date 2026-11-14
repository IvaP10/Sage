//! User-triggered, bounded LAN peer discovery owned by Sage Core.
//!
//! The runtime retains its listener and volatile candidate cache between
//! scans. Discovery data is a suggestion only: this module never pairs a
//! device, persists trust, or creates a peer lease.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::time::Duration;

use sage_peer::{DeviceIdentity, PeerId, PeerPairingNetwork};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::{CoreError, CoreResult};

pub const PEER_DISCOVERY_MULTICAST_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 17);
pub const PEER_DISCOVERY_MULTICAST_PORT: u16 = 47_821;
pub const PEER_DISCOVERY_MIN_SCAN: Duration = Duration::from_millis(100);
pub const PEER_DISCOVERY_MAX_SCAN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCandidateSnapshot {
    pub peer_id: [u8; 32],
    pub pairing_address: SocketAddr,
    pub expires_at_unix_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDiscoverySnapshot {
    pub interface: Ipv4Addr,
    pub candidates: Vec<PeerCandidateSnapshot>,
}

struct Endpoint {
    interface: Ipv4Addr,
    network: PeerPairingNetwork,
}

/// Single-owner lifecycle for the TCP pairing listener and its multicast
/// socket. `try_lock` prevents repeated UI requests from accumulating behind
/// a slow scan; callers receive a retryable busy result instead.
pub struct PeerDiscoveryRuntime {
    endpoint: Mutex<Option<Endpoint>>,
    multicast_port: u16,
}

impl Default for PeerDiscoveryRuntime {
    fn default() -> Self {
        Self::with_multicast_port(PEER_DISCOVERY_MULTICAST_PORT)
    }
}

impl PeerDiscoveryRuntime {
    pub fn with_multicast_port(multicast_port: u16) -> Self {
        Self {
            endpoint: Mutex::new(None),
            multicast_port,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_network(interface: Ipv4Addr, network: PeerPairingNetwork) -> Self {
        Self {
            endpoint: Mutex::new(Some(Endpoint { interface, network })),
            multicast_port: PEER_DISCOVERY_MULTICAST_PORT,
        }
    }

    pub async fn scan<F, Fut>(
        &self,
        requested_interface: Option<Ipv4Addr>,
        duration: Duration,
        load_identity: F,
    ) -> CoreResult<PeerDiscoverySnapshot>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = CoreResult<DeviceIdentity>>,
    {
        if !(PEER_DISCOVERY_MIN_SCAN..=PEER_DISCOVERY_MAX_SCAN).contains(&duration) {
            return Err(CoreError::InvalidAction(
                "Peer discovery scan must be between 100 ms and 5 seconds".into(),
            ));
        }
        let interface = match requested_interface {
            Some(interface) => interface,
            None => select_lan_interface()?,
        };
        validate_local_interface(interface)?;

        let mut endpoint = self.endpoint.try_lock().map_err(|_| {
            CoreError::Busy("A Sage peer discovery or pairing operation is already active".into())
        })?;
        if endpoint
            .as_ref()
            .is_none_or(|current| current.interface != interface)
        {
            let identity = load_identity().await?;
            let network = PeerPairingNetwork::bind_multicast(
                identity,
                interface,
                PEER_DISCOVERY_MULTICAST_GROUP,
                self.multicast_port,
            )
            .await
            .map_err(map_peer_error)?;
            *endpoint = Some(Endpoint { interface, network });
        }
        let endpoint = endpoint
            .as_mut()
            .expect("the endpoint is installed before use");
        let candidates = endpoint
            .network
            .discover_for(duration)
            .await
            .map_err(map_peer_error)?
            .into_iter()
            .map(|candidate| PeerCandidateSnapshot {
                peer_id: *candidate.peer_id().as_bytes(),
                pairing_address: candidate.pairing_address(),
                expires_at_unix_seconds: candidate.expires_at_unix_seconds(),
            })
            .collect();
        Ok(PeerDiscoverySnapshot {
            interface,
            candidates,
        })
    }

    /// Borrow the persistent listener through a cloned socket handle for one
    /// bounded pairing accept. Core retains the owning network and identity.
    pub async fn pairing_listener(&self) -> CoreResult<Arc<TcpListener>> {
        let endpoint = self.endpoint.lock().await;
        let endpoint = endpoint.as_ref().ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                "Sage peer pairing has no initialized local discovery endpoint".into(),
            )
        })?;
        Ok(endpoint.network.pairing_listener_handle())
    }

    /// Refresh the signed announcement for the already-bound endpoint. This
    /// does not extend a pairing invitation or grant trust; the ad is capped
    /// by the peer protocol's short discovery lifetime.
    pub async fn announce(&self) -> CoreResult<()> {
        let endpoint = self.endpoint.try_lock().map_err(|_| {
            CoreError::Busy("A Sage peer discovery operation is already active".into())
        })?;
        let endpoint = endpoint.as_ref().ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                "Sage peer pairing has no initialized local discovery endpoint".into(),
            )
        })?;
        endpoint
            .network
            .announce(sage_peer::PEER_DISCOVERY_MAX_TTL_SECONDS)
            .await
            .map_err(map_peer_error)
    }

    /// Connect through a candidate held in the verified in-memory cache. The
    /// caller cannot supply or substitute a network address.
    pub async fn connect_peer(
        &self,
        peer_id: PeerId,
        connect_timeout: Duration,
    ) -> CoreResult<TcpStream> {
        let mut endpoint = self.endpoint.try_lock().map_err(|_| {
            CoreError::Busy("A Sage peer discovery or pairing operation is already active".into())
        })?;
        let endpoint = endpoint.as_mut().ok_or_else(|| {
            CoreError::ExecutorUnavailable(
                "Sage peer pairing has no initialized local discovery endpoint".into(),
            )
        })?;
        endpoint
            .network
            .connect_peer(peer_id, connect_timeout)
            .await
            .map_err(map_peer_error)
    }
}

/// Select the address the OS would use to send a one-hop multicast packet.
/// UDP connect only asks the kernel for a route; it transmits no datagram.
pub fn select_lan_interface() -> CoreResult<Ipv4Addr> {
    let route_probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))?;
    route_probe.connect(SocketAddrV4::new(PEER_DISCOVERY_MULTICAST_GROUP, 9))?;
    let interface = match route_probe.local_addr()? {
        SocketAddr::V4(address) => *address.ip(),
        SocketAddr::V6(_) => {
            return Err(CoreError::ExecutorUnavailable(
                "No IPv4 route is available for Sage peer discovery".into(),
            ));
        }
    };
    validate_local_interface(interface)?;
    Ok(interface)
}

fn validate_local_interface(interface: Ipv4Addr) -> CoreResult<()> {
    if !is_eligible_interface(interface) {
        return Err(CoreError::PermissionRequired(
            "Sage peer discovery is limited to a local, private IPv4 interface".into(),
        ));
    }
    // Binding to the requested local address proves it belongs to this host
    // without probing or sending traffic to an arbitrary destination.
    let _bound = UdpSocket::bind(SocketAddrV4::new(interface, 0))?;
    Ok(())
}

fn is_eligible_interface(interface: Ipv4Addr) -> bool {
    !interface.is_unspecified()
        && !interface.is_multicast()
        && !interface.is_broadcast()
        && (interface.is_private() || interface.is_link_local() || interface.is_loopback())
}

fn map_peer_error(error: sage_peer::PeerError) -> CoreError {
    match error {
        sage_peer::PeerError::InvalidInput => {
            CoreError::InvalidAction("Peer discovery input is outside its bound".into())
        }
        sage_peer::PeerError::DiscoveryIo => CoreError::ExecutorUnavailable(
            "Sage could not bind or use its local peer discovery sockets".into(),
        ),
        sage_peer::PeerError::DiscoverySocket { operation, kind } => CoreError::ExecutorUnavailable(
            format!("Local peer discovery could not {operation} ({kind}). Check this Mac's local network connection and permissions, then search again."),
        ),
        sage_peer::PeerError::DiscoveryTimedOut => {
            CoreError::Timeout("Sage peer discovery timed out".into())
        }
        other => CoreError::Protocol(format!("Sage peer discovery failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_private_link_local_or_loopback_interfaces() {
        assert!(validate_local_interface(Ipv4Addr::LOCALHOST).is_ok());
        assert!(is_eligible_interface(Ipv4Addr::new(192, 168, 1, 15)));
        assert!(is_eligible_interface(Ipv4Addr::new(169, 254, 10, 2)));
        assert!(!is_eligible_interface(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(!is_eligible_interface(Ipv4Addr::UNSPECIFIED));
        assert!(!is_eligible_interface(PEER_DISCOVERY_MULTICAST_GROUP));
    }

    #[test]
    fn scan_window_is_strictly_bounded() {
        let too_short = Duration::from_millis(99);
        let too_long = PEER_DISCOVERY_MAX_SCAN + Duration::from_millis(1);
        assert!(!(PEER_DISCOVERY_MIN_SCAN..=PEER_DISCOVERY_MAX_SCAN).contains(&too_short));
        assert!(!(PEER_DISCOVERY_MIN_SCAN..=PEER_DISCOVERY_MAX_SCAN).contains(&too_long));
    }

    #[tokio::test]
    async fn loopback_scan_keeps_its_listener_and_never_lists_itself() {
        let probe = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let runtime = PeerDiscoveryRuntime::with_multicast_port(port);
        let interface = Ipv4Addr::LOCALHOST;
        let seed = [61; 32];
        let first = runtime
            .scan(Some(interface), Duration::from_millis(100), || async {
                Ok(DeviceIdentity::from_seed(seed))
            })
            .await
            .unwrap();
        assert_eq!(first.interface, interface);
        assert!(first.candidates.is_empty());
        let first_pairing_address = runtime
            .endpoint
            .lock()
            .await
            .as_ref()
            .unwrap()
            .network
            .pairing_address()
            .unwrap();
        let listener = runtime
            .pairing_listener()
            .await
            .expect("Core exposes a cloned handle to its persistent pairing listener");
        assert_eq!(listener.local_addr().unwrap(), first_pairing_address);
        let client = TcpStream::connect(first_pairing_address)
            .await
            .expect("the retained endpoint remains reachable through the cloned handle");
        let (accepted, _) = listener.accept().await.expect("accept on cloned handle");
        assert_eq!(accepted.peer_addr().unwrap(), client.local_addr().unwrap());

        let second = runtime
            .scan(Some(interface), Duration::from_millis(100), || async {
                Err(CoreError::SecretStore("unexpected key lookup".into()))
            })
            .await
            .unwrap();
        assert_eq!(second.interface, first.interface);
        assert!(second.candidates.is_empty());
        let second_pairing_address = runtime
            .endpoint
            .lock()
            .await
            .as_ref()
            .unwrap()
            .network
            .pairing_address()
            .unwrap();
        assert_eq!(second_pairing_address, first_pairing_address);
    }

    #[tokio::test]
    async fn concurrent_scan_is_rejected_without_waiting_or_loading_identity() {
        let runtime = PeerDiscoveryRuntime::default();
        let guard = runtime.endpoint.lock().await;
        let result = runtime
            .scan(
                Some(Ipv4Addr::LOCALHOST),
                Duration::from_millis(100),
                || async { Err(CoreError::SecretStore("identity must not load".into())) },
            )
            .await;
        assert!(matches!(result, Err(CoreError::Busy(_))));
        drop(guard);
    }
}
