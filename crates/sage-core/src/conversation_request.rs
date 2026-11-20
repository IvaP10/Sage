//! Bind an explicit conversation reference to a reviewed metadata search.
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    contracts::{ToolResult, Verdict},
    conversation_control::{SearchMatch, SearchPage},
    domain::{Action, ActionProposal, ActionStatus, Task},
    finalization::Finish,
    intent::{strip_prefix_ascii, strip_request_preamble, strip_suffix_ascii},
    storage::LocalStore,
};

#[derive(Debug)]
pub(crate) struct Request {
    query: String,
    archived: Option<bool>,
    include_messages: bool,
    exact_title: bool,
    open: bool,
}

pub(crate) enum Next {
    Plan(Action),
    Finish(Finish),
}

fn strip_article(text: &str) -> &str {
    ["the ", "our ", "my "]
        .iter()
        .find_map(|prefix| strip_prefix_ascii(text, prefix))
        .unwrap_or(text)
}

fn quoted(text: &str) -> Option<&str> {
    let opening = text.chars().next()?;
    let closing = match opening {
        '"' | '`' => opening,
        '“' => '”',
        _ => return None,
    };
    let value = text.strip_prefix(opening)?.strip_suffix(closing)?;
    (!value.contains([opening, closing])).then_some(value)
}

fn bare(text: &str) -> Option<&str> {
    (!text.is_empty()
        && text.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, ' ' | '-' | '_' | '\'' | '’')
        })
        && !text.split_whitespace().any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "and"
                    | "or"
                    | "then"
                    | "also"
                    | "if"
                    | "unless"
                    | "except"
                    | "without"
                    | "before"
                    | "after"
                    | "tomorrow"
                    | "later"
                    | "while"
                    | "this"
                    | "that"
                    | "current"
                    | "recent"
                    | "previous"
                    | "last"
                    | "latest"
                    | "first"
                    | "all"
                    | "another"
                    | "other"
            )
        }))
    .then_some(text)
}

impl Request {
    fn parse(request: &str) -> Option<Self> {
        if request.len() > 512 || request.chars().any(char::is_control) {
            return None;
        }
        let request = request.trim();
        let text =
            strip_request_preamble(strip_prefix_ascii(request, "Hey Sage, ").unwrap_or(request))
                .trim_end_matches(['.', '?', '!'])
                .trim();
        let (explicit_open, target) = [("find and open ", true), ("open ", true), ("find ", false)]
            .into_iter()
            .find_map(|(verb, open)| strip_prefix_ascii(text, verb).map(|target| (open, target)))?;
        let target = strip_article(target);
        let (archived, target) = if let Some(target) = strip_prefix_ascii(target, "archived ") {
            (Some(true), target)
        } else if let Some(target) = strip_prefix_ascii(target, "unarchived ") {
            (Some(false), target)
        } else {
            (None, target)
        };

        let (query, include_messages, exact_title, open) = match target.split_once(' ') {
            Some((noun, reference))
                if matches!(
                    noun.to_ascii_lowercase().as_str(),
                    "chat"
                        | "conversation"
                        | "discussion"
                        | "chats"
                        | "conversations"
                        | "discussions"
                ) =>
            {
                let singular = !noun.ends_with(['s', 'S']);
                if explicit_open && !singular {
                    return None;
                }
                if let Some(name) = ["titled ", "named ", "called "]
                    .iter()
                    .find_map(|label| strip_prefix_ascii(reference, label))
                {
                    (quoted(name)?, false, true, singular)
                } else {
                    let topic = [
                        "about ",
                        "where we discussed ",
                        "where we talked about ",
                        "where i mentioned ",
                        "where we mentioned ",
                    ]
                    .iter()
                    .find_map(|label| strip_prefix_ascii(reference, label))?;
                    (
                        quoted(topic).or_else(|| bare(strip_article(topic)))?,
                        true,
                        false,
                        singular,
                    )
                }
            }
            _ if explicit_open => {
                let name = [" chat", " conversation", " discussion"]
                    .iter()
                    .find_map(|noun| strip_suffix_ascii(target, noun))?;
                (quoted(name).or_else(|| bare(name))?, false, false, true)
            }
            _ => return None,
        };
        let query = query.trim();
        if query.len() > 256 || !query.chars().any(char::is_alphanumeric) {
            return None;
        }
        Some(Self {
            query: query.into(),
            archived,
            include_messages,
            exact_title,
            open,
        })
    }

    pub(crate) fn for_task(task: &Task) -> Option<Self> {
        if task.background
            || task.workflow_run
            || task.is_setup_check()
            || task.continuation_of.is_some()
            || task.intent.is_some()
            || task.compiled_routine.is_some()
        {
            return None;
        }
        Self::parse(&task.request)
    }

    fn search(&self) -> Action {
        Action::SearchConversations {
            query: self.query.clone(),
            include_messages: self.include_messages,
            archived: self.archived,
            max_results: 10,
            cursor: None,
        }
    }

    fn verified_search(&self, task: &Task) -> CoreResult<(Uuid, SearchPage)> {
        let result = confirmed_result(task, &self.search()).ok_or_else(changed)?;
        let page: SearchPage = serde_json::from_value(result.output.clone())?;
        for entry in &page.matches {
            if entry.conversation.id.is_nil() || entry.conversation.digest()? != entry.digest {
                return Err(changed());
            }
        }
        Ok((result.action_id, page))
    }

    fn matches<'a>(&self, task: &Task, page: &'a SearchPage) -> Vec<&'a SearchMatch> {
        page.matches
            .iter()
            .filter(|entry| {
                Some(entry.conversation.id) != task.conversation_id
                    && (!self.exact_title
                        || entry.conversation.title.eq_ignore_ascii_case(&self.query))
            })
            .collect()
    }

    pub(crate) fn next(&self, task: &Task) -> CoreResult<Next> {
        if task.actions.is_empty() {
            return Ok(Next::Plan(self.search()));
        }
        let (search_id, page) = self.verified_search(task)?;
        let matches = self.matches(task, &page);
        if !self.open {
            return Ok(Next::Finish(Finish::Answer(describe_matches(
                &matches,
                page.complete,
            ))));
        }
        let Some(target) = unique_match(&matches, page.complete) else {
            let mut summary = describe_matches(&matches, page.complete);
            if !matches.is_empty() || !page.complete {
                summary.push_str("\nUse a more specific title or topic to open one conversation.");
            }
            return Ok(Next::Finish(Finish::Incomplete(summary)));
        };
        let action = opening(target);
        if task.actions.len() == 1 {
            return Ok(Next::Plan(action));
        }
        let opened = confirmed_result(task, &action).ok_or_else(changed)?;
        require_dependency(task, opened.action_id, search_id)?;
        Ok(Next::Finish(Finish::Answer(format!(
            "Opened {:?}.",
            target.conversation.title
        ))))
    }
}

fn unique_match<'a>(matches: &[&'a SearchMatch], complete: bool) -> Option<&'a SearchMatch> {
    match (matches, complete) {
        ([target], true) => Some(target),
        _ => None,
    }
}

fn confirmed_result<'a>(task: &'a Task, action: &Action) -> Option<&'a ToolResult> {
    let mut matches = task
        .current_actions()
        .filter(|(_, state)| state.proposal.action == *action);
    let (&id, state) = matches.next()?;
    if matches.next().is_some()
        || state.status != ActionStatus::Succeeded
        || state.proposal.id != id
        || state.proposal.task_id != task.id
    {
        return None;
    }
    let mut results = task
        .tool_results
        .iter()
        .filter(|result| result.action_id == id);
    let result = results.next()?;
    (results.next().is_none()
        && result.tool == action.kind()
        && result.verdict == Verdict::Confirmed
        && result.label.scope_id == task.id)
        .then_some(result)
}

fn describe_matches(matches: &[&SearchMatch], complete: bool) -> String {
    if matches.is_empty() && complete {
        return "No previous conversation matched.".into();
    }
    let mut text = if complete {
        format!(
            "Found {} matching previous {}.",
            matches.len(),
            if matches.len() == 1 {
                "conversation"
            } else {
                "conversations"
            }
        )
    } else {
        "Showing matches from the first search page. More results may exist.".into()
    };
    for entry in matches {
        text.push_str(&format!("\n- {:?}", entry.conversation.title));
        if entry.conversation.archived {
            text.push_str(" (archived)");
        }
    }
    text
}

fn opening(target: &SearchMatch) -> Action {
    Action::OpenConversation {
        id: target.conversation.id,
        expected_digest: target.digest.clone(),
    }
}

fn changed() -> CoreError {
    CoreError::VerificationFailed(
        "The reviewed conversation search changed or did not verify one matching conversation. Search again.".into()
    )
}

fn require_dependency(task: &Task, action: Uuid, search: Uuid) -> CoreResult<()> {
    if task
        .dependencies
        .get(&action)
        .is_some_and(|ids| ids.contains(&search))
    {
        Ok(())
    } else {
        Err(changed())
    }
}

/// Recheck the approved search immediately before the bound navigation.
pub(crate) fn require_current_search(
    store: &LocalStore,
    task: &Task,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let Some(request) = Request::for_task(task) else {
        return Ok(());
    };
    let (search_id, page) = request.verified_search(task)?;
    require_dependency(task, proposal.id, search_id)?;
    let matches = request.matches(task, &page);
    let target = unique_match(&matches, page.complete).ok_or_else(changed)?;
    if !request.open
        || proposal.action != opening(target)
        || store.search_conversation_metadata(&request.search())? != page
    {
        return Err(changed());
    }
    Ok(())
}

pub(crate) fn argument_description(action: &Action) -> &'static str {
    match action {
        Action::SearchConversations { .. } => {
            "Search previous conversations using the bound query and scope. This exact history search requires review."
        }
        _ => "Open the single conversation from the verified complete search in Sage.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_conversation_references_bind_scope_without_interpreting_other_actions() {
        let topic =
            Request::parse("Hey Sage, find our conversation where we discussed my copper audit.")
                .unwrap();
        assert_eq!(topic.query, "copper audit");
        assert!(topic.include_messages && topic.open && !topic.exact_title);
        let archived = Request::parse("Open the archived bicycle repairs discussion.").unwrap();
        assert_eq!(archived.query, "bicycle repairs");
        assert_eq!(archived.archived, Some(true));
        assert!(archived.open && !archived.include_messages && !archived.exact_title);
        let exact = Request::parse("Find chats titled “Radial & Co.”.").unwrap();
        assert_eq!(exact.query, "Radial & Co.");
        assert!(exact.exact_title && !exact.open && !exact.include_messages);
        for text in [
            "Explain the sentence “Open the archived repairs chat.”",
            "Find and open chats about budget notes",
            "Find our conversation about budget notes and open Calculator",
            "Find our conversation about budget notes tomorrow",
            "Open the prior discussion if it is archived",
            "Open the chat named “Layout” and export it",
            "Open the latest conversation",
            "Open Pencil",
            "Search for the chat about budget notes",
        ] {
            assert!(Request::parse(text).is_none(), "{text}");
        }
    }
}
