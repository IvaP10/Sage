//! Bind explicitly ordered operands to the existing tools. The planner
//! still chooses each action and the broker separately approves its effect.
use std::path::PathBuf;

use serde_json::json;

use crate::{
    CoreError, CoreResult,
    contracts::{ToolResult, Verdict},
    domain::{Action, ActionGraph, Task},
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
    pdf_assembly::{self, MERGE_TOOL, VerifiedPdf},
};

pub(crate) struct OrderedSources {
    action: Action,
    open_result: bool,
}

impl OrderedSources {
    fn parse(request: &str) -> Option<Self> {
        let unquoted = crate::share_reference::unquoted_text(request);
        let normalized = unquoted
            .trim()
            .trim_end_matches(['.', '?', '!'])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let command = normalized.strip_prefix("please ").unwrap_or(&normalized);
        let (verb, operands) = command.split_once(' ')?;
        if !matches!(verb, "assemble" | "combine" | "convert" | "merge") {
            return None;
        }
        let (sources, output) = operands
            .split_once(" into ")
            .or_else(|| operands.split_once(" as "))?;
        let mut source_count = 0;
        for word in sources.split(|character: char| character.is_whitespace() || character == ',') {
            match word {
                "quoted_text" => source_count += 1,
                "" | "the" | "images" | "pdfs" | "documents" | "files" | "and" | "then"
                | "followed" | "by" => {}
                _ => return None,
            }
        }
        let output = ["a pdf at ", "one pdf at ", "a new pdf at "]
            .into_iter()
            .find_map(|prefix| output.strip_prefix(prefix))
            .unwrap_or(output);
        let tail = output.strip_prefix("quoted_text")?.trim();
        let open_result = match tail {
            "" => false,
            tail => {
                let open = tail
                    .strip_prefix("and ")
                    .or_else(|| tail.strip_prefix("then "))?;
                if !matches!(open, "open it" | "open the pdf" | "open the result") {
                    return None;
                }
                true
            }
        };
        let mut paths = crate::pdf_navigation_request::quoted_operands(request)?
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        let destination = paths.pop()?;
        if paths.len() != source_count {
            return None;
        }
        let action = if paths.iter().all(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        }) {
            Action::MergePdfDocuments {
                documents: paths,
                destination,
            }
        } else {
            Action::ComposeImagePdf {
                images: paths.into(),
                destination,
            }
        };
        pdf_assembly::validate(&action).ok()?;
        Some(Self {
            action,
            open_result,
        })
    }

    pub(crate) fn describe(task: &Task, planning: &mut PlanningContext) -> Option<Self> {
        if task.tool_results.iter().any(|result| {
            result.tool == "ask_user"
                && result.verdict == Verdict::Confirmed
                && task.action_is_current(result.action_id)
        }) {
            return None;
        }
        let requested = Self::parse(&task.request)?;
        let (property, paths, destination) = requested.operands();
        let tool = planning
            .available_tools
            .iter_mut()
            .find(|tool| tool.name == requested.action.kind())?;
        tool.input_schema["properties"][property]["const"] = json!(paths);
        tool.input_schema["properties"]["destination"]["const"] = json!(destination);
        if task.actions.is_empty()
            && planning
                .current_state
                .get(crate::tool_discovery::PREPARED_SCHEMA)
                .is_none()
        {
            planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                json!(requested.action.kind());
        }
        Some(requested)
    }

    fn operands(&self) -> (&'static str, &[PathBuf], &PathBuf) {
        match &self.action {
            Action::ComposeImagePdf {
                images,
                destination,
            } => ("images", images.paths().unwrap_or_default(), destination),
            Action::MergePdfDocuments {
                documents,
                destination,
            } => ("documents", documents, destination),
            _ => unreachable!(),
        }
    }

    pub(crate) fn validate_proposals(&self, graph: &ActionGraph, task: &Task) -> CoreResult<()> {
        let (property, paths, destination) = self.operands();
        let tool = self.action.kind();
        for node in &graph.nodes {
            let (proposed, output) = match &node.proposal.action {
                Action::ComposeImagePdf {
                    images,
                    destination,
                } if property == "images" => (images.paths(), destination),
                Action::MergePdfDocuments {
                    documents,
                    destination,
                } if property == "documents" => (Some(documents.as_slice()), destination),
                Action::AskUser { .. } => continue,
                Action::OpenLocalItem { path, application }
                    if self.open_result && tool == MERGE_TOOL =>
                {
                    let bound = if let Some((source, _)) = verified_source(task) {
                        path == &source.path
                    } else {
                        crate::plan_bindings::path_prerequisite(&node.proposal)?.is_some_and(|id| {
                            graph.nodes.iter().any(|prior| {
                                prior.proposal.id == id && prior.proposal.action == self.action
                            })
                        })
                    };
                    if !bound || application.is_some() {
                        return Err(argument(
                            "open_local_item",
                            "/path",
                            "Use the verified PDF merge as the file prerequisite and its registered handler.",
                        ));
                    }
                    continue;
                }
                _ if tool == MERGE_TOOL => {
                    return Err(argument(
                        tool,
                        "/",
                        "Use the reviewed PDF merge and only open it when the user requests that step.",
                    ));
                }
                _ => continue,
            };
            if proposed != Some(paths) {
                return Err(argument(
                    tool,
                    if property == "documents" {
                        "/documents"
                    } else {
                        "/images"
                    },
                    "Use the exact source list in the requested order.",
                ));
            }
            if destination != output {
                return Err(argument(
                    tool,
                    "/destination",
                    "Use the exact PDF destination already supplied.",
                ));
            }
        }
        Ok(())
    }
}

fn argument(tool: &str, path: &str, problem: &str) -> CoreError {
    CoreError::ModelArguments(ArgumentFeedback {
        tool: tool.into(),
        issues: vec![ArgumentIssue {
            path: path.into(),
            problem: problem.into(),
        }],
    })
}

pub(crate) fn verified_source(task: &Task) -> Option<(VerifiedPdf, &ToolResult)> {
    let mut results = task.tool_results.iter().filter(|result| {
        matches!(result.tool.as_str(), "compose_image_pdf" | MERGE_TOOL)
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    });
    let result = results.next()?;
    if results.next().is_some() {
        return None;
    }
    let state = task.actions.get(&result.action_id)?;
    if state.status != crate::domain::ActionStatus::Succeeded
        || state.proposal.action.kind() != result.tool
    {
        return None;
    }
    Some((
        VerifiedPdf::from_verified(&state.proposal, &result.output).ok()?,
        result,
    ))
}

fn open_result(request: &str) -> Option<bool> {
    OrderedSources::parse(request)
        .map(|request| request.open_result)
        .or_else(|| {
            crate::finder_image_pdf::Request::parse(request).map(|request| request.open_result)
        })
}

pub(crate) fn describe_open(task: &Task, planning: &mut PlanningContext) -> Option<VerifiedPdf> {
    if task.actions.len() != 1 || !open_result(&task.request)? {
        return None;
    }
    let (source, _) = verified_source(task)?;
    let tool = planning
        .available_tools
        .iter_mut()
        .find(|tool| tool.name == "open_local_item")?;
    tool.input_schema["properties"]["path"]["const"] = json!(source.path);
    tool.input_schema["properties"]["application"]["const"] = serde_json::Value::Null;
    tool.description = "Open the verified PDF in its registered handler. The exact file and handler choice are already bound.".into();
    if planning
        .current_state
        .get(crate::tool_discovery::PREPARED_SCHEMA)
        .is_none()
    {
        planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] = json!("open_local_item");
    }
    Some(source)
}

pub(crate) fn validate_open(graph: &ActionGraph, source: &VerifiedPdf) -> CoreResult<()> {
    if graph.nodes.iter().any(|node| matches!(&node.proposal.action,
        Action::OpenLocalItem { path, application } if path != &source.path || application.is_some()))
    {
        return Err(argument("open_local_item", "/path",
            "Use the exact verified PDF and registered handler already bound from the preceding result."));
    }
    Ok(())
}

pub(crate) fn completion(task: &Task) -> Option<String> {
    let open = open_result(&task.request)?;
    let (source, result) = verified_source(task)?;
    if !open {
        if let Some(counts) = &source.source_page_counts {
            return (task
                .current_actions()
                .filter(|(_, state)| !matches!(state.proposal.action, Action::AskUser { .. }))
                .count()
                == 1)
                .then(|| {
                    format!(
                        "Merged {} PDFs into {}. Verified all {} pages in order.",
                        counts.len(),
                        source.path.display(),
                        source.page_count
                    )
                });
        }
        return (task.actions.len() == 1).then(|| result.summary.clone());
    }
    let opened = task.actions.len() == 2 && task.tool_results.iter().any(|opened| {
        opened.tool == "open_local_item" && opened.verdict == Verdict::Confirmed
            && task.action_is_current(opened.action_id)
            && task.actions.get(&opened.action_id).is_some_and(|state| {
                matches!(&state.proposal.action, Action::OpenLocalItem { path, .. } if path == &source.path)
            })
    });
    opened.then(|| {
        format!(
            "Created and opened the verified PDF with {} pages.",
            source.page_count
        )
    })
}

pub(crate) fn unfulfilled(task: &Task) -> Option<&'static str> {
    let open = open_result(&task.request)?;
    if completion(task).is_some() {
        return None;
    }
    if verified_source(task).is_none() {
        return Some("Sage could not verify a PDF for the requested source files.");
    }
    open.then_some("Sage created and checked the PDF. Opening it was not verified.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_sequence_never_reorders_paths_or_assumes_missing_choices() {
        let request = "Combine \"/work/g.png\" and \"/work/a.jpg\" and \"/work/g.png\" into \"/work/new.pdf\" and open it.";
        let parsed = OrderedSources::parse(request).unwrap();
        let (_, paths, destination) = parsed.operands();
        assert_eq!(
            paths,
            [
                PathBuf::from("/work/g.png"),
                "/work/a.jpg".into(),
                "/work/g.png".into()
            ]
        );
        assert_eq!(destination, &PathBuf::from("/work/new.pdf"));
        assert!(parsed.open_result);
        for ambiguous in [
            request.replace(" into ", " in reverse order into "),
            request.replace("/work/new.pdf", "new.pdf"),
            request.replace("and open it.", "and send it to someone."),
        ] {
            assert!(OrderedSources::parse(&ambiguous).is_none(), "{ambiguous}");
        }
    }

    #[test]
    fn explicit_pdf_operands_bind_an_ordered_merge_and_separate_open_intent() {
        let request = "Merge the PDFs \"/work/Zeta.PDF\", followed by \"/work/Alpha.pdf\" into a new PDF at \"/work/combined.pdf\".";
        let parsed = OrderedSources::parse(request).unwrap();
        assert_eq!(
            parsed.action,
            Action::MergePdfDocuments {
                documents: vec!["/work/Zeta.PDF".into(), "/work/Alpha.pdf".into()],
                destination: "/work/combined.pdf".into(),
            }
        );
        assert!(!parsed.open_result);
        assert!(
            OrderedSources::parse(&request.replace(".pdf\".", ".pdf\" then open the result."))
                .unwrap()
                .open_result
        );
        assert!(OrderedSources::parse(&request.replace("Alpha.pdf", "Alpha.png")).is_none());
        assert!(
            OrderedSources::parse(&request.replace(" into ", " in reverse order into ")).is_none()
        );
    }
}
