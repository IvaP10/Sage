//! An installed application's signed identity is prepared before approval.
use crate::{CoreError, CoreResult};
use sage_protocol::sage::ipc::v2 as wire;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationTarget {
    pub platform: String,
    pub bundle_path: String,
    pub identifier: String,
    pub code_digest: String,
    pub code_digests: Vec<String>,
    pub signer: String,
}

impl ApplicationTarget {
    pub fn code_set_digest(digests: &[String]) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(digests.join("\n").as_bytes()))
    }
    pub fn validate(&self) -> CoreResult<()> {
        let bounded = |s: &str, max: usize| {
            !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
        };
        if self.platform != "macos"
            || !bounded(&self.bundle_path, 4096)
            || !self.bundle_path.starts_with('/')
            || !self.bundle_path.ends_with(".app")
            || self
                .bundle_path
                .split('/')
                .any(|part| matches!(part, "." | ".."))
            || !bounded(&self.identifier, 256)
            || !self
                .identifier
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
            || !bounded(&self.signer, 128)
            || self.code_digests.is_empty()
            || self.code_digests.len() > 32
            || self.code_digests.windows(2).any(|pair| pair[0] >= pair[1])
            || self.code_digests.iter().any(|digest| {
                !(40..=128).contains(&digest.len())
                    || !digest.len().is_multiple_of(2)
                    || !digest
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
            || self.code_digest != Self::code_set_digest(&self.code_digests)
        {
            return Err(CoreError::CapabilityRejected(
                "Incomplete signed application identity".into(),
            ));
        }
        Ok(())
    }

    pub fn from_proposal(proposal: &crate::domain::ActionProposal) -> CoreResult<Self> {
        let target: Self =
            serde_json::from_str(proposal.metadata.get("application_target").ok_or_else(
                || CoreError::CapabilityRejected("Application identity was not prepared".into()),
            )?)?;
        target.validate()?;
        let action_matches = match &proposal.action {
            crate::domain::Action::OpenApplication { application }
            | crate::domain::Action::SetApplicationControl { application, .. }
            | crate::domain::Action::ActivateApplicationControl { application, .. }
            | crate::domain::Action::TypeText { application, .. } => {
                application == &target.identifier
            }
            _ => false,
        };
        if !action_matches {
            return Err(CoreError::CapabilityRejected(
                "Prepared application differs from the action".into(),
            ));
        }
        Ok(target)
    }

    pub fn to_wire(&self) -> wire::ApplicationTarget {
        wire::ApplicationTarget {
            platform: self.platform.clone(),
            bundle_path: self.bundle_path.clone(),
            identifier: self.identifier.clone(),
            code_digest: self.code_digest.clone(),
            code_digests: self.code_digests.clone(),
            signer: self.signer.clone(),
        }
    }
    pub fn from_wire(value: &wire::ApplicationTarget) -> CoreResult<Self> {
        let target = Self {
            platform: value.platform.clone(),
            bundle_path: value.bundle_path.clone(),
            identifier: value.identifier.clone(),
            code_digest: value.code_digest.clone(),
            code_digests: value.code_digests.clone(),
            signer: value.signer.clone(),
        };
        target.validate()?;
        Ok(target)
    }
}

/// The adapter retains the actual accessibility objects. These opaque IDs
/// bind approval to that record without serializing native object handles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationActivationAnchor {
    pub binding_id: String,
    pub process_id: u32,
    pub window_id: String,
    pub window_title: String,
    pub control_id: String,
    pub expires_at_unix_ms: i64,
    pub before_visible: bool,
}

impl ApplicationActivationAnchor {
    pub fn validate(&self, expected_visible: bool) -> CoreResult<()> {
        let now = chrono::Utc::now().timestamp_millis();
        if !uuid::Uuid::parse_str(&self.binding_id).is_ok_and(|id| id.get_version_num() == 4)
            || self.process_id == 0
            || !crate::features::valid_lower_hex_digest(&self.window_id)
            || self.window_title.len() > 512
            || self.window_title.chars().any(char::is_control)
            || !crate::features::valid_lower_hex_digest(&self.control_id)
            || self.expires_at_unix_ms <= now
            || self.expires_at_unix_ms > now.saturating_add(125_000)
            || self.before_visible == expected_visible
        {
            return Err(CoreError::CapabilityRejected(
                "Native activation binding is invalid, expired or already satisfied".into(),
            ));
        }
        Ok(())
    }

    pub fn from_proposal(proposal: &crate::domain::ActionProposal) -> CoreResult<Self> {
        let crate::domain::Action::ActivateApplicationControl {
            expected_visible, ..
        } = &proposal.action
        else {
            return Err(CoreError::InvalidAction(
                "No native activation was requested".into(),
            ));
        };
        let anchor: Self = serde_json::from_str(
            proposal
                .metadata
                .get("application_activation_anchor")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected("Native activation was not prepared".into())
                })?,
        )?;
        anchor.validate(*expected_visible)?;
        Ok(anchor)
    }
}

#[cfg(test)]
mod native_activation_tests {
    use super::*;
    use crate::domain::{Action, ActionProposal, ElementSelector, ExpectedOutcome, Provenance};
    use crate::observation::{Evidence, Observation};
    use std::collections::BTreeMap;

    fn selector(role: &str, label: &str) -> ElementSelector {
        ElementSelector {
            role: Some(role.into()),
            label: Some(label.into()),
            automation_id: None,
            browser_selector: None,
        }
    }

    fn proposal() -> ActionProposal {
        let code_digests = vec!["a".repeat(40)];
        let target = ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/ActivationFixture.app".into(),
            identifier: "com.example.ActivationFixture".into(),
            signer: "adhoc".into(),
            code_digest: ApplicationTarget::code_set_digest(&code_digests),
            code_digests,
        };
        let anchor = ApplicationActivationAnchor {
            binding_id: uuid::Uuid::new_v4().to_string(),
            process_id: 42,
            window_id: "b".repeat(64),
            window_title: "Fixture document".into(),
            control_id: "c".repeat(64),
            expires_at_unix_ms: chrono::Utc::now().timestamp_millis() + 120_000,
            before_visible: false,
        };
        let mut proposal = ActionProposal {
            id: uuid::Uuid::new_v4(),
            task_id: uuid::Uuid::new_v4(),
            action: Action::ActivateApplicationControl {
                application: target.identifier.clone(),
                selector: selector("button", "Preferences"),
                expected_selector: selector("group", "Fixture settings"),
                expected_visible: true,
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: target.identifier.clone(),
            provenance: Provenance::model(vec![]),
            metadata: BTreeMap::from([
                (
                    "application_target".into(),
                    serde_json::to_string(&target).unwrap(),
                ),
                (
                    "application_activation_anchor".into(),
                    serde_json::to_string(&anchor).unwrap(),
                ),
            ]),
        };
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }

    #[test]
    fn native_activation_rejects_expired_malformed_and_unnecessary_bindings() {
        let proposal = proposal();
        let anchor = ApplicationActivationAnchor::from_proposal(&proposal).unwrap();
        for bad in [
            ApplicationActivationAnchor {
                binding_id: uuid::Uuid::nil().to_string(),
                ..anchor.clone()
            },
            ApplicationActivationAnchor {
                process_id: 0,
                ..anchor.clone()
            },
            ApplicationActivationAnchor {
                window_id: "x".repeat(64),
                ..anchor.clone()
            },
            ApplicationActivationAnchor {
                window_title: "Window\nspoof".into(),
                ..anchor.clone()
            },
            ApplicationActivationAnchor {
                expires_at_unix_ms: chrono::Utc::now().timestamp_millis() - 1,
                ..anchor.clone()
            },
            ApplicationActivationAnchor {
                expires_at_unix_ms: chrono::Utc::now().timestamp_millis() + 600_000,
                ..anchor.clone()
            },
            ApplicationActivationAnchor {
                before_visible: true,
                ..anchor.clone()
            },
        ] {
            assert!(bad.validate(true).is_err());
        }
    }

    #[test]
    fn native_activation_requires_negotiation_and_strict_semantic_inputs() {
        let proposal = proposal();
        crate::features::validate(&proposal.action).unwrap();
        assert!(
            crate::compiler::ActionCompiler
                .compile(proposal.clone(), &Default::default())
                .is_err()
        );
        let available = crate::compiler::ExecutorAvailability {
            native_activation: true,
            ..Default::default()
        };
        assert_eq!(
            crate::compiler::ActionCompiler
                .compile(proposal.clone(), &available)
                .is_ok(),
            cfg!(target_os = "macos")
        );
        for bad in [
            ElementSelector {
                browser_selector: Some("#button".into()),
                ..selector("button", "Preferences")
            },
            ElementSelector {
                automation_id: Some("arbitrary-id".into()),
                ..selector("button", "Preferences")
            },
            selector("textbox", "Preferences"),
            selector("button", " Preferences"),
            selector("button", "Preferences\n"),
            selector("button", &"x".repeat(161)),
        ] {
            let Action::ActivateApplicationControl {
                application,
                expected_selector,
                expected_visible,
                ..
            } = proposal.action.clone()
            else {
                unreachable!()
            };
            assert!(
                crate::features::validate(&Action::ActivateApplicationControl {
                    application,
                    selector: bad,
                    expected_selector,
                    expected_visible
                })
                .is_err()
            );
        }
        assert!(
            !crate::interaction_mode::InteractionMode::Guide
                .permits_tool("activate_application_control")
        );
    }

    #[test]
    fn native_activation_approval_binds_the_exact_node_and_ui_transition() {
        let proposal = proposal();
        let decision = crate::policy::PolicyEngine
            .evaluate(
                &proposal,
                &crate::policy::PolicyContext {
                    task_request: "Show settings".into(),
                    has_fresh_native_authentication: true,
                    is_recovery_attempt: false,
                },
            )
            .unwrap();
        assert!(matches!(
            decision,
            crate::policy::PolicyDecision::RequireApproval { .. }
        ));
        assert!(crate::policy::requires_explicit_user_approval(
            &proposal.action,
            true,
            crate::policy::RiskLevel::Consequential
        ));
        let preview = crate::policy::prepared_preview(&proposal).unwrap();
        assert!(
            preview.contains("Preferences")
                && preview.contains("Fixture settings")
                && preview.contains("external commitment")
        );
        let first_digest = crate::policy::approval_digest(&proposal).unwrap();
        let mut changed = proposal.clone();
        let mut anchor = ApplicationActivationAnchor::from_proposal(&changed).unwrap();
        anchor.control_id = "d".repeat(64);
        changed.metadata.insert(
            "application_activation_anchor".into(),
            serde_json::to_string(&anchor).unwrap(),
        );
        assert_ne!(
            first_digest,
            crate::policy::approval_digest(&changed).unwrap()
        );
    }

    #[test]
    fn native_activation_verification_refuses_wrong_process_binding_target_and_visibility() {
        let proposal = proposal();
        let ExpectedOutcome::ApplicationElementVisibility {
            target,
            process_id,
            binding_id,
            selector,
            visible,
        } = proposal.expected_outcome.clone()
        else {
            unreachable!()
        };
        let evidence = Evidence::ApplicationElementVisibility {
            target: target.clone(),
            process_id,
            binding_id: binding_id.clone(),
            selector: selector.clone(),
            visible,
        };
        let observation = |evidence| Observation {
            observed_at: chrono::Utc::now(),
            provenance: Provenance::external(
                crate::domain::ProvenanceSource::OperatingSystem,
                "fixture",
            ),
            summary: "UI only".into(),
            evidence: vec![evidence],
        };
        crate::verification::Verifier
            .verify(&proposal.expected_outcome, &observation(evidence))
            .unwrap();
        let mut wrong_target = target.clone();
        wrong_target.identifier = "com.example.Other".into();
        for bad in [
            Evidence::ApplicationElementVisibility {
                target: target.clone(),
                process_id: process_id + 1,
                binding_id: binding_id.clone(),
                selector: selector.clone(),
                visible,
            },
            Evidence::ApplicationElementVisibility {
                target: target.clone(),
                process_id,
                binding_id: uuid::Uuid::new_v4().to_string(),
                selector: selector.clone(),
                visible,
            },
            Evidence::ApplicationElementVisibility {
                target: target.clone(),
                process_id,
                binding_id: binding_id.clone(),
                selector: ElementSelector {
                    label: Some("Unrelated".into()),
                    ..selector.clone()
                },
                visible,
            },
            Evidence::ApplicationElementVisibility {
                target: target.clone(),
                process_id,
                binding_id: binding_id.clone(),
                selector: selector.clone(),
                visible: !visible,
            },
            Evidence::ApplicationElementVisibility {
                target: wrong_target,
                process_id,
                binding_id,
                selector,
                visible,
            },
        ] {
            assert!(
                crate::verification::Verifier
                    .verify(&proposal.expected_outcome, &observation(bad))
                    .is_err()
            );
        }
    }
}

/// Immutable, privacy-preserving binding for one focused native text field.
/// Field contents are represented only by SHA-256 digests and never leave the
/// platform adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationTextEntryAnchor {
    pub binding_id: String,
    pub process_id: u32,
    pub control_id: String,
    pub role: String,
    pub label: String,
    pub original_value_sha256: String,
    pub expected_value_sha256: String,
    pub selection_location: u64,
    pub selection_length: u64,
    pub expected_selection_location: u64,
}

impl ApplicationTextEntryAnchor {
    pub fn validate(&self) -> CoreResult<()> {
        let safe_text = |text: &str, max: usize| {
            !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
        };
        if uuid::Uuid::parse_str(&self.binding_id).is_err()
            || self.process_id == 0
            || !crate::features::valid_lower_hex_digest(&self.control_id)
            || !matches!(self.role.as_str(), "text_field" | "text_area")
            || !safe_text(&self.label, 256)
            || !crate::features::valid_lower_hex_digest(&self.original_value_sha256)
            || !crate::features::valid_lower_hex_digest(&self.expected_value_sha256)
            || self.selection_location > 1_048_576
            || self.selection_length > 1_048_576
            || self.expected_selection_location > 1_052_672
        {
            return Err(CoreError::VerificationFailed(
                "Focused text-field binding is invalid".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_targets_reject_ambiguous_paths_and_unqualified_platforms() {
        let target = ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.App".into(),
            code_digest: ApplicationTarget::code_set_digest(&["ab".repeat(20)]),
            code_digests: vec!["ab".repeat(20)],
            signer: "APPLE".into(),
        };
        assert_eq!(
            ApplicationTarget::from_wire(&target.to_wire()).unwrap(),
            target
        );
        for path in [
            "Example.app",
            "/Applications/../tmp/Example.app",
            "/Applications/Example",
            "/tmp/Example\0.app",
        ] {
            assert!(
                ApplicationTarget {
                    bundle_path: path.into(),
                    ..target.clone()
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            ApplicationTarget {
                platform: "linux".into(),
                ..target.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            ApplicationTarget {
                code_digest: "unverified".into(),
                ..target
            }
            .validate()
            .is_err()
        );
    }
}
