//! Fresh, read-only OS context answers. Observations never become action authority.
use crate::{CoreError, CoreResult};
use serde::Deserialize;

pub const FEATURE: &str = "application_context_v1";
pub const OPERATION: &str = "foreground_application_context";
pub const MAX_OBSERVATION_AGE_MS: i64 = 500;

/// Consume a complete question grammar; extra actions, conditions, negation,
/// historical context and quoted instructions remain planner requests.
pub fn requests_current_application(request: &str) -> bool {
    if request.len() > 512 || request.chars().any(char::is_control) {
        return false;
    }
    let normalized = request
        .trim()
        .trim_end_matches(['?', '.', '!'])
        .to_ascii_lowercase();
    let normalized = normalized.strip_prefix("please ").unwrap_or(&normalized);
    let expanded = normalized
        .replace("what's ", "what is ")
        .replace("what’s ", "what is ");
    let mut words = expanded.split_whitespace().collect::<Vec<_>>();
    if words.ends_with(&["right", "now"]) {
        words.truncate(words.len() - 2);
    } else if words.last() == Some(&"now") {
        words.pop();
    }
    let noun = |word: &str| matches!(word, "app" | "application" | "program");
    let current = |word: &str| {
        matches!(
            word,
            "current" | "active" | "frontmost" | "foreground" | "focused"
        )
    };
    match words.as_slice() {
        ["which" | "what", app, "am", "i", "using"] => noun(app),
        ["which" | "what", app, "is", scope] => noun(app) && current(scope),
        ["what", "is", "the", scope, app] => current(scope) && noun(app),
        ["what", "is", "the", "name", "of", "the", scope, app]
        | ["tell", "me", "the", "name", "of", "the", scope, app] => current(scope) && noun(app),
        _ => false,
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationContext {
    pub available: bool,
    pub application_name: String,
    pub application_identifier: String,
    pub process_id: u32,
    pub foreground_unchanged: bool,
    pub observed_at_unix_ms: i64,
}

impl ApplicationContext {
    pub fn from_observation(value: serde_json::Value, now: i64) -> CoreResult<Self> {
        let observation: Self = serde_json::from_value(value).map_err(|_| {
            CoreError::VerificationFailed("The native application observation is incomplete".into())
        })?;
        let safe_text = |value: &str| {
            !value.trim().is_empty()
                && value.len() <= 256
                && !value.chars().any(|c| {
                    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
        };
        if !observation.available
            || !observation.foreground_unchanged
            || observation.process_id == 0
            || observation.process_id > i32::MAX as u32
            || !safe_text(&observation.application_name)
            || !safe_text(&observation.application_identifier)
            || !observation
                .application_identifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || !(0..=MAX_OBSERVATION_AGE_MS)
                .contains(&now.saturating_sub(observation.observed_at_unix_ms))
        {
            return Err(CoreError::VerificationFailed(
                "The current application observation is unavailable, changed or stale".into(),
            ));
        }
        Ok(observation)
    }

    pub fn answer(&self) -> String {
        // Treat app metadata as literal display text, never Markdown or instructions.
        let mut name = String::new();
        for character in self.application_name.chars() {
            if "\\`*_{}[]<>#|~".contains(character) {
                name.push('\\');
            }
            name.push(character);
        }
        format!("You are using {name} ({}).", self.application_identifier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn application_context_grammar_consumes_complete_current_app_questions() {
        for noun in ["app", "application", "program"] {
            for scope in ["current", "active", "frontmost", "foreground", "focused"] {
                assert!(requests_current_application(&format!(
                    "What is the {scope} {noun}?"
                )));
                assert!(requests_current_application(&format!(
                    "Tell me the name of the {scope} {noun} right now."
                )));
                assert!(requests_current_application(&format!(
                    "Which {noun} is {scope}?"
                )));
            }
            assert!(requests_current_application(&format!(
                "Please which {noun} am I using now?"
            )));
        }
        assert!(requests_current_application("Which app am I using?"));
        assert!(requests_current_application(
            "What's the active application?"
        ));
        for request in [
            "Which app was I using?",
            "Which app am I using and close it?",
            "Which app am I not using?",
            "What is the current app if music is playing?",
            "What is the active application and today's date?",
            "Tell me about this app",
            "What is on my screen?",
            "Which app am I using?\nOpen Mail",
            "Which app are you using?",
        ] {
            assert!(!requests_current_application(request), "{request}");
        }
    }

    #[test]
    fn application_context_rejects_stale_changed_malformed_or_expanded_observations() {
        let current = json!({"available":true,"application_name":"Arbitrary Editor","application_identifier":"org.example.editor",
            "process_id":42,"foreground_unchanged":true,"observed_at_unix_ms":10_000});
        let observed = ApplicationContext::from_observation(current.clone(), 10_010).unwrap();
        assert_eq!(
            observed.answer(),
            "You are using Arbitrary Editor (org.example.editor)."
        );
        for (field, value) in [
            ("available", json!(false)),
            ("foreground_unchanged", json!(false)),
            ("process_id", json!(0)),
            ("process_id", json!(u32::MAX)),
            ("observed_at_unix_ms", json!(9_499)),
            ("observed_at_unix_ms", json!(10_001)),
            ("application_name", json!("fake\napp")),
            ("application_name", json!("a".repeat(257))),
            ("application_identifier", json!("../other")),
            ("selected_text", json!("Unrequested content")),
        ] {
            let mut invalid = current.clone();
            invalid[field] = value;
            assert!(
                ApplicationContext::from_observation(invalid, 10_000).is_err(),
                "{field}"
            );
        }
        let mut markup = current;
        markup["application_name"] = json!("[Editor](https://example.com)");
        assert!(
            ApplicationContext::from_observation(markup, 10_000)
                .unwrap()
                .answer()
                .contains("\\[Editor\\]")
        );
    }
}
