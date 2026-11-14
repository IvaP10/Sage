use std::fmt;

use sage_peer::{AuthenticatedPeerMessage, PeerId, PeerMessageKind};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{CompanionError, CompanionResult};

pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_LINK_BYTES: usize = 8192;
pub const MAX_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_OFFER_SECONDS: u64 = 300;
pub(crate) const CAPABILITY_SECONDS: u64 = 30;
const MAX_NAME_BYTES: usize = 255;
const MAX_PACKET_BYTES: usize = MAX_CHUNK_BYTES + 64;
const MAGIC: &[u8; 4] = b"SGC1";
const VERSION: u16 = 1;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TransferId([u8; 16]);

impl TransferId {
    pub fn from_bytes(bytes: [u8; 16]) -> CompanionResult<Self> {
        if bytes == [0; 16] {
            return Err(CompanionError::InvalidMessage);
        }
        Ok(Self(bytes))
    }
    pub(crate) fn generate() -> CompanionResult<Self> {
        Ok(Self(random_nonce()?))
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub(crate) fn directory_name(self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    pub(crate) fn from_directory_name(name: &str) -> CompanionResult<Self> {
        if name.len() != 32
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(CompanionError::InboxUnavailable);
        }
        let mut id = [0; 16];
        for (i, byte) in id.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&name[i * 2..i * 2 + 2], 16)
                .map_err(|_| CompanionError::InboxUnavailable)?;
        }
        if id == [0; 16] {
            return Err(CompanionError::InboxUnavailable);
        }
        Ok(Self(id))
    }
}

impl fmt::Debug for TransferId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("TransferId([redacted])")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentKind {
    File,
    HttpsLink,
}

/// An advertisement from this receiver instance. It is metadata, not consent.
#[derive(Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub(crate) nonce: [u8; 16],
    pub(crate) expires_at: u64,
    pub(crate) files: bool,
    pub(crate) https_links: bool,
    pub(crate) maximum_file_bytes: u64,
}

impl fmt::Debug for Capabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompanionCapabilities")
            .field("files", &self.files)
            .field("https_links", &self.https_links)
            .field("maximum_file_bytes", &self.maximum_file_bytes)
            .finish_non_exhaustive()
    }
}

impl Capabilities {
    pub fn accepts_files(&self) -> bool {
        self.files
    }
    pub fn accepts_https_links(&self) -> bool {
        self.https_links
    }
    pub fn maximum_file_bytes(&self) -> u64 {
        self.maximum_file_bytes
    }

    pub(crate) fn validate(&self) -> CompanionResult<()> {
        if self.nonce == [0; 16] || self.expires_at == 0 || self.maximum_file_bytes > MAX_FILE_BYTES
        {
            return Err(CompanionError::InvalidMessage);
        }
        Ok(())
    }

    pub(crate) fn check_time(&self, now: u64) -> CompanionResult<()> {
        if self.expires_at <= now || self.expires_at.saturating_sub(now) > CAPABILITY_SECONDS {
            return Err(CompanionError::Expired);
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TransferOffer {
    pub(crate) id: TransferId,
    pub(crate) capability_nonce: [u8; 16],
    pub(crate) source: PeerId,
    pub(crate) destination: PeerId,
    pub(crate) kind: ContentKind,
    pub(crate) issued_at: u64,
    pub(crate) expires_at: u64,
    pub(crate) size: u64,
    pub(crate) content_digest: [u8; 32],
    pub(crate) name: String,
}

impl TransferOffer {
    pub fn id(&self) -> TransferId {
        self.id
    }
    pub fn source_peer(&self) -> PeerId {
        self.source
    }
    pub fn destination_peer(&self) -> PeerId {
        self.destination
    }
    pub fn kind(&self) -> ContentKind {
        self.kind
    }
    /// Display data only. Never use a received name as a storage path.
    pub fn display_name(&self) -> &str {
        &self.name
    }
    pub fn size_bytes(&self) -> u64 {
        self.size
    }
    pub fn content_digest(&self) -> &[u8; 32] {
        &self.content_digest
    }
    pub fn expires_at_unix_seconds(&self) -> u64 {
        self.expires_at
    }

    /// Review binding for every field, including identity, type and filename.
    pub fn review_digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"sage:companion:review:v1\0");
        let mut bytes = Vec::new();
        self.encode_body(&mut bytes);
        hash.update(bytes);
        hash.finalize().into()
    }

    pub(crate) fn validate(&self) -> CompanionResult<()> {
        let valid_name = match self.kind {
            ContentKind::File => valid_display_name(&self.name),
            ContentKind::HttpsLink => {
                self.name.is_empty() && self.size > 0 && self.size <= MAX_LINK_BYTES as u64
            }
        };
        if self.id.0 == [0; 16]
            || self.capability_nonce == [0; 16]
            || self.source == self.destination
            || self.issued_at == 0
            || self.expires_at <= self.issued_at
            || self.expires_at - self.issued_at > MAX_OFFER_SECONDS
            || self.size > MAX_FILE_BYTES
            || !valid_name
        {
            return Err(CompanionError::InvalidMessage);
        }
        Ok(())
    }

    pub(crate) fn check_time(&self, now: u64) -> CompanionResult<()> {
        if self.expires_at <= now || self.issued_at > now.saturating_add(CAPABILITY_SECONDS) {
            return Err(CompanionError::Expired);
        }
        Ok(())
    }

    fn encode_body(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.id.0);
        bytes.extend_from_slice(&self.capability_nonce);
        bytes.extend_from_slice(self.source.as_bytes());
        bytes.extend_from_slice(self.destination.as_bytes());
        bytes.push(match self.kind {
            ContentKind::File => 1,
            ContentKind::HttpsLink => 2,
        });
        for value in [self.issued_at, self.expires_at, self.size] {
            bytes.extend_from_slice(&value.to_be_bytes());
        }
        bytes.extend_from_slice(&self.content_digest);
        bytes.extend_from_slice(&(self.name.len() as u16).to_be_bytes());
        bytes.extend_from_slice(self.name.as_bytes());
    }
}

impl fmt::Debug for TransferOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferOffer")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("size", &self.size)
            .field("name", &"[redacted]")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct AcceptedTransfer {
    pub(crate) id: TransferId,
    pub(crate) review_digest: [u8; 32],
    pub(crate) nonce: [u8; 16],
}

impl fmt::Debug for AcceptedTransfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcceptedTransfer")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TransferReceipt {
    pub(crate) accepted: AcceptedTransfer,
    pub(crate) size: u64,
    pub(crate) content_digest: [u8; 32],
}

impl fmt::Debug for TransferReceipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferReceipt")
            .field("id", &self.accepted.id)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl TransferReceipt {
    pub fn transfer_id(&self) -> TransferId {
        self.accepted.id
    }
    pub fn size_bytes(&self) -> u64 {
        self.size
    }
    pub fn content_digest(&self) -> &[u8; 32] {
        &self.content_digest
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Rejection {
    Declined = 1,
    Cancelled = 2,
    Expired = 3,
    InvalidContent = 4,
    Unavailable = 5,
}

pub enum Packet {
    Capabilities(Capabilities),
    Offer(TransferOffer),
    Accepted(AcceptedTransfer),
    Chunk {
        id: TransferId,
        nonce: [u8; 16],
        offset: u64,
        bytes: Zeroizing<Vec<u8>>,
    },
    Finish {
        id: TransferId,
        nonce: [u8; 16],
    },
    Cancel {
        id: TransferId,
        nonce: [u8; 16],
    },
    Receipt(TransferReceipt),
    Rejected {
        id: TransferId,
        nonce: [u8; 16],
        reason: Rejection,
    },
}

impl Packet {
    pub fn encode(&self) -> CompanionResult<Zeroizing<Vec<u8>>> {
        let mut bytes = Zeroizing::new(Vec::new());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_be_bytes());
        match self {
            Self::Capabilities(cap) => {
                cap.validate()?;
                bytes.push(0);
                bytes.extend_from_slice(&cap.nonce);
                bytes.extend_from_slice(&cap.expires_at.to_be_bytes());
                bytes.push(u8::from(cap.files) | (u8::from(cap.https_links) << 1));
                bytes.extend_from_slice(&cap.maximum_file_bytes.to_be_bytes());
            }
            Self::Offer(offer) => {
                offer.validate()?;
                bytes.push(1);
                offer.encode_body(&mut bytes);
            }
            Self::Accepted(accepted) => {
                validate_acceptance(accepted)?;
                bytes.push(2);
                encode_acceptance(&mut bytes, accepted);
            }
            Self::Chunk {
                id,
                nonce,
                offset,
                bytes: body,
            } => {
                validate_transfer(*id, nonce)?;
                if body.is_empty()
                    || body.len() > MAX_CHUNK_BYTES
                    || *offset > MAX_FILE_BYTES
                    || offset.saturating_add(body.len() as u64) > MAX_FILE_BYTES
                {
                    return Err(CompanionError::InvalidMessage);
                }
                bytes.push(3);
                bytes.extend_from_slice(id.as_bytes());
                bytes.extend_from_slice(nonce);
                bytes.extend_from_slice(&offset.to_be_bytes());
                bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
                bytes.extend_from_slice(body);
            }
            Self::Finish { id, nonce } | Self::Cancel { id, nonce } => {
                validate_transfer(*id, nonce)?;
                bytes.push(if matches!(self, Self::Finish { .. }) {
                    4
                } else {
                    5
                });
                bytes.extend_from_slice(id.as_bytes());
                bytes.extend_from_slice(nonce);
            }
            Self::Receipt(receipt) => {
                validate_acceptance(&receipt.accepted)?;
                if receipt.size > MAX_FILE_BYTES {
                    return Err(CompanionError::InvalidMessage);
                }
                bytes.push(6);
                encode_acceptance(&mut bytes, &receipt.accepted);
                bytes.extend_from_slice(&receipt.size.to_be_bytes());
                bytes.extend_from_slice(&receipt.content_digest);
            }
            Self::Rejected { id, nonce, reason } => {
                if id.0 == [0; 16] {
                    return Err(CompanionError::InvalidMessage);
                }
                bytes.push(7);
                bytes.extend_from_slice(id.as_bytes());
                bytes.extend_from_slice(nonce);
                bytes.push(*reason as u8);
            }
        }
        if bytes.len() > MAX_PACKET_BYTES {
            return Err(CompanionError::InvalidMessage);
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> CompanionResult<Self> {
        if bytes.len() < 7 || bytes.len() > MAX_PACKET_BYTES || &bytes[..4] != MAGIC {
            return Err(CompanionError::InvalidMessage);
        }
        let mut input = Input { bytes, offset: 4 };
        if input.u16()? != VERSION {
            return Err(CompanionError::InvalidMessage);
        }
        let packet = match input.u8()? {
            0 => {
                let nonce = input.array()?;
                let expires_at = input.u64()?;
                let flags = input.u8()?;
                if flags & !3 != 0 {
                    return Err(CompanionError::InvalidMessage);
                }
                Self::Capabilities(Capabilities {
                    nonce,
                    expires_at,
                    files: flags & 1 != 0,
                    https_links: flags & 2 != 0,
                    maximum_file_bytes: input.u64()?,
                })
            }
            1 => {
                let id = TransferId(input.array()?);
                let capability_nonce = input.array()?;
                let source = PeerId::from_bytes(input.array()?);
                let destination = PeerId::from_bytes(input.array()?);
                let kind = match input.u8()? {
                    1 => ContentKind::File,
                    2 => ContentKind::HttpsLink,
                    _ => return Err(CompanionError::InvalidMessage),
                };
                let issued_at = input.u64()?;
                let expires_at = input.u64()?;
                let size = input.u64()?;
                let content_digest = input.array()?;
                let name_len = input.u16()? as usize;
                if name_len > MAX_NAME_BYTES {
                    return Err(CompanionError::InvalidMessage);
                }
                let name = std::str::from_utf8(input.take(name_len)?)
                    .map_err(|_| CompanionError::InvalidMessage)?
                    .to_owned();
                Self::Offer(TransferOffer {
                    id,
                    capability_nonce,
                    source,
                    destination,
                    kind,
                    issued_at,
                    expires_at,
                    size,
                    content_digest,
                    name,
                })
            }
            2 => Self::Accepted(input.acceptance()?),
            3 => {
                let id = TransferId(input.array()?);
                let nonce = input.array()?;
                let offset = input.u64()?;
                let length = input.u32()? as usize;
                if length > MAX_CHUNK_BYTES {
                    return Err(CompanionError::InvalidMessage);
                }
                Self::Chunk {
                    id,
                    nonce,
                    offset,
                    bytes: Zeroizing::new(input.take(length)?.to_vec()),
                }
            }
            4 => Self::Finish {
                id: TransferId(input.array()?),
                nonce: input.array()?,
            },
            5 => Self::Cancel {
                id: TransferId(input.array()?),
                nonce: input.array()?,
            },
            6 => Self::Receipt(TransferReceipt {
                accepted: input.acceptance()?,
                size: input.u64()?,
                content_digest: input.array()?,
            }),
            7 => {
                let id = TransferId(input.array()?);
                let nonce = input.array()?;
                let reason = match input.u8()? {
                    1 => Rejection::Declined,
                    2 => Rejection::Cancelled,
                    3 => Rejection::Expired,
                    4 => Rejection::InvalidContent,
                    5 => Rejection::Unavailable,
                    _ => return Err(CompanionError::InvalidMessage),
                };
                Self::Rejected { id, nonce, reason }
            }
            _ => return Err(CompanionError::InvalidMessage),
        };
        if input.offset != bytes.len() {
            return Err(CompanionError::InvalidMessage);
        }
        // One canonical validation path for caller-constructed and received packets.
        packet.encode()?;
        Ok(packet)
    }
}

impl fmt::Debug for Packet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self {
            Self::Capabilities(_) => "capabilities",
            Self::Offer(_) => "offer",
            Self::Accepted(_) => "accepted",
            Self::Chunk { .. } => "chunk",
            Self::Finish { .. } => "finish",
            Self::Cancel { .. } => "cancel",
            Self::Receipt(_) => "receipt",
            Self::Rejected { .. } => "rejected",
        };
        f.debug_struct("CompanionPacket")
            .field("kind", &kind)
            .finish_non_exhaustive()
    }
}

/// Only the authenticated peer-channel opener can supply the provenance.
#[derive(Debug)]
pub struct AuthenticatedPacket {
    pub(crate) source: PeerId,
    pub(crate) destination: PeerId,
    pub(crate) packet: Packet,
}

impl AuthenticatedPacket {
    pub(crate) fn copy_capabilities(&self) -> CompanionResult<Self> {
        let Packet::Capabilities(capabilities) = &self.packet else {
            return Err(CompanionError::InvalidState);
        };
        Ok(Self {
            source: self.source,
            destination: self.destination,
            packet: Packet::Capabilities(capabilities.clone()),
        })
    }
    pub fn from_message(message: AuthenticatedPeerMessage) -> CompanionResult<Self> {
        if message.kind() != PeerMessageKind::Companion {
            return Err(CompanionError::InvalidMessage);
        }
        Ok(Self {
            source: message.source_peer(),
            destination: message.destination_peer(),
            packet: Packet::decode(message.payload())?,
        })
    }
    pub fn packet(&self) -> &Packet {
        &self.packet
    }
    pub fn source_peer(&self) -> PeerId {
        self.source
    }
    pub fn destination_peer(&self) -> PeerId {
        self.destination
    }
    pub(crate) fn for_route(&self, source: PeerId, destination: PeerId) -> CompanionResult<()> {
        if self.source != source || self.destination != destination {
            return Err(CompanionError::UnexpectedPeer);
        }
        Ok(())
    }
}

pub(crate) fn random_nonce() -> CompanionResult<[u8; 16]> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| sage_peer::PeerError::RandomnessUnavailable)?;
    if bytes == [0; 16] {
        return Err(sage_peer::PeerError::RandomnessUnavailable.into());
    }
    Ok(bytes)
}

pub(crate) fn valid_display_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name.trim() == name
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':'))
}

pub(crate) fn validate_https_link(bytes: &[u8]) -> CompanionResult<()> {
    if bytes.is_empty() || bytes.len() > MAX_LINK_BYTES {
        return Err(CompanionError::InvalidMessage);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| CompanionError::InvalidMessage)?;
    if text.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(CompanionError::InvalidMessage);
    }
    let url = url::Url::parse(text).map_err(|_| CompanionError::InvalidMessage)?;
    let authority = text
        .split_once("://")
        .and_then(|(_, tail)| tail.split(['/', '?', '#']).next());
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || authority.is_none_or(|value| value.contains('@'))
    {
        return Err(CompanionError::InvalidMessage);
    }
    Ok(())
}

fn validate_transfer(id: TransferId, nonce: &[u8; 16]) -> CompanionResult<()> {
    if id.0 == [0; 16] || *nonce == [0; 16] {
        return Err(CompanionError::InvalidMessage);
    }
    Ok(())
}
fn validate_acceptance(value: &AcceptedTransfer) -> CompanionResult<()> {
    validate_transfer(value.id, &value.nonce)
}
fn encode_acceptance(bytes: &mut Vec<u8>, value: &AcceptedTransfer) {
    bytes.extend_from_slice(value.id.as_bytes());
    bytes.extend_from_slice(&value.review_digest);
    bytes.extend_from_slice(&value.nonce);
}

struct Input<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Input<'a> {
    fn take(&mut self, length: usize) -> CompanionResult<&'a [u8]> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or(CompanionError::InvalidMessage)?;
        let value = self
            .bytes
            .get(self.offset..end)
            .ok_or(CompanionError::InvalidMessage)?;
        self.offset = end;
        Ok(value)
    }
    fn array<const N: usize>(&mut self) -> CompanionResult<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| CompanionError::InvalidMessage)
    }
    fn u8(&mut self) -> CompanionResult<u8> {
        Ok(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> CompanionResult<u16> {
        Ok(u16::from_be_bytes(self.array()?))
    }
    fn u32(&mut self) -> CompanionResult<u32> {
        Ok(u32::from_be_bytes(self.array()?))
    }
    fn u64(&mut self) -> CompanionResult<u64> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    fn acceptance(&mut self) -> CompanionResult<AcceptedTransfer> {
        Ok(AcceptedTransfer {
            id: TransferId(self.array()?),
            review_digest: self.array()?,
            nonce: self.array()?,
        })
    }
}
