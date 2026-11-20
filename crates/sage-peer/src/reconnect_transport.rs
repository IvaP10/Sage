//! Reuse confirmed trust to open a fresh authenticated connection.
//! Mutual proof of the saved pairing root gates the ordinary signed ephemeral
//! handshake. The outcome holds only traffic keys for the new connection.

use std::{
    future::{Future, ready},
    time::Duration,
};

use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};
use zeroize::Zeroizing;

use crate::{
    AuthenticatedPeerStream, DeviceIdentity, PairingQr, PairingTransportError,
    PairingTransportResult, PeerError, PeerId, PeerResult, PublicPeerIdentity,
    create_pairing_invitation, hmac_sha256, offer_body_len, pair_as_initiator, pair_as_responder,
    pairing_transport::{unix_time_seconds, validate_timeout},
};

const MAGIC: &[u8; 4] = b"SGR1";
const PREFACE_BYTES: usize = MAGIC.len() + 32 + 32;
const CHALLENGE_BYTES: usize = 32;
const PROOF_BYTES: usize = CHALLENGE_BYTES + 32;
const CLIENT_PROOF: &[u8] = b"sage:peer:trusted-reconnect:client:v1\0";
const HOST_PROOF: &[u8] = b"sage:peer:trusted-reconnect:host:v1\0";
const VERSION_DOMAIN: &[u8] = b"sage:peer:stored-trust-version:v1\0";
const OFFER_TTL: Duration = Duration::from_secs(30);

/// The identity and root loaded from an exact record in protected storage.
pub struct StoredPeerTrust {
    identity: PublicPeerIdentity,
    root: Zeroizing<[u8; 32]>,
}

impl StoredPeerTrust {
    pub fn from_protected_storage(identity: PublicPeerIdentity, root: Zeroizing<[u8; 32]>) -> Self {
        Self { identity, root }
    }

    pub fn identity(&self) -> PublicPeerIdentity {
        self.identity
    }

    /// A process-local comparison value for the exact trust used by a
    /// handshake. Keep it out of native UI events and network messages.
    pub fn version(&self) -> PeerTrustVersion {
        let input = crate::concat_bytes(&[VERSION_DOMAIN, self.identity.verifying_key_bytes()]);
        PeerTrustVersion(hmac_sha256(self.root.as_ref(), &input))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PeerTrustVersion([u8; 32]);

/// Application traffic may start only while this precise trust is current.
pub struct ReconnectedPeerStream<S> {
    pub authenticated: AuthenticatedPeerStream<S>,
    pub verified_trust: PeerTrustVersion,
}

/// Authenticate to an already trusted host. The caller resolves the address
/// and authorizes the reconnect before providing the byte stream.
pub async fn reconnect_as_client<S>(
    mut stream: S,
    local: &DeviceIdentity,
    host: StoredPeerTrust,
    deadline: Duration,
) -> PairingTransportResult<ReconnectedPeerStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    validate_timeout(deadline)?;
    let host_id = host.identity.peer_id();
    if local.peer_id() == host_id {
        return Err(PeerError::AuthenticationFailed.into());
    }
    timeout(deadline, async move {
        let preface = preface(local.peer_id(), host_id);
        send(&mut stream, &preface).await?;
        let mut challenge = [0; CHALLENGE_BYTES];
        stream.read_exact(&mut challenge).await?;
        let nonce = random_challenge()?;
        let mut proof = [0; PROOF_BYTES];
        proof[..CHALLENGE_BYTES].copy_from_slice(&nonce);
        proof[CHALLENGE_BYTES..].copy_from_slice(&proof_tag(
            &host,
            CLIENT_PROOF,
            &preface,
            &challenge,
            &nonce,
            &[],
        ));
        send(&mut stream, &proof).await?;

        let mut offer = Zeroizing::new(vec![0; offer_body_len() + 64 + 32]);
        stream.read_exact(&mut offer).await?;
        let mut tag = [0; 32];
        stream.read_exact(&mut tag).await?;
        let expected = proof_tag(&host, HOST_PROOF, &preface, &challenge, &nonce, &offer);
        if !bool::from(expected.ct_eq(&tag)) {
            return Err(PeerError::AuthenticationFailed.into());
        }
        let qr = PairingQr::from_payload_bytes(&offer)?;
        let expected_peer = host.identity;
        let paired = pair_as_responder(
            stream,
            qr,
            local,
            deadline,
            |identity| ready(identity == expected_peer),
            |identity, _| ready(identity == expected_peer),
        )
        .await?;
        Ok(ReconnectedPeerStream {
            authenticated: paired.into(),
            verified_trust: host.version(),
        })
    })
    .await
    .map_err(|_| PairingTransportError::TimedOut)?
}

/// Accept a reconnect for a peer in the host's live trust store. The lookup
/// runs after reading a bounded preface and proof. Callers recheck trust
/// before enabling application traffic.
pub async fn reconnect_as_host<S, F, R>(
    mut stream: S,
    local: &DeviceIdentity,
    lookup: F,
    deadline: Duration,
) -> PairingTransportResult<ReconnectedPeerStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(PeerId) -> R,
    R: Future<Output = Option<StoredPeerTrust>>,
{
    validate_timeout(deadline)?;
    timeout(deadline, async move {
        let mut preface = [0; PREFACE_BYTES];
        stream.read_exact(&mut preface).await?;
        let client = client_from_preface(&preface, local.peer_id())?;
        let challenge = random_challenge()?;
        send(&mut stream, &challenge).await?;
        let mut proof = [0; PROOF_BYTES];
        stream.read_exact(&mut proof).await?;
        let peer = lookup(client)
            .await
            .ok_or(PeerError::AuthenticationFailed)?;
        if peer.identity.peer_id() != client {
            return Err(PeerError::AuthenticationFailed.into());
        }
        let (nonce, claimed) = proof.split_at(CHALLENGE_BYTES);
        let expected = proof_tag(&peer, CLIENT_PROOF, &preface, &challenge, nonce, &[]);
        if !bool::from(expected.ct_eq(claimed)) {
            return Err(PeerError::AuthenticationFailed.into());
        }

        let (qr, pending) = create_pairing_invitation(local, unix_time_seconds()?, OFFER_TTL)?;
        let mut offer = qr.payload_bytes();
        let tag = proof_tag(&peer, HOST_PROOF, &preface, &challenge, nonce, &offer);
        offer.extend_from_slice(&tag);
        send(&mut stream, &offer).await?;
        let expected_peer = peer.identity;
        let paired = pair_as_initiator(stream, pending, local, deadline, |identity, _| {
            ready(identity == expected_peer)
        })
        .await?;
        Ok(ReconnectedPeerStream {
            authenticated: paired.into(),
            verified_trust: peer.version(),
        })
    })
    .await
    .map_err(|_| PairingTransportError::TimedOut)?
}

fn preface(client: PeerId, host: PeerId) -> [u8; PREFACE_BYTES] {
    let mut packet = [0; PREFACE_BYTES];
    packet[..4].copy_from_slice(MAGIC);
    packet[4..36].copy_from_slice(client.as_bytes());
    packet[36..].copy_from_slice(host.as_bytes());
    packet
}

fn client_from_preface(preface: &[u8; PREFACE_BYTES], host: PeerId) -> PeerResult<PeerId> {
    if !preface.starts_with(MAGIC) || &preface[36..] != host.as_bytes() {
        return Err(PeerError::AuthenticationFailed);
    }
    let claimed = PeerId::from_bytes(
        preface[4..36]
            .try_into()
            .map_err(|_| PeerError::InvalidInput)?,
    );
    if claimed == host {
        return Err(PeerError::AuthenticationFailed);
    }
    Ok(claimed)
}

fn random_challenge() -> PeerResult<[u8; CHALLENGE_BYTES]> {
    let mut nonce = [0; CHALLENGE_BYTES];
    getrandom::fill(&mut nonce).map_err(|_| PeerError::RandomnessUnavailable)?;
    Ok(nonce)
}

fn proof_tag(
    trust: &StoredPeerTrust,
    domain: &[u8],
    preface: &[u8; PREFACE_BYTES],
    challenge: &[u8; CHALLENGE_BYTES],
    nonce: &[u8],
    offer: &[u8],
) -> [u8; 32] {
    let transcript = Zeroizing::new(crate::concat_bytes(&[
        domain, preface, challenge, nonce, offer,
    ]));
    hmac_sha256(trust.root.as_ref(), &transcript)
}

async fn send<S: AsyncWrite + Unpin>(stream: &mut S, bytes: &[u8]) -> std::io::Result<()> {
    stream.write_all(bytes).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PeerMessageKind;

    const DEADLINE: Duration = Duration::from_secs(2);

    fn trust(identity: &DeviceIdentity, seed: u8) -> StoredPeerTrust {
        StoredPeerTrust::from_protected_storage(
            identity.public_identity(),
            Zeroizing::new([seed; 32]),
        )
    }

    #[tokio::test]
    async fn known_reconnect_uses_fresh_traffic_keys_and_retains_exact_trust_version() {
        let host = DeviceIdentity::generate().unwrap();
        let phone = DeviceIdentity::generate().unwrap();
        let mut past_frame = None;
        for _ in 0..2 {
            let (a, b) = tokio::io::duplex(4096);
            let (server, client) = tokio::join!(
                reconnect_as_host(
                    a,
                    &host,
                    |claimed| {
                        assert_eq!(claimed, phone.peer_id());
                        ready(Some(trust(&phone, 43)))
                    },
                    DEADLINE
                ),
                reconnect_as_client(b, &phone, trust(&host, 43), DEADLINE)
            );
            let server = server.unwrap();
            let client = client.unwrap();
            assert_eq!(server.authenticated.peer, phone.public_identity());
            assert_eq!(client.authenticated.peer, host.public_identity());
            assert!(server.verified_trust == trust(&phone, 43).version());
            assert!(server.verified_trust != trust(&phone, 19).version());
            let mut sender = server.authenticated.channel;
            let mut receiver = client.authenticated.channel;
            if let Some(ref earlier) = past_frame {
                assert_eq!(
                    receiver.open(earlier).unwrap_err(),
                    PeerError::AuthenticationFailed
                );
            }
            let frame = sender
                .seal(PeerMessageKind::Companion, b"new session")
                .unwrap();
            assert_eq!(&*receiver.open(&frame).unwrap(), b"new session");
            past_frame = Some(frame);
        }
    }

    #[tokio::test]
    async fn unknown_peer_wrong_root_and_replayed_proof_never_yield_an_offer() {
        let host = DeviceIdentity::generate().unwrap();
        let phone = DeviceIdentity::generate().unwrap();
        for known in [false, true] {
            let (a, b) = tokio::io::duplex(4096);
            let (server, client) = tokio::join!(
                reconnect_as_host(
                    a,
                    &host,
                    |_| ready(known.then(|| trust(&phone, 43))),
                    DEADLINE
                ),
                reconnect_as_client(b, &phone, trust(&host, 44), DEADLINE)
            );
            assert!(matches!(
                server,
                Err(PairingTransportError::Peer(PeerError::AuthenticationFailed))
            ));
            assert!(client.is_err());
        }
        let preface = preface(phone.peer_id(), host.peer_id());
        let proof_from_earlier_socket = {
            let (a, mut b) = tokio::io::duplex(4096);
            let host = &host;
            let stop = reconnect_as_host(a, host, |_| ready(None), DEADLINE);
            let capture = async {
                send(&mut b, &preface).await.unwrap();
                let mut challenge = [0; CHALLENGE_BYTES];
                b.read_exact(&mut challenge).await.unwrap();
                challenge
            };
            tokio::select! {
                _ = stop => panic!("challenge was not sent"),
                received = capture => received
            }
        };
        let root = trust(&host, 43);
        let nonce = random_challenge().unwrap();
        let mut proof = nonce.to_vec();
        proof.extend_from_slice(&proof_tag(
            &root,
            CLIENT_PROOF,
            &preface,
            &proof_from_earlier_socket,
            &nonce,
            &[],
        ));
        let (a, mut b) = tokio::io::duplex(4096);
        let (host_result, discarded) = tokio::join!(
            reconnect_as_host(a, &host, |_| ready(Some(trust(&phone, 43))), DEADLINE),
            async {
                send(&mut b, &preface).await.unwrap();
                let mut challenge = [0; CHALLENGE_BYTES];
                b.read_exact(&mut challenge).await.unwrap();
                assert_ne!(challenge, proof_from_earlier_socket);
                send(&mut b, &proof).await.unwrap();
                let mut offer = Vec::new();
                b.read_to_end(&mut offer).await.unwrap();
                offer
            }
        );
        assert!(matches!(
            host_result,
            Err(PairingTransportError::Peer(PeerError::AuthenticationFailed))
        ));
        assert!(discarded.is_empty());
    }
}
