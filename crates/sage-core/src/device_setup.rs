//! Bind a requested preference change to a verified directory and the user's
//! own device name. The resulting action follows the ordinary settings review.
use crate::{
    CoreError, CoreResult,
    companion_devices::{
        DeviceChange, DeviceDirectory, DeviceKind, DeviceProfile, DeviceProfileInput, ShareRoute,
    },
    contracts::ToolResult,
    domain::{Action, Task},
    finalization::Finish,
    storage::LocalStore,
};

#[cfg(test)]
#[path = "device_setup_tests.rs"]
mod tests;

#[path = "device_share_setup.rs"]
mod sharing;
pub(crate) use sharing::{FirstShare, check_share_directory};

pub(crate) enum Step {
    Plan(Action),
    Finish(Finish),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Remember {
        kind: DeviceKind,
        name: Option<String>,
        default: bool,
        airdrop: bool,
    },
    Rename {
        kind: DeviceKind,
        current_name: Option<String>,
        default_only: bool,
        new_name: String,
    },
    Clear {
        kind: DeviceKind,
        name: Option<String>,
    },
}

fn prefix<'a>(text: &'a str, head: &str) -> Option<&'a str> {
    text.get(..head.len())?
        .eq_ignore_ascii_case(head)
        .then(|| &text[head.len()..])
}

fn suffix<'a>(text: &'a str, tail: &str) -> Option<&'a str> {
    let i = text.len().checked_sub(tail.len())?;
    text.get(i..)?
        .eq_ignore_ascii_case(tail)
        .then(|| &text[..i])
}

fn kind_name(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Iphone => "iPhone",
        DeviceKind::Ipad => "iPad",
        DeviceKind::Mac => "Mac",
    }
}

fn kind_prefix(text: &str) -> Option<(DeviceKind, &str)> {
    [DeviceKind::Iphone, DeviceKind::Ipad, DeviceKind::Mac]
        .into_iter()
        .find_map(|kind| {
            let rest = prefix(text, kind_name(kind))?;
            (rest.is_empty() || rest.starts_with([' ', '\'', '’'])).then_some((kind, rest))
        })
}

fn name(text: &str) -> Option<String> {
    let text = text.trim();
    let quoted = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| text.strip_prefix('“').and_then(|t| t.strip_suffix('”')));
    let name = quoted.unwrap_or(text);
    let lower = name.to_lowercase();
    (crate::companion_devices::valid_device_label(name)
        && !name.contains(['"', '“', '”'])
        && !name
            .chars()
            .any(|c| matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        && (quoted.is_some()
            || (!name.contains([';', ','])
                && !lower.contains(" and ")
                && !lower.contains(" then "))))
    .then(|| name.to_owned())
}

impl Request {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.len() > 512 || text.chars().any(char::is_control) {
            return None;
        }
        let text = text.trim().trim_end_matches(['.', '?', '!']).trim_end();
        let text = prefix(text, "hey sage,").map_or(text, str::trim_start);
        let text = prefix(text, "please ").unwrap_or(text);
        if let Some(rest) = prefix(text, "remember my ") {
            let (kind, rest) = kind_prefix(rest)?;
            let rest = suffix(rest, " for sharing").unwrap_or(rest);
            let without_default = suffix(rest, " and use it as my default")
                .or_else(|| suffix(rest, " as my default"));
            let operand = without_default.unwrap_or(rest);
            let (literal, airdrop) = if operand.is_empty() {
                (None, false)
            } else {
                let quoted = prefix(operand, "'s AirDrop name as ")
                    .or_else(|| prefix(operand, "’s AirDrop name as "));
                (
                    Some(name(
                        quoted
                            .or_else(|| prefix(operand, " named "))
                            .or_else(|| prefix(operand, " called "))?,
                    )?),
                    quoted.is_some(),
                )
            };
            return Some(Self::Remember {
                kind,
                name: literal,
                default: without_default.is_some(),
                airdrop,
            });
        }
        if let Some(rest) = prefix(text, "rename ") {
            let rest = prefix(rest, "my ")
                .or_else(|| prefix(rest, "the "))
                .unwrap_or(rest);
            let default = prefix(rest, "default ");
            let (kind, rest) =
                kind_prefix(default.or_else(|| prefix(rest, "saved ")).unwrap_or(rest))?;
            let lower = rest.to_ascii_lowercase();
            let (before, to) = rest.split_at(lower.rfind(" to ")?);
            let current_name = if before.is_empty() {
                None
            } else {
                Some(name(
                    prefix(before, " from ")
                        .or_else(|| prefix(before, " named "))
                        .or_else(|| before.strip_prefix(' '))?,
                )?)
            };
            return Some(Self::Rename {
                kind,
                current_name,
                default_only: default.is_some(),
                new_name: name(&to[4..])?,
            });
        }
        if let Some(rest) = prefix(text, "clear ").or_else(|| prefix(text, "remove ")) {
            let rest = prefix(rest, "my ")
                .or_else(|| prefix(rest, "the "))
                .unwrap_or(rest);
            let target = suffix(rest, " sharing default").or_else(|| suffix(rest, " default"))?;
            let (kind, empty) = kind_prefix(target)?;
            return empty.is_empty().then_some(Self::Clear { kind, name: None });
        }
        let rest = ["don't set ", "dont set ", "don’t set ", "do not set "]
            .iter()
            .find_map(|head| prefix(text, head))?;
        let target = [" as my default", " as the default", " as default"]
            .iter()
            .find_map(|tail| suffix(rest, tail))?;
        let target = name(target)?;
        let kind = [DeviceKind::Iphone, DeviceKind::Ipad, DeviceKind::Mac]
            .into_iter()
            .find(|kind| {
                target
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|word| word.eq_ignore_ascii_case(kind_name(*kind)))
            })?;
        Some(Self::Clear {
            kind,
            name: Some(target),
        })
    }

    pub(crate) fn for_task(task: &Task) -> Option<Self> {
        if task.background
            || task.workflow_run
            || task.recovery_attempt
            || task.is_setup_check()
            || task.continuation_of.is_some()
            || task.model_connection_check.is_some()
            || task.compiled_routine.is_some()
        {
            return None;
        }
        Self::parse(&task.request)
    }

    pub(crate) fn next(&self, task: &Task, store: &LocalStore) -> CoreResult<Step> {
        if Self::for_task(task).as_ref() != Some(self) { return Err(changed()); }
        let inspect = Action::InspectDevicePreferences {};
        if task.actions.is_empty() {
            return Ok(Step::Plan(inspect));
        }
        let before = directory(task.confirmed_result(&inspect).ok_or_else(changed)?)?;
        let input = match self {
            Self::Remember {
                kind,
                name: literal,
                default,
                airdrop,
            } => {
                let label = match literal {
                    Some(value) => value.clone(),
                    None => {
                        let question = format!(
                            "What AirDrop name should I remember for your {}?",
                            kind_name(*kind)
                        );
                        let Some(reply) = clarified(task, store, &question)? else {
                            if store.device_directory()? != before {
                                return Err(changed());
                            }
                            return Ok(Step::Plan(Action::AskUser { question }));
                        };
                        name(&reply).ok_or_else(|| {
                            CoreError::InvalidAction("Enter one device name.".into())
                        })?
                    }
                };
                let prior = named(&before, *kind, &label)?;
                if *airdrop
                    && prior.is_some_and(|d| matches!(d.route, ShareRoute::Companion { .. }))
                {
                    return Err(CoreError::InvalidAction("That name identifies a paired companion. Choose its AirDrop record in Devices.".into()));
                }
                DeviceProfileInput {
                    id: prior.map(|d| d.id),
                    device_kind: *kind,
                    name: prior.map_or_else(|| label.clone(), |d| d.name.clone()),
                    route: prior.map_or_else(
                        || ShareRoute::Airdrop {
                            recipient_hint: label,
                        },
                        |d| d.route.clone(),
                    ),
                    default_for_sharing: *default || prior.is_some_and(|d| d.default_for_sharing),
                }
            }
            Self::Rename {
                kind,
                current_name,
                default_only,
                new_name,
            } => {
                let mut choices = before.devices.iter().filter(|d| {
                    d.device_kind == *kind
                        && (!default_only || d.default_for_sharing)
                        && current_name
                            .as_ref()
                            .is_none_or(|name| d.name.eq_ignore_ascii_case(name))
                });
                let selected = choices.next().ok_or_else(|| {
                    CoreError::InvalidAction("No saved device matches that description.".into())
                })?;
                let device = if choices.next().is_some() {
                    let question = format!(
                        "Which saved {} do you want to rename? Enter its current saved name.",
                        kind_name(*kind)
                    );
                    if let Some(reply) = clarified(task, store, &question)? {
                        let name = name(&reply).ok_or_else(changed)?;
                        named(&before, *kind, &name)?
                            .filter(|d| {
                                (!default_only || d.default_for_sharing)
                                    && current_name
                                        .as_ref()
                                        .is_none_or(|old| d.name.eq_ignore_ascii_case(old))
                            })
                            .ok_or_else(changed)?
                    } else {
                        if store.device_directory()? != before {
                            return Err(changed());
                        }
                        return Ok(Step::Plan(Action::AskUser { question }));
                    }
                } else {
                    selected
                };
                DeviceProfileInput {
                    name: new_name.clone(),
                    ..saved_input(device)
                }
            }
            Self::Clear { kind, name } => {
                let selected = before.default_for(*kind).filter(|d| {
                    name.as_ref()
                        .is_none_or(|value| d.name.eq_ignore_ascii_case(value))
                });
                let Some(device) = selected else {
                    if store.device_directory()? != before {
                        return Err(changed());
                    }
                    return Ok(Step::Finish(Finish::Answer(if let Some(name) = name {
                        format!("“{name}” is not set as your sharing default.")
                    } else {
                        format!("You have no sharing default for {}.", kind_name(*kind))
                    })));
                };
                DeviceProfileInput {
                    default_for_sharing: false,
                    ..saved_input(device)
                }
            }
        };
        input.validate()?;
        let action = Action::SaveDevicePreference {
            expected_revision: before.revision,
            expected_digest: before.digest()?,
            device: input.clone(),
        };
        let observed = store.device_directory()?;
        if let Some(result) = task.confirmed_result(&action) {
            let expected = DeviceChange::Save {
                input: input.clone(),
                new_id: result.action_id,
            }
            .apply(&before)?;
            if directory(result)? != expected || observed != expected {
                return Err(changed());
            }
            let summary = match self {
                Self::Rename { .. } => format!(
                    "Renamed the saved {} to “{}”.",
                    kind_name(input.device_kind),
                    input.name
                ),
                Self::Clear { .. } => format!(
                    "Cleared the {} sharing default. “{}” is still saved.",
                    kind_name(input.device_kind),
                    input.name
                ),
                Self::Remember { .. } if input.default_for_sharing => format!(
                    "Saved “{}” as your {} sharing default.",
                    input.name,
                    kind_name(input.device_kind)
                ),
                Self::Remember { .. } => format!("Saved “{}” in Devices.", input.name),
            };
            return Ok(Step::Finish(Finish::Answer(summary)));
        }
        if observed != before {
            return Err(changed());
        }
        if before.devices.iter().any(|d| saved_input(d) == input) {
            return Ok(Step::Finish(Finish::Answer(format!(
                "The saved settings for “{}” already match your request.",
                input.name
            ))));
        }
        Ok(Step::Plan(action))
    }
}

fn changed() -> CoreError {
    CoreError::VerificationFailed(
        "The reviewed device preferences or their supporting evidence changed.".into(),
    )
}

fn directory(result: &ToolResult) -> CoreResult<DeviceDirectory> {
    let directory: DeviceDirectory = serde_json::from_value(result.output["directory"].clone())?;
    if result.output["digest"] != directory.digest()? {
        return Err(changed());
    }
    Ok(directory)
}

fn named<'a>(
    directory: &'a DeviceDirectory,
    kind: DeviceKind,
    name: &str,
) -> CoreResult<Option<&'a DeviceProfile>> {
    let mut matches = directory
        .devices
        .iter()
        .filter(|d| d.device_kind == kind && d.name.eq_ignore_ascii_case(name));
    let found = matches.next();
    if matches.next().is_some() {
        return Err(CoreError::InvalidAction(
            "Several saved devices use that name. Give them distinct names in Devices.".into(),
        ));
    }
    Ok(found)
}

fn saved_input(device: &DeviceProfile) -> DeviceProfileInput {
    DeviceProfileInput {
        id: Some(device.id),
        device_kind: device.device_kind,
        name: device.name.clone(),
        route: device.route.clone(),
        default_for_sharing: device.default_for_sharing,
    }
}

fn clarified(task: &Task, store: &LocalStore, question: &str) -> CoreResult<Option<String>> {
    let answers = store.user_clarifications(task)?;
    let Some(result) = task.confirmed_result(&Action::AskUser {
        question: question.into(),
    }) else {
        return if task
            .current_actions()
            .any(|(_, s)| matches!(s.proposal.action, Action::AskUser { .. }))
        {
            Err(changed())
        } else {
            Ok(None)
        };
    };
    let reply = answers
        .into_iter()
        .find(|a| a.action_id == result.action_id && a.question == question)
        .ok_or_else(changed)?;
    Ok(Some(reply.answer))
}

pub(crate) fn description(action: &Action) -> &'static str {
    match action {
        Action::InspectDevicePreferences {} => {
            "Find the user's existing device and sharing default. This lookup is needed before choosing a recipient or making the requested device setting change."
        }
        Action::AskUser { .. } => {
            "Ask for the missing device name required to complete the request."
        }
        Action::ShareWithDevice { .. } => {
            "Share the requested item with the chosen device after reviewing the destination and content."
        }
        _ => {
            "Save the requested name and sharing-default state to the exact device record after review."
        }
    }
}
