//! A paired top-level document is a concrete target, not a browser-wide grant.
use crate::{CoreError, CoreResult};
use sage_protocol::sage::ipc::v2 as wire;
use serde::{Deserialize, Serialize};

/// Check the form-derived URL again at every broker boundary. The model
/// supplies the query and semantic field; it never supplies this resolved URL.
pub(crate) fn search_destination(proposal: &crate::domain::ActionProposal) -> CoreResult<String> {
    let crate::domain::Action::SearchBrowserPage { query, .. } = &proposal.action else {
        return Err(CoreError::InvalidAction(
            "This action is not a paired-page search".into(),
        ));
    };
    let target: BrowserTarget =
        serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(|| {
            CoreError::InvalidAction("The paired search target is missing".into())
        })?)?;
    target.validate()?;
    let destination = proposal
        .metadata
        .get("browser_search_url")
        .ok_or_else(|| CoreError::InvalidAction("The search form destination is missing".into()))?;
    let key = proposal
        .metadata
        .get("browser_search_key")
        .filter(|key| {
            !key.trim().is_empty() && key.len() <= 128 && !key.chars().any(char::is_control)
        })
        .ok_or_else(|| CoreError::InvalidAction("The search form field name is missing".into()))?;
    let parsed = url::Url::parse(destination)
        .map_err(|_| CoreError::InvalidAction("The search destination is invalid".into()))?;
    let values = parsed
        .query_pairs()
        .filter(|(name, _)| name == key.as_str())
        .map(|(_, value)| value.into_owned())
        .collect::<Vec<_>>();
    if destination.len() > 4096
        || parsed.as_str() != destination
        || proposal.target_resource != target.origin
        || parsed.origin().ascii_serialization() != target.origin
        || !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || values != [query.clone()]
    {
        return Err(CoreError::InvalidAction(
            "The search URL differs from the approved origin or query".into(),
        ));
    }
    Ok(destination.clone())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserTarget {
    pub tab_id: i32,
    pub window_id: i32,
    pub frame_id: i32,
    pub document_id: String,
    pub navigation_generation: u64,
    pub origin: String,
    pub url: String,
}

/// A short-lived reference to one DOM node in the paired document's isolated world.
/// It is preparation data; execution still needs a separately consumed browser grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserActivationAnchor {
    pub token: uuid::Uuid,
    pub expires_at_unix_ms: i64,
    pub before_visible: bool,
}

impl BrowserActivationAnchor {
    pub fn validate(&self, expected_visible: bool) -> CoreResult<()> {
        let now = chrono::Utc::now().timestamp_millis();
        if self.token.is_nil()
            || self.token.get_version_num() != 4
            || self.expires_at_unix_ms <= now
            || self.expires_at_unix_ms > now.saturating_add(125_000)
            || self.before_visible == expected_visible
        {
            return Err(CoreError::CapabilityRejected(
                "Browser activation preparation is stale or does not describe a UI transition"
                    .into(),
            ));
        }
        Ok(())
    }

    pub fn from_proposal(proposal: &crate::domain::ActionProposal) -> CoreResult<Self> {
        let crate::domain::Action::ActivateBrowserControl {
            expected_visible, ..
        } = &proposal.action
        else {
            return Err(CoreError::InvalidAction(
                "Action is not a browser activation".into(),
            ));
        };
        let anchor: Self = serde_json::from_str(
            proposal
                .metadata
                .get("browser_activation_anchor")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected(
                        "Browser activation node binding is missing".into(),
                    )
                })?,
        )?;
        anchor.validate(*expected_visible)?;
        Ok(anchor)
    }
}
impl BrowserTarget {
    pub fn validate(&self) -> CoreResult<()> {
        let url = url::Url::parse(&self.url)
            .map_err(|_| CoreError::InvalidAction("Invalid browser target URL".into()))?;
        if self.tab_id < 0
            || self.window_id < 0
            || self.frame_id != 0
            || self.document_id.is_empty()
            || self.document_id.len() > 128
            || self.navigation_generation == 0
            || self.navigation_generation > 9_007_199_254_740_991
            || !matches!(url.scheme(), "http" | "https")
            || url.origin().ascii_serialization() != self.origin
            || !url.username().is_empty()
            || url.password().is_some()
            || self.url.len() > 8192
        {
            return Err(CoreError::InvalidAction(
                "Browser target identity is incomplete or invalid".into(),
            ));
        }
        Ok(())
    }
    pub fn to_wire(&self) -> wire::BrowserTarget {
        wire::BrowserTarget {
            tab_id: self.tab_id,
            window_id: self.window_id,
            frame_id: self.frame_id,
            document_id: self.document_id.clone(),
            navigation_generation: self.navigation_generation,
            origin: self.origin.clone(),
            url: self.url.clone(),
        }
    }
    pub fn from_wire(value: &wire::BrowserTarget) -> CoreResult<Self> {
        let target = Self {
            tab_id: value.tab_id,
            window_id: value.window_id,
            frame_id: value.frame_id,
            document_id: value.document_id.clone(),
            navigation_generation: value.navigation_generation,
            origin: value.origin.clone(),
            url: value.url.clone(),
        };
        target.validate()?;
        Ok(target)
    }
}

#[cfg(test)]
mod activation_tests {
    use super::*;

    #[test]
    fn prepared_search_destination_binds_the_exact_origin_key_and_query() {
        use crate::domain::{Action, ActionProposal, ElementSelector, ExpectedOutcome, Provenance};
        let target = BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "fixture".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/".into(),
        };
        let destination = "https://example.com/results?q=caf%C3%A9+%26+C%2B%2B";
        let mut proposal = ActionProposal {
            id: uuid::Uuid::new_v4(),
            task_id: uuid::Uuid::new_v4(),
            action: Action::SearchBrowserPage {
                selector: ElementSelector {
                    role: Some("searchbox".into()),
                    label: Some("Search".into()),
                    automation_id: None,
                    browser_selector: None,
                },
                query: "café & C++".into(),
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: target.origin.clone(),
            provenance: Provenance::model(Vec::new()),
            metadata: std::collections::BTreeMap::from([
                (
                    "browser_target".into(),
                    serde_json::to_string(&target).unwrap(),
                ),
                ("browser_search_url".into(), destination.into()),
                ("browser_search_key".into(), "q".into()),
            ]),
        };
        assert_eq!(search_destination(&proposal).unwrap(), destination);
        for invalid in [
            "https://other.example/results?q=caf%C3%A9+%26+C%2B%2B",
            "https://example.com/results?q=another+query",
            "https://example.com/results?q=caf%C3%A9+%26+C%2B%2B&q=extra",
            "https://example.com/results?other=caf%C3%A9+%26+C%2B%2B",
            "https://example.com/results?q=caf%C3%A9+%26+C%2B%2B#fragment",
            "https://user:secret@example.com/results?q=caf%C3%A9+%26+C%2B%2B",
        ] {
            proposal
                .metadata
                .insert("browser_search_url".into(), invalid.into());
            assert!(search_destination(&proposal).is_err(), "{invalid}");
        }
        proposal
            .metadata
            .insert("browser_search_url".into(), destination.into());
        proposal.target_resource = "https://other.example".into();
        assert!(search_destination(&proposal).is_err());
    }

    #[test]
    fn activation_anchor_requires_a_live_bounded_nonvacuous_transition() {
        let anchor = BrowserActivationAnchor {
            token: uuid::Uuid::new_v4(),
            expires_at_unix_ms: chrono::Utc::now().timestamp_millis() + 120_000,
            before_visible: false,
        };
        assert!(anchor.validate(true).is_ok());
        assert!(anchor.validate(false).is_err());
        for invalid in [
            BrowserActivationAnchor {
                token: uuid::Uuid::nil(),
                ..anchor.clone()
            },
            BrowserActivationAnchor {
                expires_at_unix_ms: 1,
                ..anchor.clone()
            },
            BrowserActivationAnchor {
                expires_at_unix_ms: chrono::Utc::now().timestamp_millis() + 180_000,
                ..anchor
            },
        ] {
            assert!(invalid.validate(true).is_err());
        }
    }
}
