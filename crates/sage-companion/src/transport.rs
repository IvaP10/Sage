//! Transport only. On an application protocol error, drop the connection and
//! settle/abort its active receiver transfers. There is no retry or route switch.
use crate::{AuthenticatedPacket, CompanionError, CompanionResult, Packet, TransferControl};

/// Use for native task-owned content release. A Stop that interrupts a partial
/// encrypted write poisons the existing peer stream; close it and settle the
/// receiver instead of resending or reusing it. Settlement notices may use the
/// bounded `send_packet` helper after the caller resolves that stream's state.
pub async fn send_packet_with_control<W: AsyncWrite + Unpin>(
    writer: &mut PeerSecureWriter<W>,
    packet: &Packet,
    deadline: Duration,
    control: &TransferControl,
) -> CompanionResult<()> {
    tokio::select! {
        biased;
        _ = control.cancelled() => Err(CompanionError::Cancelled),
        result = send_packet(writer, packet, deadline) => result,
    }
}
use sage_peer::{PeerMessageKind, PeerSecureReader, PeerSecureWriter};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

pub async fn send_packet<W: AsyncWrite + Unpin>(
    writer: &mut PeerSecureWriter<W>,
    packet: &Packet,
    deadline: Duration,
) -> CompanionResult<()> {
    writer
        .send(PeerMessageKind::Companion, &packet.encode()?, deadline)
        .await?;
    Ok(())
}

pub async fn receive_packet<R: AsyncRead + Unpin>(
    reader: &mut PeerSecureReader<R>,
    deadline: Duration,
) -> CompanionResult<AuthenticatedPacket> {
    let message = reader
        .receive(deadline)
        .await?
        .ok_or(CompanionError::UnexpectedEof)?;
    AuthenticatedPacket::from_message(message)
}
