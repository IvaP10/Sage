//! A paired top-level document is a concrete target, not a browser-wide grant.
use crate::{CoreError, CoreResult};
use sage_protocol::sage::ipc::v2 as wire;
use serde::{Deserialize, Serialize};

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
