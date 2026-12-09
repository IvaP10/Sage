use super::*;
use crate::{
    companion_devices::{CompanionContent, CompanionRecipient, ShareMethod},
    companion_share::RequestedRecipient,
    domain::{ActionProposal, Task},
};

const DIRECTORY: &str = "first_share_directory_digest";

/// Only a direct share with an unresolved “my device” reference enters setup.
/// A current item stays bound by the ordinary foreground observation.
pub(crate) struct FirstShare {
    recipient: RequestedRecipient,
    content: CompanionContent,
}

impl FirstShare {
    pub(crate) fn for_task(task: &Task, store: &LocalStore) -> CoreResult<Option<Self>> {
        if task.background
            || task.workflow_run
            || task.recovery_attempt
            || task.is_setup_check()
            || task.continuation_of.is_some()
            || task.model_connection_check.is_some()
            || !task.actions.is_empty()
        {
            return Ok(None);
        }
        let Some(recipient) = RequestedRecipient::from_reference(&task.request) else {
            return Ok(None);
        };
        let Some(content) = share_content(task) else {
            return Ok(None);
        };
        if store
            .device_directory()?
            .default_for(recipient.device_kind)
            .is_some()
        {
            return Ok(None);
        }
        Ok(Some(Self { recipient, content }))
    }

    fn question(&self) -> String {
        let kind = kind_name(self.recipient.device_kind);
        if self.recipient.method == ShareMethod::Companion {
            format!(
                "Which paired {kind} should receive this? Enter its saved name, or reply “remember” followed by the name to make it your sharing default."
            )
        } else {
            format!(
                "Which {kind} should receive this? Enter a saved name to use it once, or a new AirDrop name to review saving it as your default. You can also reply “remember” followed by a saved name, or “AirDrop once” to choose in the picker."
            )
        }
    }

    pub(crate) fn next(&self, task: &Task, store: &LocalStore) -> CoreResult<Step> {
        if RequestedRecipient::from_reference(&task.request).as_ref() != Some(&self.recipient)
            || share_content(task).as_ref() != Some(&self.content) { return Err(changed()); }
        let inspect = Action::InspectDevicePreferences {};
        if task.actions.is_empty() {
            return Ok(Step::Plan(inspect));
        }
        let before = directory(task.confirmed_result(&inspect).ok_or_else(changed)?)?;
        let kind = self.recipient.device_kind;
        if before.default_for(kind).is_some() {
            return Err(changed());
        }
        let question = self.question();
        let Some(reply) = clarified(task, store, &question)? else {
            if store.device_directory()? != before {
                return Err(changed());
            }
            return Ok(Step::Plan(Action::AskUser { question }));
        };
        let reply = reply.trim();
        if ["cancel", "stop", "skip", "no", "never mind"]
            .iter()
            .any(|word| reply.eq_ignore_ascii_case(word))
        {
            return Ok(Step::Finish(Finish::Incomplete(
                "Sharing was cancelled before transfer.".into(),
            )));
        }
        let (action, reviewed) = if reply.eq_ignore_ascii_case("AirDrop once") {
            if self.recipient.method == ShareMethod::Companion {
                return Err(CoreError::InvalidAction(
                    "The request specified a paired companion transfer.".into(),
                ));
            }
            (self.share(ShareMethod::Airdrop, None), before)
        } else {
            let remember = prefix(reply, "remember ");
            let literal = remember.unwrap_or(reply);
            if [
                "don't ",
                "dont ",
                "don’t ",
                "do not ",
                "never ",
                "use once",
                "just once",
                "only once",
                "use it once",
            ]
            .iter()
            .any(|v| prefix(literal, v).is_some())
            {
                return Ok(Step::Finish(Finish::Incomplete(
                    "Device setup ended before saving a default or sending the item.".into(),
                )));
            }
            let once = suffix(literal, " once");
            let literal = once
                .map(|s| prefix(s, "use ").unwrap_or(s))
                .unwrap_or(literal);
            let label = name(literal).ok_or_else(|| {
                CoreError::InvalidAction("Enter one saved device name or one AirDrop name.".into())
            })?;
            let existing = named(&before, kind, &label)?;
            if (self.recipient.method == ShareMethod::Companion
                && !existing.is_some_and(|d| matches!(d.route, ShareRoute::Companion { .. })))
                || (self.recipient.method == ShareMethod::Airdrop
                    && existing.is_some_and(|d| !matches!(d.route, ShareRoute::Airdrop { .. })))
            {
                return Ok(Step::Finish(Finish::Incomplete(
                    "The saved device has no matching sharing route. Check its entry in Devices."
                        .into(),
                )));
            }
            if let Some(record) = existing
                && remember.is_none()
            {
                (self.share(self.recipient.method, Some(record.id)), before)
            } else {
                if once.is_some() {
                    return Ok(Step::Finish(Finish::Incomplete("There is no matching saved device for a one-time transfer. Use AirDrop once to choose in the system picker.".into())));
                }
                let input = if let Some(record) = existing {
                    DeviceProfileInput {
                        default_for_sharing: true,
                        ..saved_input(record)
                    }
                } else {
                    DeviceProfileInput {
                        id: None,
                        device_kind: kind,
                        name: label.clone(),
                        route: ShareRoute::Airdrop {
                            recipient_hint: label,
                        },
                        default_for_sharing: true,
                    }
                };
                input.validate()?;
                let save = Action::SaveDevicePreference {
                    device: input.clone(),
                    expected_revision: before.revision,
                    expected_digest: before.digest()?,
                };
                let Some(result) = task.confirmed_result(&save) else {
                    if store.device_directory()? != before {
                        return Err(changed());
                    }
                    return Ok(Step::Plan(save));
                };
                let expected = DeviceChange::Save {
                    input,
                    new_id: result.action_id,
                }
                .apply(&before)?;
                if directory(result)? != expected {
                    return Err(changed());
                }
                let saved = expected.default_for(kind).ok_or_else(changed)?;
                (self.share(self.recipient.method, Some(saved.id)), expected)
            }
        };
        let shares: Vec<_> = task
            .current_actions()
            .filter(|(_, s)| s.proposal.action.sharing_request().is_some())
            .collect();
        if let [(_, state)] = shares.as_slice() {
            let proposal = &state.proposal;
            let result = task
                .confirmed_result(&proposal.action)
                .ok_or_else(changed)?;
            let (method, recipient, _) = action.sharing_request().ok_or_else(changed)?;
            if !proposal
                .action
                .sharing_request()
                .is_some_and(|(actual, destination, _)| {
                    actual == method && destination == recipient
                })
                || proposal.metadata.get(DIRECTORY) != Some(&reviewed.digest()?)
            {
                return Err(changed());
            }
            let finish = if crate::airdrop::prepared(proposal) {
                Finish::Incomplete(crate::airdrop::OS_REPORTED.into())
            } else {
                Finish::Answer(result.summary.clone())
            };
            return Ok(Step::Finish(finish));
        }
        if !shares.is_empty() || store.device_directory()? != reviewed {
            return Err(changed());
        }
        Ok(Step::Plan(action))
    }

    fn share(&self, method: ShareMethod, id: Option<uuid::Uuid>) -> Action {
        Action::ShareWithDevice {
            method,
            recipient: id.map(|id| CompanionRecipient::Saved { id }),
            content: self.content.clone(),
        }
    }

    pub(crate) fn bind(
        &self,
        proposal: &mut ActionProposal,
        task: &Task,
        store: &LocalStore,
    ) -> CoreResult<()> {
        if proposal.action.sharing_request().is_none() {
            return Ok(());
        }
        if !matches!(self.next(task,store)?,Step::Plan(ref expected) if expected==&proposal.action)
        {
            return Err(changed());
        }
        let record = task.current_actions().find_map(|(_, s)| {
            matches!(s.proposal.action, Action::SaveDevicePreference { .. })
                .then_some(&s.proposal.action)
        });
        let inspect = Action::InspectDevicePreferences {};
        let reviewed = directory(
            task.confirmed_result(record.unwrap_or(&inspect))
                .ok_or_else(changed)?,
        )?;
        proposal
            .metadata
            .insert(DIRECTORY.into(), reviewed.digest()?);
        check_share_directory(proposal, store)
    }
}

pub(crate) fn check_share_directory(
    proposal: &ActionProposal,
    store: &LocalStore,
) -> CoreResult<()> {
    if let Some(digest) = proposal.metadata.get(DIRECTORY)
        && (proposal.action.sharing_request().is_none()
            || &store.device_directory()?.digest()? != digest)
    {
        return Err(changed());
    }
    Ok(())
}

fn share_content(task: &Task) -> Option<CompanionContent> {
    let raw = task
        .request
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim_end();
    let raw = prefix(raw, "hey sage,").map_or(raw, str::trim_start);
    let raw = prefix(raw, "please ").unwrap_or(raw);
    let body = ["share ", "send ", "transfer ", "airdrop "]
        .iter()
        .find_map(|verb| prefix(raw, verb))?;
    let lower = body.to_ascii_lowercase();
    let end = lower
        .rfind(" to my ")
        .or_else(|| lower.rfind(" with my "))?;
    let subject = body[..end].trim();
    if let Some(source) = crate::share_reference::requested_source(task) {
        let subject = subject.to_ascii_lowercase();
        if !subject.contains(" and ")
            && !subject.contains(" then ")
            && !subject.contains([';', ','])
        {
            return Some(CompanionContent::CurrentItem { source });
        }
        return None;
    }
    let literal = ["the file ", "the link ", "file ", "link "]
        .iter()
        .find_map(|p| prefix(subject, p))
        .unwrap_or(subject);
    let literal = literal
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| literal.strip_prefix('“').and_then(|s| s.strip_suffix('”')))
        .unwrap_or(literal);
    let content = if literal.starts_with("https://") {
        CompanionContent::HttpsLink {
            url: literal.into(),
        }
    } else {
        if !literal.starts_with('/') || literal.contains(['"', '“', '”', '\n']) {
            return None;
        }
        CompanionContent::File {
            path: literal.into(),
        }
    };
    let probe = Action::ShareWithDevice {
        method: ShareMethod::Airdrop,
        recipient: None,
        content: content.clone(),
    };
    crate::companion_share::validate(&probe).ok()?;
    Some(content)
}
