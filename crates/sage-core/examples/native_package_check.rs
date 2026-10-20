//! Read-only integration check against an already running development profile.
//! Usage: cargo run -p sage-core --example native_package_check -- PROFILE FIXTURES
//! It uses the real authenticated IPC/task path; it does not exercise the GUI.
use std::{
    collections::HashMap,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use sage_core::ipc::{authentication_proof, read_frame, server_authentication_proof, write_frame};
use sage_protocol::{PROTOCOL_VERSION, sage::ipc::v2 as wire};
use subtle::ConstantTimeEq;
use tokio::{net::UnixStream, time::timeout};
use uuid::Uuid;

fn frame(sequence: u64, payload: wire::frame::Payload) -> wire::Frame {
    wire::Frame {
        protocol_version: PROTOCOL_VERSION,
        sequence,
        payload: Some(payload),
    }
}

fn development_secret(profile: &Path) -> Result<Vec<u8>> {
    let metadata = profile.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o077 == 0,
        "profile must be a private directory"
    );
    let marker = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(profile.join(".sage-development-profile"))?;
    let mut marker_bytes = Vec::new();
    marker.take(29).read_to_end(&mut marker_bytes)?;
    ensure!(
        marker_bytes == b"Sage development profile v1\n",
        "only development profiles can be checked"
    );
    let key = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(profile.join("ipc-auth-v2.key"))?;
    let key_metadata = key.metadata()?;
    ensure!(
        key_metadata.is_file()
            && key_metadata.uid() == metadata.uid()
            && key_metadata.mode() & 0o077 == 0
            && key_metadata.nlink() == 1
            && key_metadata.len() == 32,
        "invalid development IPC secret"
    );
    let mut secret = Vec::new();
    key.take(33).read_to_end(&mut secret)?;
    ensure!(secret.len() == 32, "invalid secret length");
    Ok(secret)
}

async fn authenticate(stream: &mut UnixStream, secret: &[u8]) -> Result<()> {
    let challenge = read_frame(stream).await?;
    ensure!(
        challenge.protocol_version == PROTOCOL_VERSION && challenge.sequence == 1,
        "invalid challenge frame"
    );
    let Some(wire::frame::Payload::ServerChallenge(challenge)) = challenge.payload else {
        bail!("server did not send a challenge")
    };
    ensure!(
        challenge.nonce.len() == 32
            && challenge.minimum_protocol_version <= PROTOCOL_VERSION
            && challenge.maximum_protocol_version >= PROTOCOL_VERSION,
        "unsupported challenge"
    );
    let mut nonce = vec![0; 32];
    getrandom::fill(&mut nonce).map_err(|_| anyhow::anyhow!("secure nonce unavailable"))?;
    let version = env!("CARGO_PKG_VERSION");
    let proof = authentication_proof(
        secret,
        &challenge.nonce,
        &nonce,
        PROTOCOL_VERSION,
        wire::ClientKind::Macos as i32,
        version,
    )?;
    write_frame(
        stream,
        &frame(
            1,
            wire::frame::Payload::ClientAuthenticate(wire::ClientAuthenticate {
                client_kind: wire::ClientKind::Macos as i32,
                client_version: version.into(),
                client_nonce: nonce,
                proof: proof.to_vec(),
                supported_features: Vec::new(),
            }),
        ),
    )
    .await?;
    let reply = read_frame(stream).await?;
    ensure!(
        reply.protocol_version == PROTOCOL_VERSION && reply.sequence == 2,
        "invalid authentication frame"
    );
    let Some(wire::frame::Payload::AuthenticationResult(reply)) = reply.payload else {
        bail!("missing authentication result")
    };
    ensure!(reply.accepted, "authentication rejected: {}", reply.message);
    let expected = server_authentication_proof(secret, &proof, &reply.session_id)?;
    ensure!(
        bool::from(expected.as_slice().ct_eq(reply.server_proof.as_slice())),
        "server proof mismatch"
    );
    Ok(())
}

async fn submit_and_verify(
    stream: &mut UnixStream,
    sequence: &mut u64,
    expected_server_sequence: &mut u64,
    request: String,
    fixture: &Path,
) -> Result<serde_json::Value> {
    ensure!(
        sage_core::intent::compile(&request, &[]).is_some(),
        "fixture command must use the deterministic local grammar"
    );
    let started = std::time::Instant::now();
    let request_id = Uuid::new_v4().to_string();
    write_frame(
        stream,
        &frame(
            *sequence,
            wire::frame::Payload::UiCommand(wire::UiCommand {
                request_id: request_id.clone(),
                command: Some(wire::ui_command::Command::SubmitTask(wire::SubmitTask {
                    text: request.clone(),
                    source: wire::InputSource::Typed as i32,
                    resources: vec![wire::ResourceScope {
                        root: fixture.to_string_lossy().into_owned(),
                        effects: vec![wire::ResourceEffect::Read as i32],
                    }],
                    ..Default::default()
                })),
            }),
        ),
    )
    .await?;
    *sequence += 1;
    let mut accepted = None;
    let mut updates = HashMap::new();
    loop {
        let received = read_frame(stream).await?;
        ensure!(
            received.protocol_version == PROTOCOL_VERSION
                && received.sequence == *expected_server_sequence,
            "server sequence mismatch"
        );
        *expected_server_sequence += 1;
        if let Some(wire::frame::Payload::CoreEvent(event)) = received.payload {
            match event.event {
                Some(wire::core_event::Event::TaskAccepted(task))
                    if task.request_id == request_id =>
                {
                    eprintln!(
                        "Fixture task accepted after {} ms.",
                        started.elapsed().as_millis()
                    );
                    accepted = Some(task.task_id);
                    request_snapshot(stream, sequence).await?;
                }
                Some(wire::core_event::Event::TaskUpdate(task)) if task.request == request => {
                    updates.insert(task.task_id.clone(), *task);
                }
                Some(wire::core_event::Event::StateSnapshot(snapshot)) => {
                    for task in snapshot
                        .tasks
                        .into_iter()
                        .filter(|task| task.request == request)
                    {
                        updates.insert(task.task_id.clone(), task);
                    }
                }
                Some(wire::core_event::Event::AgentEvent(event))
                    if accepted.as_ref().is_some_and(|id| *id == event.task_id) =>
                {
                    request_snapshot(stream, sequence).await?;
                }
                Some(wire::core_event::Event::Error(error)) if error.request_id == request_id => {
                    bail!("command failed: {}", error.message);
                }
                Some(wire::core_event::Event::ApprovalRequest(_)) => {
                    bail!("read-only fixture unexpectedly requested broader authority");
                }
                _ => {}
            }
        }
        let Some(task) = accepted.as_ref().and_then(|id| updates.get(id)) else {
            continue;
        };
        match wire::TaskStatus::try_from(task.status)? {
            wire::TaskStatus::Succeeded => {
                let facts = task
                    .execution_facts
                    .as_ref()
                    .context("missing execution facts")?;
                ensure!(
                    facts.verified == 1
                        && facts.failed == 0
                        && facts.uncertain == 0
                        && facts.pending == 0
                        && task.completed_actions == 1
                        && task.total_actions == 1,
                    "unverified task result"
                );
                return Ok(serde_json::json!({
                    "task_id":task.task_id, "request":request, "status":"succeeded",
                    "verified_actions":facts.verified, "summary":task.summary,
                    "final_outcome":task.final_outcome,
                    "elapsed_ms":started.elapsed().as_millis(),
                }));
            }
            wire::TaskStatus::Failed
            | wire::TaskStatus::Cancelled
            | wire::TaskStatus::Interrupted
            | wire::TaskStatus::Partial
            | wire::TaskStatus::Answered
            | wire::TaskStatus::WaitingForApproval
            | wire::TaskStatus::WaitingForUser => bail!(
                "fixture did not verify: {:?}: {} {}",
                wire::TaskStatus::try_from(task.status)?,
                task.summary,
                task.final_outcome
            ),
            _ => {}
        }
    }
}

async fn require_unlocked(
    stream: &mut UnixStream,
    sequence: &mut u64,
    server_sequence: &mut u64,
) -> Result<()> {
    request_snapshot(stream, sequence).await?;
    timeout(Duration::from_secs(5), async {
        loop {
            let received = read_frame(stream).await?;
            ensure!(received.protocol_version == PROTOCOL_VERSION && received.sequence == *server_sequence,
                "server sequence mismatch");
            *server_sequence += 1;
            if let Some(wire::frame::Payload::CoreEvent(event)) = received.payload {
                match event.event {
                    Some(wire::core_event::Event::StateSnapshot(snapshot)) => {
                        ensure!(!snapshot.storage_locked,
                            "Protected storage is locked. Open protected history in this Sage Development profile, then retry; no fixture task was submitted.");
                        return Ok::<_, anyhow::Error>(());
                    }
                    Some(wire::core_event::Event::Error(error)) => bail!("Core state query failed: {}", error.message),
                    _ => {},
                }
            }
        }
    }).await.context("Core state query timed out before any fixture task was submitted")??;
    Ok(())
}

async fn request_snapshot(stream: &mut UnixStream, sequence: &mut u64) -> Result<()> {
    write_frame(
        stream,
        &frame(
            *sequence,
            wire::frame::Payload::UiCommand(wire::UiCommand {
                request_id: Uuid::new_v4().to_string(),
                command: Some(wire::ui_command::Command::GetState(wire::GetState {
                    include_completed_tasks: true,
                })),
            }),
        ),
    )
    .await?;
    *sequence += 1;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(
        arguments.len() == 2,
        "usage: native_package_check PROFILE FIXTURES"
    );
    let profile = Path::new(&arguments[0]).canonicalize()?;
    let fixture = Path::new(&arguments[1]).canonicalize()?;
    ensure!(
        fixture.is_dir() && fixture.join("note.docx").is_file(),
        "missing fixture document"
    );
    ensure!(
        fixture
            .to_str()
            .is_some_and(|path| !path.contains('"') && !path.chars().any(char::is_control)),
        "fixture directory needs a literal UTF-8 path"
    );
    let secret = zeroize::Zeroizing::new(development_secret(&profile)?);
    let result = timeout(Duration::from_secs(40), async {
        let mut stream = UnixStream::connect(profile.join("sage-core.sock")).await?;
        authenticate(&mut stream, &secret).await?;
        eprintln!("Authenticated the development Core; checking scoped fixture tasks.");
        let mut server_sequence = 3;
        let mut client_sequence = 2;
        require_unlocked(&mut stream, &mut client_sequence, &mut server_sequence).await?;
        let listing = submit_and_verify(
            &mut stream,
            &mut client_sequence,
            &mut server_sequence,
            format!("list files in \"{}\"", fixture.display()),
            &fixture,
        )
        .await?;
        ensure!(
            listing["final_outcome"]
                .as_str()
                .is_some_and(|text| text.contains("note.docx") && text.contains("hello.txt")),
            "listing result did not contain the expected fixture names"
        );
        let document = submit_and_verify(
            &mut stream,
            &mut client_sequence,
            &mut server_sequence,
            format!("read file \"{}\"", fixture.join("note.docx").display()),
            &fixture,
        )
        .await?;
        ensure!(
            document["final_outcome"]
                .as_str()
                .is_some_and(|text| text.contains("Sage packaged worker fixture.")),
            "document result did not contain the expected fixture text"
        );
        Ok::<_, anyhow::Error>(serde_json::json!({
            "transport":"authenticated development IPC", "listing":listing, "document":document,
            "desktop_ui_exercised":false,
        }))
    })
    .await
    .context("packaged task check timed out")??;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
