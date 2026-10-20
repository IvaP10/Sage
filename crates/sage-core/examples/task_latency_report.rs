//! Read-only timings from an existing local task. Does not connect as a UI
//! client, submit work, migrate storage, or print credential material.
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, params};
use sage_core::{file_secret_store::FileSecretStore, secrets::SecretStore};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Debug)]
struct TimedEvent {
    kind: String,
    at: DateTime<Utc>,
    action_id: Option<String>,
    task_status: Option<String>,
}

#[derive(Default)]
struct ActionTimes {
    approval_requested: Vec<DateTime<Utc>>,
    approval_resolved: Vec<DateTime<Utc>>,
    started: Vec<DateTime<Utc>>,
    observed: Vec<DateTime<Utc>>,
    succeeded: Vec<DateTime<Utc>>,
    failed: Vec<DateTime<Utc>>,
}

impl TimedEvent {
    fn parse(kind: String, payload: &str, at: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let payload: Value = serde_json::from_str(payload)?;
        let action_id = payload["kind"]["action_id"].as_str().map(str::to_owned);
        let task_status = payload["kind"]["status"].as_str().map(str::to_owned);
        Ok(Self {
            kind,
            at: DateTime::parse_from_rfc3339(at)?.with_timezone(&Utc),
            action_id,
            task_status,
        })
    }
}

fn elapsed_micros(start: &DateTime<Utc>, end: &DateTime<Utc>) -> Option<u64> {
    let elapsed = end.signed_duration_since(*start).num_microseconds()?;
    u64::try_from(elapsed).ok()
}

fn first_after<'a>(
    events: &'a [TimedEvent],
    kind: &str,
    start: &DateTime<Utc>,
) -> Option<&'a DateTime<Utc>> {
    events
        .iter()
        .find(|event| event.kind == kind && event.at >= *start)
        .map(|event| &event.at)
}

fn first_elapsed(events: &[TimedEvent], kind: &str, start: Option<&DateTime<Utc>>) -> Value {
    start
        .and_then(|start| first_after(events, kind, start))
        .and_then(|end| start.and_then(|start| elapsed_micros(start, end)))
        .map_or(Value::Null, |micros| json!(micros))
}

fn latency_metrics(
    created_at: &str,
    final_status: &str,
    events: &[TimedEvent],
) -> Result<Value, Box<dyn std::error::Error>> {
    let accepted_at = DateTime::parse_from_rfc3339(created_at)?.with_timezone(&Utc);
    let task_started = events
        .iter()
        .find(|event| event.kind == "task_started")
        .map(|event| &event.at);
    let task_terminal = task_started.and_then(|start| match final_status {
        "succeeded" | "answered" => first_after(events, "task_completed", start),
        "partial" | "failed" | "cancelled" | "interrupted" => events
            .iter()
            .find(|event| {
                event.kind == "task_status_changed"
                    && event.task_status.as_deref() == Some(final_status)
                    && event.at >= *start
            })
            .map(|event| &event.at),
        _ => None,
    });
    let first_model_response =
        task_started.and_then(|start| first_after(events, "model_response", start));

    let mut actions = BTreeMap::<String, ActionTimes>::new();
    for event in events {
        let Some(action_id) = &event.action_id else {
            continue;
        };
        let timeline = actions.entry(action_id.clone()).or_default();
        let target = match event.kind.as_str() {
            "approval_requested" => Some(&mut timeline.approval_requested),
            "approval_resolved" => Some(&mut timeline.approval_resolved),
            "action_started" => Some(&mut timeline.started),
            "observation_received" => Some(&mut timeline.observed),
            "action_succeeded" => Some(&mut timeline.succeeded),
            "action_failed" => Some(&mut timeline.failed),
            _ => None,
        };
        if let Some(target) = target {
            target.push(event.at);
        }
    }

    let action_stages: Vec<_> = actions
        .into_iter()
        .map(|(action_id, timeline)| {
            let approval_wait = timeline
                .approval_requested
                .first()
                .and_then(|start| {
                    timeline
                        .approval_resolved
                        .iter()
                        .find_map(|end| elapsed_micros(start, end))
                });
            let dispatch = timeline.started.first();
            let observation = dispatch.and_then(|start| {
                timeline
                    .observed
                    .iter()
                    .find(|end| **end >= *start)
            });
            let verified = dispatch.and_then(|start| {
                timeline
                    .succeeded
                    .iter()
                    .find(|end| **end >= *start)
            });
            let terminal = dispatch.and_then(|start| {
                timeline
                    .succeeded
                    .iter()
                    .chain(timeline.failed.iter())
                    .filter(|end| **end >= *start)
                    .min()
            });
            let approval_resolution = dispatch.and_then(|dispatch| {
                timeline
                    .approval_resolved
                    .iter()
                    .filter(|resolved| **resolved <= *dispatch)
                    .max()
            });
            json!({
                "action_id": action_id,
                "approval_wait_micros": approval_wait,
                "approval_resolution_to_dispatch_micros": approval_resolution.and_then(|start| dispatch.and_then(|end| elapsed_micros(start, end))),
                "dispatch_to_observation_micros": dispatch.and_then(|start| observation.and_then(|end| elapsed_micros(start, end))),
                "observation_to_verified_micros": observation.and_then(|start| verified.and_then(|end| elapsed_micros(start, end))),
                "dispatch_to_terminal_micros": dispatch.and_then(|start| terminal.and_then(|end| elapsed_micros(start, end))),
            })
        })
        .collect();

    Ok(json!({
        "unit": "microseconds",
        "task": {
            "accept_to_task_start_micros": task_started.and_then(|started| elapsed_micros(&accepted_at, started)),
            "task_start_to_first_model_response_micros": task_started.and_then(|started| first_model_response.and_then(|response| elapsed_micros(started, response))),
            "task_start_to_plan_generated_micros": first_elapsed(events, "plan_generated", task_started),
            "task_start_to_terminal_micros": task_started.and_then(|started| task_terminal.and_then(|terminal| elapsed_micros(started, terminal))),
        },
        "actions": action_stages,
        "scope_note": "Approval wait is reported separately. These persisted events do not measure the user's activation time or native UI rendering completion."
    }))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let profile = PathBuf::from(
        args.next()
            .ok_or("Specify the existing profile directory")?,
    );
    let request = args.next().ok_or("Specify the exact task request")?;
    let secrets = FileSecretStore::open(&profile)?;
    let key = secrets
        .get("database-v2")?
        .ok_or("Profile has no database key")?;
    let raw_key = zeroize::Zeroizing::new(format!(
        "x'{}'",
        key.expose()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ));
    let connection = Connection::open_with_flags(
        profile.join("local-state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection
        .pragma_update(None, "key", &*raw_key)
        .map_err(|_| "Database key could not be applied")?;
    let (id, status, created, updated, task): (String, String, String, String, String) = connection.query_row(
        "SELECT id,status,created_at,updated_at,task_json FROM tasks WHERE request=?1 ORDER BY created_at DESC LIMIT 1",
        [&request], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).map_err(|_| "The requested task was not found")?;
    let event_rows: Vec<(String, String, String)> = connection
        .prepare("SELECT kind,payload_json,occurred_at FROM events WHERE task_id=?1 ORDER BY occurred_at")?
        .query_map([&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let events: Vec<TimedEvent> = event_rows
        .iter()
        .map(|(kind, payload, at)| TimedEvent::parse(kind.clone(), payload, at))
        .collect::<Result<_, _>>()?;
    let event_view: Vec<Value> = events
        .iter()
        .map(|event| json!({"kind":event.kind,"at":event.at.to_rfc3339()}))
        .collect();
    let latency = latency_metrics(&created, &status, &events)?;
    let task: Value = serde_json::from_str(&task)?;
    let browser_receipts: Vec<_> = task["tool_results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|result| result["tool"] == "open_browser_tab")
        .map(|result| &result["output"])
        .collect();
    let mut journal = connection.prepare("SELECT verification_json FROM action_journal WHERE run_id=?1 AND state='confirmed' AND verification_json IS NOT NULL")?;
    let verifications: Vec<String> = journal
        .query_map([&id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut browser_evidence = Vec::new();
    for verification in verifications {
        let verification: Value = serde_json::from_str(&verification)?;
        browser_evidence.extend(
            verification["evidence"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|evidence| evidence["kind"] == "opened_browser_tab")
                .cloned(),
        );
    }
    let mut timings = connection.prepare("SELECT operation,ewma_micros,attempts,successes,failures FROM execution_timings WHERE operation=?1")?;
    let timings: Vec<Value> = timings.query_map(params!["open_browser_tab"], |row| Ok(json!({"operation":row.get::<_,String>(0)?,"ewma_micros":row.get::<_,i64>(1)?,"attempts":row.get::<_,i64>(2)?,"successes":row.get::<_,i64>(3)?,"failures":row.get::<_,i64>(4)?})))?.collect::<Result<_,_>>()?;
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"id":id,"status":status,"created_at":created,"updated_at":updated,"events":event_view,"latency":latency,"browser_evidence":browser_evidence,"browser_receipts":browser_receipts,"execution_timings":timings})
        )?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, offset_ms: i64, action_id: Option<&str>) -> TimedEvent {
        let start = DateTime::parse_from_rfc3339("2026-10-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        TimedEvent {
            kind: kind.into(),
            at: start + chrono::Duration::milliseconds(offset_ms),
            action_id: action_id.map(str::to_owned),
            task_status: None,
        }
    }

    #[test]
    fn event_parser_keeps_only_action_identity_and_time() {
        let action_id = "d803f895-2a74-4b0f-9e96-5cddfaee1a59";
        let parsed = TimedEvent::parse(
            "action_started".into(),
            &format!(r#"{{"kind":{{"type":"action_started","action_id":"{action_id}"}}}}"#),
            "2026-10-19T00:00:00Z",
        )
        .unwrap();
        assert_eq!(parsed.kind, "action_started");
        assert_eq!(parsed.action_id.as_deref(), Some(action_id));
        assert_eq!(parsed.task_status, None);
        assert_eq!(parsed.at.to_rfc3339(), "2026-10-19T00:00:00+00:00");
    }

    #[test]
    fn report_separates_approval_wait_and_action_stages_without_event_content() {
        let action = "d803f895-2a74-4b0f-9e96-5cddfaee1a59";
        let events = vec![
            event("task_started", 10, None),
            event("model_response", 40, None),
            event("plan_generated", 80, None),
            event("approval_requested", 100, Some(action)),
            event("approval_resolved", 1_100, Some(action)),
            event("action_started", 1_120, Some(action)),
            event("observation_received", 1_170, Some(action)),
            event("action_succeeded", 1_190, Some(action)),
            event("task_completed", 1_200, None),
        ];
        let report = latency_metrics("2026-10-19T00:00:00Z", "succeeded", &events).unwrap();
        assert_eq!(report["task"]["accept_to_task_start_micros"], json!(10_000));
        assert_eq!(
            report["task"]["task_start_to_first_model_response_micros"],
            json!(30_000)
        );
        assert_eq!(
            report["task"]["task_start_to_plan_generated_micros"],
            json!(70_000)
        );
        assert_eq!(
            report["task"]["task_start_to_terminal_micros"],
            json!(1_190_000)
        );
        assert_eq!(
            report["actions"][0]["approval_wait_micros"],
            json!(1_000_000)
        );
        assert_eq!(
            report["actions"][0]["approval_resolution_to_dispatch_micros"],
            json!(20_000)
        );
        assert_eq!(
            report["actions"][0]["dispatch_to_observation_micros"],
            json!(50_000)
        );
        assert_eq!(
            report["actions"][0]["observation_to_verified_micros"],
            json!(20_000)
        );
        assert_eq!(
            report["actions"][0]["dispatch_to_terminal_micros"],
            json!(70_000)
        );
        assert_eq!(report["actions"][0].as_object().unwrap().len(), 6);
    }

    #[test]
    fn invalid_or_reversed_timestamps_do_not_create_negative_latency() {
        let events = vec![
            event("task_started", 20, None),
            event("task_completed", 10, None),
        ];
        let report = latency_metrics("2026-10-19T00:00:00Z", "succeeded", &events).unwrap();
        assert_eq!(report["task"]["task_start_to_terminal_micros"], Value::Null);
    }

    #[test]
    fn recoverable_error_event_does_not_end_a_successful_task_timing() {
        let mut terminal = event("task_status_changed", 100, None);
        terminal.task_status = Some("succeeded".into());
        let events = vec![
            event("task_started", 10, None),
            event("error", 20, None),
            terminal,
            event("task_completed", 110, None),
        ];
        let report = latency_metrics("2026-10-19T00:00:00Z", "succeeded", &events).unwrap();
        assert_eq!(
            report["task"]["task_start_to_terminal_micros"],
            json!(100_000)
        );
    }
}
