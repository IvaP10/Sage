use std::{
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    time::Instant,
};

use sage_peer::PeerId;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    AcceptedTransfer, AuthenticatedPacket, CompanionError, CompanionResult, ContentKind,
    MAX_CHUNK_BYTES, MAX_FILE_BYTES, MAX_OFFER_SECONDS, Packet, Rejection, TransferControl,
    TransferId, TransferOffer, TransferOptions, TransferReceipt, protocol::validate_https_link,
};

enum Source {
    File(File),
    Link(Cursor<Zeroizing<Vec<u8>>>),
}
impl Read for Source {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::File(file) => file.read(bytes),
            Self::Link(link) => link.read(bytes),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Prepared,
    Offered,
    Sending,
    AwaitingReceipt,
    Cancelling,
    Cancelled,
    Delivered,
    Failed,
}

/// Sender-owned pinned content. No path, application command or URL is ever
/// selected from an incoming message. Construction is preparation, not release.
pub struct OutgoingTransfer {
    source: Source,
    offer: TransferOffer,
    accepted: Option<AcceptedTransfer>,
    state: State,
    offset: u64,
    sent_hash: Sha256,
    monotonic_deadline: Instant,
    finish_issued: bool,
    control: TransferControl,
}

impl OutgoingTransfer {
    pub fn prepare_file(
        mut file: File,
        display_name: String,
        capabilities: &AuthenticatedPacket,
        local_peer: PeerId,
        expected_receiver: PeerId,
        now: u64,
        options: impl Into<TransferOptions>,
    ) -> CompanionResult<Self> {
        let options = options.into();
        options.control.check()?;
        let cap = checked_capabilities(capabilities, local_peer, expected_receiver, now)?;
        if !cap.files {
            return Err(CompanionError::Unsupported);
        }
        let metadata = file.metadata().map_err(CompanionError::Io)?;
        if !metadata.is_file()
            || metadata.len() > cap.maximum_file_bytes
            || metadata.len() > MAX_FILE_BYTES
        {
            return Err(CompanionError::Unsupported);
        }
        file.seek(SeekFrom::Start(0)).map_err(CompanionError::Io)?;
        let (size, digest) = hash_reader(&mut file, cap.maximum_file_bytes, &options.control)?;
        if size != metadata.len() || file.metadata().map_err(CompanionError::Io)?.len() != size {
            return Err(CompanionError::SourceChanged);
        }
        file.seek(SeekFrom::Start(0)).map_err(CompanionError::Io)?;
        Self::prepare(
            Source::File(file),
            ContentKind::File,
            display_name,
            size,
            digest,
            capabilities,
            local_peer,
            expected_receiver,
            now,
            options,
        )
    }

    pub fn prepare_https_link(
        link: &str,
        capabilities: &AuthenticatedPacket,
        local_peer: PeerId,
        expected_receiver: PeerId,
        now: u64,
        options: impl Into<TransferOptions>,
    ) -> CompanionResult<Self> {
        let options = options.into();
        options.control.check()?;
        let cap = checked_capabilities(capabilities, local_peer, expected_receiver, now)?;
        if !cap.https_links {
            return Err(CompanionError::Unsupported);
        }
        validate_https_link(link.as_bytes())?;
        let digest = Sha256::digest(link.as_bytes()).into();
        Self::prepare(
            Source::Link(Cursor::new(Zeroizing::new(link.as_bytes().to_vec()))),
            ContentKind::HttpsLink,
            String::new(),
            link.len() as u64,
            digest,
            capabilities,
            local_peer,
            expected_receiver,
            now,
            options,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(
        source: Source,
        kind: ContentKind,
        name: String,
        size: u64,
        content_digest: [u8; 32],
        capabilities: &AuthenticatedPacket,
        local_peer: PeerId,
        expected_receiver: PeerId,
        now: u64,
        options: TransferOptions,
    ) -> CompanionResult<Self> {
        options.control.check()?;
        let lifetime = options.lifetime;
        let cap = checked_capabilities(capabilities, local_peer, expected_receiver, now)?;
        if lifetime.subsec_nanos() != 0 || !(1..=MAX_OFFER_SECONDS).contains(&lifetime.as_secs()) {
            return Err(CompanionError::InvalidMessage);
        }
        let offer = TransferOffer {
            id: TransferId::generate()?,
            capability_nonce: cap.nonce,
            source: local_peer,
            destination: expected_receiver,
            kind,
            issued_at: now,
            expires_at: now
                .checked_add(lifetime.as_secs())
                .ok_or(CompanionError::InvalidMessage)?,
            size,
            content_digest,
            name,
        };
        offer.validate()?;
        Ok(Self {
            source,
            offer,
            accepted: None,
            state: State::Prepared,
            offset: 0,
            sent_hash: Sha256::new(),
            monotonic_deadline: Instant::now() + lifetime,
            finish_issued: false,
            control: options.control,
        })
    }

    pub fn offer(&self) -> &TransferOffer {
        &self.offer
    }

    pub fn stop_handle(&self) -> TransferControl {
        self.control.clone()
    }

    /// Call only after sender-side review/authorization of the exact item and
    /// authenticated destination. This returns metadata, never content bytes.
    pub fn offer_packet(&mut self, now: u64) -> CompanionResult<Packet> {
        if self.state != State::Prepared {
            return Err(CompanionError::InvalidState);
        }
        self.check_time(now)?;
        self.state = State::Offered;
        Ok(Packet::Offer(self.offer.clone()))
    }

    pub fn accept(&mut self, message: &AuthenticatedPacket, now: u64) -> CompanionResult<()> {
        if self.state != State::Offered {
            return Err(CompanionError::InvalidState);
        }
        self.check_time(now)?;
        message.for_route(self.offer.destination, self.offer.source)?;
        let Packet::Accepted(accepted) = &message.packet else {
            return Err(CompanionError::InvalidState);
        };
        if accepted.id != self.offer.id
            || accepted.review_digest != self.offer.review_digest()
            || accepted.nonce == [0; 16]
        {
            return Err(CompanionError::InvalidMessage);
        }
        self.accepted = Some(accepted.clone());
        self.state = State::Sending;
        Ok(())
    }

    /// Produces one bounded chunk, then one explicit Finish. A changing source
    /// never gets a Finish; the receiver cannot issue a successful receipt.
    pub fn next_packet(&mut self, now: u64) -> CompanionResult<Packet> {
        if self.state != State::Sending {
            return Err(CompanionError::InvalidState);
        }
        if let Err(error) = self.check_time(now) {
            self.state = State::Failed;
            return Err(error);
        }
        let accepted = self.accepted.as_ref().ok_or(CompanionError::InvalidState)?;
        if self.offset < self.offer.size {
            let count = (self.offer.size - self.offset).min(MAX_CHUNK_BYTES as u64) as usize;
            let mut bytes = Zeroizing::new(vec![0; count]);
            if let Err(error) = self.source.read_exact(&mut bytes) {
                self.state = State::Failed;
                return if error.kind() == std::io::ErrorKind::UnexpectedEof {
                    Err(CompanionError::SourceChanged)
                } else {
                    Err(CompanionError::Io(error))
                };
            }
            if let Err(error) = self.control.check() {
                self.state = State::Failed;
                return Err(error);
            }
            self.sent_hash.update(&bytes);
            let offset = self.offset;
            self.offset += count as u64;
            return Ok(Packet::Chunk {
                id: self.offer.id,
                nonce: accepted.nonce,
                offset,
                bytes,
            });
        }
        let mut extra = [0];
        let remaining = match self.source.read(&mut extra) {
            Ok(count) => count,
            Err(error) => {
                self.state = State::Failed;
                return Err(CompanionError::Io(error));
            }
        };
        let digest: [u8; 32] = self.sent_hash.clone().finalize().into();
        if remaining != 0 || digest != self.offer.content_digest {
            self.state = State::Failed;
            return Err(CompanionError::SourceChanged);
        }
        if let Err(error) = self.control.check() {
            self.state = State::Failed;
            return Err(error);
        }
        self.state = State::AwaitingReceipt;
        self.finish_issued = true;
        Ok(Packet::Finish {
            id: self.offer.id,
            nonce: accepted.nonce,
        })
    }

    /// Stop prevents any further chunks immediately. After acceptance a Cancel
    /// packet still needs transport and receiver settlement; lack of a reply
    /// is an uncertain outcome, not proof of cancellation or delivery.
    pub fn cancel_packet(&mut self) -> CompanionResult<Option<Packet>> {
        match self.state {
            State::Prepared | State::Offered => {
                self.state = State::Cancelled;
                Ok(None)
            }
            State::Sending | State::AwaitingReceipt | State::Failed if self.accepted.is_some() => {
                self.state = State::Cancelling;
                let accepted = self.accepted.as_ref().ok_or(CompanionError::InvalidState)?;
                Ok(Some(Packet::Cancel {
                    id: self.offer.id,
                    nonce: accepted.nonce,
                }))
            }
            _ => Err(CompanionError::InvalidState),
        }
    }

    /// A receipt may arrive after Stop or expiry if the receiver already
    /// committed. It must match this exact reviewed offer and acceptance.
    pub fn verify_receipt(
        &mut self,
        message: &AuthenticatedPacket,
    ) -> CompanionResult<VerifiedDelivery> {
        if !self.finish_issued || !matches!(self.state, State::AwaitingReceipt | State::Cancelling)
        {
            return Err(CompanionError::InvalidState);
        }
        message.for_route(self.offer.destination, self.offer.source)?;
        let Packet::Receipt(receipt) = &message.packet else {
            return Err(CompanionError::InvalidState);
        };
        let accepted = self.accepted.as_ref().ok_or(CompanionError::InvalidState)?;
        if &receipt.accepted != accepted
            || receipt.size != self.offer.size
            || receipt.content_digest != self.offer.content_digest
        {
            return Err(CompanionError::ContentMismatch);
        }
        self.state = State::Delivered;
        Ok(VerifiedDelivery {
            receiver: self.offer.destination,
            receipt: receipt.clone(),
        })
    }

    pub fn acknowledge_rejection(
        &mut self,
        message: &AuthenticatedPacket,
    ) -> CompanionResult<Rejection> {
        message.for_route(self.offer.destination, self.offer.source)?;
        let Packet::Rejected { id, nonce, reason } = &message.packet else {
            return Err(CompanionError::InvalidState);
        };
        let expected_nonce = self
            .accepted
            .as_ref()
            .map_or([0; 16], |accepted| accepted.nonce);
        if *id != self.offer.id
            || *nonce != expected_nonce
            || !matches!(
                self.state,
                State::Offered | State::Sending | State::AwaitingReceipt | State::Cancelling
            )
        {
            return Err(CompanionError::InvalidState);
        }
        self.state = State::Cancelled;
        Ok(*reason)
    }

    fn check_time(&self, now: u64) -> CompanionResult<()> {
        self.control.check()?;
        self.offer.check_time(now)?;
        if Instant::now() >= self.monotonic_deadline {
            return Err(CompanionError::Expired);
        }
        Ok(())
    }
}

/// Evidence of a matching authenticated receiver receipt. It establishes what
/// that companion reported storing, not that the user opened the file/link.
#[derive(Debug)]
pub struct VerifiedDelivery {
    receiver: PeerId,
    receipt: TransferReceipt,
}
impl VerifiedDelivery {
    pub fn receiver_peer(&self) -> PeerId {
        self.receiver
    }
    pub fn receipt(&self) -> &TransferReceipt {
        &self.receipt
    }
}

fn checked_capabilities(
    message: &AuthenticatedPacket,
    local: PeerId,
    receiver: PeerId,
    now: u64,
) -> CompanionResult<&crate::Capabilities> {
    message.for_route(receiver, local)?;
    let Packet::Capabilities(cap) = &message.packet else {
        return Err(CompanionError::InvalidMessage);
    };
    cap.validate()?;
    cap.check_time(now)?;
    Ok(cap)
}

pub(crate) fn hash_reader(
    reader: &mut impl Read,
    maximum: u64,
    control: &TransferControl,
) -> CompanionResult<(u64, [u8; 32])> {
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = Zeroizing::new(vec![0; MAX_CHUNK_BYTES]);
    loop {
        control.check()?;
        let count = reader.read(&mut buffer).map_err(CompanionError::Io)?;
        control.check()?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .filter(|size| *size <= maximum)
            .ok_or(CompanionError::ContentMismatch)?;
        hash.update(&buffer[..count]);
    }
    Ok((size, hash.finalize().into()))
}
