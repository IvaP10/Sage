//! Preserve explicit file metadata operands without dispatching a search.
use chrono::{DateTime, Utc};
use serde_json::json;

use crate::{
    CoreError, CoreResult,
    contracts::Verdict,
    domain::{Action, ActionGraph, Task},
    execution::search::{self, FileSearchFilter, FileTimestamp, TimestampWindow},
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
};

fn stated_filter(request: &str) -> Option<FileSearchFilter> {
    let unquoted = crate::share_reference::unquoted_text(request);
    let words = unquoted
        .split_whitespace()
        .map(|word| word.trim_end_matches(['.', ',', ';', '!', '?']))
        .collect::<Vec<_>>();
    let metadata_only = words.windows(2).any(|pair| pair == ["metadata", "only"])
        || words.contains(&"metadata-only");
    if !metadata_only
        || words.iter().any(|word| {
            matches!(
                *word,
                "not" | "don't" | "don’t" | "except" | "excluding" | "unless"
            )
        })
    {
        return None;
    }

    let mut extensions = words.iter().filter_map(|word| {
        word.strip_prefix('.')
            .filter(|suffix| search::valid_extension(suffix))
    });
    let extension = extensions.next()?;
    if extensions.next().is_some() {
        return None;
    }

    let parse_time = |text: &str| {
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.with_timezone(&Utc))
    };
    let mut windows = words.iter().enumerate().filter_map(|(index, word)| {
        let field = match *word {
            "created" => FileTimestamp::Created,
            "modified" => FileTimestamp::Modified,
            _ => return None,
        };
        let (start, end) = match words.get(index + 1..)? {
            ["from", start, "inclusive", "to", end, "exclusive", ..]
            | ["from", start, "to", end, "exclusive", ..]
            | ["from", start, "before", end, ..]
            | ["between", start, "and", end, "exclusive", ..] => (*start, *end),
            _ => return None,
        };
        let (from, before) = (parse_time(start)?, parse_time(end)?);
        (from < before).then_some(TimestampWindow {
            field,
            from,
            before,
        })
    });
    let timestamp = windows.next()?;
    if windows.next().is_some() {
        return None;
    }
    Some(FileSearchFilter {
        extensions: vec![extension.into()],
        timestamp: Some(timestamp),
        ..FileSearchFilter::default()
    })
}

pub(crate) fn describe(task: &Task, planning: &mut PlanningContext) -> Option<FileSearchFilter> {
    if task.tool_results.iter().any(|result| {
        result.tool == "ask_user"
            && result.verdict == Verdict::Confirmed
            && task.action_is_current(result.action_id)
    }) {
        return None;
    }
    let filter = stated_filter(&task.request)?;
    let tool = planning
        .available_tools
        .iter_mut()
        .find(|tool| tool.name == "search_files")?;
    tool.input_schema = search::input_schema(Some(&filter));
    tool.description = "Find files using the exact extension and metadata time window the user supplied. Return file names without opening file contents.".into();
    if planning
        .current_state
        .get(crate::tool_discovery::PREPARED_SCHEMA)
        .is_none()
    {
        planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] = json!("search_files");
    }
    Some(filter)
}

pub(crate) fn validate_proposals(
    graph: &ActionGraph,
    requested: &FileSearchFilter,
) -> CoreResult<()> {
    for node in &graph.nodes {
        let action = &node.proposal.action;
        let issue = match action {
            Action::SearchFiles { query, .. } if !query.is_empty() => Some((
                "/query",
                "Use the bound empty query for this metadata-only search.",
            )),
            Action::SearchFiles { filter, .. } if filter.as_ref() != Some(requested) => Some((
                "/filter",
                "Use the bound extension and timestamp window from the prepared definition.",
            )),
            Action::ReadFile { .. } => Some((
                "/path",
                "The request specifies metadata only. Use the prepared search_files definition.",
            )),
            _ => None,
        };
        if let Some((path, problem)) = issue {
            return Err(CoreError::ModelArguments(ArgumentFeedback {
                tool: action.kind().into(),
                issues: vec![ArgumentIssue {
                    path: path.into(),
                    problem: problem.into(),
                }],
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_metadata_filter_binds_only_an_unambiguous_extension_and_window() {
        let request = "Find .JPEG files created between 2026-01-15T08:00:00+05:30 and 2026-01-15T09:00:00+05:30 exclusive. Metadata-only.";
        let filter = stated_filter(request).unwrap();
        assert_eq!(filter.extensions, ["jpeg"]);
        let window = filter.timestamp.unwrap();
        assert_eq!(window.field, FileTimestamp::Created);
        assert_eq!(
            window.from,
            "2026-01-15T02:30:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            window.before,
            "2026-01-15T03:30:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        for request in [
            request.replace("exclusive", "inclusive"),
            request.replace("Metadata-only.", "Read the content."),
            request.replace(".JPEG", ".JPEG and .PNG"),
            request.replace("Find", "Find everything except"),
            format!("Summarize the command \"{request}\""),
        ] {
            assert!(stated_filter(&request).is_none(), "{request}");
        }
    }
}
