//! Bounded, model-free intent compilation. This grammar proposes ordinary broker
//! actions; it never resolves files, grants authority, or executes an effect.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::contracts::ResourceScope;
use crate::domain::{
    Action, ActionGraph, ActionNode, ActionProposal, ApplicationControlValue, ElementSelector,
    ExpectedOutcome, Provenance,
};

pub const MAX_INTENT_BYTES: usize = 4096;
pub const MAX_INTENT_STEPS: usize = 8;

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
        Action::ReadFile { path, .. } => format!("Read {}", path.display()),
        Action::ListDirectory { path, .. } => format!("List files in {}", path.display()),
        Action::CreateFolder { path } => format!("Create folder {}", path.display()),
        _ => action.redacted_summary(),
    }
}

/// All-or-nothing compilation is deliberate. An unrecognized suffix such as
/// "tomorrow", "if…", "without…" or "don't…" cannot disappear into a fast path.
pub fn compile(text: &str, scopes: &[ResourceScope]) -> Option<CompiledIntent> {
    if text.len() > MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let text = text.trim();
    if reflex(text).is_some() {
        return None;
    }
    let text = strip_prefix_ascii(text, "please ").unwrap_or(text);
    // A browser-opening request is one operation, including phrases such as
    // "open a new tab in Chrome and open example.com". No model round trip
    // or separate app-opening action is needed.
    if let Some(action) = browser_tab_clause(text).or_else(|| web_search_clause(text)) {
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

fn compile_clause(text: &str, scopes: &[ResourceScope]) -> Option<Action> {
    if let Some(action) = browser_tab_clause(text).or_else(|| web_search_clause(text)) {
        return Some(action);
    }
    if let Some(action) = native_control_clause(text) {
        return Some(action);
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
        let application = if name.starts_with('"') {
            let (name, rest) = quoted_literal(name)?;
            if !rest.is_empty() || name.len() > 256 {
                return None;
            }
            name
        } else {
            application_name(name)?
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
            let path = literal_path(value)?;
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

fn browser_tab_clause(text: &str) -> Option<Action> {
    let text = text.trim();
    let (browser, destination) = if let Some(rest) = strip_prefix_ascii(text, "open a new tab in ")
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
    let browser = strip_prefix_ascii(browser, "a new ").unwrap_or(browser);
    let browser = browser.strip_suffix(" tab").unwrap_or(browser);
    let application = browser_application(browser)?;
    let destination = if destination.starts_with('"') {
        let (url, rest) = quoted_literal(destination)?;
        if !rest.is_empty() {
            return None;
        }
        url
    } else {
        destination
    };
    let url = if destination.contains("://") {
        destination.to_string()
    } else {
        format!("https://{destination}")
    };
    let url = crate::browser_launch::url(&url).ok()?.to_string();
    Some(Action::OpenBrowserTab {
        application: application.into(),
        url,
    })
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

/// A browser search is an explicit navigation with an approved, encoded query.
/// It uses no provider service and never submits a partially parsed command.
fn web_search_clause(text: &str) -> Option<Action> {
    let (browser, query) = if let Some(rest) = strip_prefix_ascii(text, "open ") {
        let (browser, query) = split_once_ascii(rest, " and search ")?;
        (browser, query)
    } else {
        let rest = strip_prefix_ascii(text, "search ")?;
        let (query, browser) = split_once_ascii(rest, " in ")?;
        (browser, query)
    };
    let application = browser_application(browser.trim())?;
    let query = strip_prefix_ascii(query, "for ").unwrap_or(query).trim();
    let query = if query.starts_with('"') {
        let (query, rest) = quoted_literal(query)?;
        if !rest.is_empty() {
            return None;
        }
        query
    } else {
        let lower = query.to_ascii_lowercase();
        if [" and ", " then ", ";"]
            .iter()
            .any(|part| lower.contains(part))
        {
            return None;
        }
        query
    };
    if query.is_empty() || query.len() > 2048 {
        return None;
    }
    let mut url = url::Url::parse("https://www.google.com/search").ok()?;
    url.query_pairs_mut().append_pair("q", query);
    let url = crate::browser_launch::url(url.as_str()).ok()?.to_string();
    Some(Action::OpenBrowserTab {
        application: application.into(),
        url,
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

fn quoted_literal(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('"')?;
    let end = text.find('"')?;
    let (value, rest) = (text.get(..end)?, text.get(end + 1..)?);
    (!value.is_empty()).then_some((value, rest))
}

fn literal_path(text: &str) -> Option<PathBuf> {
    // Quotes are mandatory: no guessed boundaries, relative roots, variables,
    // tilde expansion, or string-to-shell conversion.
    let text = text.trim();
    let path = text.strip_prefix('"')?.strip_suffix('"')?;
    if path.is_empty() || path.contains('"') || path.contains('\0') {
        return None;
    }
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}

fn application_name(name: &str) -> Option<&'static str> {
    let name = name.trim_end_matches(['.', '!']);
    [
        ("chrome", "Google Chrome"),
        ("google chrome", "Google Chrome"),
        ("firefox", "Firefox"),
        ("safari", "Safari"),
        ("vs code", "Visual Studio Code"),
        ("vscode", "Visual Studio Code"),
        ("visual studio code", "Visual Studio Code"),
        ("finder", "Finder"),
        ("terminal", "Terminal"),
        ("notes", "Notes"),
        ("apple notes", "Notes"),
        ("mail", "Mail"),
        ("calendar", "Calendar"),
        ("calculator", "Calculator"),
        ("system settings", "System Settings"),
    ]
    .into_iter()
    .find_map(|(alias, app)| name.eq_ignore_ascii_case(alias).then_some(app))
}

fn strip_prefix_ascii<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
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
    #[test]
    fn explicit_browser_search_is_one_encoded_navigation_without_a_model() {
        for (text, expected) in [
            ("open chrome and search youtube", "youtube"),
            (
                "Open Google Chrome and search for rust tutorials",
                "rust tutorials",
            ),
            ("search café & tea in safari", "café & tea"),
            ("open chrome and search \"rock and roll\"", "rock and roll"),
        ] {
            let compiled = compile(text, &[]).unwrap();
            assert_eq!(compiled.steps.len(), 1);
            let Action::OpenBrowserTab { url, .. } = &compiled.steps[0].action else {
                panic!("Expected a single search navigation")
            };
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
            "don't open chrome and search youtube",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
    }
    #[test]
    fn browser_request_is_one_model_free_operation_and_consumes_the_whole_request() {
        use super::*;
        for text in [
            "open a new tab in chrome and open youtube.com",
            "Open a new tab in Chrome and go to youtube.com",
            "open youtube.com in chrome",
            "open youtube.com in a new chrome tab",
            "open chrome and go to youtube.com",
        ] {
            let intent = compile(text, &[]).unwrap();
            assert_eq!(intent.steps.len(), 1, "{text}");
            assert_eq!(
                intent.steps[0].action,
                Action::OpenBrowserTab {
                    application: "com.google.Chrome".into(),
                    url: "https://youtube.com/".into()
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
    use super::*;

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
            "launch app Editor",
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
                application: "Notes".into()
            }
        );
        assert_eq!(
            intent.steps[1].action,
            Action::TypeText {
                application: "Notes".into(),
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
        for malformed in [
            "open Notes and write exactly:",
            "open an unfamiliar unquoted app and write exactly: text",
            "open Notes and write text",
        ] {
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
            "read /tmp/test",
            "read \"relative\"",
            "open Chrome\nopen Firefox",
            "open Chrome; open Firefox",
            "open Chrome if it is installed",
        ] {
            assert!(compile(text, &[]).is_none(), "{text}");
        }
        assert_eq!(preview("open Chrome and then"), vec!["Open Google Chrome"]);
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
            assert_eq!(preview(text), ["Open Google Chrome"], "{text}");
        }
        assert_eq!(
            preview("open Chrome and open Firefox and then read"),
            ["Open Google Chrome", "Open Firefox"]
        );
        assert_eq!(preview("open Notes and then open Notes and then open Notes and then open Notes and then read").len(), 4);
        for text in [
            "don't open Chrome and then read",
            "open Chrome tomorrow and then read",
            "open Chrome android",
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
            "open Notesx and then",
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
