//! Resolve a typed foreground reference to the exact item approved for sharing.
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    CoreError, CoreResult,
    companion_devices::{CompanionContent, ShareMethod, ShareReferenceKind},
    companion_share::RequestedRecipient,
    contracts::Verdict,
    domain::{Action, ActionGraph, ActionProposal, ActionStatus, Task},
    execution::{bridge::AdapterBridge, io::bounded_read},
    model::{PlanningContext, UserClarification},
    model_arguments::{ArgumentFeedback, ArgumentIssue},
    resources::ResourceResolver,
};

pub(crate) const FEATURE: &str = "share_reference_v1";
pub(crate) const OPERATION: &str = "resolve_share_reference";
const BINDING: &str = "foreground_share_binding";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForegroundItem {
    application_id: String,
    process_id: u32,
    content: CompanionContent,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    native_session: String,
    source: ShareReferenceKind,
    item: ForegroundItem,
}

impl Binding {
    pub(crate) fn content_kind(&self) -> &'static str {
        match self.item.content {
            CompanionContent::File { .. } => "file",
            CompanionContent::HttpsLink { .. } => "https_link",
            CompanionContent::CurrentItem { .. } => unreachable!(),
        }
    }
}

pub(crate) async fn capture(
    adapters: &AdapterBridge,
    source: ShareReferenceKind,
) -> CoreResult<Binding> {
    let native_session = adapters.session_id("native").await.ok_or_else(|| {
        CoreError::ExecutorUnavailable(
            "Connect the native client to identify the current item".into(),
        )
    })?;
    let item = observe(adapters, &native_session, source).await?;
    Ok(Binding {
        native_session,
        source,
        item,
    })
}

pub(crate) fn requested_source(task: &Task) -> Option<ShareReferenceKind> {
    if !fresh_foreground(task) {
        return None;
    }
    reference_source(&task.request)
}

fn fresh_foreground(task: &Task) -> bool {
    !task.background
        && !task.workflow_run
        && !task.recovery_attempt
        && task.continuation_of.is_none()
        && !task.is_setup_check()
}

pub(crate) fn bind_graph(
    graph: &mut ActionGraph,
    captured: Option<&CoreResult<Binding>>,
    task: &Task,
    clarifications: &[UserClarification],
    requested_recipient: Option<&RequestedRecipient>,
) -> CoreResult<()> {
    for node in &mut graph.nodes {
        let proposal = &mut node.proposal;
        let kind = proposal.action.kind();
        if let (Some(requested), Some((_, proposed, _))) =
            (requested_recipient, proposal.action.sharing_request())
            && proposed != Some(&requested.selector())
        {
            return Err(CoreError::ModelArguments(ArgumentFeedback {
                tool: kind.into(),
                issues: vec![ArgumentIssue {path: "/recipient".into(),
                    problem: "The user referred to a device with an opted-in default. Use the bound default from the loaded sharing schema.".into()}],
            }));
        }
        if matches!(
            proposal.action.sharing_request(),
            Some((ShareMethod::Airdrop, None, _))
        ) && !std::iter::once(task.request.as_str())
            .chain(clarifications.iter().map(|reply| reply.answer.as_str()))
            .any(|text| crate::airdrop::requested_method(text) == Some(ShareMethod::Airdrop))
        {
            return Err(CoreError::ModelArguments(ArgumentFeedback {
                tool: kind.into(),
                issues: vec![ArgumentIssue { path: "/recipient".into(),
                    problem: "Use the requested device's saved default or its exact saved ID. A null recipient requires an explicit AirDrop request. Ask the user if the destination is unknown.".into() }],
            }));
        }
        let Some(content) = proposal.action.sharing_content_mut() else {
            continue;
        };
        let source = match &*content {
            CompanionContent::CurrentItem { source } => *source,
            literal => match captured {
                Some(Ok(reference)) if reference.item.content == *literal => {
                    ShareReferenceKind::Foreground
                }
                Some(_) if !separately_supplied(literal, task, clarifications) => {
                    return Err(CoreError::ModelArguments(ArgumentFeedback {
                        tool: kind.into(),
                        issues: vec![ArgumentIssue { path: "/content".into(),
                            problem: "Use kind current_item and source foreground for the item the user referred to. A separate literal path or address needs a user input or a verified lookup.".into() }],
                    }));
                }
                _ => continue,
            },
        };
        let reference = captured
            .ok_or_else(fresh_request_required)?
            .as_ref()
            .map_err(|error| CoreError::ExecutorUnavailable(error.to_string()))?;
        if !matches_source(&reference.item.content, source) {
            return Err(CoreError::InvalidAction(
                "The current item does not match the requested file or link".into(),
            ));
        }
        let binding = Binding {
            native_session: reference.native_session.clone(),
            source,
            item: reference.item.clone(),
        };
        *content = binding.item.content.clone();
        proposal
            .metadata
            .insert(BINDING.into(), serde_json::to_string(&binding)?);
    }
    let mut shares = Vec::new();
    for node in &graph.nodes {
        let action = &node.proposal.action;
        let Some(share) = action.sharing_request() else {
            continue;
        };
        if shares.contains(&share)
            || task.current_actions().any(|(_, earlier)| {
                earlier.status == ActionStatus::Succeeded
                    && earlier.proposal.action.sharing_request() == Some(share)
            })
        {
            return Err(CoreError::ModelArguments(ArgumentFeedback {
                tool: action.kind().into(),
                issues: vec![ArgumentIssue {path: "/content".into(),
                    problem: "Propose the same share only once. Use the verified result if it already completed.".into()}],
            }));
        }
        shares.push(share);
    }
    Ok(())
}

fn separately_supplied(
    content: &CompanionContent,
    task: &Task,
    clarifications: &[UserClarification],
) -> bool {
    let value = match content {
        CompanionContent::File { path } => {
            let Some(path) = path.to_str() else {
                return false;
            };
            if task.created_resources.contains(path) {
                return true;
            }
            path
        }
        CompanionContent::HttpsLink { url } => url.as_str(),
        CompanionContent::CurrentItem { .. } => return false,
    };
    if value.is_empty() {
        return false;
    }
    let stated = |text: &str| {
        let separator =
            |ch: char| ch.is_whitespace() || ['"', '\'', '`', '(', ')', '<', '>'].contains(&ch);
        text.match_indices(value).any(|(start, _)| {
            let mut following = text[start + value.len()..].chars();
            let boundary = following.next().is_none_or(|ch| {
                separator(ch)
                    || (['.', ',', '!', '?'].contains(&ch)
                        && following.next().is_none_or(separator))
            });
            text[..start].chars().next_back().is_none_or(separator) && boundary
        })
    };
    stated(&task.request)
        || clarifications.iter().any(|reply| stated(&reply.answer))
        || task.tool_results.iter().any(|result| {
            result.verdict == Verdict::Confirmed
                && task.action_is_current(result.action_id)
                && task.actions.get(&result.action_id).is_some_and(|state| {
                    state.status == ActionStatus::Succeeded
                        && result.tool == state.proposal.action.kind()
                        && observed_address(&state.proposal.action, &result.output, content)
                })
        })
}

fn observed_address(action: &Action, output: &Value, content: &CompanionContent) -> bool {
    let path_at = |parent: &Path, name: &Value, expected: &Path, single_component: bool| {
        name.as_str().map(Path::new).is_some_and(|relative| {
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                && (!single_component || relative.components().count() == 1)
                && parent.join(relative) == expected
        })
    };
    match (action, content) {
        (Action::ReadFile { path, .. }, CompanionContent::File { path: expected }) => {
            path == expected
        }
        (Action::ListDirectory { path, .. }, CompanionContent::File { path: expected }) => {
            output["path"].as_str().map(Path::new) == Some(path.as_path())
                && output["entries"].as_array().is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry["kind"] == "file"
                            && entry["name_encoding"] == "utf8"
                            && path_at(path, &entry["name"], expected, true)
                    })
                })
        }
        (Action::SearchFiles { root, .. }, CompanionContent::File { path: expected }) => {
            output["root"].as_str().map(Path::new) == Some(root.as_path())
                && output["results"].as_array().is_some_and(|hits| {
                    hits.iter().any(|hit| {
                        hit["file_identity"]["directory"].as_bool() == Some(false)
                            && path_at(root, &hit["path"], expected, false)
                    })
                })
        }
        (
            Action::FetchPublic { .. } | Action::InspectBrowserPage {},
            CompanionContent::HttpsLink { url },
        ) => output["url"].as_str() == Some(url.as_str()),
        _ => false,
    }
}

pub(crate) fn describe_capture(
    planning: &mut PlanningContext,
    captured: &CoreResult<Binding>,
    requested: Option<&RequestedRecipient>,
    task: &Task,
) {
    planning.current_state["shareable_current_item"] = json!(
        captured
            .as_ref()
            .map_or("unavailable", Binding::content_kind)
    );
    if let Ok(binding) = captured {
        // A literal file or URL requires a separate supplied address or a
        // completed lookup. Until one exists, a tool with a bound recipient
        // can also bind the only established source without model inference.
        let bound_content = requested.is_some()
            && !task.request.contains('/')
            && task.created_resources.is_empty()
            && !task.tool_results.iter().any(|result| {
                result.verdict == Verdict::Confirmed
                    && task.action_is_current(result.action_id)
                    && matches!(
                        result.tool.as_str(),
                        "ask_user"
                            | "list_directory"
                            | "search_files"
                            | "read_file"
                            | "fetch_public"
                            | "inspect_browser_page"
                    )
            });
        for tool in &mut planning.available_tools {
            if tool.name == "share_with_device" {
                tool.input_schema = crate::companion_share::device_input_schema(true, requested);
                if bound_content {
                    tool.input_schema["properties"]["content"] = json!({"type":"object",
                        "const":CompanionContent::CurrentItem {source:binding.source}});
                    tool.description = "Share the captured current item with the requested iPhone, iPad or Mac using its saved route or the specified AirDrop or Sage Companion method. All arguments are already bound for review.".into();
                    planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                        json!("share_with_device");
                }
            }
        }
    }
}

pub(crate) fn require_fresh_task(proposal: &ActionProposal, task: &Task) -> CoreResult<()> {
    if proposal.metadata.contains_key(BINDING) && !fresh_foreground(task) {
        return Err(fresh_request_required());
    }
    Ok(())
}

pub(crate) async fn revalidate(
    proposal: &ActionProposal,
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
) -> CoreResult<()> {
    let Some(encoded) = proposal.metadata.get(BINDING) else {
        return Ok(());
    };
    let binding: Binding = serde_json::from_str(encoded)?;
    let item = observe(adapters, &binding.native_session, binding.source)
        .await
        .map_err(|_| changed())?;
    if item != binding.item {
        return Err(changed());
    }
    let mut fresh = proposal.clone();
    *fresh.action.sharing_content_mut().ok_or_else(changed)? = item.content;
    let resolver = resolver.clone();
    let fresh = bounded_read(move |_| resolver.prepare_proposal(&fresh))
        .await
        .map_err(|_| changed())?;
    if fresh.action != proposal.action {
        return Err(changed());
    }
    Ok(())
}

async fn observe(
    adapters: &AdapterBridge,
    session: &str,
    source: ShareReferenceKind,
) -> CoreResult<ForegroundItem> {
    let value = adapters
        .request_in_session("native", session, OPERATION, json!({"source": source}))
        .await?;
    let item: ForegroundItem = serde_json::from_value(value)?;
    let valid_content = match &item.content {
        CompanionContent::File { path } => {
            crate::resources::validate_file_path(path).is_ok()
                && path
                    .to_str()
                    .is_some_and(|path| path.len() <= 4096 && !path.chars().any(char::is_control))
        }
        CompanionContent::HttpsLink { url } => {
            sage_companion::validate_https_link(url.as_bytes()).is_ok()
        }
        _ => false,
    };
    if !valid_content
        || !matches_source(&item.content, source)
        || item.process_id == 0
        || item.application_id.is_empty()
        || item.application_id.len() > 255
        || item.application_id.chars().any(char::is_control)
    {
        return Err(CoreError::VerificationFailed(
            "The native client did not identify one shareable current item".into(),
        ));
    }
    Ok(item)
}

fn matches_source(content: &CompanionContent, source: ShareReferenceKind) -> bool {
    match content {
        CompanionContent::File { .. } => source != ShareReferenceKind::HttpsLink,
        CompanionContent::HttpsLink { .. } => source != ShareReferenceKind::File,
        _ => false,
    }
}

fn fresh_request_required() -> CoreError {
    CoreError::PermissionRequired("Refer to the current item in a fresh foreground request".into())
}

fn changed() -> CoreError {
    CoreError::ApprovalRejected("The current item changed. Review a fresh share request.".into())
}

/// Scope check for reading foreground metadata. The planner still chooses
/// the operation, recipient and requested source. Bare demonstratives must
/// point at an item, as in a request ending in "this" or referring to "this
/// with …". A future time, quoted example or device name is not a source.
fn reference_source(request: &str) -> Option<ShareReferenceKind> {
    let unquoted = unquoted_text(request);
    let words = unquoted
        .split(|ch: char| !ch.is_alphanumeric() && ch != '\'' && ch != '’')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    if words
        .iter()
        .any(|word| matches!(*word, "don't" | "dont" | "don’t" | "not" | "without"))
    {
        return None;
    }
    if !words
        .iter()
        .any(|word| matches!(*word, "share" | "send" | "airdrop" | "transfer"))
    {
        return None;
    }
    let mut targets = words.iter().enumerate().filter_map(|(index, word)| {
        let next = words.get(index + 1).copied();
        let object = match next {
            Some("file" | "document") => Some(ShareReferenceKind::File),
            Some("page" | "tab" | "link") => Some(ShareReferenceKind::HttpsLink),
            Some("item" | "selection") => Some(ShareReferenceKind::Foreground),
            _ => None,
        };
        match *word {
            "current" | "active" | "selected" => object,
            "this" | "that" => object.or_else(|| {
                (index > 0 && matches!(next, None | Some("to" | "with" | "via" | "over")))
                    .then_some(ShareReferenceKind::Foreground)
            }),
            _ => None,
        }
    });
    let source = targets.next()?;
    targets.all(|target| source == target).then_some(source)
}

pub(crate) fn unquoted_text(request: &str) -> String {
    request
        .to_lowercase()
        .split(['"', '“', '”', '`'])
        .step_by(2)
        .collect::<Vec<_>>()
        .join(" quoted_text ")
}

#[cfg(test)]
mod tests {
    use super::{
        Action, CompanionContent, ShareReferenceKind, json, observed_address, reference_source,
        requested_source, separately_supplied,
    };
    use crate::domain::Task;

    #[test]
    fn the_foreground_scope_requires_an_unquoted_reference_to_an_item() {
        for request in [
            "AirDrop this to my phone",
            "Send this to \"Work phone\"",
            "Share the active page",
            "Could you send the selected file over Sage Companion?",
            "Please share this",
        ] {
            assert!(reference_source(request).is_some(), "{request}");
        }
        for request in [
            "Share the report this Friday",
            "Summarize the active page",
            "Send my usual file",
            "Write `share this` in the report",
            "Draft a message saying “send the current document”",
            "Do not send the selected file",
            "Send the report without reading the current page",
            "Share the current page and the selected file",
        ] {
            assert!(reference_source(request).is_none(), "{request}");
        }
        assert_eq!(
            reference_source("Share the current page"),
            Some(ShareReferenceKind::HttpsLink)
        );
        assert_eq!(
            reference_source("Share this file"),
            Some(ShareReferenceKind::File)
        );
    }

    #[test]
    fn a_saved_or_resumed_run_cannot_rebind_to_whichever_item_is_open() {
        let mut task = Task::new("Share this with my phone");
        assert_eq!(
            requested_source(&task),
            Some(ShareReferenceKind::Foreground)
        );
        task.background = true;
        assert!(requested_source(&task).is_none());
        task.background = false;
        task.workflow_run = true;
        assert!(requested_source(&task).is_none());
        task.workflow_run = false;
        task.recovery_attempt = true;
        assert!(requested_source(&task).is_none());
        task.recovery_attempt = false;
        task.continuation_of = Some(uuid::Uuid::new_v4());
        assert!(requested_source(&task).is_none());
    }

    #[test]
    fn a_separate_explicit_address_can_accompany_the_current_item() {
        let task = Task::new("Share this and https://example.com/guide.");
        let link = |url: &str| CompanionContent::HttpsLink { url: url.into() };
        assert!(separately_supplied(
            &link("https://example.com/guide"),
            &task,
            &[]
        ));
        assert!(!separately_supplied(
            &link("https://example.com"),
            &task,
            &[]
        ));
        assert!(!separately_supplied(
            &link("https://example.com/guessed"),
            &task,
            &[]
        ));
    }

    #[test]
    fn file_lookup_results_must_resolve_from_the_bounded_observed_root() {
        let root = "/Users/Shared/Fixture";
        let search = Action::SearchFiles {
            root: root.into(),
            query: "report".into(),
            max_results: 5,
            filter: None,
        };
        let file = |path: &str| CompanionContent::File { path: path.into() };
        let output = json!({"root":root,"results":[
            {"path":"notes/report.txt","file_identity":{"directory":false}},
            {"path":"../outside.txt","file_identity":{"directory":false}},
            {"path":"notes/reports","file_identity":{"directory":true}}
        ]});
        assert!(observed_address(
            &search,
            &output,
            &file("/Users/Shared/Fixture/notes/report.txt")
        ));
        for path in [
            "/Users/Shared/outside.txt",
            "/Users/Shared/Fixture/notes/reports",
            "/tmp/notes/report.txt",
        ] {
            assert!(!observed_address(&search, &output, &file(path)));
        }
        let list = Action::ListDirectory {
            path: root.into(),
            page_size: 5,
            cursor: None,
        };
        let output = json!({"path":root,"entries":[
            {"name":"first.txt","kind":"file","name_encoding":"utf8"},
            {"name":"redacted.txt","kind":"file","name_encoding":"redacted"},
            {"name":"linked.txt","kind":"symlink","name_encoding":"utf8"}
        ]});
        assert!(observed_address(
            &list,
            &output,
            &file("/Users/Shared/Fixture/first.txt")
        ));
        for path in ["redacted.txt", "linked.txt"] {
            assert!(!observed_address(
                &list,
                &output,
                &file(&format!("{root}/{path}"))
            ));
        }
    }
}
