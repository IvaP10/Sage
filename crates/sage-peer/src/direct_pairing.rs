//! An explicit companion QR can carry its own signed LAN endpoint. The QR is
//! only an invitation. Both devices still verify the existing pairing transcript
//! and confirm the same authentication code before trust or sharing.

use std::net::{Ipv4Addr, SocketAddrV4};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, Signer, VerifyingKey};
use zeroize::Zeroizing;

use crate::{
    DeviceIdentity, MAX_INVITATION_TTL_SECONDS, PairingQr, PeerError, PeerResult,
    PublicPeerIdentity, offer_body_len,
};

pub const DIRECT_PAIRING_PREFIX: &str = "sage-direct:";
const MAGIC: &[u8; 4] = b"SGD1";
const SIGNATURE_BYTES: usize = 64;
const ADDRESS_BYTES: usize = 6;
const SIGNING_DOMAIN: &[u8] = b"sage:peer:direct-invitation:v1\0";

pub struct DirectPairingQr {
    address: SocketAddrV4,
    qr: PairingQr,
    inviter: PublicPeerIdentity,
}

impl DirectPairingQr {
    pub fn from_payload(payload: &str, now: u64) -> PeerResult<Self> {
        if payload.len() > 512 {
            return Err(PeerError::InvalidInput);
        }
        let encoded = payload
            .strip_prefix(DIRECT_PAIRING_PREFIX)
            .ok_or(PeerError::InvalidInput)?;
        let decoded = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(encoded)
                .map_err(|_| PeerError::InvalidInput)?,
        );
        let qr_start = MAGIC.len() + ADDRESS_BYTES;
        let signed_len = qr_start + offer_body_len() + SIGNATURE_BYTES + 32;
        if decoded.len() != signed_len + SIGNATURE_BYTES || !decoded.starts_with(MAGIC) {
            return Err(PeerError::InvalidInput);
        }
        let address = SocketAddrV4::new(
            Ipv4Addr::from(<[u8; 4]>::try_from(&decoded[4..8]).expect("checked address width")),
            u16::from_be_bytes(decoded[8..10].try_into().expect("checked port width")),
        );
        validate_address(address)?;
        let qr = PairingQr::from_payload_bytes(&decoded[qr_start..signed_len])?;
        let inviter = qr.verified_inviter(now)?;
        if qr.expires_at_unix_seconds() > now.saturating_add(MAX_INVITATION_TTL_SECONDS) {
            return Err(PeerError::InvalidInput);
        }
        let key = VerifyingKey::from_bytes(inviter.verifying_key_bytes())
            .map_err(|_| PeerError::AuthenticationFailed)?;
        let signature = Signature::from_slice(&decoded[signed_len..])
            .map_err(|_| PeerError::AuthenticationFailed)?;
        key.verify_strict(&signing_bytes(&decoded[..signed_len]), &signature)
            .map_err(|_| PeerError::AuthenticationFailed)?;
        Ok(Self {
            address,
            qr,
            inviter,
        })
    }

    pub fn address(&self) -> SocketAddrV4 {
        self.address
    }

    pub fn inviter(&self) -> PublicPeerIdentity {
        self.inviter
    }

    pub(crate) fn into_qr(self) -> PairingQr {
        self.qr
    }
}

pub fn encode_direct_invitation(
    qr: &PairingQr,
    identity: &DeviceIdentity,
    address: SocketAddrV4,
    now: u64,
) -> PeerResult<Zeroizing<String>> {
    validate_address(address)?;
    if qr.verified_inviter(now)? != identity.public_identity() {
        return Err(PeerError::AuthenticationFailed);
    }
    let mut packet = Zeroizing::new(MAGIC.to_vec());
    packet.extend_from_slice(&address.ip().octets());
    packet.extend_from_slice(&address.port().to_be_bytes());
    packet.extend_from_slice(&qr.payload_bytes());
    let signature = identity.signing_key.sign(&signing_bytes(&packet));
    packet.extend_from_slice(&signature.to_bytes());
    let mut payload = Zeroizing::new(DIRECT_PAIRING_PREFIX.to_owned());
    URL_SAFE_NO_PAD.encode_string(&packet, &mut payload);
    if payload.len() > 512 {
        return Err(PeerError::InvalidInput);
    }
    Ok(payload)
}

fn validate_address(address: SocketAddrV4) -> PeerResult<()> {
    if address.port() == 0 || !(address.ip().is_private() || address.ip().is_link_local()) {
        return Err(PeerError::InvalidInput);
    }
    Ok(())
}

fn signing_bytes(packet: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut bytes = Zeroizing::new(SIGNING_DOMAIN.to_vec());
    bytes.extend_from_slice(packet);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejecting_the_inviter_does_not_dial_the_signed_endpoint() {
        use crate::{PairingTransportError, connect_direct_as_responder};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let inviter = DeviceIdentity::from_seed([44; 32]);
        let receiver = DeviceIdentity::from_seed([45; 32]);
        let (qr, _) =
            crate::create_pairing_invitation(&inviter, now, Duration::from_secs(60)).unwrap();
        let advertised = "192.168.7.22:46823".parse().unwrap();
        let payload = encode_direct_invitation(&qr, &inviter, advertised, now).unwrap();
        let invitation = DirectPairingQr::from_payload(&payload, now).unwrap();
        let result = connect_direct_as_responder(
            invitation,
            &receiver,
            Duration::from_millis(100),
            |identity| async move {
                assert_eq!(identity, inviter.public_identity());
                false
            },
            |_, _| async { panic!("a denied invitation cannot begin pairing") },
        )
        .await;
        assert!(matches!(result, Err(PairingTransportError::Rejected)));
    }

    #[test]
    fn direct_invitation_binds_endpoint_and_transcript_without_changing_legacy_qr() {
        let inviter = DeviceIdentity::from_seed([42; 32]);
        let other = DeviceIdentity::from_seed([43; 32]);
        let (qr, _) =
            crate::create_pairing_invitation(&inviter, 5, std::time::Duration::from_secs(60))
                .unwrap();
        let address: SocketAddrV4 = "192.168.7.22:46823".parse().unwrap();
        let payload = encode_direct_invitation(&qr, &inviter, address, 5).unwrap();
        let decoded = DirectPairingQr::from_payload(&payload, 5).unwrap();
        assert_eq!(decoded.address(), address);
        assert_eq!(decoded.inviter(), inviter.public_identity());
        assert_eq!(decoded.into_qr().to_payload(), qr.to_payload());
        assert!(PairingQr::from_payload(&payload).is_err());
        assert!(DirectPairingQr::from_payload(&qr.to_payload(), 5).is_err());
        assert!(matches!(
            DirectPairingQr::from_payload(&payload, 65),
            Err(PeerError::Expired)
        ));
        assert!(matches!(
            encode_direct_invitation(&qr, &other, address, 5),
            Err(PeerError::AuthenticationFailed)
        ));

        let body = URL_SAFE_NO_PAD
            .decode(payload.strip_prefix(DIRECT_PAIRING_PREFIX).unwrap())
            .unwrap();
        for index in [7, 9, 20, body.len() - 1] {
            let mut changed = body.clone();
            changed[index] ^= 1;
            let tampered = format!("{DIRECT_PAIRING_PREFIX}{}", URL_SAFE_NO_PAD.encode(changed));
            assert!(DirectPairingQr::from_payload(&tampered, 5).is_err());
        }
        for address in [
            "127.0.0.1:46823",
            "192.168.7.22:0",
            "0.0.0.0:46823",
            "1.1.1.1:46823",
        ] {
            assert!(matches!(
                encode_direct_invitation(&qr, &inviter, address.parse().unwrap(), 5),
                Err(PeerError::InvalidInput)
            ));
        }
    }
}
