//! Typed standard editing operations, bound to one signed foreground target.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    CoreError, CoreResult,
    domain::{Action, ActionProposal},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditingOperation {
    Copy,
    Paste,
    SelectAll,
    Undo,
    Redo,
    Save,
}

impl EditingOperation {
    pub const ALL: [Self; 6] = [
        Self::Copy,
        Self::Paste,
        Self::SelectAll,
        Self::Undo,
        Self::Redo,
        Self::Save,
    ];
    pub const fn label(self) -> &'static str {
        match self {
            Self::Copy => "Copy selected text",
            Self::Paste => "Paste clipboard text",
            Self::SelectAll => "Select all text",
            Self::Undo => "Undo the last edit",
            Self::Redo => "Redo the last edit",
            Self::Save => "Save the current document",
        }
    }
    pub const fn uses_clipboard(self) -> bool {
        matches!(self, Self::Copy | Self::Paste)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditingState {
    pub value_sha256: Option<String>,
    pub selection_location: Option<u64>,
    pub selection_length: Option<u64>,
    pub clipboard_sha256: Option<String>,
    pub clipboard_change_count: Option<i64>,
    pub document_url: Option<String>,
    pub document_edited: Option<bool>,
}

impl EditingState {
    fn valid(&self) -> bool {
        [&self.value_sha256, &self.clipboard_sha256]
            .into_iter()
            .all(|value| {
                value
                    .as_deref()
                    .is_none_or(crate::features::valid_lower_hex_digest)
            })
            && match (self.selection_location, self.selection_length) {
                (Some(location), Some(length)) => location
                    .checked_add(length)
                    .is_some_and(|end| end <= 1_052_672),
                (None, None) => true,
                _ => false,
            }
            && self.clipboard_change_count.is_none_or(|count| count >= 0)
            && self.document_url.as_deref().is_none_or(|value| {
                value.len() <= 4096
                    && !value.chars().any(char::is_control)
                    && url::Url::parse(value).is_ok_and(|url| {
                        url.scheme() == "file"
                            && url.query().is_none()
                            && url.fragment().is_none()
                            && url.to_file_path().is_ok_and(|path| path.is_absolute())
                    })
            })
    }
    fn has_field(&self) -> bool {
        self.value_sha256.is_some()
            && self.selection_location.is_some()
            && self.selection_length.is_some()
    }
    fn field_matches(&self, expected: &Self) -> bool {
        self.has_field()
            && self.value_sha256 == expected.value_sha256
            && self.selection_location == expected.selection_location
            && self.selection_length == expected.selection_length
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditingAnchor {
    pub binding_id: Uuid,
    pub process_id: u32,
    pub window_id: String,
    pub window_title: String,
    pub control_id: String,
    pub label: String,
    pub operation: EditingOperation,
    pub field_utf16_length: u64,
    pub expires_at_unix_ms: i64,
    pub before: EditingState,
    pub expected: EditingState,
}

impl EditingAnchor {
    pub fn validate(&self) -> CoreResult<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let invalid = || {
            CoreError::CapabilityRejected("Native editing binding is malformed, expired, or does not represent the requested operation".into())
        };
        if self.binding_id.get_version_num() != 4
            || self.process_id == 0
            || !crate::features::valid_lower_hex_digest(&self.window_id)
            || !crate::features::valid_lower_hex_digest(&self.control_id)
            || self.window_title.len() > 512
            || self.label.trim().is_empty()
            || self.label.len() > 256
            || [&self.window_title, &self.label]
                .iter()
                .any(|value| value.chars().any(char::is_control))
            || self.expires_at_unix_ms <= now
            || self.expires_at_unix_ms > now.saturating_add(125_000)
            || !self.before.valid()
            || !self.expected.valid()
        {
            return Err(invalid());
        }
        if self.operation != EditingOperation::Save
            && (!self.before.has_field()
                || self.field_utf16_length > 1_048_576
                || self
                    .before
                    .selection_location
                    .unwrap()
                    .saturating_add(self.before.selection_length.unwrap())
                    > self.field_utf16_length)
        {
            return Err(invalid());
        }
        if self.operation != EditingOperation::Save
            && [
                self.before.document_url.as_ref(),
                self.expected.document_url.as_ref(),
            ]
            .iter()
            .any(|value| value.is_some())
        {
            return Err(invalid());
        }
        if !self.operation.uses_clipboard()
            && (self.before.clipboard_sha256.is_some()
                || self.before.clipboard_change_count.is_some()
                || self.expected.clipboard_sha256.is_some()
                || self.expected.clipboard_change_count.is_some())
        {
            return Err(invalid());
        }
        let valid = match self.operation {
            EditingOperation::Copy => {
                self.before
                    .selection_length
                    .is_some_and(|length| length > 0)
                    && self.expected.field_matches(&self.before)
                    && self.expected.clipboard_sha256.is_some()
                    && self.before.clipboard_change_count.is_some()
            }
            EditingOperation::Paste => {
                self.before.clipboard_sha256.is_some()
                    && self.before.clipboard_change_count.is_some()
                    && self.expected.has_field()
                    && self.expected.selection_length == Some(0)
                    && self.expected.clipboard_sha256 == self.before.clipboard_sha256
                    && self.expected.clipboard_change_count == self.before.clipboard_change_count
            }
            EditingOperation::SelectAll => {
                self.expected.value_sha256 == self.before.value_sha256
                    && self.expected.selection_location == Some(0)
                    && self.expected.selection_length == Some(self.field_utf16_length)
            }
            EditingOperation::Undo | EditingOperation::Redo => {
                self.expected == EditingState::default()
            }
            EditingOperation::Save => {
                self.field_utf16_length == 0
                    && self.before.document_url.is_some()
                    && self.before.document_edited.is_some()
                    && self.expected.document_url == self.before.document_url
                    && self.expected.document_edited == Some(false)
            }
        };
        if !valid {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        let Action::EditApplication {
            application: Some(application),
            operation,
        } = &proposal.action
        else {
            return Err(CoreError::CapabilityRejected(
                "Native editing target has not been resolved".into(),
            ));
        };
        let target = crate::application_target::ApplicationTarget::from_proposal(proposal)?;
        let anchor: Self = serde_json::from_str(
            proposal
                .metadata
                .get("application_edit_anchor")
                .ok_or_else(|| {
                    CoreError::CapabilityRejected("Native editing preparation is missing".into())
                })?,
        )?;
        anchor.validate()?;
        if target.identifier != *application
            || proposal.target_resource != target.identifier
            || anchor.operation != *operation
        {
            return Err(CoreError::CapabilityRejected(
                "Native editing intent differs from its prepared target".into(),
            ));
        }
        Ok(anchor)
    }

    pub fn confirms(&self, observed: &EditingState) -> bool {
        if self.validate().is_err() || !observed.valid() {
            return false;
        }
        match self.operation {
            EditingOperation::Copy => {
                observed.field_matches(&self.expected)
                    && observed.clipboard_sha256 == self.expected.clipboard_sha256
                    && observed
                        .clipboard_change_count
                        .zip(self.before.clipboard_change_count)
                        .is_some_and(|(after, before)| after > before)
            }
            EditingOperation::Paste => {
                observed.field_matches(&self.expected)
                    && observed.clipboard_sha256 == self.before.clipboard_sha256
                    && observed.clipboard_change_count == self.before.clipboard_change_count
            }
            EditingOperation::SelectAll => observed.field_matches(&self.expected),
            EditingOperation::Undo | EditingOperation::Redo => {
                observed.has_field() && observed.value_sha256 != self.before.value_sha256
            }
            EditingOperation::Save => {
                observed.document_url == self.before.document_url
                    && observed.document_edited == Some(false)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture(operation: EditingOperation) -> (EditingAnchor, EditingState) {
        let data: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../evals/fixtures/native-editing.json"
        )))
        .unwrap();
        for case in data["cases"].as_array().unwrap() {
            let mut anchor: EditingAnchor = serde_json::from_value(case["anchor"].clone()).unwrap();
            if anchor.operation == operation {
                anchor.expires_at_unix_ms = chrono::Utc::now().timestamp_millis() + 120_000;
                return (
                    anchor,
                    serde_json::from_value(case["observed"].clone()).unwrap(),
                );
            }
        }
        panic!("missing editing fixture");
    }

    #[test]
    fn native_editing_shared_states_verify_only_the_bound_operation_result() {
        for operation in EditingOperation::ALL {
            let (anchor, observed) = fixture(operation);
            anchor.validate().unwrap();
            assert!(anchor.confirms(&observed), "{operation:?}");
            let mut wrong = observed.clone();
            match operation {
                EditingOperation::Copy => wrong.clipboard_sha256 = Some("d".repeat(64)),
                EditingOperation::Paste => wrong.clipboard_change_count = Some(99),
                EditingOperation::SelectAll => wrong.selection_length = Some(1),
                EditingOperation::Undo | EditingOperation::Redo => wrong = anchor.before.clone(),
                EditingOperation::Save => {
                    wrong.document_url = Some("file:///tmp/another.txt".into())
                }
            }
            assert!(!anchor.confirms(&wrong), "{operation:?}");
            if matches!(operation, EditingOperation::Undo | EditingOperation::Redo) {
                let mut cursor_only = anchor.before.clone();
                cursor_only.selection_location = Some(0);
                cursor_only.selection_length = Some(0);
                assert!(!anchor.confirms(&cursor_only), "{operation:?}");
            }
            let mut expired = anchor.clone();
            expired.expires_at_unix_ms = chrono::Utc::now().timestamp_millis() - 1;
            assert!(expired.validate().is_err());
            let mut malformed = anchor.clone();
            malformed.control_id = "fabricated".into();
            assert!(malformed.validate().is_err());
        }
    }

    #[test]
    fn native_editing_requires_a_resolved_target_registered_executor_and_exact_approval() {
        use crate::{
            compiler::{ActionCompiler, ExecutorAvailability},
            domain::{ActionProposal, ExpectedOutcome, Provenance},
            policy::{RiskLevel, requires_explicit_user_approval},
        };
        for operation in EditingOperation::ALL {
            let target = crate::preparation::tests::target();
            let (anchor, _) = fixture(operation);
            let proposal = ActionProposal {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                action: Action::EditApplication {
                    application: Some(target.identifier.clone()),
                    operation,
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
                        "application_edit_anchor".into(),
                        serde_json::to_string(&anchor).unwrap(),
                    ),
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
                        native_editing: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            crate::contracts::PreparedAction::new(&proposal, Default::default())
                .unwrap()
                .validate()
                .unwrap();
            let mut unresolved = proposal.clone();
            unresolved.action = Action::EditApplication {
                application: None,
                operation,
            };
            assert!(EditingAnchor::from_proposal(&unresolved).is_err());
            let mut switched = proposal;
            switched.target_resource = "com.example.Other".into();
            assert!(EditingAnchor::from_proposal(&switched).is_err());
        }
    }
}
