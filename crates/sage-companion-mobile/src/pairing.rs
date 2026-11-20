use std::{net::SocketAddrV4, sync::Arc, time::Duration};

use sage_peer::{
    DeviceIdentity, DirectPairingQr, PairedPeerStream, PeerError, PeerId, PublicPeerIdentity,
    ReconnectedPeerStream, connect_direct_as_responder, reconnect_as_client,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

use crate::{
    Error, Result,
    storage::Storage,
    wire::{Event, hex},
};

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const PAIR_TIMEOUT: Duration = Duration::from_secs(65);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) enum Handshake {
    First(Box<PairedPeerStream<TcpStream>>),
    Known(Box<ReconnectedPeerStream<TcpStream>>),
}

pub(crate) enum PairEvent {
    Review {
        peer: PublicPeerIdentity,
        code: Option<String>,
        reply: oneshot::Sender<bool>,
    },
    Complete(Result<Handshake>),
}

pub(crate) struct Pairing {
    pub(crate) request: Uuid,
    pub(crate) events: mpsc::Receiver<PairEvent>,
    local_fingerprint: String,
    task: JoinHandle<()>,
    approval: Option<(Uuid, oneshot::Sender<bool>)>,
}

impl Pairing {
    pub(crate) fn start(
        request: Uuid,
        identity: Arc<DeviceIdentity>,
        invitation: DirectPairingQr,
    ) -> Self {
        let (tx, events) = mpsc::channel(2);
        let local_fingerprint = hex(identity.peer_id().as_bytes());
        let task = tokio::spawn(async move {
            let paired = timeout(
                PAIR_TIMEOUT,
                connect_direct_as_responder(
                    invitation,
                    &identity,
                    IO_TIMEOUT,
                    |peer| ask(tx.clone(), peer, None),
                    |peer, code| ask(tx.clone(), peer, Some(code)),
                ),
            )
            .await
            .map_err(|_| Error::Peer(PeerError::Expired))
            .and_then(|result| {
                result
                    .map(|paired| Handshake::First(Box::new(paired)))
                    .map_err(Error::from)
            });
            let _ = tx.send(PairEvent::Complete(paired)).await;
        });
        Self {
            request,
            task,
            events,
            local_fingerprint,
            approval: None,
        }
    }

    pub(crate) fn reconnect(
        request: Uuid,
        identity: Arc<DeviceIdentity>,
        storage: Arc<Storage>,
        peer: PeerId,
        address: SocketAddrV4,
    ) -> Self {
        let (tx, events) = mpsc::channel(2);
        let local = identity.peer_id();
        let task = tokio::spawn(async move {
            let reconnect = async move {
                // Authenticate the selected trust record before dialing.
                let trust = tokio::task::spawn_blocking(move || storage.load_trust(local, peer))
                    .await
                    .map_err(|_| Error::Storage)??;
                let stream = TcpStream::connect(address)
                    .await
                    .map_err(sage_peer::PairingTransportError::from)?;
                let paired =
                    reconnect_as_client(stream, &identity, trust, RECONNECT_TIMEOUT).await?;
                Ok(Handshake::Known(Box::new(paired)))
            };
            let result = timeout(RECONNECT_TIMEOUT, reconnect)
                .await
                .unwrap_or_else(|_| Err(sage_peer::PairingTransportError::TimedOut.into()));
            let _ = tx.send(PairEvent::Complete(result)).await;
        });
        Self {
            request,
            task,
            events,
            local_fingerprint: hex(local.as_bytes()),
            approval: None,
        }
    }

    pub(crate) fn review(
        &mut self,
        peer: PublicPeerIdentity,
        code: Option<String>,
        reply: oneshot::Sender<bool>,
    ) -> Event {
        let review = Uuid::new_v4();
        self.approval = Some((review, reply));
        Event::PairReview {
            request: self.request,
            review,
            fingerprint: hex(peer.peer_id().as_bytes()),
            local_fingerprint: self.local_fingerprint.clone(),
            code,
        }
    }

    pub(crate) fn confirm(&mut self, request: Uuid, review: Uuid, approved: bool) -> Result<()> {
        if request != self.request || self.approval.as_ref().is_none_or(|(id, _)| *id != review) {
            return Err(Error::InvalidReview);
        }
        self.approval
            .take()
            .ok_or(Error::InvalidReview)?
            .1
            .send(approved)
            .map_err(|_| Error::InvalidReview)
    }

    pub(crate) async fn cancel(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn ask(
    output: mpsc::Sender<PairEvent>,
    peer: PublicPeerIdentity,
    code: Option<String>,
) -> bool {
    let (reply, approved) = oneshot::channel();
    output
        .send(PairEvent::Review { peer, code, reply })
        .await
        .is_ok()
        && approved.await.unwrap_or_default()
}
