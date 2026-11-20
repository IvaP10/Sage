//! Bind explicitly ordered operands to the existing tools. The planner
//! still chooses each action and the broker separately approves its effect.
use std::path::PathBuf;

use serde_json::json;

use crate::{
    CoreError, CoreResult,
    contracts::{ToolResult, Verdict},
    domain::{Action, ActionGraph, Task},
    image_pdf::VerifiedImagePdf,
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
};

pub(crate) struct OrderedImages {
    images: Vec<PathBuf>,
    destination: PathBuf,
    open_result: bool,
}

impl OrderedImages {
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
                "" | "the" | "images" | "and" | "then" | "followed" | "by" => {}
                _ => return None,
            }
        }
        let output = output.strip_prefix("a pdf at ").unwrap_or(output);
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
        crate::image_pdf::validate(&Action::ComposeImagePdf {
            images: paths.clone().into(),
            destination: destination.clone(),
        })
        .ok()?;
        Some(Self {
            images: paths,
            destination,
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
        let tool = planning
            .available_tools
            .iter_mut()
            .find(|tool| tool.name == "compose_image_pdf")?;
        tool.input_schema["properties"]["images"]["const"] = json!(requested.images);
        tool.input_schema["properties"]["destination"]["const"] = json!(requested.destination);
        if task.actions.is_empty()
            && planning
                .current_state
                .get(crate::tool_discovery::PREPARED_SCHEMA)
                .is_none()
        {
            planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                json!("compose_image_pdf");
        }
        Some(requested)
    }

    pub(crate) fn validate_proposals(&self, graph: &ActionGraph) -> CoreResult<()> {
        for node in &graph.nodes {
            let Action::ComposeImagePdf {
                images,
                destination,
            } = &node.proposal.action
            else {
                continue;
            };
            if images.paths() != Some(self.images.as_slice()) {
                return Err(argument(
                    "compose_image_pdf",
                    "/images",
                    "Use the exact list in the requested order.",
                ));
            }
            if destination != &self.destination {
                return Err(argument(
                    "compose_image_pdf",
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

pub(crate) fn verified_source(task: &Task) -> Option<(VerifiedImagePdf, &ToolResult)> {
    let mut results = task.tool_results.iter().filter(|result| {
        result.tool == "compose_image_pdf"
            && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id
            && task.action_is_current(result.action_id)
    });
    let result = results.next()?;
    if results.next().is_some() {
        return None;
    }
    let state = task.actions.get(&result.action_id)?;
    if state.status != crate::domain::ActionStatus::Succeeded {
        return None;
    }
    Some((
        VerifiedImagePdf::from_verified(&state.proposal, &result.output).ok()?,
        result,
    ))
}

fn open_result(request: &str) -> Option<bool> {
    OrderedImages::parse(request)
        .map(|request| request.open_result)
        .or_else(|| {
            crate::finder_image_pdf::Request::parse(request).map(|request| request.open_result)
        })
}

pub(crate) fn describe_open(
    task: &Task,
    planning: &mut PlanningContext,
) -> Option<VerifiedImagePdf> {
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

pub(crate) fn validate_open(graph: &ActionGraph, source: &VerifiedImagePdf) -> CoreResult<()> {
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
        return Some("Sage did not verify an assembled PDF for the requested images.");
    }
    open.then_some("Sage created and checked the PDF. Opening it was not verified.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_sequence_never_reorders_paths_or_assumes_missing_choices() {
        let request = "Combine \"/work/g.png\" and \"/work/a.jpg\" and \"/work/g.png\" into \"/work/new.pdf\" and open it.";
        let parsed = OrderedImages::parse(request).unwrap();
        assert_eq!(
            parsed.images,
            [
                PathBuf::from("/work/g.png"),
                "/work/a.jpg".into(),
                "/work/g.png".into()
            ]
        );
        assert_eq!(parsed.destination, PathBuf::from("/work/new.pdf"));
        assert!(parsed.open_result);
        for ambiguous in [
            request.replace(" into ", " in reverse order into "),
            request.replace("/work/new.pdf", "new.pdf"),
            request.replace("and open it.", "and send it to someone."),
        ] {
            assert!(OrderedImages::parse(&ambiguous).is_none(), "{ambiguous}");
        }
    }
}
