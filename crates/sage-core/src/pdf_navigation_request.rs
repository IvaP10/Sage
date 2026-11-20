//! Bind explicit PDF operands without dispatching an operation or reading the file.
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::{
    CoreError, CoreResult,
    contracts::Verdict,
    domain::{Action, ActionGraph, Task},
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
};

pub(crate) fn explicit_current_reference(request: &str) -> bool {
    let text = crate::share_reference::unquoted_text(request);
    let words = text
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty() && *word != "local")
        .collect::<Vec<_>>();
    words.windows(2).any(|pair| {
        matches!(pair[0], "this" | "that" | "current" | "selected" | "active") && pair[1] == "pdf"
    })
}

pub(crate) fn quoted_operands(mut text: &str) -> Option<Vec<&str>> {
    let mut operands = Vec::new();
    while let Some(start) = text.find(['"', '`', '“', '”']) {
        let suffix = &text[start..];
        let opening = suffix.chars().next()?;
        let closing = match opening {
            '"' | '`' => opening,
            '“' => '”',
            _ => return None,
        };
        let (value, rest) = suffix[opening.len_utf8()..].split_once(closing)?;
        operands.push(value);
        text = rest;
    }
    Some(operands)
}

#[derive(Debug)]
pub(crate) struct RequestedPdf {
    path: Option<PathBuf>,
    query: Option<String>,
    occurrence: Option<u32>,
    semantic: Option<bool>,
}

fn described_passage(request: &str) -> Option<String> {
    let tail = request
        .rsplit_once(['"', '`', '”'])
        .map_or(request, |(_, tail)| tail);
    let lower = tail.to_ascii_lowercase();
    let (position, marker) = [" where ", " that ", " about "]
        .into_iter()
        .flat_map(|marker| lower.match_indices(marker))
        .filter(|(position, marker)| {
            let after = &lower[position + marker.len()..];
            *marker != " that " || (!after.starts_with("pdf") && !after.starts_with("local pdf"))
        })
        .min_by_key(|(position, _)| *position)?;
    let subject = tail[position + marker.len()..]
        .trim()
        .trim_end_matches(['.', '?', '!'])
        .trim_end();
    (!subject.is_empty()).then(|| subject.to_owned())
}

impl RequestedPdf {
    pub(crate) fn standalone_subject(request: &str) -> bool {
        if Self::parse(request).is_none_or(|parsed| parsed.semantic != Some(true)) {
            return false;
        }
        let text = crate::share_reference::unquoted_text(request);
        let text = text.trim().trim_end_matches(['.', '?', '!']);
        !text.contains(['.', '?', '!', ';', '\n', ','])
            && ![" and ", " then ", " also ", " afterwards ", " plus "]
                .iter()
                .any(|connector| text.contains(connector))
    }

    fn parse(request: &str) -> Option<Self> {
        let unquoted = crate::share_reference::unquoted_text(request);
        let mut words = unquoted.split_whitespace();
        let first = words.next()?;
        let verb = if first == "please" {
            words.next()?
        } else {
            first
        };
        if !matches!(verb, "find" | "highlight" | "show" | "locate" | "search")
            || [" don't ", " not ", " except ", " unless ", " or "]
                .iter()
                .any(|qualifier| unquoted.contains(qualifier))
        {
            return None;
        }
        let mut path = None;
        let mut query = None;
        for value in quoted_operands(request)? {
            let quoted_path = Path::new(value);
            if quoted_path.is_absolute() {
                if path.is_some()
                    || !quoted_path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
                {
                    return None;
                }
                path = Some(quoted_path.to_path_buf());
            } else if query.replace(value.to_owned()).is_some() {
                return None;
            }
        }
        if query.is_none()
            && !unquoted
                .split(|character: char| !character.is_alphanumeric())
                .any(|word| {
                    matches!(
                        word,
                        "part"
                            | "passage"
                            | "section"
                            | "sentence"
                            | "paragraph"
                            | "phrase"
                            | "word"
                            | "text"
                            | "where"
                            | "match"
                    )
                })
        {
            return None;
        }
        if explicit_current_reference(request) == path.is_some() {
            return None;
        }
        let semantic = if query.is_some() {
            Some(false)
        } else {
            query = described_passage(request);
            query.is_some().then_some(true)
        };
        crate::pdf_navigation::validate(&Action::ShowPdfMatch {
            path: path.clone(),
            query: query.as_deref().unwrap_or("word").into(),
            occurrence: 1,
            semantic: semantic == Some(true),
        })
        .ok()?;
        Some(Self {
            path,
            query,
            occurrence: None,
            semantic,
        })
    }

    pub(crate) fn describe(task: &Task, planning: &mut PlanningContext) -> Option<Self> {
        if task.workflow_run
            || task.background
            || task.recovery_attempt
            || task.continuation_of.is_some()
            || task.tool_results.iter().any(|result| {
                result.tool == "ask_user"
                    && result.verdict == Verdict::Confirmed
                    && task.action_is_current(result.action_id)
            })
        {
            return None;
        }
        let mut requested = Self::parse(&task.request)?;
        requested.occurrence = if requested.semantic == Some(true) {
            Some(1)
        } else {
            Self::single_highlight_occurrence(&task.request)
        };
        let tool = planning
            .available_tools
            .iter_mut()
            .find(|tool| tool.name == "show_pdf_match")?;
        tool.input_schema = crate::pdf_navigation::schema(requested.semantic);
        let bind = |schema: &mut serde_json::Value| {
            schema["properties"]["path"]["const"] = json!(requested.path);
            if let Some(query) = &requested.query {
                schema["properties"]["query"]["const"] = json!(query);
            }
            if let Some(occurrence) = requested.occurrence {
                schema["properties"]["occurrence"]["const"] = json!(occurrence);
            }
        };
        if let Some(alternatives) = tool
            .input_schema
            .get_mut("anyOf")
            .and_then(serde_json::Value::as_array_mut)
        {
            for schema in alternatives {
                bind(schema);
            }
        } else {
            bind(&mut tool.input_schema);
        }
        if task.actions.is_empty()
            && planning
                .current_state
                .get(crate::tool_discovery::PREPARED_SCHEMA)
                .is_none()
        {
            planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                json!("show_pdf_match");
        }
        Some(requested)
    }

    pub(crate) fn validate_proposals(&self, graph: &ActionGraph) -> CoreResult<()> {
        for node in &graph.nodes {
            let Action::ShowPdfMatch {
                path,
                query,
                occurrence,
                semantic,
            } = &node.proposal.action
            else {
                continue;
            };
            let field = if path.as_deref().map(Path::as_os_str)
                != self.path.as_deref().map(Path::as_os_str)
            {
                "/path"
            } else if self
                .query
                .as_ref()
                .is_some_and(|expected| expected != query)
            {
                "/query"
            } else if self
                .occurrence
                .is_some_and(|expected| expected != *occurrence)
            {
                "/occurrence"
            } else if self.semantic.is_some_and(|expected| expected != *semantic) {
                "/semantic"
            } else {
                continue;
            };
            return Err(CoreError::ModelArguments(ArgumentFeedback {
                tool: "show_pdf_match".into(),
                issues: vec![ArgumentIssue {
                    path: field.into(),
                    problem: "Use the explicit PDF operand already bound from the request.".into(),
                }],
            }));
        }
        Ok(())
    }

    pub(crate) fn single_highlight_occurrence(request: &str) -> Option<u32> {
        if Self::parse(request).is_none_or(|parsed| parsed.semantic != Some(false)) {
            return None;
        }
        let text = crate::share_reference::unquoted_text(request);
        let words = text
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut words = words.strip_prefix("please ").unwrap_or(&words);
        let (verb, rest) = words.split_once(' ')?;
        if !matches!(verb, "find" | "locate" | "highlight" | "show" | "search") {
            return None;
        }
        words = if verb == "search" {
            rest.strip_prefix("for ").unwrap_or(rest)
        } else {
            rest
        };
        let source = words.strip_prefix("quoted_text in ")?;
        let (source, followup) = source.split_once(" and ").unwrap_or((source, ""));
        let is_source = source == "quoted_text" || {
            let source = source.strip_prefix("the ").unwrap_or(source);
            source.split_once(' ').is_some_and(|(qualifier, noun)| {
                matches!(
                    qualifier,
                    "this" | "that" | "current" | "selected" | "active"
                ) && matches!(noun, "pdf" | "local pdf")
            })
        };
        if !is_source {
            return None;
        }
        if followup.is_empty() {
            return Some(1);
        }
        let (verb, descriptor) = followup.split_once(' ')?;
        if !matches!(verb, "highlight" | "show") {
            return None;
        }
        let descriptor = descriptor.strip_prefix("the ").unwrap_or(descriptor);
        match descriptor {
            "match" | "first match" => Some(1),
            "second match" => Some(2),
            "third match" => Some(3),
            _ => descriptor
                .strip_prefix("match ")?
                .parse::<u32>()
                .ok()
                .filter(|number| (1..=100).contains(number)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_pdf_operands_preserve_paths_phrases_and_current_references() {
        let named = RequestedPdf::parse("Find \"Two Words\" in `/work/Test Paper.PDF`.").unwrap();
        assert_eq!(named.path, Some("/work/Test Paper.PDF".into()));
        assert_eq!(named.query.as_deref(), Some("Two Words"));
        assert_eq!(named.semantic, Some(false));
        let current =
            RequestedPdf::parse("Find the part in this PDF that explains the protocol").unwrap();
        assert_eq!(current.path, None);
        assert_eq!(current.query.as_deref(), Some("explains the protocol"));
        assert_eq!(current.semantic, Some(true));
        assert!(RequestedPdf::standalone_subject(
            "Find the part in this PDF that explains the protocol."
        ));
        assert!(!RequestedPdf::standalone_subject(
            "Find the part in this PDF that explains the protocol, then summarize it."
        ));
        let named_topic = RequestedPdf::parse(
            "Show the section in `/work/What About It.pdf` where participants were selected.",
        )
        .unwrap();
        assert_eq!(
            named_topic.query.as_deref(),
            Some("participants were selected")
        );
        assert_eq!(named_topic.semantic, Some(true));
        assert_eq!(
            RequestedPdf::single_highlight_occurrence(
                "Find \"two words\" in this PDF and highlight the first match."
            ),
            Some(1)
        );
        assert_eq!(
            RequestedPdf::single_highlight_occurrence(
                "Find \"two words\" in this PDF and highlight match 7."
            ),
            Some(7)
        );
        assert_eq!(
            RequestedPdf::single_highlight_occurrence(
                "Find \"two words\" in this PDF and highlight the first match, then summarize it."
            ),
            None
        );
        for request in [
            "Rewrite \"find a word in this PDF\"",
            "Find \"notes\" in this PDF or another one",
            "Find \"notes\" in \"/work/a.pdf\" and \"/work/b.pdf\"",
            "Find \"notes\" in \"/work/a.docx\"",
            "Show me a summary of this PDF",
            "Find this PDF in my Downloads",
        ] {
            assert!(RequestedPdf::parse(request).is_none(), "{request}");
        }
    }
}
