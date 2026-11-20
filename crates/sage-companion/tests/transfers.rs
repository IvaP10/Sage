use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cap_std::{ambient_authority, fs::Dir};
use sage_companion::{
    AuthenticatedPacket, CompanionError, CompanionInbox, ContentKind, InboxPolicy, MAX_CHUNK_BYTES,
    MAX_FILE_BYTES, OutgoingTransfer, Packet, ReceiverUpdate, Rejection, TransferControl,
    TransferOptions, receive_packet, send_packet, send_packet_with_control,
};
use sage_peer::{DeviceIdentity, PairingOutcome, PeerMessageKind, create_pairing_invitation};
use sha2::{Digest, Sha256};

const NOW: u64 = 1_800_000_000;
const LIFETIME: Duration = Duration::from_secs(120);

fn private_fixture_root() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().unwrap()
}

fn channels() -> (PairingOutcome, PairingOutcome) {
    channels_with_seeds(7, 19)
}
fn channels_with_seeds(a: u8, b: u8) -> (PairingOutcome, PairingOutcome) {
    let sender = DeviceIdentity::from_seed([a; 32]);
    let receiver = DeviceIdentity::from_seed([b; 32]);
    let (qr, pending_a) = create_pairing_invitation(&sender, NOW - 10, LIFETIME).unwrap();
    let (response, pending_b) = qr
        .respond_after_local_confirmation(&receiver, NOW - 9)
        .unwrap();
    let code = pending_a.authentication_code(&response).unwrap();
    assert_eq!(code, pending_b.authentication_code());
    let (confirmation, a) = pending_a
        .confirm_after_local_confirmation(&sender, &response, &code, NOW - 8)
        .unwrap();
    let b = pending_b
        .finish_after_local_confirmation(&confirmation, &code, NOW - 7)
        .unwrap();
    (a, b)
}
fn authenticated(
    a: &mut PairingOutcome,
    b: &mut PairingOutcome,
    packet: &Packet,
) -> AuthenticatedPacket {
    authenticated_bytes(a, b, &packet.encode().unwrap())
}
fn authenticated_bytes(
    a: &mut PairingOutcome,
    b: &mut PairingOutcome,
    bytes: &[u8],
) -> AuthenticatedPacket {
    let frame = a.channel.seal(PeerMessageKind::Companion, bytes).unwrap();
    AuthenticatedPacket::from_message(b.channel.open_authenticated(&frame).unwrap()).unwrap()
}
fn open_inbox(path: &Path, local: sage_peer::PeerId, policy: InboxPolicy) -> CompanionInbox {
    CompanionInbox::open(
        Dir::open_ambient_dir(path, ambient_authority()).unwrap(),
        local,
        policy,
    )
    .unwrap()
}
fn source(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    file
}
fn file_transfer(
    bytes: &[u8],
    cap: &AuthenticatedPacket,
    a: &PairingOutcome,
    b: &PairingOutcome,
) -> (tempfile::NamedTempFile, OutgoingTransfer) {
    let source = source(bytes);
    let transfer = OutgoingTransfer::prepare_file(
        source.reopen().unwrap(),
        "reviewed-notes.txt".into(),
        cap,
        a.local_peer_id,
        b.local_peer_id,
        NOW,
        LIFETIME,
    )
    .unwrap();
    (source, transfer)
}
fn admit(
    inbox: &mut CompanionInbox,
    outgoing: &mut OutgoingTransfer,
    a: &mut PairingOutcome,
    b: &mut PairingOutcome,
) -> Packet {
    let offered = outgoing.offer_packet(NOW).unwrap();
    let message = authenticated(a, b, &offered);
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    let digest = pending.offer().review_digest();
    let accepted = inbox.approve(pending, digest, NOW).unwrap();
    outgoing
        .accept(&authenticated(b, a, &accepted), NOW)
        .unwrap();
    accepted
}

fn committed_fixture(
    inbox: &mut CompanionInbox,
    a: &mut PairingOutcome,
    b: &mut PairingOutcome,
    bytes: &[u8],
) -> sage_companion::TransferOffer {
    let cap = authenticated(b, a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut outgoing) = file_transfer(bytes, &cap, a, b);
    let offer = outgoing.offer().clone();
    admit(inbox, &mut outgoing, a, b);
    loop {
        let packet = outgoing.next_packet(NOW).unwrap();
        if let ReceiverUpdate::Completed { reply, .. } =
            inbox.receive(authenticated(a, b, &packet), NOW).unwrap()
        {
            outgoing
                .verify_receipt(&authenticated(b, a, &reply))
                .unwrap();
            return offer;
        }
    }
}

#[test]
fn received_removal_restore_and_permanent_purge_require_exact_review_and_keep_replay_fences() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let bytes = b"inbox fixture";
    let policy = InboxPolicy {
        maximum_inbox_bytes: bytes.len() as u64,
        ..InboxPolicy::default()
    };
    let mut inbox = open_inbox(root.path(), b.local_peer_id, policy.clone());
    let offer = committed_fixture(&mut inbox, &mut a, &mut b, bytes);
    let id = offer.id();
    let digest = offer.review_digest();
    let first = inbox.received_page(None, None).unwrap();
    assert!(matches!(
        inbox.set_received_removed(id, [0; 32], false, true),
        Err(CompanionError::InboxChanged)
    ));
    assert!(
        matches!(
            inbox.purge_received(id, digest),
            Err(CompanionError::InboxChanged)
        ),
        "only removed items can be permanently deleted"
    );
    inbox.set_received_removed(id, digest, false, true).unwrap();
    assert_eq!(inbox.received_page(None, None).unwrap().total_items, 0);
    let removed = inbox.received_page_for(true, None, None).unwrap();
    assert!(removed.removed);
    assert_eq!(removed.total_items, 1);
    assert_eq!(removed.stored_bytes, bytes.len() as u64);
    assert_ne!(removed.revision, first.revision);
    assert!(inbox.open_received(id).is_err());
    assert!(matches!(
        inbox.set_received_removed(id, digest, false, true),
        Err(CompanionError::InboxChanged)
    ));
    let cap = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_next_source, mut next) = file_transfer(bytes, &cap, &a, &b);
    let offered = next.offer_packet(NOW).unwrap();
    let pending = inbox
        .inspect_offer(
            &authenticated(&mut a, &mut b, &offered),
            a.local_peer_id,
            NOW,
        )
        .unwrap();
    assert!(
        matches!(
            inbox.approve(pending, next.offer().review_digest(), NOW),
            Err(CompanionError::QuotaExceeded)
        ),
        "Recently Deleted still occupies quota"
    );
    drop(inbox);
    let mut inbox = open_inbox(root.path(), b.local_peer_id, policy);
    assert_eq!(
        inbox.received_page_for(true, None, None).unwrap().revision,
        removed.revision
    );
    inbox.set_received_removed(id, digest, true, false).unwrap();
    let mut restored = Vec::new();
    inbox
        .open_received(id)
        .unwrap()
        .into_file()
        .read_to_end(&mut restored)
        .unwrap();
    assert_eq!(restored, bytes);
    inbox.set_received_removed(id, digest, false, true).unwrap();
    assert!(matches!(
        inbox.purge_received(id, [0; 32]),
        Err(CompanionError::InboxChanged)
    ));
    inbox.purge_received(id, digest).unwrap();
    assert_eq!(
        inbox
            .received_page_for(true, None, None)
            .unwrap()
            .total_items,
        0
    );
    let directory = id
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let files = fs::read_dir(root.path().join(directory))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(files, [std::ffi::OsString::from("purged")]);
    assert!(inbox.open_received(id).is_err());
    drop(inbox);
    let mut inbox = open_inbox(
        root.path(),
        b.local_peer_id,
        InboxPolicy {
            maximum_inbox_bytes: bytes.len() as u64,
            ..InboxPolicy::default()
        },
    );
    let cap = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut replacement) = file_transfer(bytes, &cap, &a, &b);
    let mut reused = Packet::Offer(replacement.offer().clone())
        .encode()
        .unwrap()
        .to_vec();
    let positions = reused
        .windows(16)
        .enumerate()
        .filter(|(_, window)| *window == replacement.offer().id().as_bytes())
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    assert_eq!(positions.len(), 1);
    reused[positions[0]..positions[0] + 16].copy_from_slice(id.as_bytes());
    let packet = Packet::decode(&reused).unwrap();
    assert!(
        matches!(
            inbox.inspect_offer(
                &authenticated(&mut a, &mut b, &packet),
                a.local_peer_id,
                NOW
            ),
            Err(CompanionError::Replay)
        ),
        "purge cannot make an admitted ID reusable, even with fresh capabilities"
    );
    admit(&mut inbox, &mut replacement, &mut a, &mut b);
    inbox.abort_all().unwrap();
    inbox.stop_handle().request_stop();
    assert!(matches!(
        inbox.purge_received(id, digest),
        Err(CompanionError::Cancelled)
    ));
}

#[test]
fn purge_recovery_child() {
    let Some(path) = std::env::var_os("SAGE_COMPANION_PURGE_ROOT") else {
        return;
    };
    let stage: usize = std::env::var("SAGE_COMPANION_PURGE_STAGE")
        .unwrap()
        .parse()
        .unwrap();
    let root = Path::new(&path);
    let (mut a, mut b) = channels();
    let mut inbox = open_inbox(root, b.local_peer_id, InboxPolicy::default());
    let offer = committed_fixture(&mut inbox, &mut a, &mut b, b"purge recovery fixture");
    inbox
        .set_received_removed(offer.id(), offer.review_digest(), false, true)
        .unwrap();
    let name = offer
        .id()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let record = root.join(name);
    // Reproduce each durable state following the real purge-intent write.
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut intent = options.open(record.join("purged")).unwrap();
    intent.write_all(&[1]).unwrap();
    intent.sync_all().unwrap();
    File::open(&record).unwrap().sync_all().unwrap();
    for name in ["content", "offer", "permit", "committed", "removed"]
        .into_iter()
        .take(stage)
    {
        fs::remove_file(record.join(name)).unwrap();
    }
    File::open(&record).unwrap().sync_all().unwrap();
    std::process::exit(79);
}

#[cfg(unix)]
#[test]
fn maintenance_refuses_symlinks_and_malformed_intents_without_erasing_unreviewed_content() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let offer = committed_fixture(&mut inbox, &mut a, &mut b, b"keep this fixture");
    inbox
        .set_received_removed(offer.id(), offer.review_digest(), false, true)
        .unwrap();
    let name = offer
        .id()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let record = root.path().join(name);
    let mut outside = tempfile::NamedTempFile::new().unwrap();
    outside.write_all(b"outside fixture stays intact").unwrap();
    fs::remove_file(record.join("content")).unwrap();
    symlink(outside.path(), record.join("content")).unwrap();
    assert!(
        inbox
            .purge_received(offer.id(), offer.review_digest())
            .is_err()
    );
    assert!(!record.join("purged").exists());
    assert_eq!(
        fs::read(outside.path()).unwrap(),
        b"outside fixture stays intact"
    );
    drop(inbox);
    fs::write(record.join("purged"), [1]).unwrap();
    fs::set_permissions(record.join("purged"), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        CompanionInbox::open(
            Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap(),
            b.local_peer_id,
            InboxPolicy::default()
        )
        .is_err()
    );
    assert_eq!(
        fs::read(outside.path()).unwrap(),
        b"outside fixture stays intact"
    );

    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let offer = committed_fixture(&mut inbox, &mut a, &mut b, b"preserve uncertain data");
    inbox
        .set_received_removed(offer.id(), offer.review_digest(), false, true)
        .unwrap();
    let name = offer
        .id()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let record = root.path().join(name);
    drop(inbox);
    fs::write(record.join("purged"), [0]).unwrap();
    fs::set_permissions(record.join("purged"), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        CompanionInbox::open(
            Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap(),
            b.local_peer_id,
            InboxPolicy::default()
        )
        .is_err()
    );
    assert_eq!(
        fs::read(record.join("content")).unwrap(),
        b"preserve uncertain data"
    );
}

#[test]
fn process_exit_settles_each_purge_state_without_restoring_or_replaying_deleted_content() {
    for stage in 0..=5 {
        let root = private_fixture_root();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "purge_recovery_child"])
            .env("SAGE_COMPANION_PURGE_ROOT", root.path())
            .env("SAGE_COMPANION_PURGE_STAGE", stage.to_string())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(79));
        let (_, b) = channels();
        let inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
        assert_eq!(inbox.received_page(None, None).unwrap().total_items, 0);
        assert_eq!(
            inbox
                .received_page_for(true, None, None)
                .unwrap()
                .total_items,
            0
        );
        for record in fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
        {
            assert_eq!(
                fs::read_dir(record)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>(),
                [std::ffi::OsString::from("purged")]
            );
        }
    }
}

#[test]
fn received_pages_survive_restart_and_fence_changes_without_claiming_fresh_content_readback() {
    fn receive_link(
        inbox: &mut CompanionInbox,
        a: &mut PairingOutcome,
        b: &mut PairingOutcome,
        index: usize,
    ) {
        let cap = authenticated(b, a, &inbox.capabilities_packet(NOW).unwrap());
        let mut outgoing = OutgoingTransfer::prepare_https_link(
            &format!("https://example.com/?item={index}"),
            &cap,
            a.local_peer_id,
            b.local_peer_id,
            NOW,
            LIFETIME,
        )
        .unwrap();
        admit(inbox, &mut outgoing, a, b);
        loop {
            let packet = outgoing.next_packet(NOW).unwrap();
            if let ReceiverUpdate::Completed { reply, .. } =
                inbox.receive(authenticated(a, b, &packet), NOW).unwrap()
            {
                outgoing
                    .verify_receipt(&authenticated(b, a, &reply))
                    .unwrap();
                break;
            }
        }
    }
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let empty = inbox.received_page(None, None).unwrap();
    assert_eq!(empty.total_items, 0);
    assert!(empty.items.is_empty() && empty.next_after.is_none());
    for index in 0..17 {
        receive_link(&mut inbox, &mut a, &mut b, index);
    }
    let first = inbox.received_page(None, None).unwrap();
    assert_eq!(first.items.len(), sage_companion::RECEIVED_PAGE_SIZE);
    assert_eq!(first.total_items, 17);
    assert_eq!(first.next_after, first.items.last().map(|offer| offer.id()));
    assert!(
        first
            .items
            .windows(2)
            .all(|items| items[0].id() < items[1].id())
    );
    let second = inbox
        .received_page(first.next_after, Some(first.revision))
        .unwrap();
    assert_eq!(second.items.len(), 1);
    assert!(second.next_after.is_none());
    assert_eq!(second.revision, first.revision);
    assert_eq!(
        inbox
            .received_page(None, Some(first.revision))
            .unwrap()
            .items[0]
            .id(),
        first.items[0].id()
    );
    assert_eq!(
        first.stored_bytes,
        inbox
            .received_offers()
            .map(|offer| offer.size_bytes())
            .sum::<u64>()
    );
    assert!(matches!(
        inbox.received_page(first.next_after, None),
        Err(CompanionError::InvalidMessage)
    ));
    drop(inbox);
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    assert_eq!(
        inbox.received_page(None, None).unwrap().revision,
        first.revision
    );
    assert_eq!(
        inbox
            .received_page(first.next_after, Some(first.revision))
            .unwrap()
            .items[0]
            .id(),
        second.items[0].id()
    );
    receive_link(&mut inbox, &mut a, &mut b, 17);
    assert!(matches!(
        inbox.received_page(first.next_after, Some(first.revision)),
        Err(CompanionError::InboxChanged)
    ));
    let fresh = inbox.received_page(None, None).unwrap();
    assert_eq!(fresh.total_items, 18);
    assert_ne!(fresh.revision, first.revision);
    let damaged = fresh.items[0].id();
    let directory = damaged
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let content = root.path().join(directory).join("content");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&content, fs::Permissions::from_mode(0o600)).unwrap();
    }
    fs::write(content, b"corrupt").unwrap();
    assert!(
        inbox.open_received(damaged).is_err(),
        "opening still requires fresh readback after a metadata listing"
    );
}

#[test]
fn file_release_requires_exact_review_and_receipt_follows_persisted_readback() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let bytes: Vec<u8> = (0..MAX_CHUNK_BYTES * 3 + 173)
        .map(|i| (i % 251) as u8)
        .collect();
    let (_source, mut outgoing) = file_transfer(&bytes, &caps, &a, &b);
    assert!(matches!(
        outgoing.next_packet(NOW),
        Err(CompanionError::InvalidState)
    ));
    let offer = outgoing.offer_packet(NOW).unwrap();
    let id = outgoing.offer().id();
    let message = authenticated(&mut a, &mut b, &offer);
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    assert_eq!(pending.offer().kind(), ContentKind::File);
    assert_eq!(
        fs::read_dir(root.path()).unwrap().count(),
        1,
        "inspection creates no content or consent"
    );
    assert!(matches!(
        inbox.approve(pending, [1; 32], NOW),
        Err(CompanionError::InvalidMessage)
    ));
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    let accepted = inbox
        .approve(pending, outgoing.offer().review_digest(), NOW)
        .unwrap();
    outgoing
        .accept(&authenticated(&mut b, &mut a, &accepted), NOW)
        .unwrap();
    assert!(inbox.open_received(id).is_err());
    let mut chunks = 0;
    let (item, receipt) = loop {
        let packet = outgoing.next_packet(NOW).unwrap();
        let update = inbox
            .receive(authenticated(&mut a, &mut b, &packet), NOW)
            .unwrap();
        match update {
            ReceiverUpdate::Progress {
                received_bytes,
                total_bytes,
                ..
            } => {
                chunks += 1;
                assert!(received_bytes <= total_bytes);
                assert!(inbox.open_received(id).is_err());
            }
            ReceiverUpdate::Completed { item, reply } => break (item, reply),
            _ => panic!("unexpected transfer settlement"),
        }
    };
    assert_eq!(chunks, 4);
    let mut readback = Vec::new();
    item.into_file().read_to_end(&mut readback).unwrap();
    assert_eq!(readback, bytes);
    let verified = outgoing
        .verify_receipt(&authenticated(&mut b, &mut a, &receipt))
        .unwrap();
    assert_eq!(verified.receiver_peer(), b.local_peer_id);
    assert_eq!(verified.receipt().size_bytes(), bytes.len() as u64);
    assert_eq!(
        verified.receipt().content_digest(),
        &<[u8; 32]>::from(Sha256::digest(&bytes))
    );
    assert!(
        outgoing
            .verify_receipt(&authenticated(&mut b, &mut a, &receipt))
            .is_err()
    );
    drop(inbox);
    let reopened = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    assert_eq!(reopened.received_offers().count(), 1);
    let mut readback = Vec::new();
    reopened
        .open_received(id)
        .unwrap()
        .into_file()
        .read_to_end(&mut readback)
        .unwrap();
    assert_eq!(readback, bytes);
}

#[test]
fn cancel_removes_partial_content_and_spent_id_survives_restart() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut outgoing) = file_transfer(&vec![42; MAX_CHUNK_BYTES * 2], &caps, &a, &b);
    let old_id = outgoing.offer().id();
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let first = outgoing.next_packet(NOW).unwrap();
    assert!(matches!(
        inbox
            .receive(authenticated(&mut a, &mut b, &first), NOW)
            .unwrap(),
        ReceiverUpdate::Progress { .. }
    ));
    let cancel = outgoing.cancel_packet().unwrap().unwrap();
    assert!(outgoing.next_packet(NOW).is_err());
    let reply = match inbox
        .receive(authenticated(&mut a, &mut b, &cancel), NOW)
        .unwrap()
    {
        ReceiverUpdate::Cancelled { reply } => reply,
        _ => panic!("not cancelled"),
    };
    assert_eq!(
        outgoing
            .acknowledge_rejection(&authenticated(&mut b, &mut a, &reply))
            .unwrap(),
        Rejection::Cancelled
    );
    assert_eq!(inbox.received_offers().count(), 0);
    drop(inbox);
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let dirs: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(dirs.len(), 1);
    assert_eq!(fs::read_dir(&dirs[0]).unwrap().count(), 0);
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut replay) = file_transfer(b"fresh content", &caps, &a, &b);
    let mut body = replay.offer_packet(NOW).unwrap().encode().unwrap();
    body[7..23].copy_from_slice(old_id.as_bytes());
    let replay = authenticated_bytes(&mut a, &mut b, &body);
    assert!(matches!(
        inbox.inspect_offer(&replay, a.local_peer_id, NOW),
        Err(CompanionError::Replay)
    ));
    assert!(
        inbox
            .receive(authenticated(&mut a, &mut b, &first), NOW)
            .is_err()
    );
}

#[test]
fn independent_disk_readback_rejects_corrupted_partial_and_early_finish() {
    for corrupt_disk in [false, true] {
        let (mut a, mut b) = channels();
        let root = private_fixture_root();
        let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
        let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
        let (_source, mut outgoing) = file_transfer(b"original bytes", &caps, &a, &b);
        let accepted = admit(&mut inbox, &mut outgoing, &mut a, &mut b);
        let mut nonce = [0; 16];
        nonce.copy_from_slice(&accepted.encode().unwrap()[55..71]);
        if corrupt_disk {
            let chunk = outgoing.next_packet(NOW).unwrap();
            inbox
                .receive(authenticated(&mut a, &mut b, &chunk), NOW)
                .unwrap();
            let entry = fs::read_dir(root.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.is_dir())
                .unwrap();
            let mut partial = File::options()
                .write(true)
                .open(entry.join("partial"))
                .unwrap();
            partial.write_all(b"modified bytes").unwrap();
        }
        let finish = Packet::Finish {
            id: outgoing.offer().id(),
            nonce,
        };
        assert!(matches!(
            inbox.receive(authenticated(&mut a, &mut b, &finish), NOW),
            Err(CompanionError::ContentMismatch)
        ));
        assert_eq!(inbox.received_offers().count(), 0);
        for entry in fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
        {
            assert_eq!(fs::read_dir(entry).unwrap().count(), 0);
        }
    }
}

#[test]
fn changed_source_never_gets_finish_and_wrong_receipt_never_proves_delivery() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (mut source, mut outgoing) = file_transfer(b"first payload", &caps, &a, &b);
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    source.seek(SeekFrom::Start(0)).unwrap();
    source.write_all(b"other payload").unwrap();
    let chunk = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    assert!(matches!(
        outgoing.next_packet(NOW),
        Err(CompanionError::SourceChanged)
    ));
    inbox.abort_peer(a.local_peer_id).unwrap();
    let (_source, mut good) = file_transfer(b"valid payload", &caps, &a, &b);
    admit(&mut inbox, &mut good, &mut a, &mut b);
    let chunk = good.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    let finish = good.next_packet(NOW).unwrap();
    let receipt = match inbox
        .receive(authenticated(&mut a, &mut b, &finish), NOW)
        .unwrap()
    {
        ReceiverUpdate::Completed { reply, .. } => reply,
        _ => panic!("no complete payload"),
    };
    let mut wrong = receipt.encode().unwrap();
    wrong[71..79].copy_from_slice(&1_u64.to_be_bytes());
    assert!(matches!(
        good.verify_receipt(&authenticated_bytes(&mut b, &mut a, &wrong)),
        Err(CompanionError::ContentMismatch)
    ));
    let cancel = good.cancel_packet().unwrap().unwrap();
    let reply = match inbox
        .receive(authenticated(&mut a, &mut b, &cancel), NOW)
        .unwrap()
    {
        ReceiverUpdate::AlreadyCommitted { reply } => reply,
        _ => panic!("late cancel cannot erase a committed item"),
    };
    good.verify_receipt(&authenticated(&mut b, &mut a, &reply))
        .unwrap();
}

#[test]
fn identity_capability_nonce_order_expiry_and_quotas_are_independent_gates() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let policy = InboxPolicy {
        maximum_inbox_bytes: 4,
        maximum_active_transfers: 1,
        maximum_records: 2,
        ..InboxPolicy::default()
    };
    let mut inbox = open_inbox(root.path(), b.local_peer_id, policy.clone());
    assert!(matches!(
        CompanionInbox::open(
            Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap(),
            b.local_peer_id,
            policy.clone()
        ),
        Err(CompanionError::InboxInUse)
    ));
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut large) = file_transfer(b"too large", &caps, &a, &b);
    let message = authenticated(&mut a, &mut b, &large.offer_packet(NOW).unwrap());
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    assert!(matches!(
        inbox.approve(pending, large.offer().review_digest(), NOW),
        Err(CompanionError::QuotaExceeded)
    ));
    let (_source, mut small) = file_transfer(b"1234", &caps, &a, &b);
    let accepted = admit(&mut inbox, &mut small, &mut a, &mut b);
    let (_source, mut another) = file_transfer(b"", &caps, &a, &b);
    let message = authenticated(&mut a, &mut b, &another.offer_packet(NOW).unwrap());
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    assert!(matches!(
        inbox.approve(pending, another.offer().review_digest(), NOW),
        Err(CompanionError::QuotaExceeded)
    ));
    let expired = inbox.expire(NOW + 121).unwrap();
    assert_eq!(expired.len(), 1);
    let chunk = small.next_packet(NOW).unwrap();
    assert!(
        inbox
            .receive(authenticated(&mut a, &mut b, &chunk), NOW)
            .is_err()
    );
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    let accepted_second = inbox
        .approve(pending, another.offer().review_digest(), NOW)
        .unwrap();
    another
        .accept(&authenticated(&mut b, &mut a, &accepted_second), NOW)
        .unwrap();
    let finish = another.next_packet(NOW).unwrap();
    assert!(matches!(
        inbox
            .receive(authenticated(&mut a, &mut b, &finish), NOW)
            .unwrap(),
        ReceiverUpdate::Completed { .. }
    ));
    let (_source, mut full) = file_transfer(b"", &caps, &a, &b);
    let msg = authenticated(&mut a, &mut b, &full.offer_packet(NOW).unwrap());
    let pending = inbox.inspect_offer(&msg, a.local_peer_id, NOW).unwrap();
    assert!(matches!(
        inbox.approve(pending, full.offer().review_digest(), NOW),
        Err(CompanionError::QuotaExceeded)
    ));
    let (mut outsider, mut outsider_to_b) = channels_with_seeds(23, 19);
    let outsider_offer = authenticated(
        &mut outsider,
        &mut outsider_to_b,
        &Packet::decode(&message.packet().encode().unwrap()).unwrap(),
    );
    assert!(matches!(
        inbox.inspect_offer(&outsider_offer, a.local_peer_id, NOW),
        Err(CompanionError::UnexpectedPeer)
    ));
    assert!(
        OutgoingTransfer::prepare_https_link(
            "https://example.com",
            &caps,
            a.local_peer_id,
            b.local_peer_id,
            NOW + 31,
            LIFETIME
        )
        .is_err()
    );
    let old_offer = Packet::decode(&message.packet().encode().unwrap()).unwrap();
    drop(inbox);
    let inbox = open_inbox(root.path(), b.local_peer_id, policy);
    assert!(matches!(
        inbox.inspect_offer(
            &authenticated(&mut a, &mut b, &old_offer),
            a.local_peer_id,
            NOW
        ),
        Err(CompanionError::Expired)
    ));
    let wrong_local = DeviceIdentity::from_seed([51; 32]).peer_id();
    drop(inbox);
    assert!(matches!(
        CompanionInbox::open(
            Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap(),
            wrong_local,
            InboxPolicy::default()
        ),
        Err(CompanionError::InboxUnavailable)
    ));
    assert!(matches!(accepted, Packet::Accepted(_)));
}

#[test]
fn out_of_order_chunk_aborts_without_a_receipt() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut outgoing) = file_transfer(&vec![3; MAX_CHUNK_BYTES * 2], &caps, &a, &b);
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let _first = outgoing.next_packet(NOW).unwrap();
    let second = outgoing.next_packet(NOW).unwrap();
    assert!(matches!(
        inbox.receive(authenticated(&mut a, &mut b, &second), NOW),
        Err(CompanionError::ContentMismatch)
    ));
    assert_eq!(inbox.received_offers().count(), 0);
}

#[test]
fn receiver_decline_releases_no_content_and_sender_cannot_continue() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let mut outgoing = OutgoingTransfer::prepare_https_link(
        "https://example.com",
        &caps,
        a.local_peer_id,
        b.local_peer_id,
        NOW,
        LIFETIME,
    )
    .unwrap();
    let offered = outgoing.offer_packet(NOW).unwrap();
    let message = authenticated(&mut a, &mut b, &offered);
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    let rejection = pending.decline();
    assert_eq!(
        outgoing
            .acknowledge_rejection(&authenticated(&mut b, &mut a, &rejection))
            .unwrap(),
        Rejection::Declined
    );
    assert!(outgoing.next_packet(NOW).is_err());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    assert_eq!(inbox.received_offers().count(), 0);
}

#[test]
fn committed_bytes_still_consume_quota_after_restart() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let policy = InboxPolicy {
        maximum_inbox_bytes: 4,
        ..InboxPolicy::default()
    };
    let mut inbox = open_inbox(root.path(), b.local_peer_id, policy.clone());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut outgoing) = file_transfer(b"1234", &caps, &a, &b);
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let chunk = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    let finish = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &finish), NOW)
        .unwrap();
    drop(inbox);
    let mut inbox = open_inbox(root.path(), b.local_peer_id, policy);
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut second) = file_transfer(b"x", &caps, &a, &b);
    let offer = second.offer_packet(NOW).unwrap();
    let message = authenticated(&mut a, &mut b, &offer);
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    assert!(matches!(
        inbox.approve(pending, second.offer().review_digest(), NOW),
        Err(CompanionError::QuotaExceeded)
    ));
    assert_eq!(inbox.received_offers().count(), 1);
}

#[test]
fn links_are_data_and_invalid_schemes_credentials_and_control_characters_fail_closed() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    for link in [
        "",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "http://example.com",
        "https://user:secret@example.com",
        "https://@example.com",
        "https://example.com\n",
        "https://example.com/a b",
        " https://example.com",
    ] {
        assert!(
            OutgoingTransfer::prepare_https_link(
                link,
                &caps,
                a.local_peer_id,
                b.local_peer_id,
                NOW,
                LIFETIME
            )
            .is_err()
        );
    }
    for label in [
        "../report.pdf",
        "/report.pdf",
        "..",
        "report\n.txt",
        "report\\x",
    ] {
        let fixture = source(b"text");
        assert!(
            OutgoingTransfer::prepare_file(
                fixture.reopen().unwrap(),
                label.into(),
                &caps,
                a.local_peer_id,
                b.local_peer_id,
                NOW,
                LIFETIME
            )
            .is_err()
        );
    }
    let mut outgoing = OutgoingTransfer::prepare_https_link(
        "https://example.com/?command=untrusted",
        &caps,
        a.local_peer_id,
        b.local_peer_id,
        NOW,
        LIFETIME,
    )
    .unwrap();
    let body = outgoing.offer_packet(NOW).unwrap().encode().unwrap();
    for end in 0..body.len() {
        assert!(Packet::decode(&body[..end]).is_err());
    }
    let mut trailing = body.to_vec();
    trailing.push(0);
    assert!(Packet::decode(&trailing).is_err());
    let mut version = body.to_vec();
    version[5] = 2;
    assert!(Packet::decode(&version).is_err());
    let mut unknown = body.to_vec();
    unknown[6] = 255;
    assert!(Packet::decode(&unknown).is_err());
    assert!(Packet::decode(&vec![0; MAX_CHUNK_BYTES + 65]).is_err());
    let frame = a.channel.seal(PeerMessageKind::Artifact, &body).unwrap();
    assert!(
        AuthenticatedPacket::from_message(b.channel.open_authenticated(&frame).unwrap()).is_err()
    );
    assert!(!format!("{:?}", Packet::decode(&body).unwrap()).contains("untrusted"));
}

#[test]
fn crash_child() {
    let Some(path) = std::env::var_os("SAGE_COMPANION_CRASH_FIXTURE") else {
        return;
    };
    let (mut a, mut b) = channels();
    let mut inbox = open_inbox(Path::new(&path), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let mut source = tempfile::tempfile().unwrap();
    source.write_all(b"incomplete harmless fixture").unwrap();
    let mut outgoing = OutgoingTransfer::prepare_file(
        source,
        "incomplete.txt".into(),
        &caps,
        a.local_peer_id,
        b.local_peer_id,
        NOW,
        LIFETIME,
    )
    .unwrap();
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let chunk = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    // Deliberately skip destructors to qualify recovery rather than RAII alone.
    std::process::exit(0);
}

#[test]
fn process_exit_recovery_discards_partial_but_retains_admission_tombstone() {
    let root = private_fixture_root();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture"])
        .env("SAGE_COMPANION_CRASH_FIXTURE", root.path())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let dir = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    assert!(dir.join("partial").exists());
    let (_, b) = channels();
    let inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    assert_eq!(inbox.received_offers().count(), 0);
    assert!(dir.is_dir());
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn recovery_rejects_symlinked_records_without_touching_outside_files() {
    use std::os::unix::fs::symlink;
    let root = private_fixture_root();
    let outside = source(b"keep this fixture");
    let dir = root.path().join("01010101010101010101010101010101");
    fs::create_dir(&dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(outside.path(), dir.join("partial")).unwrap();
    let (_, b) = channels();
    assert!(
        CompanionInbox::open(
            Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap(),
            b.local_peer_id,
            InboxPolicy::default()
        )
        .is_err()
    );
    assert_eq!(fs::read(outside.path()).unwrap(), b"keep this fixture");
    assert!(dir.join("partial").is_symlink());
}

#[tokio::test]
async fn real_loopback_tcp_pairing_transfers_link_and_file_and_correlates_receiver_receipts() {
    use sage_peer::{pair_as_initiator, pair_as_responder, split_secure_stream};
    use tokio::net::{TcpListener, TcpStream};
    let local_a = DeviceIdentity::from_seed([7; 32]);
    let local_b = DeviceIdentity::from_seed([19; 32]);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let deadline = Duration::from_secs(5);
    let (qr, pending) = create_pairing_invitation(&local_b, now, LIFETIME).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    // Approval callbacks are explicit test fixtures, not native user acceptance.
    let (receiver, sender) = tokio::join!(
        pair_as_initiator(server, pending, &local_b, deadline, |_, _| async { true }),
        pair_as_responder(
            client,
            qr,
            &local_a,
            deadline,
            |_| async { true },
            |_, _| async { true }
        ),
    );
    let receiver = receiver.unwrap();
    let sender = sender.unwrap();
    let (mut rw, mut rr) = split_secure_stream(receiver.stream, receiver.outcome.channel);
    let (mut sw, mut sr) = split_secure_stream(sender.stream, sender.outcome.channel);
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), local_b.peer_id(), InboxPolicy::default());
    let cap_packet = inbox.capabilities_packet(now).unwrap();
    let (_, caps) = tokio::try_join!(
        send_packet(&mut rw, &cap_packet, deadline),
        receive_packet(&mut sr, deadline)
    )
    .unwrap();
    let link = "https://example.com/?source=companion-check";
    let mut outgoing = OutgoingTransfer::prepare_https_link(
        link,
        &caps,
        local_a.peer_id(),
        local_b.peer_id(),
        now,
        LIFETIME,
    )
    .unwrap();
    let offer = outgoing.offer_packet(now).unwrap();
    let (_, message) = tokio::try_join!(
        send_packet(&mut sw, &offer, deadline),
        receive_packet(&mut rr, deadline)
    )
    .unwrap();
    let pending = inbox
        .inspect_offer(&message, local_a.peer_id(), now)
        .unwrap();
    let accepted = inbox
        .approve(pending, outgoing.offer().review_digest(), now)
        .unwrap();
    let (_, acceptance) = tokio::try_join!(
        send_packet(&mut rw, &accepted, deadline),
        receive_packet(&mut sr, deadline)
    )
    .unwrap();
    outgoing.accept(&acceptance, now).unwrap();
    let receipt = loop {
        let packet = outgoing.next_packet(now).unwrap();
        let (_, message) = tokio::try_join!(
            send_packet(&mut sw, &packet, deadline),
            receive_packet(&mut rr, deadline)
        )
        .unwrap();
        match inbox.receive(message, now).unwrap() {
            ReceiverUpdate::Completed { mut item, reply } => {
                assert_eq!(&*item.https_link().unwrap(), link);
                break reply;
            }
            ReceiverUpdate::Progress { .. } => (),
            _ => panic!("unexpected settlement"),
        }
    };
    let (_, message) = tokio::try_join!(
        send_packet(&mut rw, &receipt, deadline),
        receive_packet(&mut sr, deadline)
    )
    .unwrap();
    let delivery = outgoing.verify_receipt(&message).unwrap();
    assert_eq!(delivery.receiver_peer(), local_b.peer_id());
    assert_eq!(delivery.receipt().size_bytes(), link.len() as u64);
    // A second, multi-frame file uses this same authenticated connection, so
    // transport sequencing is exercised across independent reviewed transfers.
    let bytes: Vec<_> = (0..MAX_CHUNK_BYTES * 5 + 31)
        .map(|i| (i % 251) as u8)
        .collect();
    let fixture = source(&bytes);
    let mut outgoing = OutgoingTransfer::prepare_file(
        fixture.reopen().unwrap(),
        "shared-content.bin".into(),
        &caps,
        local_a.peer_id(),
        local_b.peer_id(),
        now,
        LIFETIME,
    )
    .unwrap();
    let control = outgoing.stop_handle();
    let offer = outgoing.offer_packet(now).unwrap();
    let (_, message) = tokio::try_join!(
        send_packet_with_control(&mut sw, &offer, deadline, &control),
        receive_packet(&mut rr, deadline)
    )
    .unwrap();
    let pending = inbox
        .inspect_offer(&message, local_a.peer_id(), now)
        .unwrap();
    let accepted = inbox
        .approve(pending, outgoing.offer().review_digest(), now)
        .unwrap();
    let (_, message) = tokio::try_join!(
        send_packet(&mut rw, &accepted, deadline),
        receive_packet(&mut sr, deadline)
    )
    .unwrap();
    outgoing.accept(&message, now).unwrap();
    let receipt = loop {
        let packet = outgoing.next_packet(now).unwrap();
        let (_, message) = tokio::try_join!(
            send_packet_with_control(&mut sw, &packet, deadline, &control),
            receive_packet(&mut rr, deadline)
        )
        .unwrap();
        match inbox.receive(message, now).unwrap() {
            ReceiverUpdate::Completed { item, reply } => {
                let mut received = Vec::new();
                item.into_file().read_to_end(&mut received).unwrap();
                assert_eq!(received, bytes);
                break reply;
            }
            ReceiverUpdate::Progress { .. } => (),
            _ => panic!("unexpected file settlement"),
        }
    };
    let (_, message) = tokio::try_join!(
        send_packet(&mut rw, &receipt, deadline),
        receive_packet(&mut sr, deadline)
    )
    .unwrap();
    assert_eq!(
        outgoing
            .verify_receipt(&message)
            .unwrap()
            .receipt()
            .size_bytes(),
        bytes.len() as u64
    );
    assert_eq!(inbox.received_offers().count(), 2);
    drop(sw);
    drop(sr);
    assert!(matches!(
        receive_packet(&mut rr, deadline).await,
        Err(CompanionError::UnexpectedEof)
    ));
}

#[test]
fn stop_before_preparation_and_receiver_stop_prevent_release_and_settle_partial_files() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let control = TransferControl::default();
    control.request_stop();
    assert!(matches!(
        OutgoingTransfer::prepare_https_link(
            "https://example.com",
            &caps,
            a.local_peer_id,
            b.local_peer_id,
            NOW,
            TransferOptions {
                lifetime: LIFETIME,
                control
            }
        ),
        Err(CompanionError::Cancelled)
    ));
    let (_source, mut outgoing) = file_transfer(b"prepared harmless data", &caps, &a, &b);
    let accepted = admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let chunk = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    // Even an authenticated peer cannot claim delivery before Finish.
    let mut false_receipt = accepted.encode().unwrap();
    false_receipt[6] = 6;
    false_receipt.extend_from_slice(&outgoing.offer().size_bytes().to_be_bytes());
    false_receipt.extend_from_slice(outgoing.offer().content_digest());
    outgoing.cancel_packet().unwrap();
    assert!(matches!(
        outgoing.verify_receipt(&authenticated_bytes(&mut b, &mut a, &false_receipt)),
        Err(CompanionError::InvalidState)
    ));
    inbox.stop_handle().request_stop();
    assert!(matches!(
        inbox.receive(authenticated(&mut a, &mut b, &chunk), NOW),
        Err(CompanionError::Cancelled)
    ));
    assert!(matches!(
        inbox.capabilities_packet(NOW),
        Err(CompanionError::Cancelled)
    ));
    assert_eq!(inbox.abort_all().unwrap().len(), 1);
    for dir in fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
    {
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
    drop(inbox);
    let reopened = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    assert_eq!(reopened.received_offers().count(), 0);
}

#[tokio::test]
async fn stop_during_partial_encrypted_write_poisoned_stream_cannot_be_reused() {
    use tokio::io::AsyncReadExt;
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut outgoing) = file_transfer(&vec![7; MAX_CHUNK_BYTES * 2], &caps, &a, &b);
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let packet = outgoing.next_packet(NOW).unwrap();
    let control = outgoing.stop_handle();
    let (socket, mut remote) = tokio::io::duplex(64);
    let (mut writer, reader) = sage_peer::split_secure_stream(socket, a.channel);
    let stop = async {
        let mut first = [0];
        remote.read_exact(&mut first).await.unwrap();
        control.request_stop();
    };
    let (result, ()) = tokio::join!(
        send_packet_with_control(&mut writer, &packet, Duration::from_secs(5), &control),
        stop
    );
    assert!(matches!(result, Err(CompanionError::Cancelled)));
    assert!(matches!(
        writer
            .send(
                PeerMessageKind::Companion,
                b"no reuse",
                Duration::from_secs(1)
            )
            .await,
        Err(sage_peer::PeerTransportError::Poisoned)
    ));
    assert!(matches!(
        outgoing.next_packet(NOW),
        Err(CompanionError::Cancelled)
    ));
    assert!(outgoing.cancel_packet().unwrap().is_some());
    assert_eq!(inbox.abort_all().unwrap().len(), 1);
    drop(writer);
    drop(reader);
}

#[test]
fn sparse_oversized_files_directories_disabled_capabilities_and_committed_corruption_fail_closed() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let big = source(b"");
    big.as_file().set_len(MAX_FILE_BYTES + 1).unwrap();
    assert!(matches!(
        OutgoingTransfer::prepare_file(
            big.reopen().unwrap(),
            "large.bin".into(),
            &caps,
            a.local_peer_id,
            b.local_peer_id,
            NOW,
            LIFETIME
        ),
        Err(CompanionError::Unsupported)
    ));
    assert!(
        OutgoingTransfer::prepare_file(
            File::open(root.path()).unwrap(),
            "folder".into(),
            &caps,
            a.local_peer_id,
            b.local_peer_id,
            NOW,
            LIFETIME
        )
        .is_err()
    );
    let disabled_root = private_fixture_root();
    let disabled = open_inbox(
        disabled_root.path(),
        b.local_peer_id,
        InboxPolicy {
            accept_files: false,
            accept_https_links: false,
            ..InboxPolicy::default()
        },
    );
    let no_caps = authenticated(&mut b, &mut a, &disabled.capabilities_packet(NOW).unwrap());
    assert!(matches!(
        OutgoingTransfer::prepare_https_link(
            "https://example.com",
            &no_caps,
            a.local_peer_id,
            b.local_peer_id,
            NOW,
            LIFETIME
        ),
        Err(CompanionError::Unsupported)
    ));
    let (_source, mut outgoing) = file_transfer(b"kept received bytes", &caps, &a, &b);
    let id = outgoing.offer().id();
    admit(&mut inbox, &mut outgoing, &mut a, &mut b);
    let chunk = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    let finish = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &finish), NOW)
        .unwrap();
    let dir = fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    let content = dir.join("content");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&content, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut corrupt = File::options().write(true).open(&content).unwrap();
    corrupt.write_all(b"X").unwrap();
    drop(corrupt);
    assert!(matches!(
        inbox.open_received(id),
        Err(CompanionError::ContentMismatch)
    ));
    drop(inbox);
    assert!(matches!(
        CompanionInbox::open(
            Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap(),
            b.local_peer_id,
            InboxPolicy::default()
        ),
        Err(CompanionError::ContentMismatch)
    ));
    assert!(
        content.exists(),
        "corrupt committed content is preserved for explicit recovery, never silently removed"
    );
}

async fn session_event(
    rx: &mut tokio::sync::mpsc::Receiver<sage_companion::SessionEvent>,
    matches: impl Fn(&sage_companion::SessionEvent) -> bool,
) -> sage_companion::SessionEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = rx.recv().await.expect("session event stream ended");
            if matches(&event) {
                return event;
            }
        }
    })
    .await
    .expect("session event did not arrive")
}

#[tokio::test]
async fn session_driver_requires_both_reviews_and_keeps_terminal_receipts_ahead_of_bulk_progress() {
    use sage_companion::{SessionEvent as E, SharedInbox, TransferId, spawn_session};
    let (a, b) = channels();
    let roots = [private_fixture_root(), private_fixture_root()];
    let ai = SharedInbox::new(open_inbox(
        roots[0].path(),
        a.local_peer_id,
        InboxPolicy::default(),
    ));
    let bi = SharedInbox::new(open_inbox(
        roots[1].path(),
        b.local_peer_id,
        InboxPolicy::default(),
    ));
    let (sa, sb) = tokio::io::duplex(MAX_CHUNK_BYTES * 2);
    let (a, mut ae) = spawn_session(
        sage_peer::PairedPeerStream {
            outcome: a,
            stream: sa,
        },
        ai,
    )
    .unwrap();
    let (b, mut be) = spawn_session(
        sage_peer::PairedPeerStream {
            outcome: b,
            stream: sb,
        },
        bi,
    )
    .unwrap();
    session_event(&mut ae, |event| matches!(event, E::Ready { .. })).await;
    session_event(&mut be, |event| matches!(event, E::Ready { .. })).await;
    a.prepare_https_link(
        TransferId::from_bytes([61; 16]).unwrap(),
        "https://example.com".into(),
    )
    .unwrap();
    let offer = match session_event(&mut ae, |event| matches!(event, E::Prepared { .. })).await {
        E::Prepared { offer, .. } => offer,
        _ => unreachable!(),
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(30), be.recv())
            .await
            .is_err(),
        "preparation alone must not disclose even an offer"
    );
    a.approve_send(offer.id(), [5; 32]).unwrap();
    session_event(&mut ae, |event| matches!(event, E::CommandFailed { .. })).await;
    a.approve_send(offer.id(), offer.review_digest()).unwrap();
    let incoming =
        match session_event(&mut be, |event| matches!(event, E::IncomingOffer { .. })).await {
            E::IncomingOffer { offer } => offer,
            _ => unreachable!(),
        };
    assert_eq!(incoming.id(), offer.id());
    assert_eq!(fs::read_dir(roots[1].path()).unwrap().count(), 1);
    b.review_receive(incoming.id(), incoming.review_digest(), false)
        .unwrap();
    session_event(&mut ae, |event| {
        matches!(
            event,
            E::Rejected {
                reason: Rejection::Declined,
                ..
            }
        )
    })
    .await;
    session_event(&mut be, |event| {
        matches!(
            event,
            E::Rejected {
                reason: Rejection::Declined,
                ..
            }
        )
    })
    .await;
    let data: Vec<u8> = (0..MAX_CHUNK_BYTES * 128 + 11)
        .map(|i| (i % 251) as u8)
        .collect();
    let fixture = source(&data);
    a.prepare_file(
        TransferId::from_bytes([62; 16]).unwrap(),
        fixture.reopen().unwrap(),
        "selected.bin".into(),
    )
    .unwrap();
    let offer = match session_event(&mut ae, |event| matches!(event, E::Prepared { .. })).await {
        E::Prepared { offer, .. } => offer,
        _ => unreachable!(),
    };
    a.approve_send(offer.id(), offer.review_digest()).unwrap();
    session_event(&mut be, |event| matches!(event, E::IncomingOffer { .. })).await;
    b.review_receive(offer.id(), [0; 32], true).unwrap();
    session_event(&mut be, |event| matches!(event, E::CommandFailed { .. })).await;
    b.review_receive(offer.id(), offer.review_digest(), true)
        .unwrap();
    session_event(&mut be, |event| matches!(event, E::Received { .. })).await;
    // Intentionally leave the sender event queue unread during the entire bulk
    // transfer. Coalesced progress must still leave room for its exact receipt.
    let receipt = match session_event(&mut ae, |event| matches!(event, E::Delivered { .. })).await {
        E::Delivered { receipt } => receipt,
        _ => unreachable!(),
    };
    assert_eq!(
        receipt.content_digest(),
        &<[u8; 32]>::from(Sha256::digest(&data))
    );
    let received = fs::read_dir(roots[1].path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap()
        .join("content");
    assert_eq!(fs::read(received).unwrap(), data);
    a.disconnect();
    tokio::time::timeout(Duration::from_secs(5), a.closed())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), b.closed())
        .await
        .unwrap();
    let closed = session_event(&mut ae, |event| matches!(event, E::Closed { .. })).await;
    assert!(
        matches!(closed,E::Closed{cleanup_verified:true,uncertain_outgoing,..}if uncertain_outgoing.is_empty())
    );
}

#[tokio::test]
async fn reviewed_send_rejects_changed_bytes_before_offer_and_keeps_stop_local() {
    use sage_companion::{
        ReviewedContent, SessionEvent as E, ShareSource, SharedInbox, TransferId, spawn_session,
    };
    let (a, b) = channels();
    let roots = [private_fixture_root(), private_fixture_root()];
    let ai = SharedInbox::new(open_inbox(
        roots[0].path(),
        a.local_peer_id,
        InboxPolicy::default(),
    ));
    let bi = SharedInbox::new(open_inbox(
        roots[1].path(),
        b.local_peer_id,
        InboxPolicy::default(),
    ));
    let (sa, sb) = tokio::io::duplex(MAX_CHUNK_BYTES * 2);
    let (a, mut ae) = spawn_session(
        sage_peer::PairedPeerStream {
            outcome: a,
            stream: sa,
        },
        ai,
    )
    .unwrap();
    let (b, mut be) = spawn_session(
        sage_peer::PairedPeerStream {
            outcome: b,
            stream: sb,
        },
        bi.clone(),
    )
    .unwrap();
    session_event(&mut ae, |event| matches!(event, E::Ready { .. })).await;
    session_event(&mut be, |event| matches!(event, E::Ready { .. })).await;
    let link = "https://example.com/reviewed";
    let request = |index| TransferId::from_bytes([index; 16]).unwrap();
    let wrong = a
        .send_reviewed(
            request(1),
            ShareSource::Link(link.into()),
            ReviewedContent {
                bytes: link.len() as u64,
                sha256: [0; 32],
            },
        )
        .unwrap();
    assert!(matches!(
        wrong.delivery().await,
        Err(CompanionError::SourceChanged)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(40), be.recv())
            .await
            .is_err()
    );

    let authorised = a
        .send_reviewed(
            request(2),
            ShareSource::Link(link.into()),
            ReviewedContent {
                bytes: link.len() as u64,
                sha256: Sha256::digest(link.as_bytes()).into(),
            },
        )
        .unwrap();
    let incoming = session_event(&mut be, |event| matches!(event, E::IncomingOffer { .. })).await;
    let E::IncomingOffer { offer } = incoming else {
        unreachable!()
    };
    drop(authorised);
    // The pending receiver review has released no content. Stopping its
    // sender leaves the same session usable by the other host scope.
    let manual = request(3);
    a.prepare_https_link(manual, "https://example.com/manual".into())
        .unwrap();
    let manual = session_event(&mut ae, |event| matches!(event, E::Prepared { .. })).await;
    assert!(matches!(manual, E::Prepared { .. }));
    assert!(bi.open_received(offer.id()).await.is_err());
    a.disconnect();
    tokio::time::timeout(Duration::from_secs(5), b.closed())
        .await
        .unwrap();
}

#[tokio::test]
async fn profile_stop_reaches_session_children_and_unapproved_transfer_stays_uncertain() {
    use sage_companion::{SessionEvent as E, SharedInbox, TransferId, spawn_session};
    let (a, b) = channels();
    let roots = [private_fixture_root(), private_fixture_root()];
    let ai = SharedInbox::new(open_inbox(
        roots[0].path(),
        a.local_peer_id,
        InboxPolicy::default(),
    ));
    let bi = SharedInbox::new(open_inbox(
        roots[1].path(),
        b.local_peer_id,
        InboxPolicy::default(),
    ));
    let receiver_stop = bi.stop_handle();
    let (sa, sb) = tokio::io::duplex(MAX_CHUNK_BYTES * 2);
    let (a, mut ae) = spawn_session(
        sage_peer::PairedPeerStream {
            outcome: a,
            stream: sa,
        },
        ai,
    )
    .unwrap();
    let (b, mut be) = spawn_session(
        sage_peer::PairedPeerStream {
            outcome: b,
            stream: sb,
        },
        bi,
    )
    .unwrap();
    session_event(&mut ae, |event| matches!(event, E::Ready { .. })).await;
    session_event(&mut be, |event| matches!(event, E::Ready { .. })).await;
    a.prepare_https_link(
        TransferId::from_bytes([63; 16]).unwrap(),
        "https://example.com".into(),
    )
    .unwrap();
    let offer = match session_event(&mut ae, |event| matches!(event, E::Prepared { .. })).await {
        E::Prepared { offer, .. } => offer,
        _ => unreachable!(),
    };
    a.approve_send(offer.id(), offer.review_digest()).unwrap();
    session_event(&mut be, |event| matches!(event, E::IncomingOffer { .. })).await;
    receiver_stop.request_stop();
    assert!(
        b.review_receive(offer.id(), offer.review_digest(), true)
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(5), b.closed())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), a.closed())
        .await
        .unwrap();
    assert_eq!(fs::read_dir(roots[1].path()).unwrap().count(), 1);
    let closed = session_event(&mut ae, |event| matches!(event, E::Closed { .. })).await;
    assert!(
        matches!(closed,E::Closed{uncertain_outgoing,cleanup_verified:true,..}if uncertain_outgoing==vec![offer.id()])
    );
}

#[test]
fn uncertain_storage_commit_stops_all_profile_descendants_without_a_receipt() {
    let (mut a, mut b) = channels();
    let root = private_fixture_root();
    let mut inbox = open_inbox(root.path(), b.local_peer_id, InboxPolicy::default());
    let first_connection = inbox.stop_handle().child().unwrap();
    let other_connection = inbox.stop_handle().child().unwrap();
    let caps = authenticated(&mut b, &mut a, &inbox.capabilities_packet(NOW).unwrap());
    let (_source, mut outgoing) = file_transfer(b"safe fixture", &caps, &a, &b);
    let offered = outgoing.offer_packet(NOW).unwrap();
    let message = authenticated(&mut a, &mut b, &offered);
    let pending = inbox.inspect_offer(&message, a.local_peer_id, NOW).unwrap();
    let accepted = inbox
        .approve_with_control(
            pending,
            outgoing.offer().review_digest(),
            NOW,
            first_connection.child().unwrap(),
        )
        .unwrap();
    outgoing
        .accept(&authenticated(&mut b, &mut a, &accepted), NOW)
        .unwrap();
    let chunk = outgoing.next_packet(NOW).unwrap();
    inbox
        .receive(authenticated(&mut a, &mut b, &chunk), NOW)
        .unwrap();
    let dir = fs::read_dir(root.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    // Simulate an unexpected final destination at the commit fence. The driver
    // must preserve that uncertainty instead of overwriting or issuing a receipt.
    fs::write(dir.join("content"), b"unexpected fixture").unwrap();
    let finish = outgoing.next_packet(NOW).unwrap();
    assert!(matches!(
        inbox.receive(authenticated(&mut a, &mut b, &finish), NOW),
        Err(CompanionError::InboxUnavailable)
    ));
    assert!(first_connection.stop_requested());
    assert!(other_connection.stop_requested());
    assert_eq!(inbox.received_offers().count(), 0);
    assert!(inbox.capabilities_packet(NOW).is_err());
    assert!(dir.join("partial").exists());
}
