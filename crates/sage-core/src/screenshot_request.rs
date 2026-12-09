//! Ground a relative screenshot search in the request time and configured save folder.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    application_target::ApplicationTarget,
    domain::{Action, ActionGraph, Task},
    execution::{
        bridge::AdapterBridge,
        screenshot_metadata::VerifiedScreenshot,
        search::{self, FileOrigin, FileSearchFilter, FileTimestamp, TimestampWindow},
    },
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
    plan_bindings::{self, RequestedInsertion},
};

pub(crate) const FEATURE: &str = "screenshot_location_v1";
pub(crate) const LOCATION: &str = "screenshot_location";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    root: PathBuf,
}

struct SearchIntent {
    window: TimestampWindow,
    single: bool,
}

impl SearchIntent {
    fn parse(request: &str, requested_at: DateTime<Utc>) -> Option<Self> {
        let request = crate::share_reference::unquoted_text(request);
        let words = request
            .split(|ch: char| !ch.is_alphanumeric() && ch != '\'' && ch != '’')
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>();
        let initial = words.strip_prefix(&["hey", "sage"]).unwrap_or(&words);
        let initial = initial.strip_prefix(&["please"]).unwrap_or(initial);
        let initial = initial.strip_prefix(&["can", "you"]).unwrap_or(initial);
        if !matches!(
            initial,
            ["find" | "locate" | "search", ..] | ["look", "for", ..]
        ) || words
            .iter()
            .any(|word| matches!(*word, "not" | "don't" | "don’t" | "except" | "unless"))
        {
            return None;
        }
        let capture = words
            .iter()
            .position(|word| matches!(*word, "screenshot" | "screenshots"))?;
        let single = words[capture] == "screenshot";
        let mut ranges = words.iter().enumerate().filter_map(|(index, unit)| {
            let seconds_per_unit = match *unit {
                "second" | "seconds" => 1,
                "minute" | "minutes" => 60,
                "hour" | "hours" => 3_600,
                "day" | "days" => 86_400,
                _ => return None,
            };
            let (quantity, start) = number_before(&words, index)?;
            let duration = Duration::seconds(i64::from(quantity) * seconds_per_unit);
            let cutoff = requested_at.checked_sub_signed(duration)?;
            let before = if words.get(index + 1) == Some(&"ago") {
                let tolerance = Duration::milliseconds(seconds_per_unit * 500);
                let from = cutoff.checked_sub_signed(tolerance)?;
                let before = cutoff.checked_add_signed(tolerance)?.min(requested_at);
                return Some(TimestampWindow {
                    field: FileTimestamp::Created,
                    from,
                    before,
                });
            } else if words.get(start.checked_sub(1)?) == Some(&"last")
                || words.get(start.checked_sub(1)?) == Some(&"past")
            {
                requested_at
            } else {
                return None;
            };
            Some(TimestampWindow {
                field: FileTimestamp::Created,
                from: cutoff,
                before,
            })
        });
        let window = ranges.next()?;
        ranges.next().is_none().then_some(Self { window, single })
    }

    fn filter(&self) -> FileSearchFilter {
        FileSearchFilter {
            timestamp: Some(self.window.clone()),
            origin: Some(FileOrigin::Screenshot),
            top_level: true,
            ..Default::default()
        }
    }
}

fn number_before(words: &[&str], unit: usize) -> Option<(u32, usize)> {
    const SMALL: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let offset = unit.checked_sub(1)?;
    let token = *words.get(offset)?;
    let tens = |token: &str| {
        TENS.iter()
            .position(|word| *word == token)
            .map(|n| (n as u32 + 2) * 10)
    };
    if let Some(value) = token
        .parse::<u32>()
        .ok()
        .filter(|value| (1..=999).contains(value))
        .or_else(|| tens(token))
    {
        return Some((value, offset));
    }
    let small = SMALL
        .iter()
        .position(|word| *word == token)
        .filter(|n| *n > 0)? as u32;
    if small < 10
        && let Some(tens_index) = offset.checked_sub(1)
        && let Some(tens) = tens(words[tens_index])
    {
        return Some((tens + small, tens_index));
    }
    Some((small, offset))
}

fn quotation_mask(request: &str) -> String {
    let mut mask = String::with_capacity(request.len());
    let mut closer = None;
    for ch in request.chars() {
        if let Some(close) = closer {
            mask.extend(std::iter::repeat_n(' ', ch.len_utf8()));
            if close == ch {
                closer = None;
            }
        } else if matches!(ch, '"' | '“' | '`') {
            mask.extend(std::iter::repeat_n(' ', ch.len_utf8()));
            closer = Some(if ch == '“' { '”' } else { ch });
        } else {
            mask.push(ch.to_ascii_lowercase());
        }
    }
    mask
}

fn specified_folder(request: &str) -> CoreResult<Option<PathBuf>> {
    let lower = quotation_mask(request);
    let mut markers = [" in folder ", " in the folder ", " under folder "]
        .into_iter()
        .flat_map(|prefix| {
            lower
                .match_indices(prefix)
                .map(move |(index, _)| index + prefix.len())
        });
    let Some(position) = markers.next() else {
        return Ok(None);
    };
    let invalid =
        || CoreError::InvalidAction("Give one absolute screenshot folder in quotes.".into());
    if markers.next().is_some() {
        return Err(invalid());
    }
    let (folder, _) =
        crate::intent::quoted_literal(request[position..].trim_start()).ok_or_else(invalid)?;
    Ok(Some(PathBuf::from(folder)))
}

/// Recognize an explicitly requested opening of the file just discussed.
fn opening_target(request: &str) -> Option<FileUse> {
    let lower = quotation_mask(request);
    let lower = lower.as_str();
    let mut openings = [" open it", " open the screenshot", " open that screenshot"]
        .into_iter()
        .flat_map(|prefix| {
            lower.match_indices(prefix).filter_map(move |(pos, _)| {
                let end = pos + prefix.len();
                let next = lower[end..].chars().next();
                next.is_none_or(|ch| ch.is_whitespace() || matches!(ch, ',' | '.' | '!'))
                    .then_some(end)
            })
        });
    let end = openings.next()?;
    if openings.next().is_some() {
        return None;
    }
    let qualifier = following_clause(request, lower, end);
    if qualifier.is_empty() || qualifier.to_ascii_lowercase().starts_with("and ") {
        return Some(FileUse {
            offset: end,
            application: None,
        });
    }
    let (preposition, name) = qualifier.split_once(char::is_whitespace)?;
    if !["in", "with", "using"]
        .iter()
        .any(|word| preposition.eq_ignore_ascii_case(word))
    {
        return None;
    }
    Some(FileUse {
        offset: end,
        application: Some(application_name(name)?),
    })
}

fn application_name(name: &str) -> Option<String> {
    let name = name.trim();
    let name = if name.starts_with('"') {
        let (name, tail) = crate::intent::quoted_literal(name)?;
        tail.trim().is_empty().then_some(name)?
    } else {
        // Require an unambiguous literal application name. Quoting can
        // disambiguate names containing a conjunction followed by another step.
        crate::intent::application_literal(name)?
    };
    Some(name.into())
}

fn following_clause<'a>(request: &'a str, mask: &str, offset: usize) -> &'a str {
    let tail = &mask[offset..];
    let end = tail
        .find([',', ';', '\n'])
        .into_iter()
        .chain(
            [
                " and open ",
                " and copy ",
                " and read ",
                " and extract ",
                " and insert ",
                " and paste ",
                " then ",
            ]
            .into_iter()
            .filter_map(|next| tail.find(next)),
        )
        .min()
        .unwrap_or(tail.len());
    request[offset..offset + end]
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim_end()
}

struct FileUse {
    offset: usize,
    application: Option<String>,
}

/// Bind a text operation only when its object is the previously discussed file.
fn text_target(request: &str) -> Option<FileUse> {
    let mask = quotation_mask(request);
    let mut operations = ["read", "extract", "recognize", "transcribe", "copy"]
        .into_iter()
        .flat_map(|operation| {
            let prefix = format!(" {operation} ");
            mask.match_indices(&prefix)
                .map(|(index, _)| index + prefix.len())
                .collect::<Vec<_>>()
                .into_iter()
                .map(move |offset| (offset, operation))
        })
        .filter_map(|(offset, operation)| {
            let remainder = following_clause(request, &mask, offset);
            let lower = remainder.to_ascii_lowercase();
            let reference = [
                "its text",
                "text from it",
                "the text from it",
                "the screenshot's text",
                "text from the screenshot",
            ]
            .into_iter()
            .find(|reference| {
                lower
                    .strip_prefix(reference)
                    .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
            })?;
            let suffix = remainder[reference.len()..].trim();
            if operation == "copy" {
                let (preposition, application) = suffix.split_once(char::is_whitespace)?;
                if !preposition.eq_ignore_ascii_case("into") {
                    return None;
                }
                Some(FileUse {
                    offset,
                    application: Some(application_name(application)?),
                })
            } else {
                suffix.is_empty().then_some(FileUse {
                    offset,
                    application: None,
                })
            }
        });
    let request = operations.next()?;
    operations.next().is_none().then_some(request)
}

struct Destination {
    requested: String,
    identifier: String,
    ready: bool,
}

pub(crate) struct RequestedSearch {
    root: PathBuf,
    filter: FileSearchFilter,
    max_results: u32,
    completed: Option<Uuid>,
    selected: Option<Uuid>,
    opening: Option<FileUse>,
    opening_pending: bool,
    text: Option<FileUse>,
    read: Option<Uuid>,
    destination: Option<Destination>,
    insertion: Option<RequestedInsertion>,
    prepared: bool,
}

impl RequestedSearch {
    pub(crate) async fn describe(
        adapters: &AdapterBridge,
        task: &Task,
        planning: &mut PlanningContext,
    ) -> CoreResult<Option<Self>> {
        let Some(intent) = SearchIntent::parse(&task.request, task.created_at) else {
            return Ok(None);
        };
        let filter = intent.filter();
        let max_results = if intent.single { 2 } else { 10 };
        let previous = task.current_actions().find_map(|(id, state)| {
            let Action::SearchFiles {
                root,
                query,
                max_results: count,
                filter: Some(previous_filter),
            } = &state.proposal.action
            else {
                return None;
            };
            (query.is_empty() && *count == max_results && previous_filter == &filter)
                .then_some((*id, root))
        });
        let root = if let Some((_, previous_root)) = previous {
            previous_root.clone()
        } else if let Some(explicit) = specified_folder(&task.request)? {
            explicit
        } else {
            let location: Location =
                serde_json::from_value(adapters.request("native", LOCATION, json!({})).await?)?;
            location.root
        };
        validate_root(&root)?;
        let result = previous.and_then(|(id, _)| {
            plan_bindings::verified_source(task, id, |action| {
                matches!(action, Action::SearchFiles { .. })
            })
            .map(|source| (id, source))
        });
        let completed = result.as_ref().map(|(id, _)| *id);
        let selected = result.and_then(|(id, (proposal, result))| {
            VerifiedScreenshot::from_verified(proposal, &result.output)
                .ok()
                .map(|_| id)
        });
        let opening = intent
            .single
            .then(|| opening_target(&task.request))
            .flatten();
        let opened = selected.and_then(|id| confirmed_consumer(task, id, "open_local_item"));
        let read = selected
            .and_then(|id| confirmed_consumer(task, id, "read_image_text"))
            .map(|result| result.action_id);
        let opening_pending = opening.is_some() && selected.is_some() && opened.is_none();
        let text = intent.single.then(|| text_target(&task.request)).flatten();
        let mut setup = Self {
            root,
            filter,
            max_results,
            completed,
            selected,
            opening,
            opening_pending,
            text,
            read,
            destination: None,
            insertion: None,
            prepared: false,
        };
        setup
            .bind_definition(adapters, task, planning, opened)
            .await?;
        Ok(Some(setup))
    }

    async fn bind_definition(
        &mut self,
        adapters: &AdapterBridge,
        task: &Task,
        planning: &mut PlanningContext,
        opened: Option<&crate::contracts::ToolResult>,
    ) -> CoreResult<()> {
        if self.completed.is_none() {
            if let Some(tool) = planning
                .available_tools
                .iter_mut()
                .find(|tool| tool.name == "search_files")
            {
                tool.input_schema = search::input_schema(Some(&self.filter));
                tool.input_schema["properties"]["root"]["const"] = json!(self.root);
                tool.input_schema["properties"]["max_results"]["const"] = json!(self.max_results);
                tool.description = "Find saved screenshots using the exact folder and creation window already bound from the request. Use an empty argument object.".into();
                planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                    json!("search_files");
            }
            return Ok(());
        }
        let Some(source) = self.selected else {
            planning.trusted_constraints.push(
                "The requested screenshot search did not confirm one exact file. Report the verified candidates or ask the user to identify the correct screenshot before using it.".into(),
            );
            return Ok(());
        };
        if self.opening_pending && self.open_before_text() {
            return self.bind_open(planning, source);
        }
        if let Some(text) = &self.text {
            if let Some(read) = self.read {
                if let Some(application) = &text.application {
                    let target = requested_application(adapters, application).await?;
                    let insertion = RequestedInsertion::describe_application(task, planning, read, application, Some(&target.identifier))
                        .ok_or_else(|| CoreError::ExecutorUnavailable("The verified text cannot be inserted into the requested editor with the current input limits or permissions.".into()))?;
                    let pending = insertion.pending();
                    self.insertion = Some(insertion);
                    let visible_viewer = opened
                        .and_then(|opened| task.actions.get(&opened.action_id))
                        .and_then(|state| {
                            crate::local_item_open::Review::from_proposal(&state.proposal).ok()
                        })
                        .is_some_and(|review| review.application == target);
                    let focused = task.tool_results.iter().any(|result| {
                        (opened.is_none_or(|open| open.observed_at < result.observed_at))
                            && plan_bindings::verified_source(task, result.action_id, |action| matches!(action, Action::OpenApplication { .. }))
                                .is_some_and(|(proposal, _)| matches!(&proposal.action, Action::OpenApplication { application } if application == &target.identifier))
                    });
                    let ready = !pending || visible_viewer || focused;
                    self.destination = Some(Destination {
                        requested: application.clone(),
                        identifier: target.identifier.clone(),
                        ready,
                    });
                    if !ready {
                        self.prepared = true;
                        return bind_arguments(
                            planning,
                            "open_application",
                            json!({"application":application}),
                            "Bring the explicitly named destination editor forward so its focused field can be reviewed. The application is bound. Use an empty argument object.",
                        );
                    }
                    self.prepared = pending;
                    if self.prepared {
                        return Ok(());
                    }
                }
            } else {
                self.prepared = true;
                return bind_arguments(
                    planning,
                    "read_image_text",
                    json!({"path":{"from_result":source}}),
                    "Recognize text in the exact image confirmed by the search. Its path is bound. Use an empty argument object.",
                );
            }
        }
        if self.opening_pending {
            return self.bind_open(planning, source);
        }
        planning.trusted_constraints.push(
            "The requested screenshot search is already verified. Use its confirmed path reference for any remaining work.".into(),
        );
        Ok(())
    }

    fn open_before_text(&self) -> bool {
        self.opening.as_ref().is_some_and(|open| {
            self.text
                .as_ref()
                .is_none_or(|text| open.offset < text.offset)
        })
    }

    fn bind_open(&mut self, planning: &mut PlanningContext, source: Uuid) -> CoreResult<()> {
        let application = &self.opening.as_ref().expect("pending opening").application;
        self.prepared = true;
        bind_arguments(
            planning,
            "open_local_item",
            json!({"path":{"from_result":source},"application":application}),
            "Open the exact file confirmed by the completed search with the requested app. The file and handler are bound. Use an empty argument object.",
        )
    }

    pub(crate) fn needs_prepared_followup(&self) -> bool {
        self.prepared
    }

    pub(crate) fn validate_proposals(&self, graph: &ActionGraph) -> CoreResult<()> {
        for node in &graph.nodes {
            let proposal = &node.proposal;
            match &proposal.action {
                Action::SearchFiles {
                    root,
                    query,
                    max_results,
                    filter,
                } if self.completed.is_none()
                    || filter
                        .as_ref()
                        .is_some_and(|filter| filter.origin == Some(FileOrigin::Screenshot)) =>
                {
                    if root != &self.root
                        || !query.is_empty()
                        || *max_results != self.max_results
                        || filter.as_ref() != Some(&self.filter)
                    {
                        return Err(argument(
                            "search_files",
                            "/filter",
                            "Use the exact folder, creation window and limit bound for this screenshot search.",
                        ));
                    }
                    if self.completed.is_some() {
                        return Err(argument(
                            "search_files",
                            "/filter",
                            "The requested search has already completed. Use its verified result.",
                        ));
                    }
                }
                Action::OpenLocalItem { application, .. } if self.opening.is_some() => {
                    if application != &self.opening.as_ref().expect("known opening").application {
                        return Err(argument(
                            "open_local_item",
                            "/application",
                            "Use the exact handler requested for the found screenshot.",
                        ));
                    }
                    if self.completed.is_some() && !self.opening_pending {
                        return Err(argument(
                            "open_local_item",
                            "/path",
                            "Open only one uniquely verified screenshot. Report the result or clarify the file when needed.",
                        ));
                    }
                    self.require_search_path(graph, proposal)?;
                }
                Action::ReadImageText { .. } if self.text.is_some() => {
                    if self.read.is_some() {
                        return Err(argument(
                            "read_image_text",
                            "/path",
                            "Use the text already verified from the selected file.",
                        ));
                    }
                    self.require_search_path(graph, proposal)?;
                    if self.open_before_text()
                        && (self.opening_pending || self.completed.is_none())
                        && !graph.nodes.iter().any(|previous| {
                            node.depends_on.contains(&previous.proposal.id)
                                && matches!(previous.proposal.action, Action::OpenLocalItem { .. })
                        })
                    {
                        return Err(argument(
                            "read_image_text",
                            "/path",
                            "Verify the requested opening before reading the screenshot text.",
                        ));
                    }
                }
                Action::TypeText { application, .. }
                    if self
                        .text
                        .as_ref()
                        .and_then(|text| text.application.as_ref())
                        .is_some_and(|requested| {
                            application.eq_ignore_ascii_case(requested)
                                || self.destination.as_ref().is_some_and(|target| {
                                    application.eq_ignore_ascii_case(&target.identifier)
                                })
                        }) =>
                {
                    let source = plan_bindings::insertion_prerequisite(proposal)?;
                    let correct = if let Some(read) = self.read {
                        source == Some(read)
                    } else {
                        source.is_some_and(|source| {
                            graph.nodes.iter().any(|previous| {
                                previous.proposal.id == source
                                    && matches!(
                                        previous.proposal.action,
                                        Action::ReadImageText { .. }
                                    )
                            })
                        })
                    };
                    if !correct
                        && self
                            .insertion
                            .as_ref()
                            .is_none_or(|insertion| insertion.pending())
                    {
                        return Err(argument(
                            "type_text",
                            "/text",
                            "Insert the verified result of the screenshot text read.",
                        ));
                    }
                    if let Some(target) = &self.destination
                        && !target.ready
                        && !graph.nodes.iter().any(|previous| node.depends_on.contains(&previous.proposal.id)
                            && matches!(&previous.proposal.action, Action::OpenApplication { application }
                                if application.eq_ignore_ascii_case(&target.requested) || application.eq_ignore_ascii_case(&target.identifier)))
                    {
                        return Err(argument("type_text", "/application", "Bring the requested editor forward before preparing its focused field."));
                    }
                }
                Action::OpenApplication { application }
                    if self.destination.as_ref().is_some_and(|target| {
                        target.ready
                            && (application.eq_ignore_ascii_case(&target.requested)
                                || application.eq_ignore_ascii_case(&target.identifier))
                    }) =>
                {
                    return Err(argument(
                        "open_application",
                        "/application",
                        "The requested destination is already available for its reviewed insertion.",
                    ));
                }
                _ => {}
            }
        }
        if let Some(insertion) = &self.insertion {
            insertion.validate_proposals(graph)?;
        }
        Ok(())
    }

    fn require_search_path(
        &self,
        graph: &ActionGraph,
        proposal: &crate::domain::ActionProposal,
    ) -> CoreResult<()> {
        if let Some(id) = self.selected {
            if plan_bindings::retained_path_source(proposal)? == Some(id) {
                return Ok(());
            }
        } else if self.completed.is_none()
            && let Some(id) = plan_bindings::path_prerequisite(proposal)?
            && graph.nodes.iter().any(|node| node.proposal.id == id
                && matches!(&node.proposal.action, Action::SearchFiles { filter: Some(filter), .. } if filter == &self.filter))
        {
            return Ok(());
        }
        Err(argument(
            proposal.action.kind(),
            "/path",
            "Use the exact path reference from one confirmed screenshot search.",
        ))
    }
}

fn confirmed_consumer<'a>(
    task: &'a Task,
    source: Uuid,
    kind: &str,
) -> Option<&'a crate::contracts::ToolResult> {
    task.current_actions().find_map(|(id, state)| {
        if state.proposal.action.kind() != kind
            || plan_bindings::path_prerequisite(&state.proposal)
                .ok()
                .flatten()
                != Some(source)
        {
            return None;
        }
        plan_bindings::verified_source(task, *id, |action| action.kind() == kind)
            .map(|(_, result)| result)
    })
}

async fn requested_application(
    adapters: &AdapterBridge,
    application: &str,
) -> CoreResult<ApplicationTarget> {
    let value = adapters
        .request(
            "native",
            "application_identity",
            json!({"application":application}),
        )
        .await?;
    let target: ApplicationTarget = serde_json::from_value(value["application_target"].clone())?;
    target.validate()?;
    Ok(target)
}

fn bind_arguments(
    planning: &mut PlanningContext,
    name: &str,
    inputs: Value,
    description: &str,
) -> CoreResult<()> {
    let tool = planning
        .available_tools
        .iter_mut()
        .find(|tool| tool.name == name)
        .ok_or_else(|| {
            CoreError::ExecutorUnavailable(format!(
                "The requested operation requires the {name} capability."
            ))
        })?;
    for (name, value) in inputs.as_object().expect("closed bound arguments") {
        tool.input_schema["properties"][name]["const"] = value.clone();
    }
    tool.description = description.into();
    planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] = json!(name);
    Ok(())
}

fn validate_root(root: &Path) -> CoreResult<()> {
    crate::resources::validate_file_path(root)?;
    if root.parent().is_none()
        || root.to_str().is_none_or(|value| {
            value.len() > search::MAX_ROOT_BYTES || value.chars().any(char::is_control)
        })
        || crate::policy::protected_path_reason(root).is_some()
    {
        return Err(CoreError::PolicyDenied(
            "The screenshot search needs one permitted local folder.".into(),
        ));
    }
    Ok(())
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

#[cfg(all(test, target_os = "macos"))]
#[path = "screenshot_request_tests.rs"]
mod tests;
