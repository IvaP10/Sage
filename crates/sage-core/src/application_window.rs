//! Typed window changes bound to one signed process and retained native window.
use crate::{
    CoreError, CoreResult,
    domain::{Action, ActionProposal},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowOperation {
    Minimize,
    Restore,
}
impl WindowOperation {
    pub const fn minimized(self) -> bool {
        matches!(self, Self::Minimize)
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Minimize => "Minimize window",
            Self::Restore => "Restore window",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowState {
    pub minimized: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowAnchor {
    pub binding_id: Uuid,
    pub process_id: u32,
    pub window_id: String,
    pub window_title: String,
    pub operation: WindowOperation,
    pub expires_at_unix_ms: i64,
    pub requires_foreground: bool,
    pub before: WindowState,
    pub expected: WindowState,
}
impl WindowAnchor {
    pub fn validate(&self) -> CoreResult<()> {
        let now = chrono::Utc::now().timestamp_millis();
        if self.binding_id.get_version_num() != 4
            || self.process_id == 0
            || !crate::features::valid_lower_hex_digest(&self.window_id)
            || self.window_title.len() > 512
            || self.window_title.chars().any(char::is_control)
            || self.expires_at_unix_ms <= now
            || self.expires_at_unix_ms > now.saturating_add(125_000)
            || self.expected.minimized != self.operation.minimized()
        {
            return Err(CoreError::CapabilityRejected(
                "Native window binding is invalid, expired or differs from its operation".into(),
            ));
        }
        Ok(())
    }
    pub fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let Action::ControlApplicationWindow {
            application: Some(application),
            operation,
            window_title,
        } = &proposal.action
        else {
            return Err(CoreError::CapabilityRejected(
                "The window's application has not been resolved".into(),
            ));
        };
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let anchor: Self = serde_json::from_str(
            proposal
                .metadata
                .get("application_window_anchor")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected("Native window preparation is missing".into())
                })?,
        )?;
        anchor.validate()?;
        if application != &target.identifier
            || proposal.target_resource != target.identifier
            || *operation != anchor.operation
            || window_title
                .as_ref()
                .is_some_and(|title| title != &anchor.window_title)
            || proposal
                .metadata
                .get("application_window_scope")
                .map(String::as_str)
                != Some(if anchor.requires_foreground {
                    "current"
                } else {
                    "named"
                })
        {
            return Err(CoreError::CapabilityRejected(
                "The window request differs from its prepared binding".into(),
            ));
        }
        Ok(anchor)
    }
    pub fn confirms(&self, state: &WindowState) -> bool {
        self.validate().is_ok() && state == &self.expected
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub fn fixture(operation: WindowOperation) -> WindowAnchor {
        WindowAnchor {
            binding_id: Uuid::new_v4(),
            process_id: 42,
            window_id: "c".repeat(64),
            window_title: "Example document".into(),
            operation,
            expires_at_unix_ms: chrono::Utc::now().timestamp_millis() + 120_000,
            requires_foreground: true,
            before: WindowState {
                minimized: !operation.minimized(),
            },
            expected: WindowState {
                minimized: operation.minimized(),
            },
        }
    }

    #[test]
    fn native_window_shared_wire_fixtures_preserve_operation_constraints() {
        let fixtures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../evals/fixtures/native_window_states.json"
        ))
        .unwrap();
        assert_eq!(fixtures["version"], 1);
        let cases = fixtures["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 2);
        for case in cases {
            let mut anchor: WindowAnchor = serde_json::from_value(case.clone()).unwrap();
            assert!(anchor.validate().is_err());
            anchor.expires_at_unix_ms = chrono::Utc::now().timestamp_millis() + 120_000;
            anchor.validate().unwrap();
            assert!(anchor.confirms(&anchor.expected));
            assert!(!anchor.confirms(&anchor.before));
            let encoded = serde_json::to_value(&anchor).unwrap();
            assert_eq!(
                serde_json::from_value::<WindowAnchor>(encoded).unwrap(),
                anchor
            );
        }
    }
    #[test]
    fn native_window_binding_rejects_expiry_identity_and_result_substitution() {
        for operation in [WindowOperation::Minimize, WindowOperation::Restore] {
            let anchor = fixture(operation);
            anchor.validate().unwrap();
            assert!(anchor.confirms(&anchor.expected));
            assert!(!anchor.confirms(&anchor.before));
            let mut bad = anchor.clone();
            bad.expected.minimized = !operation.minimized();
            assert!(bad.validate().is_err());
            let mut bad = anchor.clone();
            bad.expires_at_unix_ms = 0;
            assert!(!bad.confirms(&anchor.expected));
            let mut bad = anchor.clone();
            bad.process_id = 0;
            assert!(bad.validate().is_err());
            let mut bad = anchor.clone();
            bad.window_id = "c".repeat(63);
            assert!(bad.validate().is_err());
            let mut bad = anchor.clone();
            bad.window_title = "Changed\nwindow".into();
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn native_window_requires_a_resolved_target_registered_executor_and_exact_approval() {
        use crate::{
            compiler::{ActionCompiler, ExecutorAvailability},
            domain::{ExpectedOutcome, Provenance},
            policy::{RiskLevel, requires_explicit_user_approval},
        };
        for operation in [WindowOperation::Minimize, WindowOperation::Restore] {
            let target = crate::preparation::tests::target();
            let anchor = fixture(operation);
            let proposal = ActionProposal {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                action: Action::ControlApplicationWindow {
                    application: Some(target.identifier.clone()),
                    operation,
                    window_title: Some(anchor.window_title.clone()),
                },
                expected_outcome: ExpectedOutcome::UserAnswered,
                target_resource: target.identifier.clone(),
                provenance: Provenance::user(),
                metadata: std::collections::BTreeMap::from([
                    (
                        "application_target".into(),
                        serde_json::to_string(&target).unwrap(),
                    ),
                    (
                        "application_window_anchor".into(),
                        serde_json::to_string(&anchor).unwrap(),
                    ),
                    ("application_window_scope".into(), "current".into()),
                ]),
            };
            assert!(requires_explicit_user_approval(
                &proposal.action,
                true,
                RiskLevel::Consequential
            ));
            assert!(
                ActionCompiler
                    .compile(proposal.clone(), &ExecutorAvailability::default())
                    .is_err()
            );
            ActionCompiler
                .compile(
                    proposal.clone(),
                    &ExecutorAvailability {
                        native_window_control: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            crate::contracts::PreparedAction::new(&proposal, Default::default())
                .unwrap()
                .validate()
                .unwrap();
            let mut changed = proposal.clone();
            changed.target_resource = "com.example.Other".into();
            assert!(WindowAnchor::from_proposal(&changed).is_err());
            let mut changed = proposal.clone();
            changed
                .metadata
                .insert("application_window_scope".into(), "named".into());
            assert!(WindowAnchor::from_proposal(&changed).is_err());
            let mut changed = proposal.clone();
            if let Action::ControlApplicationWindow { window_title, .. } = &mut changed.action {
                *window_title = Some("Another document".into());
            }
            assert!(WindowAnchor::from_proposal(&changed).is_err());
            let mut changed = proposal;
            if let Action::ControlApplicationWindow { application, .. } = &mut changed.action {
                *application = None;
            }
            assert!(WindowAnchor::from_proposal(&changed).is_err());
        }
    }
}
