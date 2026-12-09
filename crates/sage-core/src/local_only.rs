//! Per-run local-processing authority for explicit offline requests.
use crate::context::ContextObservation;
use crate::domain::{Action, Task};
use crate::intent::{strip_prefix_ascii, strip_request_preamble, strip_suffix_ascii};
use crate::model::ModelProvider;
use crate::{CoreError, CoreResult};
use std::path::PathBuf;

pub(crate) const GUIDANCE: &str = "The user requires local processing for this task. Use only the offered local file and Sage data operations, and ask for any missing local file or selection. Use only verified local evidence when explaining the user's documents.";

const CLAUSE_PUNCTUATION: &[char] = &['.', ',', '\n', ':', ';', '!', '?'];

fn privacy_clause(clause: &str) -> bool {
    let clause = clause.trim().to_lowercase().replace('’', "'");
    let words: Vec<_> = clause.split_whitespace().collect();
    let words = words.strip_prefix(&["please"]).unwrap_or(&words);
    let local = |words: &[&str]| {
        matches!(
            words,
            ["offline" | "locally"]
                | [
                    "completely" | "entirely" | "fully" | "strictly",
                    "offline" | "locally"
                ]
        )
    };
    match words {
        ["work" | "stay" | "run" | "operate" | "process", rest @ ..] => {
            local(rest) || matches!(rest, ["this" | "it" | "everything", "offline" | "locally"])
        }
        [
            "keep",
            "it" | "this" | "everything",
            "on",
            "my" | "this" | "the",
            "mac" | "device" | "computer",
        ]
        | ["keep", "it" | "this" | "everything", "offline" | "local"]
        | ["use", "only", "my" | "the" | "a", "local", "model"]
        | ["no", "internet" | "cloud"]
        | ["offline", "only"] => true,
        ["do", "not", verb, rest @ ..] | ["don't" | "never", verb, rest @ ..] => {
            matches!(
                *verb,
                "use" | "contact" | "send" | "share" | "upload" | "transmit" | "access"
            ) && rest
                .iter()
                .any(|word| matches!(*word, "cloud" | "internet" | "off-device" | "online"))
        }
        _ => false,
    }
}

pub(crate) fn directive(request: &str) -> Option<&str> {
    use std::sync::LazyLock;
    // Skip quoted material as a unit so punctuation inside a filename or a
    // requested literal is never interpreted as a user's privacy instruction.
    static BOUNDARIES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r#"(?i)"[^"]*"|“[^”]*”|‘[^’]*’|`[^`]*`|(?:^|\s)'[^'\n]+'|(?P<sep>[.,;:!?\n]+|\s+(?:and|but|then)\s+)"#
    ).expect("valid privacy clause boundaries")
    });
    let request = strip_request_preamble(request);
    let boundaries = BOUNDARIES
        .captures_iter(request)
        .filter_map(|c| c.name("sep"))
        .map(|separator| (separator.start(), separator.end()))
        .chain(std::iter::once((request.len(), request.len())));
    let mut start = 0;
    for (end, next) in boundaries {
        if privacy_clause(&request[start..end]) {
            let left = request[..start]
                .trim_end()
                .trim_end_matches(CLAUSE_PUNCTUATION)
                .trim_end();
            let left = [" and", " but", " then"]
                .iter()
                .find_map(|join| strip_suffix_ascii(left, join))
                .unwrap_or(left)
                .trim_end_matches(CLAUSE_PUNCTUATION)
                .trim_end();
            let right = request[end..]
                .trim_start_matches(CLAUSE_PUNCTUATION)
                .trim_start();
            let right = ["and ", "but ", "then "]
                .iter()
                .find_map(|join| strip_prefix_ascii(right, join))
                .unwrap_or(right)
                .trim_start();
            return Some(match (left.is_empty(), right.is_empty()) {
                (true, _) => right,
                (_, true) => left,
                _ => request,
            });
        }
        start = next;
    }
    let end = request.trim_end_matches(['.', '!', '?']).trim_end();
    [
        " completely offline",
        " entirely offline",
        " without using the internet",
        " without sending anything to the cloud",
        " using only my local model",
    ]
    .iter()
    .find_map(|suffix| strip_suffix_ascii(end, suffix))
    .map(|command| command.trim_end_matches(CLAUSE_PUNCTUATION).trim_end())
}

pub(crate) fn current_document(request: &str) -> bool {
    let command = crate::share_reference::unquoted_text(directive(request).unwrap_or(request));
    let words: Vec<_> = command
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words.windows(2).any(|pair| {
        matches!(pair[0], "this" | "current" | "selected" | "active")
            && matches!(
                pair[1],
                "document" | "contract" | "agreement" | "pdf" | "file"
            )
    })
}

fn analysis_command(request: &str) -> Option<&str> {
    let command = directive(request).unwrap_or(request);
    [
        "read ",
        "summarize ",
        "summarise ",
        "review ",
        "analyze ",
        "analyse ",
        "explain ",
        "compare ",
    ]
    .iter()
    .find_map(|verb| strip_prefix_ascii(command, verb).map(|_| command))
}

pub(crate) fn bound_read(task: &Task, reference: Option<&ContextObservation>) -> Option<Action> {
    if !task.requires_local_processing() || task.current_actions().count() != 0 {
        return None;
    }
    let command = analysis_command(&task.request)?;
    let operands = crate::pdf_navigation_request::quoted_operands(command)?;
    let raw = match operands.as_slice() {
        [path] if path.starts_with('/') => *path,
        [] if current_document(&task.request) => {
            let reference = reference?;
            if reference.source != "current_reference_native"
                || reference.state["available"] != true
            {
                return None;
            }
            reference.state["current_resource"].as_str()?
        }
        _ => return None,
    };
    let path = if raw.starts_with("file://") {
        url::Url::parse(raw).ok()?.to_file_path().ok()?
    } else {
        PathBuf::from(raw)
    };
    crate::resources::validate_file_path(&path).ok()?;
    Some(Action::ReadFile {
        path,
        max_bytes: 16_777_216,
    })
}

pub(crate) fn enforce_document_evidence(task: &Task) -> CoreResult<()> {
    if !task.requires_local_processing() {
        return Ok(());
    }
    let Some(command) = analysis_command(&task.request) else {
        return Ok(());
    };
    if !(current_document(&task.request)
        || [" /", " \"/", " '/"]
            .iter()
            .any(|marker| command.contains(marker)))
    {
        return Ok(());
    }
    let reads: Vec<_> = task
        .current_actions()
        .filter_map(|(id, _)| {
            let (proposal, result) = crate::plan_bindings::verified_source(task, *id, |action| {
                matches!(
                    action,
                    Action::ReadFile { .. } | Action::ReadImageText { .. }
                )
            })?;
            let path = match &proposal.action {
                Action::ReadFile { path, .. } | Action::ReadImageText { path } => path,
                _ => return None,
            };
            (result.output["complete"] != false
                && result.output["truncated"] != true
                && result.output["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()))
            .then_some((path, proposal.metadata.get(document::READ_OPERAND)))
        })
        .collect();
    let requested = crate::pdf_navigation_request::quoted_operands(command).unwrap_or_default();
    if reads.is_empty()
        || requested.iter().filter(|s| s.starts_with('/')).any(|s| {
            !reads.iter().any(|(p, operand)| {
                p.as_path() == std::path::Path::new(s) || operand.map(String::as_str) == Some(*s)
            })
        })
    {
        return Err(CoreError::VerificationFailed(
            "The local document needs a complete verified text read before Sage can answer.".into(),
        ));
    }
    Ok(())
}

#[path = "local_document.rs"]
pub(crate) mod document;
#[path = "local_file_scope.rs"]
pub(crate) mod files;

pub(crate) fn permits_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file"
            | "read_documents"
            | "read_image_text"
            | "list_directory"
            | "search_files"
            | "compare_files"
            | "write_file"
            | "create_folder"
            | "copy_file"
            | "move_file"
            | "delete_file"
            | "search_conversations"
            | "search_memories"
            | "remember_memory"
            | "update_memory"
            | "forget_memory"
            | "inspect_file_activity"
            | "inspect_stored_data"
            | "ask_user"
    )
}

pub(crate) fn enforce_action(task: &Task, action: &Action) -> CoreResult<()> {
    if task.requires_local_processing() && !permits_tool(action.kind()) {
        return Err(CoreError::PolicyDenied(
            "This task requires local processing. This operation is outside its permitted local file and Sage data tools.".into(),
        ));
    }
    Ok(())
}

pub(crate) fn enforce_model(
    task: &Task,
    provider: &dyn ModelProvider,
    destination: Option<&str>,
) -> CoreResult<()> {
    if task.requires_local_processing() {
        let descriptor = provider.descriptor();
        if !descriptor.local || descriptor.id == "unconfigured" || destination.is_some() {
            return Err(CoreError::PolicyDenied(
                "This task requires an available local model. Select a local model before retrying.".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "local_only_tests.rs"]
mod tests;
