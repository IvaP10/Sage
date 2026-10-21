//! Read-only diagnostics for recent Chrome failures in a development profile.
//! Does not open LocalStore (which performs restart recovery) or print secrets.
use anyhow::{Context, Result, ensure};
use prost::Message;
use rusqlite::{Connection, OpenFlags};
use sage_core::{file_secret_store::FileSecretStore, secrets::SecretStore};
use sage_protocol::sage::ipc::v2::AdapterResult;
use serde_json::Value;
use std::path::PathBuf;

fn main() -> Result<()> {
    let root = PathBuf::from(
        std::env::args()
            .nth(1)
            .context("Supply the exact development profile")?,
    );
    ensure!(
        root.is_absolute() && root.canonicalize()? == root,
        "Invalid profile path"
    );
    ensure!(
        std::fs::read(root.join(".sage-development-profile"))? == b"Sage development profile v1\n",
        "Only a development profile may be inspected"
    );
    let secrets = FileSecretStore::open(&root)?;
    let key = secrets
        .get("database-v2")?
        .context("No existing database key")?;
    ensure!(key.expose().len() == 32, "Invalid database key");
    let key_text = zeroize::Zeroizing::new(format!(
        "x'{}'",
        key.expose()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ));
    let db = Connection::open_with_flags(
        root.join("local-state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.pragma_update(None, "key", &*key_text)
        .map_err(|_| anyhow::anyhow!("Could not apply the database key"))?;
    let mut tasks =
        db.prepare("SELECT id,status,task_json FROM tasks ORDER BY updated_at DESC LIMIT 12")?;
    let tasks = tasks.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for task in tasks {
        let (id, status, raw) = task?;
        let task: Value = serde_json::from_str(&raw)?;
        if !task["request"]
            .as_str()
            .unwrap_or("")
            .to_lowercase()
            .contains("chrome")
        {
            continue;
        }
        println!(
            "task={id} status={status} outcome={}",
            task["final_outcome"]
        );
        let mut actions =
            db.prepare("SELECT action_id,state FROM action_journal WHERE run_id=?1")?;
        for action in actions.query_map([&id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            let (action, state) = action?;
            println!(" action={action} journal={state}");
        }
        let mut receipts = db.prepare("SELECT r.request_id,r.kind,a.content FROM worker_receipts r LEFT JOIN private_artifacts a ON a.id=r.artifact_id WHERE r.run_id=?1 ORDER BY r.received_at")?;
        for receipt in receipts.query_map([&id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })? {
            let (request, kind, body) = receipt?;
            if let Some(body) = body
                && let Ok(response) = AdapterResult::decode(body.as_slice())
            {
                println!(
                    " receipt={request} kind={kind} success={} effect_state={} error={}",
                    response.success, response.effect_state, response.error
                );
                let data: Value = serde_json::from_str(&response.json).unwrap_or(Value::Null);
                println!(
                    " browser_pid={} url_dispatched={} dispatch_ms={}",
                    response.observed_process_id, data["url_dispatched"], data["dispatch_ms"]
                );
            } else {
                println!(" receipt={request} kind={kind} no retained response body");
            }
        }
    }
    Ok(())
}
