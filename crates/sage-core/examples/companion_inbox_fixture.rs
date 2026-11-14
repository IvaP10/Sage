//! Development-only persisted-inbox fixture for native UI checks.
//! Creates a NEW profile, performs real loopback pairing with scripted approvals,
//! and writes verified receives through the companion protocol. No model, LAN
//! discovery, native approval or physical-device delivery is claimed.

#[cfg(debug_assertions)]
mod fixture {
    use anyhow::{Context, Result, ensure};
    use cap_std::{ambient_authority, fs::Dir};
    use sage_companion::{
        AuthenticatedPacket, CompanionInbox, InboxPolicy, OutgoingTransfer, Packet, ReceiverUpdate,
    };
    use sage_core::{SageCore, config::CoreConfig, model::UnconfiguredModelProvider};
    use sage_peer::{PairingOutcome, PeerMessageKind};
    use std::{
        fs,
        io::Write,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        path::PathBuf,
        sync::Arc,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };
    use tokio::net::{TcpListener, TcpStream};

    fn profile(path: &std::path::Path) -> Result<()> {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .context("Fixture requires a new directory; existing profiles are never modified")?;
        let mut marker = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join(".sage-development-profile"))?;
        marker.write_all(b"Sage development profile v1\n")?;
        marker.sync_all()?;
        sage_core::development_profile::validate(path)?;
        Ok(())
    }
    fn authenticated(
        a: &mut PairingOutcome,
        b: &mut PairingOutcome,
        packet: &Packet,
    ) -> Result<AuthenticatedPacket> {
        let frame = a
            .channel
            .seal(PeerMessageKind::Companion, &packet.encode()?)?;
        Ok(AuthenticatedPacket::from_message(
            b.channel.open_authenticated(&frame)?,
        )?)
    }
    fn receive(
        inbox: &mut CompanionInbox,
        outgoing: &mut OutgoingTransfer,
        a: &mut PairingOutcome,
        b: &mut PairingOutcome,
        now: u64,
    ) -> Result<()> {
        let offer = authenticated(a, b, &outgoing.offer_packet(now)?)?;
        let pending = inbox.inspect_offer(&offer, a.local_peer_id, now)?;
        let digest = pending.offer().review_digest();
        let accepted = inbox.approve(pending, digest, now)?;
        outgoing.accept(&authenticated(b, a, &accepted)?, now)?;
        loop {
            let packet = outgoing.next_packet(now)?;
            if let ReceiverUpdate::Completed { reply, .. } =
                inbox.receive(authenticated(a, b, &packet)?, now)?
            {
                outgoing.verify_receipt(&authenticated(b, a, &reply)?)?;
                return Ok(());
            }
        }
    }
    pub async fn run() -> Result<()> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        ensure!(
            args.len() == 2 && args[0] == "--create-development-fixture",
            "Usage: companion_inbox_fixture --create-development-fixture NEW_PROFILE"
        );
        let target = PathBuf::from(&args[1]);
        ensure!(
            target.is_absolute()
                && !target.exists()
                && target.parent().is_some_and(|parent| parent.is_dir()),
            "Choose a new absolute profile path with an existing parent"
        );
        profile(&target)?;
        let target = target.canonicalize()?;
        let receiver = SageCore::new(
            CoreConfig::existing_profile(&target)?,
            Arc::new(UnconfiguredModelProvider),
        )?;
        let source_root = tempfile::tempdir()?;
        let source_profile = source_root.path().join("sender");
        profile(&source_profile)?;
        let sender = SageCore::new(
            CoreConfig::existing_profile(&source_profile.canonicalize()?)?,
            Arc::new(UnconfiguredModelProvider),
        )?;
        let invitation = receiver.create_peer_pairing_invitation().await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let stream = TcpStream::connect(listener.local_addr()?).await?;
        let (a, b) = tokio::join!(
            sender.complete_peer_pairing_from_qr(
                stream,
                invitation.qr_payload(),
                Duration::from_secs(5),
                |_| async { true },
                |_, _| async { true }
            ),
            receiver.accept_peer_pairing(&listener, Duration::from_secs(5), |_, _| async { true })
        );
        let mut a = a?.outcome;
        let mut b = b?.outcome;
        let inbox_path = target.join("companion-inbox");
        fs::DirBuilder::new().mode(0o700).create(&inbox_path)?;
        let mut inbox = CompanionInbox::open(
            Dir::open_ambient_dir(&inbox_path, ambient_authority())?,
            b.local_peer_id,
            InboxPolicy::default(),
        )?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        for _ in 0..17 {
            let capabilities = authenticated(&mut b, &mut a, &inbox.capabilities_packet(now)?)?;
            let mut outgoing = OutgoingTransfer::prepare_https_link(
                "https://example.com",
                &capabilities,
                a.local_peer_id,
                b.local_peer_id,
                now,
                Duration::from_secs(120),
            )?;
            receive(&mut inbox, &mut outgoing, &mut a, &mut b, now)?;
        }
        let mut source = tempfile::NamedTempFile::new()?;
        source.write_all(
            b"Sage AirDrop acceptance check.\nThis test file contains no personal data.\n",
        )?;
        let capabilities = authenticated(&mut b, &mut a, &inbox.capabilities_packet(now)?)?;
        let mut outgoing = OutgoingTransfer::prepare_file(
            source.reopen()?,
            "Companion-inbox-check.txt".into(),
            &capabilities,
            a.local_peer_id,
            b.local_peer_id,
            now,
            Duration::from_secs(120),
        )?;
        let file_id = uuid::Uuid::from_bytes(*outgoing.offer().id().as_bytes());
        receive(&mut inbox, &mut outgoing, &mut a, &mut b, now)?;
        ensure!(
            inbox.received_page(None, None)?.total_items == 18,
            "Fixture did not commit every item"
        );
        ensure!(
            receiver.snapshot(false).await.tasks.is_empty(),
            "Fixture must not create tasks"
        );
        println!(
            "{}",
            serde_json::json!({"fixture":true,"profile":target,"items":18,"file_id":file_id,"file_bytes":73,"native_or_physical_delivery":false,"review_decisions":"scripted fixture approvals; no execution authority"})
        );
        Ok(())
    }
}

#[cfg(debug_assertions)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fixture::run().await
}

#[cfg(not(debug_assertions))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("Persisted inbox fixtures require a development build")
}
