//! Resolve selected local files into an exact, reviewed PDF input.
use std::{collections::BTreeSet, io::ErrorKind, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    CoreError, CoreResult,
    domain::{Action, ActionGraph, ActionProposal, LocalFileInputs, LocalFileSelection, Task},
    execution::{bridge::AdapterBridge, io::bounded_read},
    finder_selection::{self, FilenameOrder},
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
    pdf_assembly,
    resources::ResourceResolver,
};

const SELECTION_REVIEW: &str = "finder_image_selection_review";
const SELECTED_INPUT: LocalFileInputs = LocalFileInputs::Selection {
    source: LocalFileSelection::FinderSelection,
};

#[derive(Debug)]
pub(crate) struct Request {
    expected_count: Option<usize>,
    order: FilenameOrder,
    destination: Option<PathBuf>,
    pub(crate) open_result: bool,
}

impl Request {
    pub(crate) fn for_task(task: &Task) -> Option<Self> {
        if task.background
            || task.workflow_run
            || task.recovery_attempt
            || task.continuation_of.is_some()
            || task.is_setup_check()
            || !task.actions.is_empty()
        {
            return None;
        }
        Self::parse(&task.request)
    }

    pub(crate) fn parse(request: &str) -> Option<Self> {
        let normalized = crate::share_reference::unquoted_text(request)
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let normalized = ["please ", "can you ", "could you "]
            .into_iter()
            .find_map(|prefix| normalized.strip_prefix(prefix))
            .unwrap_or(&normalized);
        let (verb, operands) = normalized.split_once(' ')?;
        if !matches!(verb, "assemble" | "combine" | "convert" | "merge" | "turn") {
            return None;
        }
        let (sources, output) = operands
            .split_once(" into ")
            .or_else(|| operands.split_once(" as "))?;
        let (sources, source_order) = split_order(sources);
        let sources = sources.strip_suffix(" in finder").unwrap_or(sources);
        let sources = sources.strip_prefix("the ").unwrap_or(sources);
        let (scope, item) = sources.split_once(' ')?;
        if !matches!(scope, "these" | "selected" | "highlighted") {
            return None;
        }
        let (count, kind) = item.rsplit_once(' ').map_or(("", item), |(count, kind)| {
            (count.strip_suffix(" selected").unwrap_or(count), kind)
        });
        if !matches!(
            kind,
            "images" | "photos" | "pictures" | "image" | "photo" | "picture"
        ) {
            return None;
        }
        let expected_count = match count {
            "" | "selected" => matches!(kind, "image" | "photo" | "picture").then_some(1),
            count => Some(finder_selection::number(count)?),
        };

        let (output, open_result) = if let Some(output) = [
            " without opening it",
            " without opening",
            " and keep it closed",
        ]
        .into_iter()
        .find_map(|suffix| output.strip_suffix(suffix))
        {
            (output, false)
        } else {
            let output = [
                " and open it",
                " then open it",
                " and open the pdf",
                " and show me the result",
            ]
            .into_iter()
            .find_map(|suffix| output.strip_suffix(suffix))
            .unwrap_or(output);
            (output, true)
        };
        let (output, output_order) = split_order(output);
        if source_order.is_some() && output_order.is_some() && source_order != output_order {
            return None;
        }
        let order = source_order
            .or(output_order)
            .unwrap_or(FilenameOrder::Ascending);
        let quoted = crate::pdf_navigation_request::quoted_operands(request)?;
        let destination = match (output, quoted.as_slice()) {
            ("a pdf" | "one pdf" | "a single pdf" | "pdf", []) => None,
            (
                "quoted_text"
                | "a pdf at quoted_text"
                | "one pdf at quoted_text"
                | "a single pdf at quoted_text",
                [path],
            ) => {
                let path = PathBuf::from(path);
                pdf_assembly::validate(&Action::ComposeImagePdf {
                    images: SELECTED_INPUT,
                    destination: path.clone(),
                })
                .ok()?;
                Some(path)
            }
            _ => return None,
        };
        Some(Self {
            expected_count,
            order,
            destination,
            open_result,
        })
    }

    pub(crate) async fn capture(
        self,
        adapters: &AdapterBridge,
        resolver: &ResourceResolver,
    ) -> CoreResult<Selection> {
        let binding = finder_selection::Binding::capture(adapters).await?;
        if let Some(count) = self.expected_count
            && count != binding.paths().len()
        {
            return Err(CoreError::InvalidAction(format!(
                "You specified {count} images, and Finder has {} items selected.",
                binding.paths().len()
            )));
        }
        let mut images = pdf_assembly::inspect_selection(resolver, binding.paths().to_vec()).await?;
        images.sort_by(|first, second| self.order.compare(&first.path, &second.path));
        if images
            .iter()
            .map(|image| &image.path)
            .collect::<BTreeSet<_>>()
            .len()
            != images.len()
        {
            return Err(CoreError::InvalidAction(
                "Choose distinct local images in Finder".into(),
            ));
        }
        let review = Review {
            binding,
            order: self.order,
            images_sha256: pdf_assembly::images_digest(&images)?,
        };
        let paths = images
            .into_iter()
            .map(|image| image.path)
            .collect::<Vec<_>>();
        let destination = match self.destination {
            Some(path) => path,
            None => default_destination(&paths, resolver).await?,
        };
        Ok(Selection {
            paths,
            destination,
            review,
        })
    }
}

fn split_order(text: &str) -> (&str, Option<FilenameOrder>) {
    for (suffix, order) in [
        (" in reverse filename order", FilenameOrder::Descending),
        (" in descending filename order", FilenameOrder::Descending),
        (" in reverse alphabetical order", FilenameOrder::Descending),
        (" in reverse order", FilenameOrder::Descending),
        (" in ascending filename order", FilenameOrder::Ascending),
        (" in filename order", FilenameOrder::Ascending),
        (" in alphabetical order", FilenameOrder::Ascending),
        (" in the correct order", FilenameOrder::Ascending),
        (" in order", FilenameOrder::Ascending),
    ] {
        if let Some(operand) = text.strip_suffix(suffix) {
            return (operand, Some(order));
        }
    }
    (text, None)
}

async fn default_destination(
    paths: &[PathBuf],
    resolver: &ResourceResolver,
) -> CoreResult<PathBuf> {
    let parent = paths
        .first()
        .and_then(|path| path.parent())
        .filter(|parent| paths.iter().all(|path| path.parent() == Some(parent)))
        .ok_or_else(|| {
            CoreError::InvalidAction(
                "The selected images span folders. Specify an absolute PDF destination.".into(),
            )
        })?
        .to_owned();
    let resolver = resolver.clone();
    bounded_read(move |_| {
        for suffix in 1..=100 {
            let filename = if suffix == 1 {
                "Images.pdf".into()
            } else {
                format!("Images {suffix}.pdf")
            };
            let path = parent.join(filename);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    return resolver.prepare_new_pdf_path(&path);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(CoreError::InvalidAction(
            "Specify an unused PDF destination.".into(),
        ))
    })
    .await
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    binding: finder_selection::Binding,
    order: FilenameOrder,
    images_sha256: String,
}

pub(crate) struct Selection {
    paths: Vec<PathBuf>,
    destination: PathBuf,
    review: Review,
}

impl Selection {
    pub(crate) fn describe(&self, task: &Task, planning: &mut PlanningContext) {
        let Some(tool) = planning
            .available_tools
            .iter_mut()
            .find(|tool| tool.name == "compose_image_pdf")
        else {
            return;
        };
        tool.input_schema["properties"]["images"] = json!({
            "const": SELECTED_INPUT, "description": "The exact Finder selection is already bound by Sage."
        });
        tool.input_schema["properties"]["destination"]["const"] = json!(self.destination);
        tool.description = "Create one PDF from the bound Finder selection. The inputs, page order, and unused destination are already bound for review.".into();
        if task.actions.is_empty()
            && planning
                .current_state
                .get(crate::tool_discovery::PREPARED_SCHEMA)
                .is_none()
        {
            planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                json!("compose_image_pdf");
        }
    }
}

pub(crate) fn bind_graph(graph: &mut ActionGraph, selection: Option<&Selection>) -> CoreResult<()> {
    for node in &mut graph.nodes {
        let proposal = &mut node.proposal;
        let Action::ComposeImagePdf {
            images,
            destination,
        } = &mut proposal.action
        else {
            continue;
        };
        let Some(selection) = selection else {
            if *images == SELECTED_INPUT {
                return Err(arguments(
                    "/images",
                    "Use exact source paths unless Sage has bound a fresh Finder selection.",
                ));
            }
            continue;
        };
        if *images != SELECTED_INPUT {
            return Err(arguments(
                "/images",
                "Use the exact Finder selection already bound by Sage.",
            ));
        }
        if *destination != selection.destination {
            return Err(arguments(
                "/destination",
                "Use the exact unused PDF path already bound by Sage.",
            ));
        }
        *images = selection.paths.clone().into();
        proposal.metadata.insert(
            SELECTION_REVIEW.into(),
            serde_json::to_string(&selection.review)?,
        );
    }
    Ok(())
}

fn arguments(path: &str, problem: &str) -> CoreError {
    CoreError::ModelArguments(ArgumentFeedback {
        tool: "compose_image_pdf".into(),
        issues: vec![ArgumentIssue {
            path: path.into(),
            problem: problem.into(),
        }],
    })
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    let Some(review) = proposal.metadata.remove(SELECTION_REVIEW) else {
        return pdf_assembly::prepare(resolver, proposal).await;
    };
    let review: Review = serde_json::from_str(&review)?;
    review.binding.recheck(adapters).await?;
    pdf_assembly::prepare_ordered(
        resolver,
        proposal,
        Some((review.order, review.images_sha256)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::bridge::AdapterEndpoint;
    use sage_protocol::sage::ipc::v2 as wire;
    use tokio::sync::{mpsc, watch};
    use uuid::Uuid;

    #[test]
    fn contextual_operands_include_count_and_order_only_when_explicit_or_reviewable() {
        let request =
            Request::parse("Convert these ten images into one PDF in the correct order.").unwrap();
        assert_eq!(request.expected_count, Some(10));
        assert_eq!(request.order, FilenameOrder::Ascending);
        assert!(request.destination.is_none());
        assert!(request.open_result);

        let request = Request::parse("Merge the selected 13 pictures in Finder in reverse filename order into a PDF at \"/tmp/Examples.pdf\" without opening it.").unwrap();
        assert_eq!(request.expected_count, Some(13));
        assert_eq!(request.order, FilenameOrder::Descending);
        assert_eq!(request.destination, Some("/tmp/Examples.pdf".into()));
        assert!(!request.open_result);

        for request in [
            "What happens if I merge these images into one PDF?",
            "Convert these images into one PDF and share it with a coworker.",
            "Merge these images into a PDF in creation time order.",
            "Combine these images in reverse filename order into one PDF in filename order.",
            "Convert selected images into a PDF at \"relative.pdf\".",
        ] {
            assert!(Request::parse(request).is_none(), "{request}");
        }
    }

    #[tokio::test]
    async fn stale_finder_selection_or_file_identity_cannot_reach_approval() {
        for changed_selection in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let first = root.join("Shot 2.png");
            let second = root.join("Shot 10.png");
            for path in [&first, &second] {
                std::fs::write(path, b"fixture image metadata").unwrap();
            }
            let selected = [first.clone(), second.clone()];
            let (sender, mut requests) = mpsc::channel(2);
            let session = Uuid::new_v4().to_string();
            let (_core_data, core) = crate::preparation::tests::core();
            let adapters = core.adapters.clone();
            adapters
                .register(
                    "native",
                    &session,
                    wire::ClientKind::Macos as i32,
                    AdapterEndpoint {
                        requests: sender,
                        cancellations: None,
                        terminate: watch::channel(false).0,
                    },
                    &[finder_selection::FEATURE.into()],
                )
                .await
                .unwrap();
            let adapter = adapters.clone();
            let mock = tokio::spawn(async move {
                for round in 0..2 {
                    let request = requests.recv().await.unwrap();
                    assert_eq!(request.operation, finder_selection::OPERATION);
                    let paths = if round != 0 && changed_selection {
                        &selected[..1]
                    } else {
                        &selected
                    };
                    adapter
                        .complete(
                            &session,
                            wire::AdapterResult {
                                request_id: request.request_id,
                                success: true,
                                json: json!({"process_id":42, "paths":paths}).to_string(),
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                }
            });
            let resolver = ResourceResolver::new(Vec::new()).unwrap();
            let selection = Request::parse("Merge these two photos into a single PDF.")
                .unwrap()
                .capture(&adapters, &resolver)
                .await
                .unwrap();
            let plan = json!({
                "goal":"Compose the selected images","answer":"","actions":[
                    {"kind":"compose_image_pdf","payload":{"images":SELECTED_INPUT,"destination":selection.destination},
                     "depends_on":[]}
                ]
            });
            let crate::model::ModelTurn::Actions(mut graph) =
                crate::model::parse_turn(&plan.to_string(), Uuid::new_v4()).unwrap()
            else {
                unreachable!()
            };
            assert!(bind_graph(&mut graph.clone(), None).is_err());
            bind_graph(&mut graph, Some(&selection)).unwrap();
            if !changed_selection {
                let replacement = root.join("Replacement");
                std::fs::write(&replacement, b"fixture image metadata").unwrap();
                std::fs::rename(replacement, &first).unwrap();
            }
            let error = prepare(&adapters, &resolver, &mut graph.nodes[0].proposal)
                .await
                .unwrap_err();
            assert!(matches!(error, CoreError::VerificationFailed(_)), "{error}");
            assert!(!selection.destination.exists());
            mock.await.unwrap();
        }
    }
}
