use std::{
    fs::{self, File},
    net::{Ipv4Addr, SocketAddr},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cap_std::{ambient_authority, fs::Dir};
use sage_companion::{
    CompanionInbox, InboxPolicy, SessionEvent, SessionHandle, SharedInbox, TransferId,
    TransferOffer, spawn_session,
};
use sage_companion_mobile::{
    SageMobileClient, sage_mobile_close, sage_mobile_open, sage_mobile_poll, sage_mobile_stop,
    sage_mobile_submit,
};
use sage_peer::{
    DeviceIdentity, StoredPeerTrust, create_pairing_invitation, encode_direct_invitation,
    pair_as_initiator, reconnect_as_host,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{sleep, timeout},
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(5);
const PUBLIC_LINK: &str = "https://example.com/sage-bridge-check";

struct Phone(*mut SageMobileClient);

impl Phone {
    fn open(path: &Path) -> Option<Self> {
        let path = path.to_str().unwrap().as_bytes();
        // The slice stays live for the call; the temporary profile is private.
        let client = unsafe { sage_mobile_open(path.as_ptr(), path.len()) };
        (!client.is_null()).then_some(Self(client))
    }

    fn submit(&self, command: Value, file: Option<&File>) -> bool {
        let bytes = serde_json::to_vec(&command).unwrap();
        // The client, bytes and optional freshly opened file stay live.
        unsafe {
            sage_mobile_submit(
                self.0,
                bytes.as_ptr(),
                bytes.len(),
                file.map_or(-1, File::as_raw_fd),
            )
        }
    }

    fn request(&self, command: Value) {
        assert!(self.submit(command, None));
    }

    async fn next(&self, name: &str) -> Value {
        timeout(WAIT, async {
            let mut bytes = vec![0; 24576];
            loop {
                // This buffer matches the native ABI's required capacity.
                let len = unsafe { sage_mobile_poll(self.0, bytes.as_mut_ptr(), bytes.len()) };
                assert!(len >= 0, "bridge closed while waiting for {name}");
                if len == 0 {
                    sleep(Duration::from_millis(5)).await;
                    continue;
                }
                let event: Value = serde_json::from_slice(&bytes[..len as usize]).unwrap();
                if event["event"] == name || event["phase"] == name {
                    return event;
                }
                if name == "reconnected" {
                    assert_ne!(event["event"], "pair_review");
                }
                assert_ne!(event["phase"], "closed", "unexpected closure before {name}");
                assert_ne!(
                    event["event"], "failure",
                    "unexpected command failure before {name}"
                );
            }
        })
        .await
        .unwrap_or_else(|_| panic!("bridge timed out waiting for {name}"))
    }

    fn stop(&self) {
        // The wrapper still owns the live client.
        unsafe { sage_mobile_stop(self.0) };
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        // This wrapper uniquely owns the client throughout the test.
        unsafe { sage_mobile_close(self.0) };
    }
}

fn private_temp() -> TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn new_transfer() -> TransferId {
    TransferId::from_bytes(*Uuid::new_v4().as_bytes()).unwrap()
}

#[tokio::test]
async fn bridge_refuses_a_loose_or_corrupt_identity_and_exposes_an_empty_inbox() {
    let temp = private_temp();
    let root = temp.path();
    let phone = Phone::open(root).unwrap();
    assert!(
        Phone::open(root).is_none(),
        "an active inbox has one native owner"
    );
    let seed = root.join("identity-seed");
    assert_eq!(
        fs::metadata(&seed).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::metadata(&seed).unwrap().len(), 32);
    let read = Uuid::new_v4();
    phone.request(json!({"operation":"inbox","request":read}));
    let page = phone.next("inbox").await;
    assert_eq!(page["request"], json!(read));
    assert_eq!(page["items"], json!([]));
    assert!(!phone.submit(
        json!({"operation":"pair","request":read,"additional":"unknown"}),
        None
    ));
    drop(phone);

    let other = private_temp();
    let other_seed = other.path().join("identity-seed");
    std::os::unix::fs::symlink(&seed, &other_seed).unwrap();
    assert!(Phone::open(other.path()).is_none());
    fs::remove_file(&other_seed).unwrap();
    fs::write(&other_seed, [0_u8; 32]).unwrap();
    fs::set_permissions(&other_seed, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Phone::open(other.path()).is_none());
    fs::set_permissions(&other_seed, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(other_seed, b"partial").unwrap();
    assert!(Phone::open(other.path()).is_none());
}

#[tokio::test]
#[ignore = "requires a private local IPv4 set as SAGE_DIRECT_PAIRING_TEST_IPV4"]
async fn native_bridge_pairs_on_a_private_interface_and_verifies_files_and_links() {
    let interface: Ipv4Addr = std::env::var("SAGE_DIRECT_PAIRING_TEST_IPV4")
        .unwrap()
        .parse()
        .unwrap();
    assert!(interface.is_private() || interface.is_link_local());
    let listener = TcpListener::bind((interface, 0)).await.unwrap();
    let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    let mac = Arc::new(DeviceIdentity::generate().unwrap());
    let fingerprint = mac
        .peer_id()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let mac_directory = private_temp();
    let mac_inbox = SharedInbox::new(
        CompanionInbox::open(
            Dir::open_ambient_dir(mac_directory.path(), ambient_authority()).unwrap(),
            mac.peer_id(),
            InboxPolicy::default(),
        )
        .unwrap(),
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (qr, pending) = create_pairing_invitation(&mac, now, Duration::from_secs(60)).unwrap();
    let signed = encode_direct_invitation(&qr, &mac, address, now).unwrap();
    let phone_directory = private_temp();
    let phone = Phone::open(phone_directory.path()).unwrap();
    let pair = Uuid::new_v4();
    phone.request(json!({"operation":"pair","request":pair,"invitation":signed.as_str()}));
    let review = phone.next("pair_review").await;
    assert_eq!(review["request"], json!(pair));
    assert_eq!(review["fingerprint"], fingerprint.as_str());
    assert!(review["code"].is_null());
    phone.request(
        json!({"operation":"confirm","request":pair,"review":Uuid::new_v4(),"approved":true}),
    );
    assert_eq!(phone.next("failure").await["request"], json!(pair));
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    phone.request(
        json!({"operation":"confirm","request":pair,"review":review["review"],"approved":true}),
    );

    let (stream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let (expected_code, mac_code) = tokio::sync::oneshot::channel();
    let local_fingerprint = review["local_fingerprint"].as_str().unwrap().to_owned();
    let host = mac.clone();
    let mac_pair = tokio::spawn(async move {
        pair_as_initiator(stream, pending, &host, WAIT, |local, code| async move {
            let observed = local
                .peer_id()
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            assert_eq!(observed, local_fingerprint);
            expected_code.send(code).unwrap();
            true
        })
        .await
        .unwrap()
    });
    let code = phone.next("pair_review").await;
    assert_eq!(
        code["code"],
        timeout(WAIT, mac_code).await.unwrap().unwrap()
    );
    assert_eq!(code["fingerprint"], fingerprint.as_str());
    phone.request(
        json!({"operation":"confirm","request":pair,"review":review["review"],"approved":true}),
    );
    phone.next("failure").await;
    phone.request(
        json!({"operation":"confirm","request":pair,"review":code["review"],"approved":true}),
    );
    let first = mac_pair.await.unwrap();
    let trusted_phone = first.outcome.trusted_peer;
    let saved_trust = StoredPeerTrust::from_protected_storage(
        trusted_phone,
        first.outcome.trust_material.copy_for_key_store(),
    );
    let (handle, mut mac_events) = spawn_session(first, mac_inbox.clone()).unwrap();
    let paired = phone.next("paired").await;
    assert_eq!(paired["peer"], fingerprint.as_str());
    let session = &paired["session"];
    assert_eq!(phone.next("ready").await["session"], *session);
    assert!(matches!(
        mac_event(&mut mac_events).await,
        SessionEvent::Ready { .. }
    ));
    let trust = phone_directory.path().join("trust").join(&fingerprint);
    assert_eq!(
        fs::metadata(&trust).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let previous_trust = Sha256::digest(zeroize::Zeroizing::new(fs::read(&trust).unwrap()));

    let payload = b"local Sage bridge fixture".repeat(9000);
    let fixture = mac_directory.path().join("fixture.txt");
    fs::write(&fixture, &payload).unwrap();
    handle
        .prepare_file(
            new_transfer(),
            File::open(&fixture).unwrap(),
            "fixture.txt".into(),
        )
        .unwrap();
    let file_offer = mac_prepared(&mut mac_events).await;
    handle
        .approve_send(file_offer.id(), file_offer.review_digest())
        .unwrap();
    let incoming = phone.next("incoming_review").await;
    let reviewed = &incoming["offer"];
    let id = &reviewed["id"];
    let review_digest = &reviewed["digest"];
    phone.request(json!({"operation":"receive","session":session,"id":id,"digest":"0".repeat(64),"approved":true}));
    assert_eq!(phone.next("command_failed").await["id"], *id);
    phone.request(json!({"operation":"receive","session":session,"id":id,"digest":review_digest,"approved":true}));
    assert_eq!(phone.next("received").await["offer"], *reviewed);
    await_mac_receipt(&mut mac_events, &file_offer).await;
    let export = Uuid::new_v4();
    phone.request(
        json!({"operation":"stage_export","request":export,"id":id,"digest":"0".repeat(64)}),
    );
    assert_eq!(phone.next("failure").await["request"], json!(export));
    phone.request(
        json!({"operation":"stage_export","request":export,"id":id,"digest":review_digest}),
    );
    let staged = phone.next("export").await;
    let copy = Path::new(staged["path"].as_str().unwrap());
    assert_eq!(fs::read(copy).unwrap(), payload);
    assert_eq!(copy.file_name().unwrap(), "fixture.txt");
    phone.request(json!({"operation":"release_export","request":export}));
    timeout(WAIT, async {
        while copy.exists() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    handle
        .prepare_https_link(new_transfer(), PUBLIC_LINK.into())
        .unwrap();
    let link_offer = mac_prepared(&mut mac_events).await;
    handle
        .approve_send(link_offer.id(), link_offer.review_digest())
        .unwrap();
    let incoming = phone.next("incoming_review").await;
    let link = &incoming["offer"];
    phone.request(json!({"operation":"receive","session":session,"id":link["id"],"digest":link["digest"],"approved":true}));
    phone.next("received").await;
    await_mac_receipt(&mut mac_events, &link_offer).await;
    let read = Uuid::new_v4();
    phone.request(
        json!({"operation":"read_link","request":read,"id":link["id"],"digest":link["digest"]}),
    );
    let readback = phone.next("link").await;
    assert_eq!(readback["request"], json!(read));
    assert_eq!(readback["link"], PUBLIC_LINK);

    let source = File::open(&fixture).unwrap();
    let file_request = Uuid::new_v4();
    assert!(phone.submit(json!({"operation":"prepare_file","session":session,"request":file_request,"name":"phone.txt"}), Some(&source)));
    drop(source);
    fs::write(&fixture, b"the original changed after selection").unwrap();
    let prepared = phone.next("prepared").await;
    assert_eq!(prepared["request"], json!(file_request));
    assert_eq!(prepared["offer"]["bytes"], payload.len());
    assert!(
        timeout(Duration::from_millis(50), mac_events.recv())
            .await
            .is_err()
    );
    phone_to_mac(
        &phone,
        session,
        prepared,
        &handle,
        &mut mac_events,
        &mac_inbox,
        &payload,
    )
    .await;

    let share = Uuid::new_v4();
    phone.request(
        json!({"operation":"prepare_link","session":session,"request":share,"link":PUBLIC_LINK}),
    );
    let prepared = phone.next("prepared").await;
    phone_to_mac(
        &phone,
        session,
        prepared,
        &handle,
        &mut mac_events,
        &mac_inbox,
        PUBLIC_LINK.as_bytes(),
    )
    .await;
    phone.stop();
    assert_eq!(phone.next("closed").await["cleanup_verified"], true);
    timeout(WAIT, handle.closed()).await.unwrap();
    drop(phone);

    let reopened = timeout(WAIT, async {
        loop {
            if let Some(phone) = Phone::open(phone_directory.path()) {
                break phone;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    reopened.request(json!({"operation":"inbox","request":Uuid::new_v4()}));
    let page = reopened.next("inbox").await;
    assert_eq!(page["total"], 2);
    assert!(page["items"].as_array().unwrap().contains(reviewed));
    assert!(page["items"].as_array().unwrap().contains(link));

    let list = Uuid::new_v4();
    reopened.request(json!({"operation":"known_peers","request":list}));
    let known = reopened.next("known_peers").await;
    assert_eq!(known["request"], json!(list));
    assert_eq!(
        known["peers"],
        json!([{
            "fingerprint": fingerprint, "service_name": sage_companion::companion_service_name(mac.peer_id())
        }])
    );
    assert_eq!(known["service_type"], sage_companion::BONJOUR_SERVICE_TYPE);

    let unknown = Uuid::new_v4();
    reopened.request(json!({
        "operation":"reconnect","request":unknown,
        "peer":"b0".repeat(32),"ipv4":interface,"port":address.port()
    }));
    assert_eq!(
        reopened.next("pair_failed").await["request"],
        json!(unknown)
    );
    assert!(
        timeout(Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
    let restart = Uuid::new_v4();
    reopened.request(json!({
        "operation":"reconnect","request":restart,
        "peer":fingerprint,"ipv4":interface,"port":address.port()
    }));
    let (stream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let reconnected = reconnect_as_host(
        stream,
        &mac,
        |claimed| async move {
            assert_eq!(claimed, trusted_phone.peer_id());
            Some(saved_trust)
        },
        WAIT,
    )
    .await
    .unwrap();
    let (handle, mut mac_events) =
        spawn_session(reconnected.authenticated, mac_inbox.clone()).unwrap();
    let restart_event = reopened.next("reconnected").await;
    assert_eq!(restart_event["request"], json!(restart));
    assert_eq!(restart_event["peer"], fingerprint);
    assert_ne!(restart_event["session"], *session);
    assert_eq!(
        reopened.next("ready").await["session"],
        restart_event["session"]
    );
    assert!(matches!(
        mac_event(&mut mac_events).await,
        SessionEvent::Ready { .. }
    ));
    assert_eq!(
        Sha256::digest(zeroize::Zeroizing::new(fs::read(&trust).unwrap())),
        previous_trust
    );
    let link = "https://example.com/sage-reconnection-check";
    let request = Uuid::new_v4();
    reopened.request(json!({
        "operation":"prepare_link","session":restart_event["session"],"request":request,"link":link
    }));
    let prepared = reopened.next("prepared").await;
    assert_eq!(prepared["request"], json!(request));
    assert!(
        timeout(Duration::from_millis(40), mac_events.recv())
            .await
            .is_err()
    );
    phone_to_mac(
        &reopened,
        &restart_event["session"],
        prepared,
        &handle,
        &mut mac_events,
        &mac_inbox,
        link.as_bytes(),
    )
    .await;
    reopened.stop();
    assert_eq!(reopened.next("closed").await["cleanup_verified"], true);
    timeout(WAIT, handle.closed()).await.unwrap();
}

async fn mac_event(events: &mut mpsc::Receiver<SessionEvent>) -> SessionEvent {
    timeout(WAIT, events.recv())
        .await
        .unwrap()
        .expect("Mac connection dropped")
}

async fn mac_prepared(events: &mut mpsc::Receiver<SessionEvent>) -> TransferOffer {
    loop {
        match mac_event(events).await {
            SessionEvent::Prepared { offer, .. } => return offer,
            SessionEvent::Closed { .. } => panic!("Mac connection closed before preparation"),
            _ => {}
        }
    }
}

async fn await_mac_receipt(events: &mut mpsc::Receiver<SessionEvent>, offer: &TransferOffer) {
    loop {
        match mac_event(events).await {
            SessionEvent::Delivered { receipt } => {
                assert_eq!(receipt.transfer_id(), offer.id());
                assert_eq!(receipt.content_digest(), offer.content_digest());
                return;
            }
            SessionEvent::Closed { .. } => panic!("Mac connection closed before receipt"),
            _ => {}
        }
    }
}

async fn phone_to_mac(
    phone: &Phone,
    session: &Value,
    prepared: Value,
    mac: &SessionHandle,
    events: &mut mpsc::Receiver<SessionEvent>,
    inbox: &SharedInbox,
    expected: &[u8],
) {
    let offer = &prepared["offer"];
    phone.request(
        json!({"operation":"send","session":session,"id":offer["id"],"digest":offer["digest"]}),
    );
    let observed = loop {
        match mac_event(events).await {
            SessionEvent::IncomingOffer { offer } => break offer,
            SessionEvent::Closed { .. } => panic!("Mac connection closed before review"),
            _ => {}
        }
    };
    assert_eq!(
        offer["id"],
        json!(Uuid::from_bytes(*observed.id().as_bytes()))
    );
    mac.review_receive(observed.id(), observed.review_digest(), true)
        .unwrap();
    let delivered = phone.next("delivered").await;
    assert_eq!(delivered["sha256"], offer["sha256"]);
    let received = inbox.open_received(observed.id()).await.unwrap();
    let mut actual = Vec::new();
    std::io::Read::read_to_end(&mut received.into_file(), &mut actual).unwrap();
    assert_eq!(actual, expected);
    while !matches!(mac_event(events).await, SessionEvent::Received { .. }) {}
}
