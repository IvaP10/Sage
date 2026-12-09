//! Bounded, model-free intent compilation. This grammar proposes ordinary broker
//! actions; it never resolves files, grants authority, or executes an effect.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::contracts::ResourceScope;
use crate::domain::{
    Action, ActionGraph, ActionNode, ActionProposal, ApplicationControlValue, ElementSelector,
    ExpectedOutcome, Provenance, UserFolder,
};

pub const MAX_INTENT_BYTES: usize = 4096;
pub const MAX_INTENT_STEPS: usize = 8;

const POLITE_PREFIXES: &[&str] = &[
    "can you please ",
    "could you please ",
    "would you please ",
    "will you please ",
    "i need you to ",
    "i want you to ",
    "help me to ",
    "please ",
    "can you ",
    "could you ",
    "would you ",
    "will you ",
    "help me ",
];
const ACTION_VERBS: &[&str] = &[
    "activate",
    "arrange",
    "bookmark",
    "browse",
    "calculate",
    "capture",
    "change",
    "check",
    "click",
    "close",
    "compare",
    "connect",
    "copy",
    "create",
    "decrease",
    "delete",
    "disable",
    "download",
    "enable",
    "exit",
    "export",
    "fetch",
    "fill",
    "find",
    "forget",
    "group",
    "increase",
    "install",
    "launch",
    "list",
    "lock",
    "look",
    "lower",
    "make",
    "minimize",
    "minimise",
    "move",
    "mute",
    "navigate",
    "open",
    "paste",
    "pause",
    "pin",
    "play",
    "press",
    "raise",
    "read",
    "redo",
    "refresh",
    "remind",
    "remember",
    "rename",
    "reopen",
    "reconnect",
    "restore",
    "resume",
    "run",
    "save",
    "screenshot",
    "scroll",
    "search",
    "select",
    "send",
    "set",
    "show",
    "sort",
    "split",
    "start",
    "stop",
    "submit",
    "switch",
    "take",
    "toggle",
    "turn",
    "type",
    "undo",
    "unlock",
    "unmute",
    "unminimize",
    "update",
    "upload",
    "visit",
    "write",
    "zoom",
    "go",
];
// Leading verbs whose ordinary imperative form asks Sage to cause an effect
// or inspect an external resource. Cognitive requests such as "compare" and
// "check" remain eligible for a direct answer without an execution plan.
const EXECUTION_REQUIRED_VERBS: &[&str] = &[
    "activate",
    "arrange",
    "bookmark",
    "browse",
    "capture",
    "change",
    "click",
    "close",
    "connect",
    "copy",
    "create",
    "decrease",
    "delete",
    "disable",
    "download",
    "enable",
    "exit",
    "export",
    "fetch",
    "fill",
    "forget",
    "group",
    "increase",
    "install",
    "launch",
    "lock",
    "lower",
    "make",
    "minimize",
    "minimise",
    "move",
    "mute",
    "navigate",
    "open",
    "paste",
    "pause",
    "pin",
    "play",
    "press",
    "raise",
    "read",
    "redo",
    "refresh",
    "remember",
    "rename",
    "remind",
    "reopen",
    "reconnect",
    "restore",
    "resume",
    "run",
    "save",
    "screenshot",
    "scroll",
    "search",
    "select",
    "send",
    "set",
    "show",
    "sort",
    "split",
    "start",
    "stop",
    "submit",
    "switch",
    "take",
    "toggle",
    "turn",
    "type",
    "undo",
    "unlock",
    "unmute",
    "unminimize",
    "update",
    "upload",
    "visit",
    "write",
    "zoom",
    "go",
];

pub(crate) fn strip_request_preamble(text: &str) -> &str {
    let mut text = strip_prefix_ascii(text.trim(), "Hey Sage, ")
        .or_else(|| strip_prefix_ascii(text.trim(), "Sage, "))
        .unwrap_or(text.trim());
    for _ in 0..2 {
        let Some(rest) = POLITE_PREFIXES
            .iter()
            .find_map(|prefix| strip_prefix_ascii(text, prefix))
        else {
            break;
        };
        text = rest.trim_start();
    }
    text
}

pub(crate) fn action_request_verb(text: &str) -> Option<&'static str> {
    let first_word = strip_request_preamble(text)
        .trim_start_matches(|character: char| !character.is_alphanumeric())
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    ACTION_VERBS
        .iter()
        .copied()
        .find(|verb| *verb == first_word.as_str())
}

pub(crate) fn is_action_request(text: &str) -> bool {
    action_request_verb(text).is_some()
}

pub(crate) fn request_requires_execution(text: &str) -> bool {
    action_request_verb(text).is_some_and(|verb| EXECUTION_REQUIRED_VERBS.contains(&verb))
}

/// Identify a request whose entire operand is literal chat text. In
/// particular, words inside the literal cannot become executable clauses.
pub(crate) fn literal_chat_reply(text: &str) -> bool {
    if text.len() > MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return false;
    }
    let text = strip_request_preamble(text).trim_end_matches(['.', '!', '?']);
    let Some(text) = ["reply with ", "respond with ", "answer with ", "say "]
        .into_iter()
        .find_map(|prefix| strip_prefix_ascii(text, prefix))
    else {
        return false;
    };
    let text = ["just ", "only ", "exactly "]
        .into_iter()
        .find_map(|prefix| strip_prefix_ascii(text, prefix))
        .unwrap_or(text);
    let text = ["the word ", "the phrase ", "the text "]
        .into_iter()
        .find_map(|prefix| strip_prefix_ascii(text, prefix))
        .unwrap_or(text)
        .trim();
    if text.contains(['"', '“', '”']) {
        let text = text.replace(['“', '”'], "\"");
        return quoted_literal(&text).is_some_and(|(_, rest)| rest.trim().is_empty());
    }
    !text.is_empty()
        && text.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'))
}

/// Parse one literal assignment to a previously learned control. This grammar
/// only produces typed data; the caller must resolve one current stored
/// capability and submit the result through the normal broker path.
pub(crate) fn parse_control_assignment(text: &str) -> Option<(String, ApplicationControlValue)> {
    if text.len() > MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let words = text.split_whitespace().collect::<Vec<_>>();
    if words.len() < 4 || !words[0].eq_ignore_ascii_case("set") {
        return None;
    }
    let value_index = words
        .iter()
        .rposition(|word| word.eq_ignore_ascii_case("to"))?;
    if value_index < 2 || value_index + 2 != words.len() {
        return None;
    }
    let label = words[1..value_index].join(" ");
    if label.trim().is_empty() || label.len() > 128 {
        return None;
    }
    let raw_value = words[value_index + 1];
    let value = if raw_value.eq_ignore_ascii_case("on") || raw_value.eq_ignore_ascii_case("true") {
        ApplicationControlValue::Boolean(true)
    } else if raw_value.eq_ignore_ascii_case("off") || raw_value.eq_ignore_ascii_case("false") {
        ApplicationControlValue::Boolean(false)
    } else {
        ApplicationControlValue::Number(raw_value.parse::<f64>().ok()?)
    };
    value.validate().ok()?;
    Some((label, value))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reflex {
    Stop,
    Hold,
    Correct,
}

/// Only an utterance-leading control phrase is a reflex. Quoted text, a file
/// name, "don't stop", and mentions such as "read stop.txt" are never controls.
pub fn reflex(text: &str) -> Option<Reflex> {
    if text.len() > MAX_INTENT_BYTES {
        return None;
    }
    let text = text.trim_start();
    let text = text.strip_prefix("Sage, ").unwrap_or(text);
    let word_end = text
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let word = &text[..word_end];
    // Reject a partial word, e.g. "stopwatch", and a quoted/literal prefix.
    if word.eq_ignore_ascii_case("stop") {
        return Some(Reflex::Stop);
    }
    if word.eq_ignore_ascii_case("wait") {
        return Some(Reflex::Hold);
    }
    if word.eq_ignore_ascii_case("no") || word.eq_ignore_ascii_case("actually") {
        return Some(Reflex::Correct);
    }
    let mut words = text.split_whitespace();
    if words.next().is_some_and(|w| w.eq_ignore_ascii_case("hold"))
        && words.next().is_some_and(|w| {
            w.trim_end_matches([',', '.', '!'])
                .eq_ignore_ascii_case("on")
        })
    {
        return Some(Reflex::Hold);
    }
    None
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentStep {
    pub action: Action,
    /// A sequential clause waits for every preceding clause. Parallel clauses
    /// retain the same preceding barrier; admission still checks effect safety.
    pub dependencies: BTreeSet<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledIntent {
    pub steps: Vec<IntentStep>,
}

/// Broker-owned bindings preserve source intent separately from resource
/// canonicalization and native identity metadata added during preparation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentBinding {
    pub action_id: Uuid,
    pub action: Action,
    pub dependencies: BTreeSet<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentState {
    pub revision: u64,
    pub steps: Vec<IntentBinding>,
    pub retired: BTreeSet<Uuid>,
    pub change_summary: String,
}

impl CompiledIntent {
    fn with_browser_launches(self) -> Option<Self> {
        let mut steps = Vec::new();
        let mut completed = Vec::new();
        for step in self.steps {
            let mut dependencies = step
                .dependencies
                .iter()
                .map(|index| completed.get(*index).copied())
                .collect::<Option<BTreeSet<_>>>()?;
            if let Action::OpenBrowserTab { application, .. } = &step.action
                && application == "com.google.Chrome"
            {
                let launch = steps.len();
                steps.push(IntentStep {
                    action: Action::OpenApplication {
                        application: application.clone(),
                    },
                    dependencies,
                });
                dependencies = BTreeSet::from([launch]);
            }
            completed.push(steps.len());
            steps.push(IntentStep {
                action: step.action,
                dependencies,
            });
        }
        Some(Self { steps })
    }

    pub(crate) fn direct_browser_launch(&self) -> Option<(&Action, &Action)> {
        let [launch, browser] = self.steps.as_slice() else {
            return None;
        };
        match (&launch.action, &browser.action) {
            (
                Action::OpenApplication { application },
                Action::OpenBrowserTab {
                    application: browser_application,
                    ..
                },
            ) if application == "com.google.Chrome"
                && application == browser_application
                && launch.dependencies.is_empty()
                && browser.dependencies == BTreeSet::from([0]) =>
            {
                Some((&launch.action, &browser.action))
            }
            _ => None,
        }
    }

    pub fn bind(&self, task_id: Uuid, goal: String) -> (ActionGraph, IntentState) {
        let graph = self.graph(task_id, goal);
        let state = IntentState {
            revision: 1,
            steps: graph
                .nodes
                .iter()
                .map(|node| IntentBinding {
                    action_id: node.proposal.id,
                    action: node.proposal.action.clone(),
                    dependencies: node.depends_on.clone(),
                })
                .collect(),
            retired: BTreeSet::new(),
            change_summary: String::new(),
        };
        (graph, state)
    }
    pub fn graph(&self, task_id: Uuid, goal: String) -> ActionGraph {
        let ids: Vec<_> = self.steps.iter().map(|_| Uuid::new_v4()).collect();
        ActionGraph {
            goal,
            nodes: self
                .steps
                .iter()
                .enumerate()
                .map(|(index, step)| ActionNode {
                    proposal: ActionProposal {
                        id: ids[index],
                        task_id,
                        action: step.action.clone(),
                        // The resource resolver/verifier installs the real outcome.
                        expected_outcome: ExpectedOutcome::UserAnswered,
                        target_resource: String::new(),
                        provenance: Provenance::user(),
                        metadata: BTreeMap::from([("intent_compiler".into(), "1".into())]),
                    },
                    depends_on: step.dependencies.iter().map(|i| ids[*i]).collect(),
                })
                .collect(),
        }
    }

    pub fn summaries(&self) -> Vec<String> {
        self.steps
            .iter()
            .map(|step| summary(&step.action))
            .collect()
    }
}

pub fn summary(action: &Action) -> String {
    match action {
        Action::OpenApplication { application } => format!("Open {application}"),
        Action::OpenUserFolder { folder, .. } => format!("Open the {folder:?} folder in Finder"),
        Action::ReadFile { path, .. } => format!("Read {}", path.display()),
        Action::ListDirectory { path, .. } => format!("List files in {}", path.display()),
        Action::CreateFolder { path } => format!("Create folder {}", path.display()),
        _ => action.redacted_summary(),
    }
}

/// All-or-nothing compilation is deliberate. An unrecognized suffix such as
/// "tomorrow", "if…", "without…" or "don't…" cannot disappear into a fast path.
/// This is syntax only: Core must ground literal app names before selecting
/// this route. A grammatical target can still refer to something other than an app.
pub fn compile(text: &str, scopes: &[ResourceScope]) -> Option<CompiledIntent> {
    if let Some(action) = crate::public_research::compile(text) {
        return Some(CompiledIntent { steps: vec![IntentStep { action, dependencies: BTreeSet::new() }] });
    }
    compile_clauses(text, scopes)?.with_browser_launches()
}

/// Preserve a named native app when playback is requested, without treating
/// the unimplemented playback portion as completed or inventing a website.
/// This is separate from `compile`: the whole request is not executable yet.
pub fn native_playback_request(text: &str) -> Option<CompiledIntent> {
    if text.len() > MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let text = strip_request_preamble(text).trim();
    let (opening, query) = split_once_ascii(text, " and play ")
        .or_else(|| split_once_ascii(text, " and then play "))?;
    literal_search_query(query)?;
    if !query.trim_start().starts_with('"')
        && query.split_whitespace().any(|word| {
            [
                "if", "unless", "without", "tomorrow", "later", "after", "before", "don't",
            ]
            .iter()
            .any(|modifier| word.eq_ignore_ascii_case(modifier))
        })
    {
        return None;
    }
    let Action::OpenApplication { application } = compile_clause(opening.trim(), &[])? else {
        return None;
    };
    Some(CompiledIntent {
        steps: vec![IntentStep {
            action: Action::OpenApplication { application },
            dependencies: BTreeSet::new(),
        }],
    })
}

fn compile_clauses(text: &str, scopes: &[ResourceScope]) -> Option<CompiledIntent> {
    if text.len() > MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim();
    if reflex(text).is_some() {
        return None;
    }
    let text = strip_request_preamble(text).trim();
    let text = text.trim_end_matches(['.', '!', '?']).trim_end();
    // Consume the complete browser request before splitting ordinary clauses.
    // The broker adds an explicit app launch before the dependent tab action.
    if let Some(action) = browser_tab_clause(text)
        .or_else(|| browser_text_find_clause(text))
        .or_else(|| browser_tab_control_clause(text))
        .or_else(|| browser_internal_page_clause(text))
        .or_else(|| site_search_clause(text))
        .or_else(|| web_search_clause(text))
        .or_else(|| public_service_clause(text))
        .or_else(|| create_user_folder_clause(text))
    {
        return Some(CompiledIntent {
            steps: vec![IntentStep {
                action,
                dependencies: BTreeSet::new(),
            }],
        });
    }
    if let Some(intent) = open_and_write_exactly(text, scopes) {
        return Some(intent);
    }
    let clauses = clauses(text)?;
    let mut steps = Vec::with_capacity(clauses.len());
    let mut barrier = BTreeSet::new();
    for (clause, sequential) in clauses {
        if sequential {
            barrier = (0..steps.len()).collect();
        }
        steps.push(IntentStep {
            action: compile_clause(clause.trim(), scopes)?,
            dependencies: barrier.clone(),
        });
    }
    if steps.is_empty() {
        None
    } else {
        Some(CompiledIntent { steps })
    }
}

fn browser_tab_control_clause(text: &str) -> Option<Action> {
    if clauses(text)?.len() != 1 {
        return None;
    }
    let lower = text.to_ascii_lowercase().replace('-', " ");
    let words = lower
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let has = |word: &str| words.contains(&word);
    let has_fullscreen = has("fullscreen") || (has("full") && has("screen"));
    let operation = if has("scroll") && (has("top") || has("beginning")) && !has("bottom") {
        crate::domain::BrowserTabOperation::ScrollToTop
    } else if (has("refresh") || has("reload"))
        && ["page", "tab", "browser", "website", "site"]
            .iter()
            .any(|word| has(word))
    {
        crate::domain::BrowserTabOperation::Reload
    } else if has("back")
        && ["page", "tab", "browser", "website", "site"]
            .iter()
            .any(|word| has(word))
    {
        crate::domain::BrowserTabOperation::GoBack
    } else if (has("forward") || has("forwards"))
        && ["page", "tab", "browser", "website", "site"]
            .iter()
            .any(|word| has(word))
    {
        crate::domain::BrowserTabOperation::GoForward
    } else if has("close") && (has("page") || has("tab")) {
        crate::domain::BrowserTabOperation::CloseTab
    } else if (has("previous") || has("prev")) && has("tab") {
        crate::domain::BrowserTabOperation::PreviousTab
    } else if (has("next") || has("following")) && has("tab") {
        crate::domain::BrowserTabOperation::NextTab
    } else if has("bookmark") && (has("page") || has("site") || has("website")) {
        crate::domain::BrowserTabOperation::BookmarkPage
    } else if (has("reopen") || has("restore")) && (has("closed") || has("close")) && has("tab") {
        crate::domain::BrowserTabOperation::ReopenLastClosedTab
    } else if has("zoom") && (has("in") || has("increase") || has("enlarge")) {
        crate::domain::BrowserTabOperation::ZoomIn
    } else if has("zoom") && (has("reset") || has("default") || has("normal")) {
        crate::domain::BrowserTabOperation::ResetZoom
    } else if has_fullscreen && (has("exit") || has("leave")) {
        crate::domain::BrowserTabOperation::ExitFullscreen
    } else if has_fullscreen && (has("make") || has("enter") || has("go") || has("switch")) {
        crate::domain::BrowserTabOperation::EnterFullscreen
    } else if has("unmute") && (has("tab") || has("browser")) {
        crate::domain::BrowserTabOperation::Unmute
    } else if has("mute") && (has("tab") || has("browser")) {
        crate::domain::BrowserTabOperation::Mute
    } else {
        return None;
    };
    // Consume the whole operation clause. Extra verbs, negation, counts,
    // other targets and conditions must not disappear into a word match.
    let operation_words: &[&str] = match operation {
        crate::domain::BrowserTabOperation::ScrollToTop => &[
            "scroll",
            "back",
            "to",
            "top",
            "beginning",
            "all",
            "way",
            "its",
            "page",
            "website",
            "site",
            "browser",
            "tab",
        ],
        crate::domain::BrowserTabOperation::Reload => &[
            "refresh", "reload", "page", "tab", "browser", "website", "site",
        ],
        crate::domain::BrowserTabOperation::GoBack => &[
            "go", "navigate", "back", "one", "1", "page", "tab", "browser", "website", "site",
        ],
        crate::domain::BrowserTabOperation::GoForward => &[
            "go", "navigate", "forward", "forwards", "one", "1", "page", "tab", "browser",
            "website", "site",
        ],
        crate::domain::BrowserTabOperation::CloseTab => &["close", "page", "tab", "browser"],
        crate::domain::BrowserTabOperation::PreviousTab => &[
            "switch", "move", "go", "to", "previous", "prev", "tab", "browser",
        ],
        crate::domain::BrowserTabOperation::NextTab => &[
            "switch",
            "move",
            "go",
            "to",
            "next",
            "following",
            "tab",
            "browser",
        ],
        crate::domain::BrowserTabOperation::BookmarkPage => {
            &["bookmark", "save", "as", "a", "page", "site", "website"]
        }
        crate::domain::BrowserTabOperation::ReopenLastClosedTab => &[
            "reopen", "restore", "last", "most", "recently", "closed", "tab", "browser",
        ],
        crate::domain::BrowserTabOperation::ZoomIn => &[
            "zoom", "in", "on", "increase", "enlarge", "page", "tab", "browser", "website", "site",
        ],
        crate::domain::BrowserTabOperation::ResetZoom => &[
            "zoom", "reset", "to", "default", "normal", "page", "tab", "browser", "website", "site",
        ],
        crate::domain::BrowserTabOperation::EnterFullscreen => &[
            "make",
            "enter",
            "go",
            "switch",
            "to",
            "full",
            "screen",
            "fullscreen",
            "browser",
            "window",
        ],
        crate::domain::BrowserTabOperation::ExitFullscreen => &[
            "exit",
            "leave",
            "full",
            "screen",
            "fullscreen",
            "browser",
            "window",
        ],
        crate::domain::BrowserTabOperation::Mute => &["mute", "browser", "tab"],
        crate::domain::BrowserTabOperation::Unmute => &["unmute", "browser", "tab"],
    };
    if !words.iter().all(|word| {
        ["the", "this", "current", "active", "my", "please"].contains(word)
            || operation_words.contains(word)
    }) {
        return None;
    }
    Some(Action::BrowserTabControl { operation })
}

fn browser_text_find_clause(text: &str) -> Option<Action> {
    let (prefix_rest, prefix_is_page_scoped) = [
        ("search this page for ", true),
        ("search the current page for ", true),
        ("search the page for ", true),
        ("find the word ", false),
        ("find text ", false),
        ("find ", false),
        ("search for ", false),
    ]
    .into_iter()
    .find_map(|(prefix, page_scoped)| {
        strip_prefix_ascii(text.trim(), prefix).map(|rest| (rest, page_scoped))
    })?;
    let (rest, has_page_scope_suffix) = [
        " on this page",
        " on the current page",
        " on the page",
        " in this page",
        " in the page",
        " on this website",
        " on the website",
    ]
    .into_iter()
    .find_map(|suffix| strip_suffix_ascii(prefix_rest.trim(), suffix).map(|rest| (rest, true)))
    .unwrap_or((prefix_rest.trim(), false));
    if !prefix_is_page_scoped && !has_page_scope_suffix {
        return None;
    }
    let rest = rest.trim();
    let query = if let Some(quoted) = rest.strip_prefix('\'') {
        let end = quoted.find('\'')?;
        if !quoted[end + 1..].trim().is_empty() {
            return None;
        }
        quoted.get(..end)?.to_string()
    } else if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        if !quoted[end + 1..].trim().is_empty() {
            return None;
        }
        quoted.get(..end)?.to_string()
    } else {
        if clauses(rest)?.len() != 1 {
            return None;
        }
        rest.to_string()
    };
    if query.trim().is_empty()
        || query.len() > 128
        || query.chars().any(char::is_control)
        || query
            .chars()
            .any(|character| matches!(character, '"' | '\''))
    {
        return None;
    }
    Some(Action::FindBrowserText { query })
}

fn create_user_folder_clause(text: &str) -> Option<Action> {
    let rest = [
        "create a folder called ",
        "create a folder named ",
        "create folder called ",
        "make a folder called ",
        "make a folder named ",
    ]
    .into_iter()
    .find_map(|prefix| strip_prefix_ascii(text, prefix))?;
    let name = [" on my desktop", " on the desktop", " on desktop"]
        .into_iter()
        .find_map(|suffix| strip_suffix_ascii(rest.trim(), suffix))?;
    let name = name.trim();
    if name.is_empty()
        || name.len() > 128
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\' | ':'))
    {
        return None;
    }
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    Some(Action::CreateFolder {
        path: home.join("Desktop").join(name),
    })
}

/// A preview never reads a target. Complete leading clauses may be prepared,
/// even while the final clause is unfinished. They never authorize execution.
pub fn preview(text: &str) -> Vec<String> {
    preparation(text, &[]).map_or_else(Vec::new, |intent| intent.summaries())
}

pub(crate) fn preparation(text: &str, scopes: &[ResourceScope]) -> Option<CompiledIntent> {
    if let Some(intent) = compile(text, scopes) {
        return Some(intent);
    }
    if text.len() > MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim_end();
    let mut quoted = false;
    let mut result = None;
    let mut boundaries = 0;
    let mut next_boundary = 0;
    for (index, character) in text.char_indices() {
        if character == '"' {
            quoted = !quoted;
        }
        if character != ' ' || quoted || index < next_boundary {
            continue;
        }
        if let Some(delimiter) = [" and then", " then", " and"].iter().find(|delimiter| {
            strip_prefix_ascii(&text[index..], delimiter)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        }) {
            next_boundary = index + delimiter.len();
            boundaries += 1;
            if boundaries >= MAX_INTENT_STEPS {
                return None;
            }
            if let Some(intent) = compile(&text[..index], scopes) {
                result = Some(intent);
            }
        }
    }
    result
}

/// Returns one explicit, local prefix eligible to start while native speech is
/// still arriving. Only app opening and a single-file read are supported here;
/// all other actions wait for the complete request.
pub(crate) fn streamed_action_prefix(
    text: &str,
    scopes: &[ResourceScope],
) -> Option<(CompiledIntent, String)> {
    let text = text.trim_end();
    let prefix_length = text.len().checked_sub(" and then".len())?;
    if !text.is_char_boundary(prefix_length)
        || !text[prefix_length..].eq_ignore_ascii_case(" and then")
    {
        return None;
    }
    let prefix = text[..prefix_length].trim();
    let compiled = compile(prefix, scopes)?;
    if compiled.steps.len() != 1
        || !matches!(
            compiled.steps.first()?.action,
            Action::OpenApplication { .. } | Action::ReadFile { .. }
        )
    {
        return None;
    }
    Some((compiled, prefix.to_string()))
}

fn native_window_clause(text: &str) -> Option<Action> {
    use crate::application_window::WindowOperation as Op;
    let (operation, rest) = [
        ("minimize ", Op::Minimize),
        ("minimise ", Op::Minimize),
        ("restore ", Op::Restore),
        ("unminimize ", Op::Restore),
    ]
    .into_iter()
    .find_map(|(verb, op)| strip_prefix_ascii(text, verb).map(|rest| (op, rest)))?;
    let (body, application) = if let Some((body, name)) = split_unquoted_ascii(rest, " in ") {
        let name = name.trim();
        let application = if name.starts_with('"') {
            let (name, remaining) = quoted_literal(name)?;
            if !remaining.is_empty() {
                return None;
            }
            name.to_owned()
        } else {
            application_literal(name)?.to_owned()
        };
        (body.trim(), Some(application))
    } else {
        (rest.trim(), None)
    };
    let body = strip_prefix_ascii(body, "the ").unwrap_or(body);
    let window_title = if let Some(quoted) = strip_prefix_ascii(body, "window ") {
        let (title, remaining) = quoted_literal(quoted)?;
        if !remaining.is_empty()
            || title.is_empty()
            || title.len() > 512
            || title.chars().any(char::is_control)
        {
            return None;
        }
        Some(title.to_owned())
    } else {
        let lower = body.to_ascii_lowercase();
        if !matches!(
            lower.as_str(),
            "window" | "this window" | "current window" | "active window" | "minimized window"
        ) {
            return None;
        }
        if lower == "minimized window" && operation != Op::Restore {
            return None;
        }
        None
    };
    Some(Action::ControlApplicationWindow {
        application,
        operation,
        window_title,
    })
}

fn split_unquoted_ascii<'a>(text: &'a str, delimiter: &str) -> Option<(&'a str, &'a str)> {
    let mut quoted = false;
    for (index, character) in text.char_indices() {
        if character == '"' {
            quoted = !quoted;
        }
        if !quoted
            && text
                .get(index..index + delimiter.len())
                .is_some_and(|part| part.eq_ignore_ascii_case(delimiter))
        {
            return Some((&text[..index], &text[index + delimiter.len()..]));
        }
    }
    None
}

fn native_editing_clause(text: &str) -> Option<Action> {
    use crate::application_edit::EditingOperation as Op;
    let (body, application) = split_once_ascii(text, " in ")
        .and_then(|(body, name)| {
            let application = if name.trim().starts_with('"') {
                let (name, remaining) = quoted_literal(name.trim())?;
                remaining.is_empty().then(|| name.to_owned())?
            } else {
                application_literal(name.trim())?.to_owned()
            };
            Some((body, Some(application)))
        })
        .unwrap_or((text, None));
    let lower = body.to_ascii_lowercase();
    let words = lower.split_whitespace().collect::<Vec<_>>();
    let (operation, allowed): (Op, &[&str]) = match *words.first()? {
        "copy"
            if words
                .iter()
                .any(|word| ["text", "selection"].contains(word)) =>
        {
            (
                Op::Copy,
                &[
                    "copy",
                    "the",
                    "selected",
                    "text",
                    "selection",
                    "current",
                    "my",
                    "please",
                ],
            )
        }
        "paste" => (
            Op::Paste,
            &[
                "paste",
                "the",
                "clipboard",
                "text",
                "what",
                "i",
                "just",
                "copied",
                "here",
                "into",
                "current",
                "field",
                "focused",
                "my",
                "please",
            ],
        ),
        "select" if words.contains(&"all") && words.contains(&"text") => (
            Op::SelectAll,
            &[
                "select", "all", "the", "text", "here", "in", "this", "field", "current",
                "focused", "document", "my", "please",
            ],
        ),
        "undo" => (
            Op::Undo,
            &[
                "undo", "my", "last", "edit", "the", "previous", "change", "action", "please",
            ],
        ),
        "redo" => (
            Op::Redo,
            &[
                "redo", "my", "last", "edit", "the", "previous", "change", "action", "please",
            ],
        ),
        "save" => (
            Op::Save,
            &[
                "save", "this", "document", "the", "current", "file", "my", "please",
            ],
        ),
        _ => return None,
    };
    words
        .iter()
        .all(|word| allowed.contains(word))
        .then_some(Action::EditApplication {
            application,
            operation,
        })
}

fn system_audio_clause(text: &str) -> Option<Action> {
    use crate::system_audio::AudioRequest;
    fn volume_object(text: &str) -> bool {
        let lower = text.trim().to_ascii_lowercase();
        let lower = lower
            .strip_prefix("the ")
            .or_else(|| lower.strip_prefix("my "))
            .unwrap_or(&lower);
        matches!(
            lower,
            "volume" | "output volume" | "system volume" | "speaker volume" | "speakers volume"
        )
    }
    fn audio_object(text: &str) -> bool {
        let lower = text.trim().to_ascii_lowercase();
        let lower = lower
            .strip_prefix("the ")
            .or_else(|| lower.strip_prefix("my "))
            .unwrap_or(&lower);
        matches!(
            lower,
            "speakers"
                | "speaker"
                | "sound"
                | "audio"
                | "output"
                | "output audio"
                | "system audio"
                | "laptop speakers"
        ) || volume_object(lower)
    }
    fn percent(text: &str) -> Option<f64> {
        let value = text.trim().to_ascii_lowercase();
        let number = value
            .strip_suffix('%')
            .or_else(|| value.strip_suffix(" percent"))
            .unwrap_or(&value)
            .trim();
        if number.is_empty()
            || number.len() > 8
            || !number.bytes().all(|v| v.is_ascii_digit() || v == b'.')
        {
            return None;
        }
        number
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
    }
    for (verb, muted) in [("unmute ", false), ("mute ", true)] {
        if let Some(object) = strip_prefix_ascii(text, verb) {
            return audio_object(object).then(|| AudioRequest::Muted(muted).action());
        }
    }
    if let Some(rest) = strip_prefix_ascii(text, "set ") {
        let (object, value) = split_once_ascii(rest, " to ")?;
        return volume_object(object)
            .then(|| percent(value))
            .flatten()
            .map(|value| AudioRequest::Volume(value).action());
    }
    let (body, amount) = if let Some((body, amount)) = split_once_ascii(text, " by ") {
        (body, percent(amount).filter(|value| *value > 0.0)?)
    } else {
        (text, 5.0)
    };
    for (verb, sign) in [
        ("turn up ", 1.0),
        ("increase ", 1.0),
        ("raise ", 1.0),
        ("turn down ", -1.0),
        ("lower ", -1.0),
        ("decrease ", -1.0),
    ] {
        if let Some(object) = strip_prefix_ascii(body, verb) {
            return volume_object(object).then(|| AudioRequest::Delta(sign * amount).action());
        }
    }
    let rest = strip_prefix_ascii(body, "turn ")?;
    for (suffix, sign) in [(" up", 1.0), (" down", -1.0)] {
        if let Some(object) = strip_suffix_ascii(rest, suffix) {
            return volume_object(object).then(|| AudioRequest::Delta(sign * amount).action());
        }
    }
    None
}

fn compile_clause(text: &str, scopes: &[ResourceScope]) -> Option<Action> {
    if crate::session_restore::setup_name(text).is_some() {
        return None;
    }
    if crate::browser_download::recent_open_selector(text).is_some() {
        return None;
    }
    if let Some(action) = native_window_clause(text) {
        return Some(action);
    }
    if let Some(action) = system_audio_clause(text) {
        return Some(action);
    }
    if let Some(feature) = crate::sage_preferences::disabled_in_clause(text) {
        return Some(Action::DisableSageFeature { feature });
    }
    if let Some(action) = native_editing_clause(text) {
        return Some(action);
    }
    if let Some(action) = browser_tab_clause(text)
        .or_else(|| browser_text_find_clause(text))
        .or_else(|| browser_tab_control_clause(text))
        .or_else(|| site_search_clause(text))
        .or_else(|| web_search_clause(text))
        .or_else(|| public_service_clause(text))
        .or_else(|| browser_scroll_clause(text))
    {
        return Some(action);
    }
    if let Some(action) = open_user_folder_clause(text) {
        return Some(action);
    }
    if let Some(action) = native_control_clause(text) {
        return Some(action);
    }
    if let Some(name) = ["quit application ", "close application ", "quit app ", "close app ", "quit ", "close "]
        .into_iter().find_map(|prefix| strip_prefix_ascii(text, prefix))
    {
        let name = name.trim();
        let application = if name.starts_with('"') {
            let (name, rest) = quoted_literal(name)?;
            if !rest.is_empty() || name.len() > 256 { return None; }
            name
        } else { application_literal(name)? };
        return Some(Action::CloseApplication { application:application.into() });
    }
    if let Some(name) = [
        "open application ",
        "launch application ",
        "open app ",
        "launch app ",
        "open ",
        "launch ",
    ]
    .into_iter()
    .find_map(|prefix| strip_prefix_ascii(text, prefix))
    {
        let name = name.trim();
        if !name.starts_with('"')
            && let Some(action) = public_service_clause(&format!("open {name}"))
        {
            return Some(action);
        }
        let application = if name.starts_with('"') {
            let (name, rest) = quoted_literal(name)?;
            if !rest.is_empty() || name.len() > 256 {
                return None;
            }
            name
        } else {
            application_literal(name)?
        };
        return Some(Action::OpenApplication {
            application: application.into(),
        });
    }
    if text.eq_ignore_ascii_case("list files") || text.eq_ignore_ascii_case("show files") {
        let [scope] = scopes else {
            return None;
        };
        return Some(Action::ListDirectory {
            path: scope.root.clone(),
            page_size: 32,
            cursor: None,
        });
    }
    for verb in [
        "list files in ",
        "list ",
        "read file ",
        "read ",
        "create folder ",
    ] {
        if let Some(value) = strip_prefix_ascii(text, verb) {
            let path = literal_path(value, scopes)?;
            return Some(if verb.starts_with("list") {
                Action::ListDirectory {
                    path,
                    page_size: 32,
                    cursor: None,
                }
            } else if verb.starts_with("read") {
                Action::ReadFile {
                    path,
                    max_bytes: 64 * 1024,
                }
            } else {
                Action::CreateFolder { path }
            });
        }
    }
    None
}

fn open_user_folder_clause(text: &str) -> Option<Action> {
    let (name, user_folder_prefix) = if let Some(name) = strip_prefix_ascii(text.trim(), "open my ")
    {
        (name, true)
    } else if let Some(name) = strip_prefix_ascii(text.trim(), "open the ") {
        (name, false)
    } else {
        (strip_prefix_ascii(text.trim(), "open ")?, false)
    };
    let name = name.trim();
    let in_finder = strip_suffix_ascii(name, " in Finder");
    let finder_requested = in_finder.is_some();
    let name = in_finder.unwrap_or(name).trim_end();
    let explicitly_names_folder = strip_suffix_ascii(name, " folder").is_some();
    let name = strip_suffix_ascii(name, " folder").unwrap_or(name);
    let folder = match name.trim().to_ascii_lowercase().as_str() {
        "applications" if explicitly_names_folder || finder_requested => UserFolder::Applications,
        "desktop" => UserFolder::Desktop,
        "documents" | "my documents" => UserFolder::Documents,
        "downloads" | "my downloads" => UserFolder::Downloads,
        "movies" | "videos" => UserFolder::Movies,
        "music" if explicitly_names_folder || user_folder_prefix || finder_requested => UserFolder::Music,
        "pictures" => UserFolder::Pictures,
        "photos" if explicitly_names_folder || user_folder_prefix || finder_requested => UserFolder::Pictures,
        "public" => UserFolder::Public,
        "trash" | "recycle bin" | "trash or recycle bin" => UserFolder::Trash,
        _ => return None,
    };
    Some(Action::OpenUserFolder {
        application: "com.apple.finder".into(),
        folder,
    })
}

fn browser_tab_clause(text: &str) -> Option<Action> {
    let text = text.trim();
    let explicit_window = strip_prefix_ascii(text, "open a new window in ")
        .or_else(|| strip_prefix_ascii(text, "open new window in "));
    let (browser, destination) = if let Some(rest) = explicit_window
        .or_else(|| strip_prefix_ascii(text, "open a new tab in "))
        .or_else(|| strip_prefix_ascii(text, "open new tab in "))
    {
        [" and open ", " and go to ", " and navigate to "]
            .into_iter()
            .find_map(|delimiter| split_once_ascii(rest, delimiter))?
    } else {
        let rest = strip_prefix_ascii(text, "open ")?;
        if let Some((browser, destination)) = split_once_ascii(rest, " and go to ") {
            (browser, destination)
        } else {
            let (destination, browser) = split_once_ascii(rest, " in ")?;
            (browser, destination)
        }
    };
    let (application, window_requested) = browser_placement(browser)?;
    let new_window = explicit_window.is_some() || window_requested;
    let destination = if destination.starts_with('"') {
        let (url, rest) = quoted_literal(destination)?;
        if !rest.is_empty() {
            return None;
        }
        url
    } else {
        destination
    };
    let url = browser_destination(destination)?;
    Some(Action::OpenBrowserTab {
        application: application.into(),
        url,
        new_window,
    })
}

fn browser_internal_page_clause(text: &str) -> Option<Action> {
    let normalized = strip_request_preamble(text)
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .to_ascii_lowercase();
    let words = normalized
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let verb = *words.first()?;
    let allowed_verbs = ["open", "create", "start", "show", "view", "display", "list"];
    if !allowed_verbs.contains(&verb) {
        return None;
    }
    let has_browser_context = words.iter().any(|word| {
        matches!(
            *word,
            "browser"
                | "browsing"
                | "chrome"
                | "bookmark"
                | "bookmarks"
                | "favorites"
                | "favourites"
        )
    });
    let irrelevant = [
        "a", "an", "the", "my", "me", "this", "that", "current", "new", "in", "on", "to", "tab",
        "page", "window", "browser", "browsing", "chrome",
    ];
    let subject = words
        .iter()
        .copied()
        .filter(|word| *word != verb && !irrelevant.contains(word))
        .collect::<Vec<_>>();
    let new_tab_words = ["new", "tab"];
    let forbidden_browser = words
        .iter()
        .any(|word| matches!(*word, "firefox" | "safari" | "edge" | "opera"));
    let url = if forbidden_browser {
        return None;
    } else if matches!(verb, "open" | "create" | "start")
        && new_tab_words.iter().all(|word| words.contains(word))
        && has_browser_context
        && subject.is_empty()
    {
        "chrome://newtab/"
    } else if has_browser_context && subject.as_slice() == ["history"] {
        "chrome://history/"
    } else if has_browser_context
        && (subject.as_slice() == ["downloads"] || subject.as_slice() == ["download"])
    {
        "chrome://downloads/"
    } else if has_browser_context
        && ["bookmarks", "bookmark", "favorites", "favourites"]
            .iter()
            .any(|target| subject.as_slice() == [*target])
    {
        "chrome://bookmarks/"
    } else {
        return None;
    };
    Some(Action::OpenBrowserTab {
        application: "com.google.Chrome".into(),
        url: url.into(),
        new_window: false,
    })
}

fn browser_placement(browser: &str) -> Option<(&'static str, bool)> {
    let browser = browser.trim();
    let fresh =
        strip_prefix_ascii(browser, "a new ").or_else(|| strip_prefix_ascii(browser, "new "));
    let (browser, new_window) = if let Some(fresh) = fresh {
        if let Some(browser) = strip_suffix_ascii(fresh, " window") {
            (browser, true)
        } else {
            (strip_suffix_ascii(fresh, " tab")?, false)
        }
    } else {
        (browser, false)
    };
    Some((browser_application(browser)?, new_window))
}

fn browser_destination(destination: &str) -> Option<String> {
    let known_site = [
        ("youtube", "https://www.youtube.com/"),
        ("wikipedia", "https://www.wikipedia.org/"),
        ("google", "https://www.google.com/"),
        ("github", "https://github.com/"),
    ]
    .into_iter()
    .find_map(|(name, url)| destination.eq_ignore_ascii_case(name).then_some(url));
    let url = known_site.map(str::to_owned).unwrap_or_else(|| {
        if destination.contains("://") {
            destination.to_owned()
        } else {
            format!("https://{destination}")
        }
    });
    Some(crate::browser_launch::url(&url).ok()?.to_string())
}

pub(crate) fn strip_suffix_ascii<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let prefix = text.len().checked_sub(suffix.len())?;
    text.get(prefix..)?
        .eq_ignore_ascii_case(suffix)
        .then(|| &text[..prefix])
}

fn browser_application(browser: &str) -> Option<&'static str> {
    [
        ("chrome", "com.google.Chrome"),
        ("google chrome", "com.google.Chrome"),
        ("safari", "com.apple.Safari"),
        ("firefox", "org.mozilla.firefox"),
        ("brave", "com.brave.Browser"),
        ("edge", "com.microsoft.edgemac"),
    ]
    .into_iter()
    .find_map(|(alias, bundle)| browser.eq_ignore_ascii_case(alias).then_some(bundle))
}

/// Explicit searches on supported public sites are exact encoded navigations.
/// This does not inspect an existing tab or submit a page's arbitrary form.
fn site_search_clause(text: &str) -> Option<Action> {
    let (site, browser, query) = if let Some(rest) = strip_prefix_ascii(text, "open ") {
        let (target, query) = split_once_ascii(rest, " and search for ")
            .or_else(|| split_once_ascii(rest, " and search "))?;
        let (site, browser) = split_once_ascii(target, " in ")?;
        (site, browser, query)
    } else {
        let rest = strip_prefix_ascii(text, "search ")?;
        let (site, rest) = split_once_ascii(rest, " for ")?;
        let (query, browser) = rsplit_once_ascii(rest, " in ")
            .filter(|(_, browser)| browser_placement(browser).is_some())
            .unwrap_or((rest, "chrome"));
        (site, browser, query)
    };
    let (application, new_window) = browser_placement(browser)?;
    let site = site.trim().to_ascii_lowercase();
    let query = literal_search_query(query)?;
    if site == "spotify" || site == "open.spotify.com" {
        let mut url = url::Url::parse("https://open.spotify.com/search/").ok()?;
        url.path_segments_mut().ok()?.pop_if_empty().push(query);
        return Some(Action::OpenBrowserTab {
            application: application.into(),
            url: crate::browser_launch::url(url.as_str()).ok()?.to_string(),
            new_window,
        });
    }
    let (base, parameter) = match site.as_str() {
        "google" | "google.com" | "the web" | "web" => ("https://www.google.com/search", "q"),
        "youtube" | "youtube.com" | "www.youtube.com" => {
            ("https://www.youtube.com/results", "search_query")
        }
        "amazon" | "amazon.com" => ("https://www.amazon.com/s", "k"),
        "amazon india" | "amazon.in" => ("https://www.amazon.in/s", "k"),
        "wikipedia" | "wikipedia.org" | "en.wikipedia.org" => {
            ("https://en.wikipedia.org/w/index.php", "search")
        }
        "github" | "github.com" => ("https://github.com/search", "q"),
        _ => return None,
    };
    let mut url = url::Url::parse(base).ok()?;
    url.query_pairs_mut().append_pair(parameter, query);
    Some(Action::OpenBrowserTab {
        application: application.into(),
        url: crate::browser_launch::url(url.as_str()).ok()?.to_string(),
        new_window,
    })
}

/// Compile one bounded vertical scroll on the active paired page. A request
/// for an absolute edge is left unsupported because one relative scroll cannot
/// prove that the page reached that edge.
fn browser_scroll_clause(text: &str) -> Option<Action> {
    let rest = strip_prefix_ascii(text, "scroll ")?;
    let (direction, rest) = if let Some(rest) = strip_prefix_ascii(rest, "down") {
        (crate::domain::BrowserScrollDirection::Down, rest)
    } else {
        (
            crate::domain::BrowserScrollDirection::Up,
            strip_prefix_ascii(rest, "up")?,
        )
    };
    let rest = rest.trim();
    let pixels = if rest.is_empty()
        || ["page", "this page", "a bit", "slightly"]
            .iter()
            .any(|suffix| rest.eq_ignore_ascii_case(suffix))
    {
        500
    } else if let Some(value) = strip_prefix_ascii(rest, "by ")
        && let Some(value) = strip_suffix_ascii(value.trim(), " pixels")
    {
        let pixels = value.trim().parse::<u16>().ok()?;
        (100..=1000).contains(&pixels).then_some(pixels)?
    } else {
        return None;
    };
    Some(Action::ScrollBrowserPage { direction, pixels })
}

fn literal_search_query(query: &str) -> Option<&str> {
    let query = query.trim();
    let query = if query.starts_with('"') {
        let (query, rest) = quoted_literal(query)?;
        if !rest.is_empty() {
            return None;
        }
        query
    } else {
        if query.eq_ignore_ascii_case("for") {
            return None;
        }
        let lower = query.to_ascii_lowercase();
        if [" and ", " then ", ";"]
            .iter()
            .any(|part| lower.contains(part))
        {
            return None;
        }
        query
    };
    (!query.is_empty() && query.len() <= 2048).then_some(query)
}

/// A browser search is an explicit navigation with an approved, encoded query.
/// It uses no provider service and never submits a partially parsed command.
fn web_search_clause(text: &str) -> Option<Action> {
    let (browser, query) = if let Some(rest) =
        strip_prefix_ascii(text, "open ").or_else(|| strip_prefix_ascii(text, "launch "))
    {
        [
            " and search ",
            " and look up ",
            " and find ",
            " to search ",
            " to look up ",
            " to find ",
        ]
        .into_iter()
        .find_map(|delimiter| split_once_ascii(rest, delimiter))?
    } else {
        let rest = strip_prefix_ascii(text, "search ")
            .or_else(|| strip_prefix_ascii(text, "look up "))
            .or_else(|| strip_prefix_ascii(text, "find "))?;
        let (query, browser) = split_once_ascii(rest, " in ")?;
        (browser, query)
    };
    let (application, new_window) = browser_placement(browser)?;
    let query = strip_prefix_ascii(query, "for ").unwrap_or(query).trim();
    let query = literal_search_query(query)?;
    let mut url = url::Url::parse("https://www.google.com/search").ok()?;
    url.query_pairs_mut().append_pair("q", query);
    let url = crate::browser_launch::url(url.as_str()).ok()?.to_string();
    Some(Action::OpenBrowserTab {
        application: application.into(),
        url,
        new_window,
    })
}

/// A small public-service catalog turns explicit open/visit requests into
/// canonical HTTPS navigation. This is destination resolution, not a mapping
/// from individual user commands.
fn public_service_clause(text: &str) -> Option<Action> {
    let destination = ["open ", "launch ", "go to ", "visit "]
        .into_iter()
        .find_map(|prefix| strip_prefix_ascii(text, prefix))?
        .trim();
    // A generic site category is an explicit request to find a site of that
    // type. Search for the category instead of inventing a particular domain.
    if let Some(category) =
        strip_prefix_ascii(destination, "a ").or_else(|| strip_prefix_ascii(destination, "an "))
        && let Some(category) = strip_suffix_ascii(category.trim(), " website")
    {
        let query = format!("{} website", category.trim());
        if query.len() <= 256 {
            let mut url = url::Url::parse("https://www.google.com/search").ok()?;
            url.query_pairs_mut().append_pair("q", &query);
            return Some(Action::OpenBrowserTab {
                application: "com.google.Chrome".into(),
                url: crate::browser_launch::url(url.as_str()).ok()?.to_string(),
                new_window: false,
            });
        }
    }
    let destination = strip_prefix_ascii(destination, "the ").unwrap_or(destination);
    let destination = strip_suffix_ascii(destination, " website")
        .or_else(|| strip_suffix_ascii(destination, " site"))
        .unwrap_or(destination)
        .trim();
    let url = match destination
        .trim_end_matches(['.', '!', '?'])
        .to_ascii_lowercase()
        .as_str()
    {
        "amazon india" => "https://www.amazon.in/",
        "chatgpt" => "https://chatgpt.com/",
        "github" => "https://github.com/",
        "gmail" => "https://mail.google.com/",
        "google maps" => "https://maps.google.com/",
        "netflix" => "https://www.netflix.com/",
        "prime video" => "https://www.primevideo.com/",
        "wikipedia" => "https://www.wikipedia.org/",
        "youtube" => "https://www.youtube.com/",
        _ => return None,
    };
    Some(Action::OpenBrowserTab {
        application: "com.google.Chrome".into(),
        url: url.into(),
        new_window: false,
    })
}

/// Compile an explicit "open app and write exactly this" request into the
/// existing app-open and focused-field actions. The field remains runtime
/// grounded, and native preparation binds its signed app, value and cursor
/// before the ordinary one-use typing approval.
fn open_and_write_exactly(text: &str, scopes: &[ResourceScope]) -> Option<CompiledIntent> {
    let (open_clause, value) = split_once_ascii(text, " and write exactly: ")?;
    if value.trim().is_empty() || value.len() > 4096 {
        return None;
    }
    let Action::OpenApplication { application } = compile_clause(open_clause.trim(), scopes)?
    else {
        return None;
    };
    Some(CompiledIntent {
        steps: vec![
            IntentStep {
                action: Action::OpenApplication {
                    application: application.clone(),
                },
                dependencies: BTreeSet::new(),
            },
            IntentStep {
                action: Action::TypeText {
                    application,
                    selector: None,
                    text: value.into(),
                    sensitive: false,
                },
                dependencies: BTreeSet::from([0]),
            },
        ],
    })
}

fn split_once_ascii<'a>(text: &'a str, delimiter: &str) -> Option<(&'a str, &'a str)> {
    let index = text.to_ascii_lowercase().find(delimiter)?;
    Some((text.get(..index)?, text.get(index + delimiter.len()..)?))
}

fn rsplit_once_ascii<'a>(text: &'a str, delimiter: &str) -> Option<(&'a str, &'a str)> {
    let index = text.to_ascii_lowercase().rfind(delimiter)?;
    Some((text.get(..index)?, text.get(index + delimiter.len()..)?))
}

/// Exact quoted names keep role/label/app boundaries independent of any
/// particular application. These are proposals only; native object lookup,
/// signed identity, one-use approval and readback remain in the broker path.
fn native_control_clause(text: &str) -> Option<Action> {
    let action = if let Some(rest) = strip_prefix_ascii(text, "set ") {
        let (selector, rest) = named_selector(rest)?;
        let (application, rest) = named_application(rest)?;
        let value = strip_prefix_ascii(rest, " to ")?;
        let value = if value.eq_ignore_ascii_case("on") || value.eq_ignore_ascii_case("true") {
            true
        } else if value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("false") {
            false
        } else {
            return None;
        };
        Action::SetApplicationToggle {
            application: application.into(),
            selector,
            value,
        }
    } else if let Some(rest) = strip_prefix_ascii(text, "type ") {
        let (value, rest) = quoted_literal(rest)?;
        let (selector, rest) = named_selector(strip_prefix_ascii(rest, " into ")?)?;
        let (application, rest) = named_application(rest)?;
        if !rest.is_empty() {
            return None;
        }
        Action::TypeText {
            application: application.into(),
            selector: Some(selector),
            text: value.into(),
            sensitive: false,
        }
    } else {
        let rest =
            strip_prefix_ascii(text, "click ").or_else(|| strip_prefix_ascii(text, "press "))?;
        let (selector, rest) = named_selector(rest)?;
        let (application, rest) = named_application(rest)?;
        let (expected_visible, rest) = if let Some(rest) = strip_prefix_ascii(rest, " to show ") {
            (true, rest)
        } else {
            (false, strip_prefix_ascii(rest, " to hide ")?)
        };
        let (expected_selector, rest) = named_selector(rest)?;
        if !rest.is_empty() {
            return None;
        }
        Action::ActivateApplicationControl {
            application: application.into(),
            selector,
            expected_selector,
            expected_visible,
        }
    };
    crate::features::validate(&action).ok()?;
    Some(action)
}

fn named_selector(text: &str) -> Option<(ElementSelector, &str)> {
    let quote = text.find('"')?;
    let role = text.get(..quote)?.strip_suffix(' ')?;
    let role = role
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase();
    let (label, rest) = quoted_literal(text.get(quote..)?)?;
    Some((
        ElementSelector {
            role: Some(role),
            label: Some(label.into()),
            automation_id: None,
            browser_selector: None,
        },
        rest,
    ))
}

fn named_application(text: &str) -> Option<(&str, &str)> {
    let (application, rest) = quoted_literal(strip_prefix_ascii(text, " in ")?)?;
    if application.len() > 256 {
        return None;
    }
    Some((application, rest))
}

pub(crate) fn quoted_literal(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('"')?;
    let end = text.find('"')?;
    let (value, rest) = (text.get(..end)?, text.get(end + 1..)?);
    (!value.is_empty()).then_some((value, rest))
}

fn literal_path(text: &str, scopes: &[ResourceScope]) -> Option<PathBuf> {
    // One token has exact boundaries; paths containing spaces need quotes.
    // Relative names bind only to one explicitly selected folder. This is
    // lexical resolution, never a search, expansion or permission grant.
    let text = text.trim();
    let path = if text.starts_with('"') {
        text.strip_prefix('"')?.strip_suffix('"')?
    } else {
        if text
            .chars()
            .any(|c| !c.is_alphanumeric() && !matches!(c, '/' | '.' | '-' | '_'))
        {
            return None;
        }
        text
    };
    if path.is_empty() || path.contains('"') || path.contains('\0') {
        return None;
    }
    let path = PathBuf::from(path);
    if path.components().any(|part| {
        matches!(
            part,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return None;
    }
    if path.is_absolute() {
        Some(path)
    } else {
        let [scope] = scopes else {
            return None;
        };
        scope.root.is_absolute().then(|| scope.root.join(path))
    }
}

/// Preserve the user's literal target. The native adapter discovers installed
/// bundles and resolves their declared names; this parser has no app catalog.
/// Qualified, contextual and alternative targets require further planning.
pub(crate) fn application_literal(name: &str) -> Option<&str> {
    let name = strip_prefix_ascii(name.trim(), "the ").unwrap_or(name.trim());
    let name = strip_suffix_ascii(name, " application")
        .or_else(|| strip_suffix_ascii(name, " app"))
        .unwrap_or(name)
        .trim();
    if name.is_empty()
        || name.len() > 256
        || matches!(name.to_ascii_lowercase().as_str(), "app" | "application")
        || name
            .chars()
            .any(|c| !c.is_alphanumeric() && !matches!(c, ' ' | '.' | '_' | '-' | '+'))
        || name.split_whitespace().any(|word| {
            [
                "if", "unless", "without", "with", "tomorrow", "later", "after", "before", "or",
                "and", "then", "in", "on", "at", "for", "from", "to", "my", "this", "that",
                "current", "active", "latest", "recent", "new", "previous", "last", "selected",
                "first", "second", "third", "next", "result", "here", "there", "the", "a", "an",
                "file", "folder", "website", "site", "page", "tab", "window", "screen", "documentation", "docs",
            ]
            .iter()
            .any(|reserved| word.eq_ignore_ascii_case(reserved))
        })
    {
        return None;
    }
    Some(name)
}

pub(crate) fn strip_prefix_ascii<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|s| s.eq_ignore_ascii_case(prefix))?;
    text.get(prefix.len()..)
}

fn clauses(text: &str) -> Option<Vec<(&str, bool)>> {
    let bytes = text.as_bytes();
    let mut quoted = false;
    let mut start = 0;
    let mut i = 0;
    let mut sequential = false;
    let mut result = Vec::new();
    while i < bytes.len() {
        if bytes[i] == b'"' {
            quoted = !quoted;
        }
        if !quoted && bytes[i] == b' ' {
            let tail = &text[i..];
            if let Some((delimiter, next_sequential)) =
                [(" and then ", true), (" then ", true), (" and ", false)]
                    .into_iter()
                    .find(|(delimiter, _)| strip_prefix_ascii(tail, delimiter).is_some())
            {
                result.push((&text[start..i], sequential));
                if result.len() >= MAX_INTENT_STEPS {
                    return None;
                }
                i += delimiter.len();
                start = i;
                sequential = next_sequential;
                continue;
            }
        }
        i += 1;
    }
    if quoted {
        return None;
    }
    result.push((&text[start..], sequential));
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::compile;
    use crate::domain::Action;

    #[test]
    fn quitting_uses_literal_app_names_and_never_becomes_document_closure() {
        for name in ["Quill Studio", "org.example.Canvas", "工具箱"] {
            for verb in ["Close", "Quit", "Please quit application"] {
                let plan = compile(&format!("{verb} {name}."), &[]).unwrap();
                assert!(matches!(&plan.steps[0].action, Action::CloseApplication { application } if application == name));
                assert_eq!(plan.steps.len(), 1);
            }
        }
        for request in ["Do not close Quill Studio", "Close the active window",
            "Close the document in Quill Studio", "Quit Quill Studio without saving",
            "Close Quill Studio if it has no unsaved work", "Force quit Quill Studio"] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
        assert!(matches!(compile("Close this browser tab.", &[]).unwrap().steps[0].action,
            Action::BrowserTabControl { operation:crate::domain::BrowserTabOperation::CloseTab }));
    }

    #[test]
    fn literal_app_names_are_preserved_without_an_app_catalog() {
        for name in [
            "Arbitrary Editor",
            "org.example.Editor",
            "工具箱",
            "Synthetic-App 9",
        ] {
            for request in [
                format!("Open {name}"),
                format!("Launch the {name} application."),
            ] {
                let intent = compile(&request, &[]).unwrap();
                assert!(matches!(&intent.steps[0].action,
                    Action::OpenApplication { application } if application == name));
            }
        }
    }

    #[test]
    fn standard_user_folders_compile_to_the_typed_finder_capability() {
        for (request, expected) in [
            ("Open my Downloads folder.", UserFolder::Downloads),
            ("Open Downloads in Finder.", UserFolder::Downloads),
            ("Open the Applications folder.", UserFolder::Applications),
            ("Open the Documents folder in Finder.", UserFolder::Documents),
            ("Open my Music in Finder.", UserFolder::Music),
            ("Open my Documents folder.", UserFolder::Documents),
            ("Open my Photos folder.", UserFolder::Pictures),
            ("Open my Music folder.", UserFolder::Music),
            ("Open the Trash or Recycle Bin.", UserFolder::Trash),
        ] {
            let intent = compile(request, &[]).unwrap();
            let task_id = uuid::Uuid::new_v4();
            intent
                .graph(task_id, request.into())
                .validate(task_id)
                .unwrap();
            assert!(matches!(
                &intent.steps[0].action,
                Action::OpenUserFolder { application, folder }
                    if application == "com.apple.finder" && *folder == expected
            ));
            crate::features::validate(&intent.steps[0].action).unwrap();
        }
    }

    #[test]
    fn folder_surface_qualifiers_and_documentation_requests_do_not_become_arbitrary_app_names() {
        for request in ["Open Downloads in Arbitrary Editor", "Open Documents in a new Finder window",
            "Open Downloads in Finder without changing focus", "Open the official Vector documentation",
            "Open Vector docs"] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
        let plan = compile("Open application \"Vector Documentation\"", &[]).unwrap();
        assert!(matches!(&plan.steps[0].action, Action::OpenApplication { application } if application == "Vector Documentation"));
    }

    #[test]
    fn app_name_fallback_does_not_capture_file_or_browser_location_requests() {
        for request in [
            "Open my latest screenshot.",
            "Open the sign-in screen for this website.",
            "Open TextEdit if I have no unsaved documents",
            "Open Brave; do not create a new window",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }

    #[test]
    fn application_alternatives_require_observation_instead_of_a_catalog_guess() {
        assert!(compile("Open Example Editor or Another Editor.", &[]).is_none());
    }

    #[test]
    fn explicit_public_service_openings_use_the_official_https_destination() {
        for (request, expected_url) in [
            ("Open Amazon India.", "https://www.amazon.in/"),
            ("Open ChatGPT.", "https://chatgpt.com/"),
            ("Open Gmail.", "https://mail.google.com/"),
            ("Open Google Maps.", "https://maps.google.com/"),
            ("Open Prime Video.", "https://www.primevideo.com/"),
            ("Go to Wikipedia.", "https://www.wikipedia.org/"),
            ("Open YouTube.", "https://www.youtube.com/"),
        ] {
            let intent = compile(request, &[]).unwrap();
            assert!(
                matches!(
                    intent.steps.last().map(|step| &step.action),
                    Some(Action::OpenBrowserTab { url, .. }) if url == expected_url
                ),
                "{request}"
            );
        }
    }

    #[test]
    fn browser_utility_requests_route_only_to_fixed_local_chrome_pages() {
        for (request, expected) in [
            ("Open a new browser tab.", "chrome://newtab/"),
            ("Create a new tab in my browser.", "chrome://newtab/"),
            ("Show my browser history.", "chrome://history/"),
            ("Display browsing history.", "chrome://history/"),
            ("Show my browser downloads.", "chrome://downloads/"),
            ("View Chrome downloads.", "chrome://downloads/"),
            ("Show my bookmarks.", "chrome://bookmarks/"),
            ("View my favorites in Chrome.", "chrome://bookmarks/"),
        ] {
            let intent = compile(request, &[]).unwrap();
            assert!(
                matches!(
                    intent.steps.last().map(|step| &step.action),
                    Some(Action::OpenBrowserTab { application, url, new_window: false })
                        if application == "com.google.Chrome" && url == expected
                ),
                "{request}"
            );
            crate::features::validate(&intent.steps.last().unwrap().action).unwrap();
        }
        for request in [
            "Open chrome://settings.",
            "Open the browser's internal settings page.",
            "Show my downloads.",
            "Open a new tab in Firefox.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }

    #[test]
    fn generic_website_categories_search_for_the_requested_site_type() {
        let intent = compile("Open a weather website.", &[]).unwrap();
        assert!(matches!(
            intent.steps.last().map(|step| &step.action),
            Some(Action::OpenBrowserTab { url, .. })
                if url == "https://www.google.com/search?q=weather+website"
        ));
        assert!(compile("Open a website.", &[]).is_none());
    }

    #[test]
    fn music_requests_keep_the_native_app_and_preserve_incomplete_playback() {
        for (request, name) in [
            ("open Arbitrary Player", "Arbitrary Player"),
            ("launch Another Player", "Another Player"),
            ("Can you open arbitrary player?", "arbitrary player"),
        ] {
            let intent = compile(request, &[]).unwrap();
            assert!(matches!(&intent.steps[0].action,
                Action::OpenApplication { application } if application == name));
        }
        for request in [
            "open apple music and play a coldplay by kid laroi",
            "Open Music and then play Coldplay by The Kid LAROI",
            "Please open Spotify and play a song",
        ] {
            assert!(compile(request, &[]).is_none());
            let opening = native_playback_request(request)
                .unwrap_or_else(|| panic!("native playback request was not recognized: {request}"));
            assert_eq!(opening.steps.len(), 1);
            assert!(matches!(
                &opening.steps[0].action,
                Action::OpenApplication { .. }
            ));
        }
        for request in [
            "don't open Music and play a song",
            "open Apple Music in Chrome and play a song",
            "open Music and play a song then delete files",
            "open Music and play a song and open Mail",
            "open Music and play a song tomorrow",
            "open Music and play a song if I'm home",
            "open Music and play ",
        ] {
            assert!(native_playback_request(request).is_none(), "{request}");
        }
    }

    #[test]
    fn explicit_browser_search_launches_chrome_before_one_encoded_navigation_without_a_model() {
        for (text, expected) in [
            ("open chrome and search youtube", "youtube"),
            ("Can you open Chrome and search YouTube?", "YouTube"),
            (
                "Could you please open Chrome and search YouTube?",
                "YouTube",
            ),
            ("launch Chrome and look up YouTube", "YouTube"),
            ("Could you launch Chrome and look up YouTube?", "YouTube"),
            ("Could you launch Chrome to look up YouTube?", "YouTube"),
            ("Open Chrome to search for Rust tutorials", "Rust tutorials"),
            ("look up Rust tutorials in Safari", "Rust tutorials"),
            ("find café & tea in Chrome", "café & tea"),
            (
                "Open Google Chrome and search for rust tutorials",
                "rust tutorials",
            ),
            ("search café & tea in safari", "café & tea"),
            ("open chrome and search \"rock and roll\"", "rock and roll"),
        ] {
            let compiled = compile(text, &[]).unwrap();
            let search = compiled.steps.last().unwrap();
            let Action::OpenBrowserTab {
                application,
                url,
                new_window,
            } = &search.action
            else {
                panic!("Expected a single search navigation")
            };
            assert!(!new_window);
            if application == "com.google.Chrome" {
                assert_eq!(compiled.steps.len(), 2);
                assert!(compiled.direct_browser_launch().is_some());
            } else {
                assert_eq!(compiled.steps.len(), 1);
            }
            let url = url::Url::parse(url).unwrap();
            assert_eq!(url.host_str(), Some("www.google.com"));
            assert_eq!(
                url.query_pairs().collect::<Vec<_>>(),
                [("q".into(), expected.into())]
            );
        }
        for text in [
            "open chrome and search",
            "open chrome and search youtube then delete files",
            "open chrome and search youtube and open mail",
            "Could you launch Chrome to look up YouTube and summarize the results?",
            "don't open chrome and search youtube",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
    }
    #[test]
    fn browser_request_launches_before_the_tab_and_consumes_the_whole_request() {
        use super::*;
        for text in [
            "open a new tab in chrome and open youtube.com",
            "Open a new tab in Chrome and go to youtube.com",
            "open youtube.com in chrome",
            "open youtube.com in a new chrome tab",
            "open chrome and go to youtube.com",
        ] {
            let intent = compile(text, &[]).unwrap();
            assert_eq!(intent.steps.len(), 2, "{text}");
            assert_eq!(
                intent.steps[0].action,
                Action::OpenApplication {
                    application: "com.google.Chrome".into()
                }
            );
            assert_eq!(intent.steps[1].dependencies, BTreeSet::from([0]));
            assert_eq!(
                intent.steps[1].action,
                Action::OpenBrowserTab {
                    application: "com.google.Chrome".into(),
                    url: "https://youtube.com/".into(),
                    new_window: false,
                }
            );
            assert!(streamed_action_prefix(&format!("{text} and then"), &[]).is_none());
        }
        for text in [
            "open a new tab in chrome and open youtube.com tomorrow",
            "open a new tab in chrome and open youtube.com unless busy",
            "open a new tab in chrome and open file:///tmp/private",
            "open file in chrome",
            "open youtube.com in chrome without asking",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
    }
    #[test]
    fn browser_window_requests_preserve_placement_and_literal_destinations() {
        for text in [
            "Open YouTube in a new Chrome window",
            "open youtube in new chrome window",
            "Open a new window in Chrome and go to YouTube",
            "Open a new Chrome window and go to YouTube",
        ] {
            let compiled = compile(text, &[]).expect(text);
            assert_eq!(compiled.steps.len(), 2, "{text}");
            assert_eq!(
                compiled.steps[1].action,
                Action::OpenBrowserTab {
                    application: "com.google.Chrome".into(),
                    url: "https://www.youtube.com/".into(),
                    new_window: true,
                },
                "{text}"
            );
            assert!(compiled.direct_browser_launch().is_some());
        }
        let compiled = compile(
            "Open a new Chrome window and search for Rust ownership",
            &[],
        )
        .unwrap();
        assert!(matches!(&compiled.steps[1].action,
            Action::OpenBrowserTab { url, new_window: true, .. }
            if url == "https://www.google.com/search?q=Rust+ownership"));
        for text in [
            "Open YouTube in a new Chrome window and delete my files",
            "Open YouTube in a private Chrome window",
            "Open YouTube in a new Chrome window without asking",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
    }
    #[test]
    fn named_site_searches_keep_the_site_query_and_requested_window() {
        for text in [
            "Open YouTube in a new Chrome window and search for Rust ownership tutorials",
            "Search YouTube for Rust ownership tutorials in a new Chrome window",
        ] {
            let intent = compile(text, &[]).expect(text);
            assert_eq!(intent.steps.len(), 2);
            assert_eq!(
                intent.steps[1].action,
                Action::OpenBrowserTab {
                    application: "com.google.Chrome".into(),
                    url: "https://www.youtube.com/results?search_query=Rust+ownership+tutorials"
                        .into(),
                    new_window: true,
                }
            );
            assert!(intent.direct_browser_launch().is_some());
        }
        for text in [
            "Open YouTube in a new Chrome window and search for cats then delete files",
            "Open YouTube in a new Chrome window and search for",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
        let intent = compile("Search GitHub for \"café & rust\" in Chrome", &[]).unwrap();
        assert!(
            matches!(&intent.steps[1].action, Action::OpenBrowserTab { url, new_window: false, .. }
            if url == "https://github.com/search?q=caf%C3%A9+%26+rust")
        );
    }

    #[test]
    fn explicit_public_site_searches_default_to_chrome_without_dropping_the_query() {
        for (request, expected_url) in [
            (
                "Search Google for AI news",
                "https://www.google.com/search?q=AI+news",
            ),
            (
                "Search the web for what RAG means in AI",
                "https://www.google.com/search?q=what+RAG+means+in+AI",
            ),
            (
                "Search YouTube for beginner Python tutorials",
                "https://www.youtube.com/results?search_query=beginner+Python+tutorials",
            ),
            (
                "Search Spotify for lo-fi study music",
                "https://open.spotify.com/search/lo-fi%20study%20music",
            ),
            (
                "Search Amazon for USB-C hubs",
                "https://www.amazon.com/s?k=USB-C+hubs",
            ),
        ] {
            let intent = compile(request, &[]).expect(request);
            assert_eq!(intent.steps.len(), 2, "{request}");
            assert!(matches!(
                &intent.steps[0].action,
                Action::OpenApplication { application } if application == "com.google.Chrome"
            ));
            assert!(
                matches!(
                    &intent.steps[1].action,
                    Action::OpenBrowserTab { application, url, new_window: false }
                        if application == "com.google.Chrome" && url == expected_url
                ),
                "{request}: {:?}",
                intent.steps[1].action
            );
        }
        for request in [
            "Search YouTube for cats and open the first result",
            "Search the web for RAG then delete my files",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }

    #[test]
    fn relative_browser_scrolls_are_bounded_and_absolute_edges_are_not_guessed() {
        for (request, direction, pixels) in [
            (
                "Scroll down.",
                crate::domain::BrowserScrollDirection::Down,
                500,
            ),
            (
                "Scroll up a bit.",
                crate::domain::BrowserScrollDirection::Up,
                500,
            ),
            (
                "Scroll down by 800 pixels.",
                crate::domain::BrowserScrollDirection::Down,
                800,
            ),
        ] {
            let intent = compile(request, &[]).expect(request);
            assert_eq!(intent.steps.len(), 1);
            assert_eq!(
                intent.steps[0].action,
                Action::ScrollBrowserPage { direction, pixels }
            );
        }
        for request in [
            "Scroll to the bottom.",
            "Scroll down by 10 pixels.",
            "Scroll down by 10000 pixels.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }

    #[test]
    fn browser_tab_controls_route_by_operation_and_object_words() {
        for (request, operation) in [
            (
                "Zoom in on this page.",
                crate::domain::BrowserTabOperation::ZoomIn,
            ),
            (
                "Increase the page zoom.",
                crate::domain::BrowserTabOperation::ZoomIn,
            ),
            (
                "Reset the browser zoom.",
                crate::domain::BrowserTabOperation::ResetZoom,
            ),
            (
                "Mute this browser tab.",
                crate::domain::BrowserTabOperation::Mute,
            ),
            (
                "Unmute the current tab.",
                crate::domain::BrowserTabOperation::Unmute,
            ),
            (
                "Make this browser window full screen.",
                crate::domain::BrowserTabOperation::EnterFullscreen,
            ),
            (
                "Exit fullscreen.",
                crate::domain::BrowserTabOperation::ExitFullscreen,
            ),
            (
                "Scroll back to the top.",
                crate::domain::BrowserTabOperation::ScrollToTop,
            ),
            (
                "Scroll the current website to its beginning.",
                crate::domain::BrowserTabOperation::ScrollToTop,
            ),
            (
                "Refresh this page.",
                crate::domain::BrowserTabOperation::Reload,
            ),
            (
                "Reload the current website.",
                crate::domain::BrowserTabOperation::Reload,
            ),
            (
                "Go back one page.",
                crate::domain::BrowserTabOperation::GoBack,
            ),
            (
                "Go forward one page.",
                crate::domain::BrowserTabOperation::GoForward,
            ),
            (
                "Close this browser tab.",
                crate::domain::BrowserTabOperation::CloseTab,
            ),
            (
                "Switch to the previous tab.",
                crate::domain::BrowserTabOperation::PreviousTab,
            ),
            (
                "Switch to the next tab.",
                crate::domain::BrowserTabOperation::NextTab,
            ),
            (
                "Bookmark this page.",
                crate::domain::BrowserTabOperation::BookmarkPage,
            ),
            (
                "Reopen the last closed tab.",
                crate::domain::BrowserTabOperation::ReopenLastClosedTab,
            ),
        ] {
            let intent = compile(request, &[]).expect(request);
            assert_eq!(intent.steps.len(), 1, "{request}");
            assert_eq!(
                intent.steps[0].action,
                Action::BrowserTabControl { operation },
                "{request}"
            );
        }
        assert!(compile("Mute Spotify", &[]).is_none());
        assert!(matches!(
            compile("Find the word zoom on this page", &[])
                .unwrap()
                .steps[0]
                .action,
            Action::FindBrowserText { .. }
        ));
        let before = crate::domain::BrowserTabState::ScrollPosition {
            scroll_x: 12.0,
            scroll_y: 1200.0,
        };
        assert_eq!(
            crate::domain::BrowserTabOperation::ScrollToTop.expected_state(&before),
            Some(crate::domain::BrowserTabState::ScrollPosition {
                scroll_x: 12.0,
                scroll_y: 0.0,
            })
        );
        assert!(
            crate::domain::BrowserTabOperation::ScrollToTop
                .expected_state(&crate::domain::BrowserTabState::ScrollPosition {
                    scroll_x: f64::INFINITY,
                    scroll_y: 1200.0,
                })
                .is_none()
        );
        let before = crate::domain::BrowserTabState::Navigation {
            navigation_generation: 8,
        };
        assert_eq!(
            crate::domain::BrowserTabOperation::Reload.expected_state(&before),
            Some(crate::domain::BrowserTabState::Navigation {
                navigation_generation: 9,
            })
        );
        assert_eq!(
            crate::domain::BrowserTabOperation::GoBack.expected_state(&before),
            Some(crate::domain::BrowserTabState::Navigation {
                navigation_generation: 9,
            })
        );
        assert!(
            crate::domain::BrowserTabOperation::GoForward
                .expected_state(&crate::domain::BrowserTabState::Navigation {
                    navigation_generation: 9_007_199_254_740_991,
                })
                .is_none()
        );
        assert_eq!(
            crate::domain::BrowserTabOperation::CloseTab.expected_state(
                &crate::domain::BrowserTabState::TabPresence {
                    tab_id: 7,
                    window_id: 4,
                    exists: true,
                }
            ),
            Some(crate::domain::BrowserTabState::TabPresence {
                tab_id: 7,
                window_id: 4,
                exists: false,
            })
        );
        let before = crate::domain::BrowserTabState::TabSelection {
            source_tab_id: 7,
            destination_tab_id: 8,
            window_id: 4,
        };
        assert_eq!(
            crate::domain::BrowserTabOperation::NextTab.expected_state(&before),
            Some(crate::domain::BrowserTabState::ActiveTab {
                tab_id: 8,
                window_id: 4,
            })
        );
        assert_eq!(
            crate::domain::BrowserTabOperation::BookmarkPage.expected_state(
                &crate::domain::BrowserTabState::Bookmark {
                    url: "https://example.com/page".into(),
                    exists: false,
                }
            ),
            Some(crate::domain::BrowserTabState::Bookmark {
                url: "https://example.com/page".into(),
                exists: true,
            })
        );
        assert_eq!(
            crate::domain::BrowserTabOperation::ReopenLastClosedTab.expected_state(
                &crate::domain::BrowserTabState::RestorableTabSession {
                    session_id: "session-1".into(),
                }
            ),
            Some(crate::domain::BrowserTabState::RestoredTabSession {
                session_id: "session-1".into(),
                tab_id: -1,
                window_id: -1,
            })
        );
    }

    #[test]
    fn browser_find_routes_the_requested_term_without_matching_a_whole_command() {
        for (request, query) in [
            ("Find the word 'privacy' on this page.", "privacy"),
            (
                "Find \"appointment details\" on the current page.",
                "appointment details",
            ),
            ("Search this page for invoices.", "invoices"),
            ("Find privacy on the page.", "privacy"),
        ] {
            assert_eq!(
                compile(request, &[]).unwrap().steps[0].action,
                Action::FindBrowserText {
                    query: query.into()
                },
                "{request}"
            );
        }
        for request in [
            "Find the word '' on this page.",
            "Find 'unfinished on this page.",
            "Search this page for 'two' terms' on this page.",
            "Find the official syllabus PDF and open it.",
            "Find the Contact button on this page and click it.",
            "Find the latest email and open it.",
            "Find invoices in Downloads and move them into a folder.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }

    #[test]
    fn browser_tab_control_does_not_reduce_duplicate_cleanup_to_closing_one_tab() {
        assert!(
            compile(
                "Find exact duplicate browser tabs and close only the extras.",
                &[]
            )
            .is_none()
        );
        assert_eq!(
            compile("Close this browser tab.", &[]).unwrap().steps[0].action,
            Action::BrowserTabControl {
                operation: crate::domain::BrowserTabOperation::CloseTab,
            }
        );
    }

    #[test]
    fn browser_controls_consume_complete_clauses_and_compose_with_other_actions() {
        for request in [
            "Don't close this browser tab.",
            "Close the previous tab.",
            "Go back two pages.",
            "Refresh this page after saving the document.",
            "Zoom in on the page to 200 percent.",
            "Find duplicate browser tabs and close only the extras.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
        let compiled = compile("Refresh this page then switch to the next tab.", &[]).unwrap();
        assert_eq!(compiled.steps.len(), 2);
        assert!(matches!(
            compiled.steps[0].action,
            Action::BrowserTabControl {
                operation: crate::domain::BrowserTabOperation::Reload
            }
        ));
        assert!(matches!(
            compiled.steps[1].action,
            Action::BrowserTabControl {
                operation: crate::domain::BrowserTabOperation::NextTab
            }
        ));
        assert_eq!(compiled.steps[1].dependencies, BTreeSet::from([0]));
        let search = compile(
            "Search this page for \"terms and conditions\" then bookmark this page.",
            &[],
        )
        .unwrap();
        assert_eq!(search.steps.len(), 2);
        assert!(
            matches!(&search.steps[0].action, Action::FindBrowserText { query } if query == "terms and conditions")
        );
        assert_eq!(search.steps[1].dependencies, BTreeSet::from([0]));
    }

    #[test]
    fn native_window_routes_complete_typed_requests_and_preserves_targets() {
        use crate::application_window::WindowOperation as Op;
        for (request, operation) in [
            ("Minimize this window.", Op::Minimize),
            ("Minimise the active window.", Op::Minimize),
            ("Restore the minimized window.", Op::Restore),
        ] {
            let intent = compile(request, &[]).unwrap();
            assert_eq!(
                intent.steps[0].action,
                Action::ControlApplicationWindow {
                    application: None,
                    operation,
                    window_title: None
                }
            );
        }
        let intent = compile(
            "Minimize window \"Quarterly notes\" in \"Example Editor\".",
            &[],
        )
        .unwrap();
        assert_eq!(
            intent.steps[0].action,
            Action::ControlApplicationWindow {
                application: Some("Example Editor".into()),
                operation: Op::Minimize,
                window_title: Some("Quarterly notes".into())
            }
        );
        let intent = compile(
            "Restore window \"Notes in progress\" in \"An in house Editor\".",
            &[],
        )
        .unwrap();
        assert_eq!(
            intent.steps[0].action,
            Action::ControlApplicationWindow {
                application: Some("An in house Editor".into()),
                operation: Op::Restore,
                window_title: Some("Notes in progress".into())
            }
        );
        for text in ["Minimise this window.", "Unminimize this window."] {
            assert!(request_requires_execution(text), "{text}");
        }
        for request in [
            "Do not minimize this window.",
            "Minimize all windows.",
            "Minimize this window after the call.",
            "Minimize the second window.",
            "Restore the last minimized window.",
            "Minimize this window and close the app.",
            "Minimize window \"\".",
            "Restore my backup.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }

    #[test]
    fn system_audio_routes_arbitrary_values_without_dropping_targets_or_qualifiers() {
        use crate::system_audio::AudioRequest as R;
        for (text, expected) in [
            ("Set the output volume to 37.5%.", R::Volume(37.5)),
            ("Set my system volume to 63 percent.", R::Volume(63.0)),
            ("Increase the volume.", R::Delta(5.0)),
            ("Raise speaker volume by 12.5%.", R::Delta(12.5)),
            ("Turn my volume down by 17 percent.", R::Delta(-17.0)),
            ("Lower system volume.", R::Delta(-5.0)),
            ("Mute the speakers.", R::Muted(true)),
            ("Unmute my system audio.", R::Muted(false)),
        ] {
            let compiled = compile(text, &[]).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(compiled.steps.len(), 1);
            assert_eq!(compiled.steps[0].action, expected.action(), "{text}");
            assert!(request_requires_execution(text), "{text}");
        }
        for text in [
            "Do not mute the speakers.",
            "Set the volume to 101%.",
            "Set the volume to -2%.",
            "Mute the microphone.",
            "Mute Spotify.",
            "Increase music volume.",
            "Increase volume by zero.",
            "Increase volume after the meeting.",
            "Mute audio except the current call.",
            "Set volume to 40 and brightness to 50.",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
        let tab = compile("Mute the current tab.", &[]).unwrap();
        assert!(matches!(
            tab.steps[0].action,
            Action::BrowserTabControl { .. }
        ));
        let sequence = compile("Set volume to 18% then mute the speakers.", &[]).unwrap();
        assert_eq!(sequence.steps.len(), 2);
        assert_eq!(sequence.steps[1].dependencies, BTreeSet::from([0]));
    }

    #[test]
    fn native_editing_routes_operations_and_preserves_scope_and_qualifiers() {
        use crate::application_edit::EditingOperation as Op;
        for (request, operation) in [
            ("Copy the selected text.", Op::Copy),
            ("Paste what I just copied.", Op::Paste),
            ("Select all the text here.", Op::SelectAll),
            ("Undo my last edit.", Op::Undo),
            ("Redo the previous change.", Op::Redo),
            ("Save this document.", Op::Save),
        ] {
            let compiled = compile(request, &[]).unwrap();
            assert_eq!(
                compiled.steps[0].action,
                Action::EditApplication {
                    application: None,
                    operation
                }
            );
        }
        assert_eq!(
            compile("Paste clipboard text in \"Example Editor\".", &[])
                .unwrap()
                .steps[0]
                .action,
            Action::EditApplication {
                application: Some("Example Editor".into()),
                operation: Op::Paste
            }
        );
        for request in [
            "Don't paste the clipboard.",
            "Copy the selected file.",
            "Copy the current page's link.",
            "Paste the clipboard into the search bar.",
            "Save this image to Downloads.",
            "Undo the edit after the meeting.",
            "Paste and submit the form.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
        let sequence = compile("Copy selected text then paste clipboard text.", &[]).unwrap();
        assert_eq!(sequence.steps.len(), 2);
        assert_eq!(sequence.steps[1].dependencies, BTreeSet::from([0]));
    }

    #[test]
    fn desktop_folder_creation_preserves_the_explicit_folder_name() {
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        let intent = compile("Create a folder called Sage Tests on my desktop.", &[]).unwrap();
        assert_eq!(intent.steps.len(), 1);
        assert_eq!(
            intent.steps[0].action,
            Action::CreateFolder {
                path: home.join("Desktop").join("Sage Tests")
            }
        );
        assert!(crate::features::validate(&intent.steps[0].action).is_ok());
        for request in [
            "Create a folder called .. on my desktop.",
            "Create a folder called ../Private on my desktop.",
        ] {
            assert!(compile(request, &[]).is_none(), "{request}");
        }
    }
    use super::*;

    #[test]
    fn effectful_imperatives_require_an_execution_plan_but_cognitive_requests_do_not() {
        for request in [
            "Open Chrome and search YouTube",
            "Can you please launch Calculator?",
            "Sage, go to the YouTube homepage",
            "read this file",
            "Show my browser downloads",
            "Take a screenshot of this window",
            "Turn up the volume",
            "Minimize this window",
            "Undo my last edit",
        ] {
            assert!(request_requires_execution(request), "{request}");
        }
        for request in [
            "Compare batteries and fuel cells",
            "Check whether this arithmetic is correct",
            "Find a name for my project",
            "List three ways to save energy",
        ] {
            assert!(!request_requires_execution(request), "{request}");
        }
    }

    #[test]
    fn complete_known_commands_need_no_reasoner() {
        let intent = compile(
            "Please open Chrome and open Firefox then launch VS Code",
            &[],
        )
        .unwrap();
        assert_eq!(intent.steps.len(), 3);
        assert!(intent.steps[0].dependencies.is_empty());
        assert!(intent.steps[1].dependencies.is_empty());
        assert_eq!(intent.steps[2].dependencies, BTreeSet::from([0, 1]));
        let id = Uuid::new_v4();
        intent.graph(id, "Open apps".into()).validate(id).unwrap();

        for request in [
            "Can you open Calculator?",
            "Sage, could you please open Calculator?",
        ] {
            assert_eq!(
                compile(request, &[]).unwrap().steps[0].action,
                Action::OpenApplication {
                    application: "Calculator".into(),
                },
                "{request}"
            );
        }
    }

    #[test]
    fn exact_quoted_applications_are_not_limited_to_known_aliases() {
        for application in [
            "TextEdit",
            "An unfamiliar editor",
            "com.example.NewEditor",
            "Éditeur",
            "/Applications/My Editor.app",
        ] {
            for prefix in ["open ", "open application ", "launch app "] {
                let compiled = compile(&format!("{prefix}\"{application}\""), &[]).unwrap();
                assert_eq!(
                    compiled.steps[0].action,
                    Action::OpenApplication {
                        application: application.into()
                    }
                );
            }
        }
        for text in [
            "open \"\"",
            "open \"Editor\" tomorrow",
            "open \"Editor",
            "open \"Editor\"; open Chrome",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
    }

    #[test]
    fn explicit_native_controls_compile_without_prepared_authority() {
        let compiled = compile("Please set checkbox \"Show grid\" in \"My Editor\" to on then set switch \"Animate\" in \"com.example.Editor\" to false", &[]).unwrap();
        assert_eq!(compiled.steps.len(), 2);
        assert_eq!(compiled.steps[1].dependencies, BTreeSet::from([0]));
        assert!(
            matches!(&compiled.steps[0].action, Action::SetApplicationToggle { application, selector, value: true }
            if application == "My Editor" && selector.role.as_deref() == Some("checkbox") && selector.label.as_deref() == Some("Show grid"))
        );
        assert!(matches!(
            &compiled.steps[1].action,
            Action::SetApplicationToggle { value: false, .. }
        ));
        let (graph, binding) = compiled.bind(Uuid::new_v4(), "Explicit native changes".into());
        assert_eq!(binding.steps.len(), 2);
        for node in graph.nodes {
            assert_eq!(
                node.proposal.expected_outcome,
                ExpectedOutcome::UserAnswered
            );
            assert!(node.proposal.target_resource.is_empty());
            assert_eq!(
                node.proposal.metadata,
                BTreeMap::from([("intent_compiler".into(), "1".into())])
            );
        }
    }

    #[test]
    fn native_text_literals_preserve_data_and_require_exact_field_boundaries() {
        let text = "  don't stop and then wait — こんにちは  ";
        let compiled = compile(
            &format!("TYPE \"{text}\" INTO TEXT AREA \"Draft\" IN \"My Editor\""),
            &[],
        )
        .unwrap();
        assert_eq!(compiled.steps.len(), 1);
        assert!(
            matches!(&compiled.steps[0].action, Action::TypeText { application, selector: Some(selector), text: value, sensitive: false }
            if application == "My Editor" && selector.role.as_deref() == Some("text_area") && selector.label.as_deref() == Some("Draft") && value == text)
        );
    }

    #[test]
    fn exact_native_open_and_write_uses_verified_focused_text_entry_without_reasoning() {
        let intent = compile(
            "Open Apple Notes and write exactly: Sage live verification",
            &[],
        )
        .unwrap();
        assert_eq!(intent.steps.len(), 2);
        assert_eq!(
            intent.steps[0].action,
            Action::OpenApplication {
                application: "Apple Notes".into()
            }
        );
        assert_eq!(
            intent.steps[1].action,
            Action::TypeText {
                application: "Apple Notes".into(),
                selector: None,
                text: "Sage live verification".into(),
                sensitive: false,
            }
        );
        assert!(intent.steps[0].dependencies.is_empty());
        assert_eq!(intent.steps[1].dependencies, BTreeSet::from([0]));

        // The same operation remains application-generic when the user names
        // an unfamiliar signed target explicitly.
        let generic = compile(
            "open \"com.example.Editor\" and write exactly: keep this exact text",
            &[],
        )
        .unwrap();
        assert!(matches!(
            &generic.steps[1].action,
            Action::TypeText {
                application,
                selector: None,
                text,
                ..
            } if application == "com.example.Editor" && text == "keep this exact text"
        ));
        for malformed in ["open Notes and write exactly:", "open Notes and write text"] {
            assert!(compile(malformed, &[]).is_none(), "{malformed}");
        }
    }

    #[test]
    fn explicit_native_activation_requires_its_complete_visibility_condition() {
        let compiled = compile("click menu item \"Preferences\" in \"com.example.App\" to show group \"Options\" then press button \"Cancel\" in \"com.example.App\" to hide sheet \"Options\"", &[]).unwrap();
        assert_eq!(compiled.steps.len(), 2);
        assert!(
            matches!(&compiled.steps[0].action, Action::ActivateApplicationControl { selector, expected_selector, expected_visible: true, .. }
            if selector.role.as_deref() == Some("menu_item") && expected_selector.role.as_deref() == Some("group"))
        );
        assert!(matches!(
            &compiled.steps[1].action,
            Action::ActivateApplicationControl {
                expected_visible: false,
                ..
            }
        ));
        assert_eq!(compiled.steps[1].dependencies, BTreeSet::from([0]));
    }

    #[test]
    fn malformed_or_qualified_native_requests_never_lose_their_suffix() {
        for text in [
            "set checkbox \"Show grid\" in \"Editor\" to on tomorrow",
            "set checkbox \"Show grid\" in \"Editor\" to on unless I say stop",
            "don't set checkbox \"Show grid\" in \"Editor\" to on",
            "set slider \"Brightness\" in \"Editor\" to on",
            "set checkbox \"Show grid\" in \"Editor\" to 1",
            "set checkbox \"Show grid\" in Editor to on",
            "set checkbox \"Show  grid\" in \"Editor\" to on",
            "set checkbox \"Show grid\" in \"browser:7\" to on",
            "set checkbox \"Show grid\" in \"Editor\" to on and",
            "type \"hello\" into button \"Draft\" in \"Editor\"",
            "type \"hello\" into text field \"Draft\" in \"Editor\" without approval",
            "type \"\" into text field \"Draft\" in \"Editor\"",
            "click button \"Save\" in \"Editor\"",
            "click button \"Save\" in \"Editor\" to show group \"Saved\" if possible",
            "click checkbox \"Save\" in \"Editor\" to show group \"Saved\"",
            "click button \"Save\" in \"Editor\" to show raw selector \"#saved\"",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
        for text in [
            format!("set checkbox \"{}\" in \"Editor\" to on", "x".repeat(161)),
            format!("set checkbox \"Grid\" in \"{}\" to on", "x".repeat(257)),
            format!(
                "type \"{}\" into text field \"Draft\" in \"Editor\"",
                "x".repeat(MAX_INTENT_BYTES)
            ),
        ] {
            assert!(compile(&text, &[]).is_none());
        }
    }

    #[test]
    fn native_mutations_never_start_from_a_partial_speech_prefix() {
        for text in [
            "set checkbox \"Grid\" in \"Editor\" to on and then",
            "type \"hello\" into text field \"Draft\" in \"Editor\" and then",
            "click button \"Preferences\" in \"Editor\" to show group \"Settings\" and then",
        ] {
            assert!(streamed_action_prefix(text, &[]).is_none());
            assert!(compile(text, &[]).is_none());
        }
    }

    #[test]
    fn incomplete_ambiguous_and_qualified_commands_never_execute() {
        for text in [
            "open Chrome and",
            "open Chrome and then",
            "open Chrome tomorrow",
            "don't open Chrome",
            "open Chrome unless I say stop",
            "open Chrome and delete files",
            "read /tmp/test tomorrow",
            "read \"relative\"",
            "open Chrome\nopen Firefox",
            "open Chrome; open Firefox",
            "open Chrome if it is installed",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
        assert_eq!(preview("open Chrome and then"), vec!["Open Chrome"]);
    }

    #[test]
    fn exact_file_names_bind_only_to_one_selected_folder_without_guessing() {
        let scope = ResourceScope {
            root: "/selected".into(),
            effects: BTreeSet::from([crate::contracts::Effect::Read]),
        };
        for (request, expected) in [
            ("Read sample.txt", "/selected/sample.txt"),
            ("read notes/sample.txt", "/selected/notes/sample.txt"),
            ("read \"project plan.txt\"", "/selected/project plan.txt"),
            (
                "read \"/selected/project plan.txt\"",
                "/selected/project plan.txt",
            ),
            ("read /selected/sample.txt", "/selected/sample.txt"),
        ] {
            let compiled = compile(request, std::slice::from_ref(&scope)).unwrap();
            assert!(
                matches!(&compiled.steps[0].action, Action::ReadFile { path, .. } if path == &PathBuf::from(expected))
            );
        }
        for request in [
            "read ../sample.txt",
            "read \"notes/../sample.txt\"",
            "read ./sample.txt",
            "read sample.txt tomorrow",
            "read $FILE",
            "read ~/sample.txt",
            "read sample.txt;delete",
        ] {
            assert!(
                compile(request, std::slice::from_ref(&scope)).is_none(),
                "{request}"
            );
        }
        assert!(compile("read sample.txt", &[]).is_none());
        let other = ResourceScope {
            root: "/other".into(),
            ..scope.clone()
        };
        assert!(compile("read sample.txt", &[scope, other]).is_none());
    }

    #[test]
    fn quoted_paths_do_not_turn_into_instructions() {
        let parsed = compile(
            "read \"/tmp/stop and then open Chrome\" and list \"/tmp/ä files\"",
            &[],
        )
        .unwrap();
        assert_eq!(parsed.steps.len(), 2);
        assert_eq!(
            parsed.steps[0].action,
            Action::ReadFile {
                path: "/tmp/stop and then open Chrome".into(),
                max_bytes: 65536
            }
        );
        assert!(compile("read \"/tmp/file\" tomorrow", &[]).is_none());
        assert!(compile("read \"/tmp/unterminated", &[]).is_none());
    }

    #[test]
    fn preparation_retains_only_complete_leading_clauses() {
        for text in [
            "open Chrome and then read",
            "OPEN CHROME AND THEN read \"/tmp/unfinished",
            "open Chrome and then open the",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
            let expected = if text.starts_with("OPEN") {
                "Open CHROME"
            } else {
                "Open Chrome"
            };
            assert_eq!(preview(text), [expected], "{text}");
        }
        assert_eq!(
            preview("open Chrome and open Firefox and then read"),
            ["Open Chrome", "Open Firefox"]
        );
        assert_eq!(preview("open Notes and then open Notes and then open Notes and then open Notes and then read").len(), 4);
        for text in [
            "don't open Chrome and then read",
            "open Chrome tomorrow and then read",
            "open Chrome on Android",
            "read \"/tmp/and then open Chrome",
            "open Chrome\nand then read",
        ] {
            assert!(preparation(text, &[]).is_none(), "{text}");
        }
        let scope = ResourceScope {
            root: "/tmp/selected".into(),
            effects: BTreeSet::from([crate::contracts::Effect::Read]),
        };
        assert_eq!(
            preparation("list files and then read", &[scope])
                .unwrap()
                .summaries(),
            ["List files in /tmp/selected"]
        );
    }

    #[test]
    fn streamed_prefix_requires_one_supported_action_and_an_explicit_boundary() {
        let (intent, prefix) = streamed_action_prefix("Open Notes and then", &[]).unwrap();
        assert_eq!(prefix, "Open Notes");
        assert_eq!(intent.summaries(), ["Open Notes"]);
        for text in [
            "open Notes",
            "open Notes then",
            "open Notes and then read",
            "open Notes and open Safari and then",
            "open Notes and then tomorrow",
        ] {
            assert!(streamed_action_prefix(text, &[]).is_none(), "{text}");
        }
    }

    #[test]
    fn streamed_prefix_accepts_one_exact_file_read_but_no_mutation_or_directory_listing() {
        let path = std::env::temp_dir().join("sage-streamed-read.txt");
        let request = format!("Read \"{}\" and then", path.display());
        let (intent, prefix) = streamed_action_prefix(&request, &[]).unwrap();
        assert_eq!(prefix, format!("Read \"{}\"", path.display()));
        assert!(matches!(intent.steps[0].action, Action::ReadFile { .. }));

        for action in [
            format!("Create folder \"{}\" and then", path.display()),
            format!("List files in \"{}\" and then", path.display()),
            format!(
                "Read \"{}\" and then read \"{}\" and then",
                path.display(),
                path.display()
            ),
        ] {
            assert!(streamed_action_prefix(&action, &[]).is_none(), "{action}");
        }
    }

    #[test]
    fn reflex_uses_word_boundaries_and_never_literal_mentions() {
        for text in [
            "Stop",
            "stop!",
            "wait",
            "hold on",
            "No, open Firefox",
            "Actually open Notes",
        ] {
            assert!(reflex(text).is_some(), "{text}");
        }
        for text in [
            "don't stop",
            "stopwatch",
            "nobody",
            "read stop.txt",
            "\"stop\"",
            "open Notes",
            "hold only",
        ] {
            assert!(reflex(text).is_none(), "{text}");
        }
    }

    #[test]
    fn parser_is_bounded_and_utf8_safe() {
        assert!(compile(&"x".repeat(MAX_INTENT_BYTES + 1), &[]).is_none());
        assert!(compile(&["open Notes"; 9].join(" and "), &[]).is_none());
        assert!(compile("🦀 and αβγ", &[]).is_none());
        assert!(compile("list files", &[]).is_none());
    }

    #[test]
    fn learned_control_assignment_is_one_bounded_typed_literal() {
        assert_eq!(
            parse_control_assignment("Set Master Volume to 0.5"),
            Some(("Master Volume".into(), ApplicationControlValue::Number(0.5)))
        );
        assert_eq!(
            parse_control_assignment("set Enable Sound to on"),
            Some((
                "Enable Sound".into(),
                ApplicationControlValue::Boolean(true)
            ))
        );
        assert_eq!(
            parse_control_assignment("SET Enable Sound TO off"),
            Some((
                "Enable Sound".into(),
                ApplicationControlValue::Boolean(false)
            ))
        );
        for text in [
            "set Volume to 0.5 tomorrow",
            "set Volume to NaN",
            "set Volume to inf",
            "set Volume to 0.5 and launch Safari",
            "set Volume to 0.5; delete the document",
            "set Volume to -0.5\nthen publish",
            "set Volume",
            "set Volume to true extra",
        ] {
            assert!(parse_control_assignment(text).is_none(), "{text}");
        }
    }
}
