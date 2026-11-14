//! Lightweight, authority-free companion file and link transfers.
//!
//! Reuses the existing paired, authenticated Sage peer stream. A device name
//! is never an identity. Offers require an explicit receiver approval, bytes
//! stay in an app-owned inbox, and a delivery receipt is available only after
//! durable storage and independent readback. This library does not discover,
//! pair, reconnect, launch URLs, execute files, or control another application.
//! Native clients must still wire their authentication, review and Stop UI.

#![forbid(unsafe_code)]

mod control;
mod inbox;
mod outgoing;
mod protocol;
mod session;
mod transport;

pub use control::{TransferControl, TransferOptions};
pub use inbox::{
    CompanionInbox, InboxPolicy, PendingOffer, RECEIVED_PAGE_SIZE, ReceivedItem, ReceivedPage,
    ReceiverUpdate,
};
pub use outgoing::{OutgoingTransfer, VerifiedDelivery};
pub use protocol::{
    AcceptedTransfer, AuthenticatedPacket, Capabilities, ContentKind, MAX_CHUNK_BYTES,
    MAX_FILE_BYTES, MAX_LINK_BYTES, MAX_OFFER_SECONDS, Packet, Rejection, TransferId,
    TransferOffer, TransferReceipt,
};
pub use session::{SessionEvent, SessionHandle, SessionPhase, SharedInbox, spawn_session};
pub use transport::{receive_packet, send_packet, send_packet_with_control};

#[derive(Debug, thiserror::Error)]
pub enum CompanionError {
    #[error("companion message is malformed or outside its bound")]
    InvalidMessage,
    #[error("companion message came from an unexpected authenticated device")]
    UnexpectedPeer,
    #[error("companion offer, capability advertisement, or acceptance has expired")]
    Expired,
    #[error("the receiving companion does not support this content")]
    Unsupported,
    #[error("companion transfer is in the wrong state")]
    InvalidState,
    #[error("companion transfer was already admitted; it will not be repeated")]
    Replay,
    #[error("companion inbox is full")]
    QuotaExceeded,
    #[error("companion inbox is in use by another receiver")]
    InboxInUse,
    #[error("companion inbox is unavailable or contains an invalid record")]
    InboxUnavailable,
    #[error("received items changed; refresh the inbox before continuing")]
    InboxChanged,
    #[error("companion connection or command queue is busy")]
    Busy,
    #[error("prepared source changed before transfer completion")]
    SourceChanged,
    #[error("received content did not match the reviewed size or digest")]
    ContentMismatch,
    #[error("companion transfer was cancelled")]
    Cancelled,
    #[error("companion stream closed before the transfer completed")]
    UnexpectedEof,
    #[error(transparent)]
    Peer(#[from] sage_peer::PeerError),
    #[error(transparent)]
    Transport(#[from] sage_peer::PeerTransportError),
    #[error("companion content I/O failed")]
    Io(#[source] std::io::Error),
}

pub type CompanionResult<T> = Result<T, CompanionError>;
