use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    time::{Duration, Instant},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use sage_peer::PeerId;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{
    AcceptedTransfer, AuthenticatedPacket, Capabilities, CompanionError, CompanionResult,
    ContentKind, MAX_FILE_BYTES, MAX_LINK_BYTES, Packet, Rejection, TransferControl, TransferId,
    TransferOffer, TransferReceipt,
    outgoing::hash_reader,
    protocol::{CAPABILITY_SECONDS, random_nonce, validate_https_link},
};

const LOCK_NAME: &str = "inbox.lock";
const LOCK_MAGIC: &[u8; 6] = b"SGCI01";
const MAX_INBOX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_RECORDS: usize = 10_000;
pub const RECEIVED_PAGE_SIZE: usize = 16;
const RECORD_FILES: [&str; 7] = [
    "offer",
    "permit",
    "partial",
    "content",
    "committed",
    "removed",
    "purged",
];

/// A bounded index of previously committed content. Opening an item still
/// performs fresh content readback; this index is not an availability proof.
pub struct ReceivedPage {
    pub removed: bool,
    pub revision: [u8; 32],
    pub after: Option<TransferId>,
    pub next_after: Option<TransferId>,
    pub items: Vec<TransferOffer>,
    pub total_items: usize,
    pub stored_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct InboxPolicy {
    pub accept_files: bool,
    pub accept_https_links: bool,
    pub maximum_file_bytes: u64,
    pub maximum_inbox_bytes: u64,
    pub maximum_active_transfers: usize,
    pub maximum_records: usize,
}
impl Default for InboxPolicy {
    fn default() -> Self {
        Self {
            accept_files: true,
            accept_https_links: true,
            maximum_file_bytes: MAX_FILE_BYTES,
            maximum_inbox_bytes: 1024 * 1024 * 1024,
            maximum_active_transfers: 4,
            maximum_records: MAX_RECORDS,
        }
    }
}
impl InboxPolicy {
    fn validate(&self) -> CompanionResult<()> {
        if self.maximum_file_bytes > MAX_FILE_BYTES
            || self.maximum_inbox_bytes == 0
            || self.maximum_inbox_bytes > MAX_INBOX_BYTES
            || !(1..=4).contains(&self.maximum_active_transfers)
            || !(1..=MAX_RECORDS).contains(&self.maximum_records)
        {
            return Err(CompanionError::InvalidMessage);
        }
        Ok(())
    }
    fn allows(&self, offer: &TransferOffer) -> bool {
        match offer.kind {
            ContentKind::File => self.accept_files && offer.size <= self.maximum_file_bytes,
            ContentKind::HttpsLink => {
                self.accept_https_links && offer.size <= MAX_LINK_BYTES as u64
            }
        }
    }
}

/// Immutable, authenticated metadata for the native receiver review screen.
/// Creating this value neither reserves storage nor accepts content.
#[derive(Debug)]
pub struct PendingOffer {
    offer: TransferOffer,
}
impl PendingOffer {
    pub fn offer(&self) -> &TransferOffer {
        &self.offer
    }
    pub fn decline(self) -> Packet {
        Packet::Rejected {
            id: self.offer.id,
            nonce: [0; 16],
            reason: Rejection::Declined,
        }
    }
}

struct Active {
    dir: Dir,
    file: File,
    offer: TransferOffer,
    accepted: AcceptedTransfer,
    received: u64,
    hash: Sha256,
    deadline: Instant,
    control: TransferControl,
}
impl Active {
    fn check_time(&self, now: u64) -> CompanionResult<()> {
        self.control.check()?;
        self.offer.check_time(now)?;
        if Instant::now() >= self.deadline {
            return Err(CompanionError::Expired);
        }
        Ok(())
    }
}

/// A dedicated private app-owned directory capability. It accepts no ambient
/// paths from peers and never writes outside this directory. The native host
/// supplies it from Application Support/the iOS app container, not shared temp.
/// One process owns its lock. Record IDs remain spent after cancellation or a
/// crash; changing policy or restarting cannot make the same offer reusable.
pub struct CompanionInbox {
    root: Dir,
    _lock: File,
    local: PeerId,
    policy: InboxPolicy,
    nonce: [u8; 16],
    spent: BTreeSet<TransferId>,
    active: BTreeMap<TransferId, Active>,
    completed: BTreeMap<TransferId, (TransferOffer, TransferReceipt)>,
    removed: BTreeMap<TransferId, (TransferOffer, TransferReceipt)>,
    reserved_bytes: u64,
    poisoned: bool,
    control: TransferControl,
}

impl CompanionInbox {
    pub fn open(root: Dir, local_peer: PeerId, policy: InboxPolicy) -> CompanionResult<Self> {
        Self::open_with_control(root, local_peer, policy, TransferControl::default())
    }

    pub fn open_with_control(
        root: Dir,
        local_peer: PeerId,
        policy: InboxPolicy,
        control: TransferControl,
    ) -> CompanionResult<Self> {
        control.check()?;
        policy.validate()?;
        require_private_directory(&root)?;
        let mut options = private_options();
        options.read(true).write(true).create(true);
        let mut lock = root
            .open_with(LOCK_NAME, &options)
            .map_err(|_| CompanionError::InboxUnavailable)?
            .into_std();
        if !lock
            .metadata()
            .map_err(|_| CompanionError::InboxUnavailable)?
            .is_file()
        {
            return Err(CompanionError::InboxUnavailable);
        }
        lock.try_lock().map_err(|_| CompanionError::InboxInUse)?;
        if lock
            .metadata()
            .map_err(|_| CompanionError::InboxUnavailable)?
            .len()
            == 0
        {
            lock.write_all(LOCK_MAGIC)
                .and_then(|()| lock.write_all(local_peer.as_bytes()))
                .and_then(|()| lock.sync_all())
                .map_err(|_| CompanionError::InboxUnavailable)?;
            sync_dir(&root)?;
        }
        let mut header = [0; 38];
        lock.seek(SeekFrom::Start(0))
            .and_then(|_| lock.read_exact(&mut header))
            .map_err(|_| CompanionError::InboxUnavailable)?;
        if lock
            .metadata()
            .map_err(|_| CompanionError::InboxUnavailable)?
            .len()
            != header.len() as u64
            || &header[..6] != LOCK_MAGIC
            || &header[6..] != local_peer.as_bytes()
        {
            return Err(CompanionError::InboxUnavailable);
        }
        let mut inbox = Self {
            root,
            _lock: lock,
            local: local_peer,
            policy,
            nonce: random_nonce()?,
            spent: BTreeSet::new(),
            active: BTreeMap::new(),
            completed: BTreeMap::new(),
            removed: BTreeMap::new(),
            reserved_bytes: 0,
            poisoned: false,
            control,
        };
        inbox.recover()?;
        Ok(inbox)
    }

    pub fn stop_handle(&self) -> TransferControl {
        self.control.clone()
    }

    pub fn local_peer_id(&self) -> PeerId {
        self.local
    }

    /// Advertise only on an authenticated connection. This is not approval.
    pub fn capabilities_packet(&self, now: u64) -> CompanionResult<Packet> {
        self.ensure_usable()?;
        Ok(Packet::Capabilities(Capabilities {
            nonce: self.nonce,
            expires_at: now
                .checked_add(CAPABILITY_SECONDS)
                .ok_or(CompanionError::InvalidMessage)?,
            files: self.policy.accept_files,
            https_links: self.policy.accept_https_links,
            maximum_file_bytes: self.policy.maximum_file_bytes,
        }))
    }

    pub fn inspect_offer(
        &self,
        message: &AuthenticatedPacket,
        expected_sender: PeerId,
        now: u64,
    ) -> CompanionResult<PendingOffer> {
        self.ensure_usable()?;
        message.for_route(expected_sender, self.local)?;
        let Packet::Offer(offer) = &message.packet else {
            return Err(CompanionError::InvalidState);
        };
        if offer.source != expected_sender || offer.destination != self.local {
            return Err(CompanionError::UnexpectedPeer);
        }
        self.check_offer(offer, now)?;
        Ok(PendingOffer {
            offer: offer.clone(),
        })
    }

    /// Invoke only after the receiver's user reviews and accepts this exact
    /// digest. The paired identity, directory entry or capability advertisement
    /// never calls this automatically. The durable fence precedes acceptance.
    pub fn approve(
        &mut self,
        pending: PendingOffer,
        reviewed_digest: [u8; 32],
        now: u64,
    ) -> CompanionResult<Packet> {
        self.approve_with_control(pending, reviewed_digest, now, self.control.child()?)
    }

    pub fn approve_with_control(
        &mut self,
        pending: PendingOffer,
        reviewed_digest: [u8; 32],
        now: u64,
        control: TransferControl,
    ) -> CompanionResult<Packet> {
        self.ensure_usable()?;
        control.check()?;
        if !control.descends_from(&self.control) {
            return Err(CompanionError::InvalidState);
        }
        let offer = pending.offer;
        self.check_offer(&offer, now)?;
        if offer.review_digest() != reviewed_digest {
            return Err(CompanionError::InvalidMessage);
        }
        if self.active.len() >= self.policy.maximum_active_transfers
            || self.spent.len() >= self.policy.maximum_records
            || self.reserved_bytes.saturating_add(offer.size) > self.policy.maximum_inbox_bytes
        {
            return Err(CompanionError::QuotaExceeded);
        }
        let accepted = AcceptedTransfer {
            id: offer.id,
            review_digest: reviewed_digest,
            nonce: random_nonce()?,
        };
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match self
            .root
            .create_dir_with(offer.id.directory_name(), &builder)
        {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(CompanionError::Replay);
            }
            Err(_) => return Err(CompanionError::InboxUnavailable),
        }
        self.spent.insert(offer.id);
        let prepare = || -> CompanionResult<(Dir, File)> {
            // Sync the admission directory itself before returning consent.
            sync_dir(&self.root)?;
            let dir = self
                .root
                .open_dir_nofollow(offer.id.directory_name())
                .map_err(|_| CompanionError::InboxUnavailable)?;
            require_private_directory(&dir)?;
            write_new(&dir, "offer", &Packet::Offer(offer.clone()).encode()?)?;
            write_new(&dir, "permit", &accepted.nonce)?;
            let file = create_new(&dir, "partial", true)?;
            file.sync_all()
                .map_err(|_| CompanionError::InboxUnavailable)?;
            sync_dir(&dir)?;
            Ok((dir, file))
        };
        let (dir, file) = match prepare() {
            Ok(value) => value,
            Err(error) => {
                self.poison();
                return Err(error);
            }
        };
        self.reserved_bytes += offer.size;
        let lifetime = Duration::from_secs(offer.expires_at - now);
        self.active.insert(
            offer.id,
            Active {
                dir,
                file,
                offer,
                accepted: accepted.clone(),
                received: 0,
                hash: Sha256::new(),
                deadline: Instant::now() + lifetime,
                control,
            },
        );
        Ok(Packet::Accepted(accepted))
    }

    pub fn receive(
        &mut self,
        message: AuthenticatedPacket,
        now: u64,
    ) -> CompanionResult<ReceiverUpdate> {
        self.ensure_usable()?;
        if message.destination != self.local {
            return Err(CompanionError::UnexpectedPeer);
        }
        let (id, nonce) = match &message.packet {
            Packet::Chunk { id, nonce, .. }
            | Packet::Finish { id, nonce }
            | Packet::Cancel { id, nonce } => (*id, *nonce),
            _ => return Err(CompanionError::InvalidState),
        };
        if let Some((offer, receipt)) = self.completed.get(&id).or_else(|| self.removed.get(&id)) {
            message.for_route(offer.source, self.local)?;
            if matches!(message.packet, Packet::Cancel { .. }) && nonce == receipt.accepted.nonce {
                // A committed receive cannot be undone by a late Cancel.
                return Ok(ReceiverUpdate::AlreadyCommitted {
                    reply: Packet::Receipt(receipt.clone()),
                });
            }
            return Err(CompanionError::Replay);
        }
        let active = self.active.get(&id).ok_or(CompanionError::InvalidState)?;
        message.for_route(active.offer.source, self.local)?;
        if nonce != active.accepted.nonce {
            return Err(CompanionError::InvalidMessage);
        }
        if matches!(message.packet, Packet::Cancel { .. }) {
            self.abort_one(id)?;
            return Ok(ReceiverUpdate::Cancelled {
                reply: Packet::Rejected {
                    id,
                    nonce,
                    reason: Rejection::Cancelled,
                },
            });
        }
        if let Err(error) = active.check_time(now) {
            self.abort_one(id)?;
            return Err(error);
        }
        match message.packet {
            Packet::Chunk { offset, bytes, .. } => {
                let active = self
                    .active
                    .get_mut(&id)
                    .ok_or(CompanionError::InvalidState)?;
                if offset != active.received
                    || active.received.saturating_add(bytes.len() as u64) > active.offer.size
                {
                    self.abort_one(id)?;
                    return Err(CompanionError::ContentMismatch);
                }
                if let Err(error) = active.file.write_all(&bytes) {
                    self.abort_one(id)?;
                    return Err(CompanionError::Io(error));
                }
                active.hash.update(&bytes);
                active.received += bytes.len() as u64;
                Ok(ReceiverUpdate::Progress {
                    id,
                    received_bytes: active.received,
                    total_bytes: active.offer.size,
                })
            }
            Packet::Finish { .. } => self.finish(id),
            _ => Err(CompanionError::InvalidState),
        }
    }

    pub fn expire(&mut self, now: u64) -> CompanionResult<Vec<(PeerId, Packet)>> {
        self.expire_matching(None, now)
    }

    pub fn expire_peer(&mut self, peer: PeerId, now: u64) -> CompanionResult<Vec<Packet>> {
        Ok(self
            .expire_matching(Some(peer), now)?
            .into_iter()
            .map(|(_, packet)| packet)
            .collect())
    }

    fn expire_matching(
        &mut self,
        peer: Option<PeerId>,
        now: u64,
    ) -> CompanionResult<Vec<(PeerId, Packet)>> {
        self.ensure_usable()?;
        let expired: Vec<_> = self
            .active
            .iter()
            .filter(|(_, active)| {
                peer.is_none_or(|peer| active.offer.source == peer)
                    && active.check_time(now).is_err()
            })
            .map(|(id, active)| {
                (
                    *id,
                    active.offer.source,
                    active.accepted.nonce,
                    if active.control.stop_requested() {
                        Rejection::Cancelled
                    } else {
                        Rejection::Expired
                    },
                )
            })
            .collect();
        let mut replies = Vec::new();
        for (id, peer, nonce, reason) in expired {
            self.abort_one(id)?;
            replies.push((peer, Packet::Rejected { id, nonce, reason }));
        }
        Ok(replies)
    }

    /// Disconnect/Stop settlement for one peer. Returned packets are notices,
    /// not evidence that the sender actually received them.
    pub fn abort_peer(&mut self, peer: PeerId) -> CompanionResult<Vec<Packet>> {
        let ids: Vec<_> = self
            .active
            .iter()
            .filter(|(_, active)| active.offer.source == peer)
            .map(|(id, active)| (*id, active.accepted.nonce))
            .collect();
        let mut replies = Vec::new();
        let mut failed = false;
        for (id, nonce) in ids {
            if self.abort_one(id).is_err() {
                failed = true;
            } else {
                replies.push(Packet::Rejected {
                    id,
                    nonce,
                    reason: Rejection::Cancelled,
                });
            }
        }
        if failed {
            Err(CompanionError::InboxUnavailable)
        } else {
            Ok(replies)
        }
    }

    /// Settle partial receives after Stop or transport shutdown. Cleanup stays
    /// available after Stop was requested; committed files are preserved.
    pub fn abort_all(&mut self) -> CompanionResult<Vec<(PeerId, Packet)>> {
        let peers: BTreeSet<_> = self
            .active
            .values()
            .map(|active| active.offer.source)
            .collect();
        let mut replies = Vec::new();
        let mut failed = false;
        for peer in peers {
            match self.abort_peer(peer) {
                Ok(packets) => replies.extend(packets.into_iter().map(|packet| (peer, packet))),
                Err(_) => failed = true,
            }
        }
        if failed {
            Err(CompanionError::InboxUnavailable)
        } else {
            Ok(replies)
        }
    }

    pub fn received_offers(&self) -> impl Iterator<Item = &TransferOffer> {
        self.completed.values().map(|(offer, _)| offer)
    }

    pub fn received_page(
        &self,
        after: Option<TransferId>,
        expected_revision: Option<[u8; 32]>,
    ) -> CompanionResult<ReceivedPage> {
        self.received_page_for(false, after, expected_revision)
    }

    pub fn received_page_for(
        &self,
        removed: bool,
        after: Option<TransferId>,
        expected_revision: Option<[u8; 32]>,
    ) -> CompanionResult<ReceivedPage> {
        self.ensure_usable()?;
        if after.is_some() && expected_revision.is_none() {
            return Err(CompanionError::InvalidMessage);
        }
        let mut hash = Sha256::new();
        hash.update(b"sage:companion:received-index:v2\0");
        hash.update(self.local.as_bytes());
        hash.update((self.completed.len() as u64).to_be_bytes());
        hash.update((self.removed.len() as u64).to_be_bytes());
        let mut stored_bytes = 0_u64;
        for (is_removed, (offer, _)) in self
            .completed
            .values()
            .map(|entry| (false, entry))
            .chain(self.removed.values().map(|entry| (true, entry)))
        {
            self.control.check()?;
            hash.update([u8::from(is_removed)]);
            let encoded = Packet::Offer(offer.clone()).encode()?;
            hash.update((encoded.len() as u64).to_be_bytes());
            hash.update(&encoded);
            if removed == is_removed {
                stored_bytes = stored_bytes
                    .checked_add(offer.size)
                    .ok_or(CompanionError::InboxUnavailable)?;
            }
        }
        let index = if removed {
            &self.removed
        } else {
            &self.completed
        };
        let revision: [u8; 32] = hash.finalize().into();
        if expected_revision.is_some_and(|expected| expected != revision)
            || after.is_some_and(|id| !index.contains_key(&id))
        {
            return Err(CompanionError::InboxChanged);
        }
        let mut items: Vec<_> = index
            .iter()
            .filter(|(id, _)| after.is_none_or(|after| **id > after))
            .take(RECEIVED_PAGE_SIZE + 1)
            .map(|(_, (offer, _))| offer.clone())
            .collect();
        let more = items.len() > RECEIVED_PAGE_SIZE;
        items.truncate(RECEIVED_PAGE_SIZE);
        let next_after = more.then(|| {
            items
                .last()
                .expect("a full page precedes the extra item")
                .id
        });
        Ok(ReceivedPage {
            removed,
            revision,
            after,
            next_after,
            items,
            total_items: index.len(),
            stored_bytes,
        })
    }

    /// Only native local user actions call this API. It grants no peer access.
    /// A stale view cannot move or restore a different version of a record.
    pub fn set_received_removed(
        &mut self,
        id: TransferId,
        review_digest: [u8; 32],
        expected_removed: bool,
        removed: bool,
    ) -> CompanionResult<TransferOffer> {
        self.ensure_usable()?;
        if expected_removed == removed {
            return Err(CompanionError::InvalidMessage);
        }
        let index = if expected_removed {
            &self.removed
        } else {
            &self.completed
        };
        let (offer, receipt) = index
            .get(&id)
            .cloned()
            .ok_or(CompanionError::InboxChanged)?;
        if offer.review_digest() != review_digest {
            return Err(CompanionError::InboxChanged);
        }
        let dir = self.record_for_maintenance(&offer, &receipt, expected_removed)?;
        let mut file = open_regular(&dir, "content")?;
        verify_file(&mut file, &offer, &self.control)?;
        self.control.check()?;
        let result = (|| {
            if removed {
                write_new(&dir, "removed", &[1])?;
            } else {
                dir.remove_file("removed").map_err(CompanionError::Io)?;
            }
            sync_dir(&dir)?;
            if marker(&dir, "removed")? != removed {
                return Err(CompanionError::InboxUnavailable);
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.poison();
            return Err(error);
        }
        if removed {
            self.completed.remove(&id);
            self.removed.insert(id, (offer.clone(), receipt));
        } else {
            self.removed.remove(&id);
            self.completed.insert(id, (offer.clone(), receipt));
        }
        Ok(offer)
    }

    /// Permanently remove a reviewed item from Recently Deleted. The durable
    /// purge intent precedes every unlink, so recovery can settle partial work.
    /// The opaque admitted-ID directory remains a replay fence.
    pub fn purge_received(
        &mut self,
        id: TransferId,
        review_digest: [u8; 32],
    ) -> CompanionResult<()> {
        self.ensure_usable()?;
        let (offer, receipt) = self
            .removed
            .get(&id)
            .cloned()
            .ok_or(CompanionError::InboxChanged)?;
        if offer.review_digest() != review_digest {
            return Err(CompanionError::InboxChanged);
        }
        let dir = self.record_for_maintenance(&offer, &receipt, true)?;
        self.control.check()?;
        let result = (|| {
            write_new(&dir, "purged", &[1])?;
            sync_dir(&dir)?;
            if !marker(&dir, "purged")? {
                return Err(CompanionError::InboxUnavailable);
            }
            discard_purged(&dir)
        })();
        if let Err(error) = result {
            self.poison();
            return Err(error);
        }
        self.removed.remove(&id);
        self.reserved_bytes = self
            .reserved_bytes
            .checked_sub(offer.size)
            .ok_or(CompanionError::InboxUnavailable)?;
        Ok(())
    }

    fn record_for_maintenance(
        &self,
        offer: &TransferOffer,
        receipt: &TransferReceipt,
        removed: bool,
    ) -> CompanionResult<Dir> {
        let dir = self
            .root
            .open_dir_nofollow(offer.id.directory_name())
            .map_err(|_| CompanionError::InboxUnavailable)?;
        require_private_directory(&dir)?;
        validate_record_entries(&dir)?;
        let Packet::Offer(stored_offer) = Packet::decode(&read_bounded(&dir, "offer", 1024)?)?
        else {
            return Err(CompanionError::InboxUnavailable);
        };
        if !marker(&dir, "committed")?
            || marker(&dir, "removed")? != removed
            || marker(&dir, "purged")?
            || stored_offer.review_digest() != offer.review_digest()
            || read_bounded(&dir, "permit", 16)?.as_slice() != receipt.accepted.nonce
        {
            return Err(CompanionError::InboxUnavailable);
        }
        Ok(dir)
    }

    pub fn open_received(&self, id: TransferId) -> CompanionResult<ReceivedItem> {
        self.open_received_with_control(id, &self.control)
    }

    pub(crate) fn open_received_with_control(
        &self,
        id: TransferId,
        control: &TransferControl,
    ) -> CompanionResult<ReceivedItem> {
        self.ensure_usable()?;
        if !control.descends_from(&self.control) {
            return Err(CompanionError::InvalidState);
        }
        control.check()?;
        let (offer, _) = self
            .completed
            .get(&id)
            .ok_or(CompanionError::InvalidState)?;
        let dir = self
            .root
            .open_dir_nofollow(id.directory_name())
            .map_err(|_| CompanionError::InboxUnavailable)?;
        let mut file = open_regular(&dir, "content")?;
        verify_file(&mut file, offer, control)?;
        file.seek(SeekFrom::Start(0)).map_err(CompanionError::Io)?;
        Ok(ReceivedItem {
            offer: offer.clone(),
            file,
        })
    }

    fn finish(&mut self, id: TransferId) -> CompanionResult<ReceiverUpdate> {
        let active = self
            .active
            .get_mut(&id)
            .ok_or(CompanionError::InvalidState)?;
        let digest: [u8; 32] = active.hash.clone().finalize().into();
        if active.received != active.offer.size || digest != active.offer.content_digest {
            self.abort_one(id)?;
            return Err(CompanionError::ContentMismatch);
        }
        if let Err(error) = active
            .file
            .sync_all()
            .map_err(CompanionError::Io)
            .and_then(|()| verify_file(&mut active.file, &active.offer, &active.control))
        {
            self.abort_one(id)?;
            return Err(error);
        }
        // From here on a storage failure is uncertain. Preserve the record and
        // require recovery; never issue a cancellation or successful receipt.
        let commit = || -> CompanionResult<File> {
            active.control.check()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                active
                    .file
                    .set_permissions(std::fs::Permissions::from_mode(0o400))
                    .map_err(CompanionError::Io)?;
            }
            match active.dir.symlink_metadata("content") {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                _ => return Err(CompanionError::InboxUnavailable),
            }
            active
                .dir
                .rename("partial", &active.dir, "content")
                .map_err(|_| CompanionError::InboxUnavailable)?;
            sync_dir(&active.dir)?;
            active.control.check()?;
            write_new(&active.dir, "committed", &[1])?;
            sync_dir(&active.dir)?;
            let mut file = open_regular(&active.dir, "content")?;
            // Reopen through the inbox capability and read again, so a receipt
            // also covers the file exposed to the native receiver UI.
            verify_file(&mut file, &active.offer, &active.control)?;
            file.seek(SeekFrom::Start(0)).map_err(CompanionError::Io)?;
            Ok(file)
        };
        let file = match commit() {
            Ok(file) => file,
            Err(error) => {
                self.poison();
                return Err(error);
            }
        };
        let active = self
            .active
            .remove(&id)
            .ok_or(CompanionError::InvalidState)?;
        let receipt = TransferReceipt {
            accepted: active.accepted,
            size: active.offer.size,
            content_digest: active.offer.content_digest,
        };
        self.completed
            .insert(id, (active.offer.clone(), receipt.clone()));
        Ok(ReceiverUpdate::Completed {
            item: ReceivedItem {
                offer: active.offer,
                file,
            },
            reply: Packet::Receipt(receipt),
        })
    }

    fn check_offer(&self, offer: &TransferOffer, now: u64) -> CompanionResult<()> {
        offer.validate()?;
        offer.check_time(now)?;
        if offer.destination != self.local {
            return Err(CompanionError::UnexpectedPeer);
        }
        if offer.capability_nonce != self.nonce {
            return Err(CompanionError::Expired);
        }
        if !self.policy.allows(offer) {
            return Err(CompanionError::Unsupported);
        }
        if self.spent.contains(&offer.id) {
            return Err(CompanionError::Replay);
        }
        Ok(())
    }

    fn abort_one(&mut self, id: TransferId) -> CompanionResult<()> {
        let active = self
            .active
            .remove(&id)
            .ok_or(CompanionError::InvalidState)?;
        // Dropping the descriptor precedes deletion; keep its random ID directory
        // as a tombstone, including after an expired/disconnected transfer.
        let size = active.offer.size;
        let dir = active.dir;
        drop(active.file);
        if discard_uncommitted(&dir).is_err() {
            self.poison();
            return Err(CompanionError::InboxUnavailable);
        }
        self.reserved_bytes = self
            .reserved_bytes
            .checked_sub(size)
            .ok_or(CompanionError::InboxUnavailable)?;
        Ok(())
    }

    fn recover(&mut self) -> CompanionResult<()> {
        let entries = self
            .root
            .entries()
            .map_err(|_| CompanionError::InboxUnavailable)?;
        for entry in entries {
            self.control.check()?;
            let entry = entry.map_err(|_| CompanionError::InboxUnavailable)?;
            if entry.file_name() == LOCK_NAME {
                continue;
            }
            if self.spent.len() >= self.policy.maximum_records {
                return Err(CompanionError::QuotaExceeded);
            }
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| CompanionError::InboxUnavailable)?;
            let id = TransferId::from_directory_name(&name)?;
            let dir = self
                .root
                .open_dir_nofollow(name)
                .map_err(|_| CompanionError::InboxUnavailable)?;
            require_private_directory(&dir)?;
            validate_record_entries(&dir)?;
            self.spent.insert(id);
            if marker(&dir, "purged")? {
                discard_purged(&dir)?;
                continue;
            }
            let removed = marker(&dir, "removed")?;
            if !marker(&dir, "committed")? {
                if removed {
                    return Err(CompanionError::InboxUnavailable);
                }
                discard_uncommitted(&dir)?;
                continue;
            }
            let packet = Packet::decode(&read_bounded(&dir, "offer", 1024)?)?;
            let Packet::Offer(offer) = packet else {
                return Err(CompanionError::InboxUnavailable);
            };
            if offer.id != id || offer.destination != self.local {
                return Err(CompanionError::InboxUnavailable);
            }
            let nonce: [u8; 16] = read_bounded(&dir, "permit", 16)?
                .try_into()
                .map_err(|_| CompanionError::InboxUnavailable)?;
            if nonce == [0; 16] {
                return Err(CompanionError::InboxUnavailable);
            }
            let mut file = open_regular(&dir, "content")?;
            verify_file(&mut file, &offer, &self.control)?;
            self.reserved_bytes = self
                .reserved_bytes
                .checked_add(offer.size)
                .filter(|value| *value <= self.policy.maximum_inbox_bytes)
                .ok_or(CompanionError::QuotaExceeded)?;
            let receipt = TransferReceipt {
                accepted: AcceptedTransfer {
                    id,
                    review_digest: offer.review_digest(),
                    nonce,
                },
                size: offer.size,
                content_digest: offer.content_digest,
            };
            if removed {
                self.removed.insert(id, (offer, receipt));
            } else {
                self.completed.insert(id, (offer, receipt));
            }
        }
        self.control.check()
    }

    fn poison(&mut self) {
        self.poisoned = true;
        // Every session uses a child of this profile control. An uncertain
        // storage commit must stop new release throughout the shared inbox.
        self.control.request_stop();
    }

    fn ensure_usable(&self) -> CompanionResult<()> {
        self.control.check()?;
        if self.poisoned {
            Err(CompanionError::InboxUnavailable)
        } else {
            Ok(())
        }
    }
}

impl Drop for CompanionInbox {
    fn drop(&mut self) {
        let ids: Vec<_> = self.active.keys().copied().collect();
        for id in ids {
            let _ = self.abort_one(id);
        }
    }
}

pub enum ReceiverUpdate {
    Progress {
        id: TransferId,
        received_bytes: u64,
        total_bytes: u64,
    },
    Completed {
        item: ReceivedItem,
        reply: Packet,
    },
    Cancelled {
        reply: Packet,
    },
    AlreadyCommitted {
        reply: Packet,
    },
}

/// App-owned content. Export/open remains a separate native user action.
pub struct ReceivedItem {
    offer: TransferOffer,
    file: File,
}
impl ReceivedItem {
    pub fn offer(&self) -> &TransferOffer {
        &self.offer
    }
    pub fn into_file(self) -> File {
        self.file
    }
    pub fn https_link(&mut self) -> CompanionResult<Zeroizing<String>> {
        if self.offer.kind != ContentKind::HttpsLink {
            return Err(CompanionError::InvalidState);
        }
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(CompanionError::Io)?;
        let mut bytes = Zeroizing::new(Vec::new());
        Read::by_ref(&mut self.file)
            .take(MAX_LINK_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(CompanionError::Io)?;
        validate_https_link(&bytes)?;
        let text =
            String::from_utf8(bytes.to_vec()).map_err(|_| CompanionError::ContentMismatch)?;
        Ok(Zeroizing::new(text))
    }
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.mode(0o600);
    options
}
fn create_new(dir: &Dir, name: &str, read: bool) -> CompanionResult<File> {
    let mut options = private_options();
    options.read(read).write(true).create_new(true);
    dir.open_with(name, &options)
        .map(|file| file.into_std())
        .map_err(CompanionError::Io)
}
fn write_new(dir: &Dir, name: &str, bytes: &[u8]) -> CompanionResult<()> {
    let mut file = create_new(dir, name, false)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(CompanionError::Io)
}
fn open_regular(dir: &Dir, name: &str) -> CompanionResult<File> {
    let mut options = private_options();
    options.read(true);
    let file = dir
        .open_with(name, &options)
        .map_err(CompanionError::Io)?
        .into_std();
    let metadata = file.metadata().map_err(CompanionError::Io)?;
    if !metadata.is_file() {
        return Err(CompanionError::InboxUnavailable);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(CompanionError::InboxUnavailable);
        }
    }
    Ok(file)
}
fn read_bounded(dir: &Dir, name: &str, bound: usize) -> CompanionResult<Vec<u8>> {
    let file = open_regular(dir, name)?;
    let mut bytes = Vec::new();
    file.take(bound as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(CompanionError::Io)?;
    if bytes.len() > bound {
        return Err(CompanionError::InboxUnavailable);
    }
    Ok(bytes)
}
fn sync_dir(dir: &Dir) -> CompanionResult<()> {
    dir.try_clone()
        .and_then(|dir| dir.into_std_file().sync_all())
        .map_err(|_| CompanionError::InboxUnavailable)
}
fn require_private_directory(dir: &Dir) -> CompanionResult<()> {
    let metadata = dir
        .dir_metadata()
        .map_err(|_| CompanionError::InboxUnavailable)?;
    if !metadata.is_dir() {
        return Err(CompanionError::InboxUnavailable);
    }
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(CompanionError::InboxUnavailable);
    }
    Ok(())
}
fn validate_record_entries(dir: &Dir) -> CompanionResult<()> {
    for entry in dir
        .entries()
        .map_err(|_| CompanionError::InboxUnavailable)?
    {
        let entry = entry.map_err(|_| CompanionError::InboxUnavailable)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| CompanionError::InboxUnavailable)?;
        if !RECORD_FILES.contains(&name.as_str()) {
            return Err(CompanionError::InboxUnavailable);
        }
        // Do not follow a symlink or recursively erase an unexpected directory.
        let metadata = dir
            .symlink_metadata(&name)
            .map_err(|_| CompanionError::InboxUnavailable)?;
        if !metadata.is_file() {
            return Err(CompanionError::InboxUnavailable);
        }
    }
    Ok(())
}
fn marker(dir: &Dir, name: &str) -> CompanionResult<bool> {
    match read_bounded(dir, name, 1) {
        Ok(bytes) if bytes == [1] => Ok(true),
        Err(CompanionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(CompanionError::InboxUnavailable),
    }
}
fn discard_purged(dir: &Dir) -> CompanionResult<()> {
    validate_record_entries(dir)?;
    if !marker(dir, "purged")? {
        return Err(CompanionError::InboxUnavailable);
    }
    for name in [
        "partial",
        "content",
        "offer",
        "permit",
        "committed",
        "removed",
    ] {
        match dir.remove_file(name) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(CompanionError::InboxUnavailable),
        }
    }
    sync_dir(dir)?;
    for name in [
        "partial",
        "content",
        "offer",
        "permit",
        "committed",
        "removed",
    ] {
        match dir.symlink_metadata(name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err(CompanionError::InboxUnavailable),
        }
    }
    if !marker(dir, "purged")? {
        return Err(CompanionError::InboxUnavailable);
    }
    Ok(())
}
fn discard_uncommitted(dir: &Dir) -> CompanionResult<()> {
    validate_record_entries(dir)?;
    match dir.symlink_metadata("committed") {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        _ => return Err(CompanionError::InboxUnavailable),
    }
    for name in ["partial", "content", "offer", "permit"] {
        match dir.remove_file(name) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(CompanionError::InboxUnavailable),
        }
    }
    sync_dir(dir)
}
fn verify_file(
    file: &mut File,
    offer: &TransferOffer,
    control: &TransferControl,
) -> CompanionResult<()> {
    control.check()?;
    if file.metadata().map_err(CompanionError::Io)?.len() != offer.size {
        return Err(CompanionError::ContentMismatch);
    }
    file.seek(SeekFrom::Start(0)).map_err(CompanionError::Io)?;
    let (size, digest) = hash_reader(file, offer.size, control)?;
    if size != offer.size || digest != offer.content_digest {
        return Err(CompanionError::ContentMismatch);
    }
    if offer.kind == ContentKind::HttpsLink {
        file.seek(SeekFrom::Start(0)).map_err(CompanionError::Io)?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(MAX_LINK_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(CompanionError::Io)?;
        validate_https_link(&bytes).map_err(|_| CompanionError::ContentMismatch)?;
    }
    Ok(())
}
