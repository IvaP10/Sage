//! Task-local guidance from a signed foreground application's exposed menus.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use crate::{CoreError, CoreResult, application_target::ApplicationTarget};

pub(crate) const FEATURE: &str = "application_menu_observation_v1";
pub(crate) const READ: &str = "read_application_menu";
const MAX_TITLE_BYTES: usize = 128;
const MAX_MENU_BYTES: usize = 32 * 1024;
const MAX_MENU_ENTRIES: usize = 128;
const MAX_DEPTH: usize = 5;
const MAX_AGE_MS: i64 = 2_500;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Request<'a> {
    pub application: Option<&'a str>,
    topic: &'a str,
}

fn prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| text[prefix.len()..].trim())
}

fn current(application: &str) -> bool {
    [
        "this app",
        "this application",
        "the current app",
        "the current application",
        "the active app",
        "the foreground app",
        "its menus",
    ]
    .iter()
    .any(|name| application.eq_ignore_ascii_case(name))
}

/// Recognize an explicit read-only menu question with one current or named
/// application. The topic remains data supplied by the user.
pub(crate) fn requested(text: &str) -> Option<Request<'_>> {
    if text.len() > 512 || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim().trim_end_matches(['?', '.', '!']).trim_end();
    let text = prefix(text, "hey sage,").unwrap_or(text);
    let text = prefix(text, "please ").unwrap_or(text);
    let (topic, application) = if let Some(installed) = prefix(text, "i just installed ") {
        let (name, question) = installed.split_once(". ")?;
        (
            prefix(question, "find out how to ").or_else(|| prefix(question, "show me how to "))?,
            name,
        )
    } else if let Some(topic) = [
        "explore this app and find out whether it supports ",
        "find out whether this app supports ",
        "does this app support ",
        "does the current app support ",
    ]
    .iter()
    .find_map(|start| prefix(text, start))
    {
        (topic, "this app")
    } else {
        let body = [
            "find out how to ",
            "find the menu for ",
            "where is the menu for ",
            "where is the menu item for ",
            "where in the menus can i ",
            "look for the menu for ",
        ]
        .iter()
        .find_map(|start| prefix(text, start))?;
        let split = body.to_ascii_lowercase().rfind(" in ")?;
        (&body[..split], &body[split + 4..])
    };
    let topic = topic.trim();
    let application = application.trim().trim_matches(['"', '“', '”']).trim();
    let words = topic
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty());
    if topic.len() > 240
        || topic.contains([';', '!', '?'])
        || words.clone().any(|word| {
            ["and", "then", "afterward"]
                .iter()
                .any(|join| word.eq_ignore_ascii_case(join))
        })
        || terms(topic).is_empty()
        || !valid_title(application)
        || application.contains([',', ';', '!', '?', '/', '\\'])
        || application.to_ascii_lowercase().contains(" and then ")
        || !application.chars().next().is_some_and(char::is_alphabetic)
    {
        return None;
    }
    Some(Request {
        application: (!current(application)).then_some(application),
        topic,
    })
}

fn valid_title(title: &str) -> bool {
    !title.is_empty()
        && title.len() <= MAX_TITLE_BYTES
        && title.trim() == title
        && !title.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn terms(text: &str) -> BTreeSet<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter_map(|token| {
            let mut word = token.to_lowercase();
            if matches!(
                word.as_str(),
                "" | "a"
                    | "an"
                    | "the"
                    | "in"
                    | "to"
                    | "for"
                    | "that"
                    | "with"
                    | "of"
                    | "from"
                    | "at"
                    | "by"
                    | "using"
                    | "my"
                    | "me"
                    | "menu"
                    | "item"
                    | "command"
            ) {
                return None;
            }
            if word.len() > 4 && word.ends_with('s') && !word.ends_with("ss") {
                word.pop();
            }
            Some(word)
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    application_target: ApplicationTarget,
    observed_process_id: u32,
    application_name: String,
    observed_at_unix_ms: i64,
    entries: Vec<Entry>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: Vec<String>,
    enabled: Option<bool>,
}

pub(crate) fn answer(
    request: &Request<'_>,
    prepared: Option<&ApplicationTarget>,
    reply: Value,
    now_ms: i64,
) -> CoreResult<String> {
    let invalid = || {
        CoreError::VerificationFailed(
            "Sage could not verify the current application's menu paths.".into(),
        )
    };
    if serde_json::to_vec(&reply)?.len() > MAX_MENU_BYTES {
        return Err(invalid());
    }
    let observation: Observation = serde_json::from_value(reply).map_err(|_| invalid())?;
    observation.application_target.validate()?;
    if request.application.is_some() != prepared.is_some()
        || prepared.is_some_and(|target| target != &observation.application_target)
        || observation.observed_process_id == 0
        || !(0..=MAX_AGE_MS).contains(&now_ms.saturating_sub(observation.observed_at_unix_ms))
        || !valid_title(&observation.application_name)
        || observation.entries.len() > MAX_MENU_ENTRIES
        || observation.entries.iter().any(|entry| {
            !(1..=MAX_DEPTH).contains(&entry.path.len())
                || entry.path.iter().any(|title| !valid_title(title))
        })
    {
        return Err(invalid());
    }
    Ok(render(request.topic, observation))
}

fn render(topic: &str, observation: Observation) -> String {
    let query = terms(topic);
    let mut matches = observation
        .entries
        .iter()
        .filter_map(|entry| {
            let label = terms(entry.path.last()?);
            let leaf_matches = label.intersection(&query).count();
            if leaf_matches == 0 {
                return None;
            }
            let path = terms(&entry.path.join(" "));
            let score = (path.intersection(&query).count(), leaf_matches);
            Some((score, entry))
        })
        .collect::<Vec<_>>();
    matches.sort_unstable_by(|(left, left_entry), (right, right_entry)| {
        right
            .cmp(left)
            .then_with(|| left_entry.path.cmp(&right_entry.path))
    });
    let name = inline_label(&observation.application_name);
    let Some(((coverage, _), _)) = matches.first().copied() else {
        return if observation.truncated {
            format!(
                "The exposed menus for {name} were incomplete. Sage found no matching menu label for {} in the entries it could read.",
                inline_label(topic)
            )
        } else {
            format!(
                "Sage found no matching menu label for {} in the exposed menus for {name}.",
                inline_label(topic)
            )
        };
    };
    let mut paths = BTreeSet::new();
    let rendered = matches
        .into_iter()
        .filter(|((count, _), entry)| *count == coverage && paths.insert(&entry.path))
        .take(4)
        .map(|(_, entry)| match entry.enabled {
            Some(false) => format!("- {} (disabled)", inline_label(&entry.path.join(" › "))),
            _ => format!("- {}", inline_label(&entry.path.join(" › "))),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let detail = if coverage < query.len() {
        "\n\nThe menu labels only confirm part of the requested details."
    } else {
        ""
    };
    format!("Menu paths in {name}\n\n{rendered}{detail}")
}

fn inline_label(label: &str) -> String {
    let ticks = label
        .split(|ch| ch != '\x60')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let delimiter = "\x60".repeat(ticks + 1);
    format!("{delimiter} {label} {delimiter}")
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use chrono::Utc;
    use sage_protocol::sage::ipc::v2 as wire;
    use serde_json::json;
    use tokio::{
        sync::{mpsc, watch},
        time::timeout,
    };
    use uuid::Uuid;

    use super::*;
    use crate::{
        SageCore, config::CoreConfig, domain::TaskStatus, execution::bridge::AdapterEndpoint,
        model::UnconfiguredModelProvider,
    };

    #[test]
    fn only_explicit_menu_questions_bind_one_foreground_target() {
        let question =
            "Hey Sage, I just installed Frame Bench. Find out how to export a video in 1080p.";
        let parsed = requested(question).unwrap();
        assert_eq!(parsed.application, Some("Frame Bench"));
        assert_eq!(parsed.topic, "export a video in 1080p");
        let parsed =
            requested("Explore this app and find out whether it supports automatic backups.")
                .unwrap();
        assert_eq!(parsed.application, None);
        assert_eq!(parsed.topic, "automatic backups");
        for question in [
            "Which apps can export a video?",
            "Export a video from Frame Bench.",
            "Where is the menu for print in App A, then press Print?",
            "Find the menu for exporting and then send it in Frame Bench.",
        ] {
            assert!(requested(question).is_none(), "{question}");
        }
    }

    fn target(identifier: &str) -> ApplicationTarget {
        let code_digests = vec!["a".repeat(40)];
        ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Frame Bench.app".into(),
            identifier: identifier.into(),
            code_digest: ApplicationTarget::code_set_digest(&code_digests),
            code_digests,
            signer: "fixture".into(),
        }
    }

    #[tokio::test]
    async fn named_menu_request_uses_one_signed_passive_observation_without_a_model_or_effect() {
        for case in [
            "current",
            "named",
            "stale",
            "changed",
            "dispatched",
            "unnegotiated",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let core = SageCore::new(
                CoreConfig::for_test(directory.path()),
                Arc::new(UnconfiguredModelProvider),
            )
            .unwrap();
            let session = Uuid::new_v4().to_string();
            let (sender, mut receiver) = mpsc::channel(4);
            let (terminate, _) = watch::channel(false);
            let negotiated = if case == "unnegotiated" {
                vec![]
            } else {
                vec![FEATURE.into()]
            };
            core.adapters
                .register(
                    "native",
                    &session,
                    wire::ClientKind::Macos as i32,
                    AdapterEndpoint {
                        requests: sender,
                        terminate,
                        cancellations: None,
                    },
                    &negotiated,
                )
                .await
                .unwrap();
            let app = target("example.framebench");
            let named = matches!(case, "named" | "changed");
            let scope = if named { "Frame Bench" } else { "this app" };
            let id = core
                .submit_task(format!("Find the menu for export video in {scope}."))
                .await
                .unwrap();
            if named {
                let lookup = timeout(Duration::from_secs(5), receiver.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(lookup.operation, "application_identity");
                assert_eq!(
                    serde_json::from_str::<Value>(&lookup.json).unwrap()["application"],
                    "Frame Bench"
                );
                core.adapters
                    .complete(
                        &session,
                        wire::AdapterResult {
                            request_id: lookup.request_id,
                            success: true,
                            json: "{}".into(),
                            application_target: Some(app.to_wire()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            if case != "unnegotiated" {
                let read = timeout(Duration::from_secs(5), receiver.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(read.operation, READ);
                assert!(read.grant.is_none() && read.browser_target.is_none());
                assert_eq!(read.application_target, named.then(|| app.to_wire()));
                assert_eq!(read.json, "{}");
                let reply = if case == "changed" {
                    target("example.replacement")
                } else {
                    app
                };
                let time = Utc::now().timestamp_millis() - if case == "stale" { 10_000 } else { 0 };
                core.adapters
                    .complete(
                        &session,
                        wire::AdapterResult {
                            request_id: read.request_id,
                            success: true,
                            json:
                                json!({"application_name":"Frame Bench", "observed_at_unix_ms":time,
                        "entries":[
                            {"path":["File", "Export Video…"],"enabled":true},
                            {"path":["Edit", "Select All"],"enabled":true},
                            {"path":["File", "Export PDF…"],"enabled":false},
                        ],"truncated":false})
                                .to_string(),
                            application_target: Some(reply.to_wire()),
                            observed_process_id: 149,
                            effect_state: if case == "dispatched" {
                                wire::AdapterEffectState::Dispatched
                            } else {
                                wire::AdapterEffectState::NotDispatched
                            } as i32,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            let task = timeout(Duration::from_secs(5), async {
                loop {
                    let task = core.get_task(id).await.unwrap();
                    if task.status.is_terminal() {
                        break task;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .unwrap();
            assert!(task.actions.is_empty() && task.tool_results.is_empty());
            assert!(receiver.try_recv().is_err());
            let success = matches!(case, "current" | "named");
            assert_eq!(
                task.status,
                if success {
                    TaskStatus::Answered
                } else {
                    TaskStatus::Failed
                },
                "{case}: {:?}",
                task.final_outcome
            );
            if success {
                let answer = task.final_outcome.unwrap();
                assert!(answer.contains("File › Export Video…"), "{answer}");
                assert!(
                    !answer.contains("Select All") && !answer.contains("Export PDF"),
                    "{answer}"
                );
            }
        }
    }
}
