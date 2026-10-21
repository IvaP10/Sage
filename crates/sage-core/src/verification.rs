use crate::domain::{Action, ActionProposal, Condition, ExpectedOutcome};
use crate::error::{CoreError, CoreResult};
use crate::observation::{Evidence, Observation};

#[derive(Debug, Default)]
pub struct Verifier;

/// Verification is selected by the installed tool, never by a model's claim.
pub fn bind_required_outcome(proposal: &mut ActionProposal) -> CoreResult<()> {
    use sha2::{Digest, Sha256};
    proposal.expected_outcome = match &proposal.action {
        Action::InspectBrowserPage {} => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            ExpectedOutcome::BrowserInspected { target }
        }
        Action::ListDirectory {
            path,
            page_size,
            cursor,
        } => ExpectedOutcome::DirectoryPage {
            path: path.clone(),
            page_size: *page_size,
            cursor: cursor.clone(),
        },
        Action::SearchFiles {
            root,
            query,
            max_results,
        } => {
            let root_identity = proposal
                .metadata
                .get("file_precondition")
                .and_then(|value| {
                    serde_json::from_str::<Option<crate::contracts::FileIdentity>>(value).ok()
                })
                .flatten()
                .filter(|identity| identity.directory)
                .ok_or_else(|| {
                    CoreError::InvalidAction("Search root identity is unavailable".into())
                })?;
            ExpectedOutcome::FilesSearched {
                root: root.clone(),
                root_identity,
                query_sha256: format!("{:x}", Sha256::digest(query.as_bytes())),
                max_results: *max_results,
            }
        }
        Action::FetchPublic { url, .. } => ExpectedOutcome::PublicResource { url: url.clone() },
        Action::ReadFile { path, max_bytes }
            if proposal.metadata.contains_key("procedure_stream_output") =>
        {
            let valid_identifier = |name: &str| {
                !name.is_empty()
                    && name.len() <= 96
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            };
            let metadata_value = |key: &str, description: &str| {
                proposal
                    .metadata
                    .get(key)
                    .filter(|value| valid_identifier(value))
                    .ok_or_else(|| CoreError::InvalidAction(description.into()))
            };
            let channel_id = metadata_value(
                "procedure_stream_channel_id",
                "Streamed file read requires one exact bounded channel identity",
            )?;
            let producer_node = metadata_value(
                "procedure_node_id",
                "Streamed file read requires an exact producer node",
            )?;
            let output_port = metadata_value(
                "procedure_stream_output",
                "Streamed file read requires one exact output port",
            )?;
            let consumer_node = metadata_value(
                "procedure_stream_consumer_node",
                "Streamed file read requires an exact consumer node",
            )?;
            let maximum_bytes = proposal
                .metadata
                .get("procedure_stream_max_bytes")
                .and_then(|bytes| bytes.parse::<u64>().ok())
                .filter(|bytes| {
                    (1..=crate::execution::files::MAX_BYTES).contains(bytes) && bytes <= max_bytes
                })
                .ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Streamed file read requires a bounded byte count within its read grant"
                            .into(),
                    )
                })?;
            if proposal
                .metadata
                .get("procedure_stream_node")
                .map(String::as_str)
                != Some("true")
                || !proposal.metadata.contains_key("procedure_id")
            {
                return Err(CoreError::InvalidAction(
                    "Streamed file read metadata is missing its procedure identity".into(),
                ));
            }
            ExpectedOutcome::FileReadMatchesStream {
                path: path.clone(),
                channel_id: channel_id.clone(),
                producer_node: producer_node.clone(),
                output_port: output_port.clone(),
                consumer_node: consumer_node.clone(),
                maximum_bytes,
            }
        }
        Action::ReadFile { path, .. } => ExpectedOutcome::Condition {
            condition: Condition::FileExists { path: path.clone() },
        },
        Action::WriteFile { path, content, .. }
            if proposal.metadata.contains_key("procedure_stream_input") =>
        {
            let channel_id = proposal
                .metadata
                .get("procedure_stream_channel_id")
                .filter(|channel| {
                    !channel.is_empty()
                        && channel.len() <= 96
                        && channel
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                })
                .ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Streamed file write requires one exact bounded channel identity".into(),
                    )
                })?;
            let source_node = proposal
                .metadata
                .get("procedure_stream_producer_node")
                .filter(|node| {
                    !node.is_empty()
                        && node.len() <= 96
                        && node.bytes().all(|byte| {
                            byte.is_ascii_lowercase()
                                || byte.is_ascii_digit()
                                || b"._-".contains(&byte)
                        })
                })
                .ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Streamed file write requires an exact producer node".into(),
                    )
                })?;
            let maximum_bytes = proposal
                .metadata
                .get("procedure_stream_max_bytes")
                .and_then(|bytes| bytes.parse::<u64>().ok())
                .filter(|bytes| (1..=crate::execution::files::MAX_BYTES).contains(bytes))
                .ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Streamed file write requires a bounded byte count for approval".into(),
                    )
                })?;
            if !content.is_empty()
                || proposal
                    .metadata
                    .get("procedure_stream_node")
                    .map(String::as_str)
                    != Some("true")
                || !proposal.metadata.contains_key("procedure_id")
                || !proposal.metadata.contains_key("procedure_node_id")
                || proposal
                    .metadata
                    .get("procedure_stream_input")
                    .map(String::as_str)
                    != Some("content")
            {
                return Err(CoreError::InvalidAction(
                    "Streamed file write metadata does not match the file-content input".into(),
                ));
            }
            ExpectedOutcome::FileMatchesStream {
                path: path.clone(),
                channel_id: channel_id.clone(),
                producer_node: source_node.clone(),
                maximum_bytes,
            }
        }
        Action::WriteFile { path, content, .. } => ExpectedOutcome::FileContains {
            path: path.clone(),
            sha256: format!("{:x}", Sha256::digest(content.as_bytes())),
        },
        Action::CopyFile { destination, .. } => match proposal
            .metadata
            .get("file_sha256")
            .filter(|value| crate::features::valid_lower_hex_digest(value))
        {
            Some(sha256) => ExpectedOutcome::FileContains {
                path: destination.clone(),
                sha256: sha256.clone(),
            },
            None => proposal.expected_outcome.clone(),
        },
        Action::CompareFiles { first, second } => {
            let first_sha = proposal
                .metadata
                .get("file_sha256")
                .filter(|value| crate::features::valid_lower_hex_digest(value));
            let second_sha = proposal
                .metadata
                .get("file_second_sha256")
                .filter(|value| crate::features::valid_lower_hex_digest(value));
            let first_parent = proposal
                .metadata
                .get("file_source_parent_identity")
                .filter(|value| !value.is_empty());
            let second_parent = proposal
                .metadata
                .get("file_parent_identity")
                .filter(|value| !value.is_empty());
            match (first_sha, second_sha, first_parent, second_parent) {
                (Some(first_sha), Some(second_sha), Some(first_parent), Some(second_parent)) => {
                    ExpectedOutcome::FilesCompared {
                        first: first.clone(),
                        second: second.clone(),
                        first_sha256: first_sha.clone(),
                        second_sha256: second_sha.clone(),
                        first_parent_identity: first_parent.clone(),
                        second_parent_identity: second_parent.clone(),
                    }
                }
                _ => proposal.expected_outcome.clone(),
            }
        }
        Action::MoveFile {
            source,
            destination,
        } => {
            let identity = proposal
                .metadata
                .get("file_source_precondition")
                .and_then(|value| {
                    serde_json::from_str::<Option<crate::contracts::FileIdentity>>(value).ok()
                })
                .flatten()
                .filter(|identity| !identity.directory)
                .ok_or_else(|| {
                    CoreError::InvalidAction("Move source identity is unavailable".into())
                })?;
            let source_parent_identity = proposal
                .metadata
                .get("file_source_parent_identity")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    CoreError::InvalidAction("Move source parent identity is unavailable".into())
                })?
                .clone();
            let destination_parent_identity = proposal
                .metadata
                .get("file_parent_identity")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Move destination parent identity is unavailable".into(),
                    )
                })?
                .clone();
            let sha256 = proposal
                .metadata
                .get("file_sha256")
                .filter(|value| crate::features::valid_lower_hex_digest(value))
                .ok_or_else(|| {
                    CoreError::InvalidAction("Move source fingerprint is unavailable".into())
                })?
                .clone();
            ExpectedOutcome::FileMoved {
                source: source.clone(),
                destination: destination.clone(),
                identity,
                source_parent_identity,
                destination_parent_identity,
                sha256,
            }
        }
        Action::CreateFolder { path } => ExpectedOutcome::Condition {
            condition: Condition::FolderExists { path: path.clone() },
        },
        Action::DeleteFile { path } => ExpectedOutcome::Condition {
            condition: Condition::FileAbsent { path: path.clone() },
        },
        Action::OpenApplication { .. }
        | Action::OpenUserFolder { .. }
        | Action::InspectApplication { .. } => ExpectedOutcome::SignedApplication {
            target: crate::application_target::ApplicationTarget::from_proposal(proposal)?,
        },
        Action::OpenBrowserTab {
            url, new_window, ..
        } => ExpectedOutcome::OpenedBrowserTab {
            target: crate::application_target::ApplicationTarget::from_proposal(proposal)?,
            url: url.clone(),
            new_window: *new_window,
        },
        Action::SetApplicationControl {
            control_id, value, ..
        } => ExpectedOutcome::ApplicationControlValue {
            target: crate::application_target::ApplicationTarget::from_proposal(proposal)?,
            control_id: control_id.clone(),
            value: value.clone(),
        },
        Action::SetApplicationToggle {
            selector, value, ..
        } => {
            let anchor =
                crate::application_target::ApplicationToggleAnchor::from_proposal(proposal)?;
            ExpectedOutcome::ApplicationToggleValue {
                target: crate::application_target::ApplicationTarget::from_proposal(proposal)?,
                process_id: anchor.process_id,
                binding_id: anchor.binding_id,
                control_id: anchor.control_id,
                selector: selector.clone(),
                value: *value,
            }
        }
        Action::ActivateApplicationControl {
            expected_selector,
            expected_visible,
            ..
        } => {
            let anchor =
                crate::application_target::ApplicationActivationAnchor::from_proposal(proposal)?;
            ExpectedOutcome::ApplicationElementVisibility {
                target: crate::application_target::ApplicationTarget::from_proposal(proposal)?,
                process_id: anchor.process_id,
                binding_id: anchor.binding_id,
                selector: expected_selector.clone(),
                visible: *expected_visible,
            }
        }
        Action::TypeText { .. } => {
            let anchor: crate::application_target::ApplicationTextEntryAnchor =
                serde_json::from_str(
                    proposal
                        .metadata
                        .get("application_text_entry_anchor")
                        .ok_or_else(|| {
                            CoreError::InvalidAction(
                                "Focused text-entry binding is unavailable".into(),
                            )
                        })?,
                )?;
            anchor.validate()?;
            ExpectedOutcome::ApplicationTextValue {
                target: crate::application_target::ApplicationTarget::from_proposal(proposal)?,
                process_id: anchor.process_id,
                control_id: anchor.control_id,
                value_sha256: anchor.expected_value_sha256,
                selection_location: anchor.expected_selection_location,
                selection_length: 0,
            }
        }
        Action::SetBrowserControl { selector, value } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            if proposal.target_resource != target.origin {
                return Err(CoreError::InvalidAction(
                    "Browser control resource does not match the paired tab".into(),
                ));
            }
            ExpectedOutcome::Condition {
                condition: Condition::BrowserControlValue {
                    target,
                    selector: selector.clone(),
                    value: *value,
                },
            }
        }
        Action::FillBrowserField { selector, text } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            if proposal.target_resource != target.origin {
                return Err(CoreError::InvalidAction(
                    "Browser field resource does not match the paired tab".into(),
                ));
            }
            ExpectedOutcome::Condition {
                condition: Condition::BrowserFieldValue {
                    target,
                    selector: selector.clone(),
                    value_sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
                },
            }
        }
        Action::SelectBrowserOption {
            selector,
            option_label,
        } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            if proposal.target_resource != target.origin {
                return Err(CoreError::InvalidAction(
                    "Browser dropdown resource does not match the paired tab".into(),
                ));
            }
            ExpectedOutcome::Condition {
                condition: Condition::BrowserSelectValue {
                    target,
                    selector: selector.clone(),
                    option_sha256: format!("{:x}", Sha256::digest(option_label.as_bytes())),
                },
            }
        }
        Action::ActivateBrowserControl {
            expected_selector,
            expected_visible,
            ..
        } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            crate::browser_target::BrowserActivationAnchor::from_proposal(proposal)?;
            if proposal.target_resource != target.origin {
                return Err(CoreError::InvalidAction(
                    "Browser activation resource differs from the paired tab".into(),
                ));
            }
            ExpectedOutcome::Condition {
                condition: Condition::BrowserElementVisibility {
                    target,
                    selector: expected_selector.clone(),
                    visible: *expected_visible,
                },
            }
        }
        Action::SearchBrowserPage { .. } => ExpectedOutcome::Condition {
            condition: Condition::UrlEquals {
                url: crate::browser_target::search_destination(proposal)?,
            },
        },
        Action::FollowBrowserLink { .. } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            let destination = proposal.metadata.get("browser_link_url").ok_or_else(|| {
                CoreError::InvalidAction("Prepared browser link destination is unavailable".into())
            })?;
            let parsed = url::Url::parse(destination).map_err(|_| {
                CoreError::InvalidAction("Prepared browser link destination is invalid".into())
            })?;
            if proposal.target_resource != target.origin
                || destination.len() > 4096
                || parsed.origin().ascii_serialization() != target.origin
                || !matches!(parsed.scheme(), "http" | "https")
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.query().is_some()
                || parsed.fragment().is_some()
                || parsed.as_str() != destination
                || destination == target.url.as_str()
            {
                return Err(CoreError::InvalidAction(
                    "Prepared browser link differs from the paired origin".into(),
                ));
            }
            ExpectedOutcome::Condition {
                condition: Condition::UrlEquals {
                    url: destination.clone(),
                },
            }
        }
        Action::ScrollBrowserPage { direction, pixels } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            let start_y = proposal
                .metadata
                .get("browser_scroll_start_y")
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| value.is_finite() && (0.0..=10_000_000.0).contains(value))
                .ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Prepared browser scroll position is unavailable".into(),
                    )
                })?;
            if proposal.target_resource != target.origin || !(100..=1_000).contains(pixels) {
                return Err(CoreError::InvalidAction(
                    "Browser scroll scope or distance is invalid".into(),
                ));
            }
            ExpectedOutcome::BrowserScrolled {
                target,
                start_y,
                direction: *direction,
                pixels: *pixels,
            }
        }
        Action::BrowserTabControl { operation } => {
            let target: crate::browser_target::BrowserTarget =
                serde_json::from_str(proposal.metadata.get("browser_target").ok_or_else(
                    || CoreError::InvalidAction("Paired browser target is unavailable".into()),
                )?)?;
            target.validate()?;
            let before: crate::domain::BrowserTabState = serde_json::from_str(
                proposal
                    .metadata
                    .get("browser_tab_control_before")
                    .ok_or_else(|| {
                        CoreError::InvalidAction("Prepared browser tab state is unavailable".into())
                    })?,
            )?;
            let after: crate::domain::BrowserTabState = serde_json::from_str(
                proposal
                    .metadata
                    .get("browser_tab_control_after")
                    .ok_or_else(|| {
                        CoreError::InvalidAction("Expected browser tab state is unavailable".into())
                    })?,
            )?;
            if proposal.target_resource != target.origin
                || operation.expected_state(&before).as_ref() != Some(&after)
            {
                return Err(CoreError::InvalidAction(
                    "Browser tab-control preparation is stale or invalid".into(),
                ));
            }
            ExpectedOutcome::BrowserTabControlled {
                target,
                operation: *operation,
                before,
                after,
            }
        }
        Action::NavigateUrl {
            url,
            new_tab: false,
        } => ExpectedOutcome::Condition {
            condition: Condition::UrlEquals { url: url.clone() },
        },
        Action::WaitForCondition { condition, .. } => ExpectedOutcome::Condition {
            condition: condition.clone(),
        },
        Action::AskUser { .. } => ExpectedOutcome::UserAnswered,
        _ => {
            return Err(CoreError::ExecutorUnavailable(
                "This operation has no qualified independent verifier".into(),
            ));
        }
    };
    Ok(())
}

impl Verifier {
    pub fn verify(&self, expected: &ExpectedOutcome, observation: &Observation) -> CoreResult<()> {
        if (chrono::Utc::now() - observation.observed_at)
            .num_seconds()
            .abs()
            > 30
        {
            return Err(CoreError::VerificationFailed("Observation expired".into()));
        }
        let verified = match expected {
            ExpectedOutcome::DirectoryPage { path, page_size, cursor } => observation.evidence.iter().any(|evidence| matches!(evidence,
                Evidence::DirectoryPage { path: observed, page_size: observed_size, cursor: observed_cursor, page_sha256, snapshot_sha256, total_entries }
                if observed == &path.to_string_lossy() && observed_size == page_size && observed_cursor == cursor
                    && (1..=crate::execution::directory::MAX_PAGE_ENTRIES).contains(page_size)
                    && *total_entries as usize <= crate::execution::directory::MAX_DIRECTORY_ENTRIES
                    && [page_sha256,snapshot_sha256].iter().all(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())))),
            ExpectedOutcome::BrowserInspected { target } => target.validate().is_ok() && observation.evidence.iter().any(|evidence|
                matches!(evidence, Evidence::BrowserInspection { target: observed, snapshot_sha256 } if observed == target && crate::features::valid_lower_hex_digest(snapshot_sha256))),
            ExpectedOutcome::BrowserTabControlled { target, operation, after, .. } => target.validate().is_ok() && observation.evidence.iter().any(|evidence| {
                if operation.is_navigation() {
                    matches!(evidence, Evidence::BrowserTabNavigation { tab_id, window_id, operation: observed_operation, state }
                        if *tab_id == target.tab_id && *window_id == target.window_id
                            && observed_operation == operation && browser_tab_state_matches(state, after))
                } else {
                    matches!(evidence, Evidence::BrowserTabState { target: observed, state }
                        if observed == target && browser_tab_state_matches(state, after))
                }
            }),
            ExpectedOutcome::SignedApplication { target } => target.validate().is_ok() && observation.evidence.iter().any(
                |evidence| matches!(evidence, Evidence::SignedApplication { target: observed, process_id } if observed == target && *process_id > 0)),
            ExpectedOutcome::OpenedBrowserTab { target, url, new_window: expected_window } => target.validate().is_ok() && observation.evidence.iter().any(
                |evidence| matches!(evidence, Evidence::OpenedBrowserTab { target: observed, process_id, requested_url, observed_url, binding_id, new_tab, new_window, window_id, .. }
                    if observed == target && *process_id > 0 && requested_url == url && *new_tab
                    && new_window == expected_window && (!*expected_window || *window_id > 0)
                    && uuid::Uuid::parse_str(binding_id).is_ok_and(|id| id.get_version_num() == 4)
                    && crate::browser_launch::matches_destination(url, observed_url))),
            // Launch Services returning a signed Chrome process proves only
            // that Sage sent a URL request. It does not prove that Chrome
            // created or selected the requested tab, so this evidence must
            // leave the dispatched action uncertain rather than completed.
            ExpectedOutcome::BrowserUrlDispatched { .. } => false,
            ExpectedOutcome::ApplicationControlValue { target, control_id, value } => {
                target.validate().is_ok()
                    && observation.evidence.iter().any(|evidence| matches!(
                        evidence,
                        Evidence::ApplicationControlValue {
                            target: observed_target,
                            process_id,
                            control_id: observed_control,
                            value: observed_value,
                        } if observed_target == target
                            && *process_id > 0
                            && observed_control == control_id
                            && observed_value == value
                    ))
            }
            ExpectedOutcome::ApplicationToggleValue { target, process_id, binding_id, control_id, selector, value } => {
                target.validate().is_ok()
                    && *process_id > 0
                    && uuid::Uuid::parse_str(binding_id).is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == *binding_id)
                    && crate::features::valid_lower_hex_digest(control_id)
                    && observation.evidence.iter().any(|evidence| matches!(
                        evidence,
                        Evidence::ApplicationToggleValue {
                            target: observed_target, process_id: observed_process,
                            binding_id: observed_binding, control_id: observed_control,
                            selector: observed_selector, value: observed_value,
                        } if observed_target == target && observed_process == process_id
                            && observed_binding == binding_id && observed_control == control_id
                            && observed_selector == selector && observed_value == value
                    ))
            }
            ExpectedOutcome::ApplicationElementVisibility { target, process_id, binding_id, selector, visible } => {
                target.validate().is_ok()
                    && *process_id > 0
                    && uuid::Uuid::parse_str(binding_id).is_ok_and(|id| id.get_version_num() == 4)
                    && observation.evidence.iter().any(|evidence| matches!(
                        evidence,
                        Evidence::ApplicationElementVisibility {
                            target: observed_target,
                            process_id: observed_process,
                            binding_id: observed_binding,
                            selector: observed_selector,
                            visible: observed_visible,
                        } if observed_target == target
                            && observed_process == process_id
                            && observed_binding == binding_id
                            && observed_selector == selector
                            && observed_visible == visible
                    ))
            }
            ExpectedOutcome::ApplicationTextValue { target, process_id, control_id, value_sha256, selection_location, selection_length } => {
                target.validate().is_ok()
                    && *process_id > 0
                    && crate::features::valid_lower_hex_digest(value_sha256)
                    && observation.evidence.iter().any(|evidence| matches!(
                        evidence,
                        Evidence::ApplicationTextValue {
                            target: observed_target,
                            process_id: observed_process_id,
                            control_id: observed_control,
                            value_sha256: observed_digest,
                            selection_location: observed_selection,
                            selection_length: observed_selection_length,
                        } if observed_target == target
                            && observed_process_id == process_id
                            && observed_control == control_id
                            && observed_digest == value_sha256
                            && observed_selection == selection_location
                            && observed_selection_length == selection_length
                    ))
            }
            ExpectedOutcome::PublicResource {url}=>observation.evidence.iter().any(|evidence|matches!(evidence,Evidence::FetchedResource{url:observed,status,sha256} if observed==url && (200..300).contains(status) && sha256.len()==64)),
            ExpectedOutcome::Condition { condition } => match condition {
                Condition::FolderExists { path } => observation.evidence.iter().any(|evidence| {
                    matches!(evidence, Evidence::FileState { path: observed, exists: true, is_directory: true, .. } if observed == &path.to_string_lossy())
                }),
                Condition::FileExists { path } => observation.evidence.iter().any(|evidence| {
                    matches!(evidence, Evidence::FileState { path: observed, exists: true, .. } if observed == &path.to_string_lossy())
                }),
                Condition::FileAbsent { path } => observation.evidence.iter().any(|evidence| {
                    matches!(evidence, Evidence::FileState { path: observed, exists: false, .. } if observed == &path.to_string_lossy())
                }),
                Condition::ApplicationRunning { application } => observation.evidence.iter().any(
                    |evidence| matches!(evidence, Evidence::ApplicationState { application: observed, running: true } if observed == application),
                ),
                Condition::UrlEquals { url } => observation.evidence.iter().any(
                    |evidence| matches!(evidence, Evidence::BrowserState { url: observed } if observed == url),
                ),
                Condition::ElementPresent { selector } => observation
                    .evidence
                    .iter()
                    .any(|evidence| matches!(evidence, Evidence::ElementState { description, present: true } if description == &format!("{selector:?}"))),
                Condition::BrowserControlValue {
                    target,
                    selector,
                    value,
                } => observation.evidence.iter().any(|evidence| matches!(
                    evidence,
                    Evidence::BrowserControlValue {
                        target: observed_target,
                        selector: observed_selector,
                        value: observed_value,
                    } if observed_target == target
                        && observed_selector == selector
                        && observed_value == value
                )),
                Condition::BrowserFieldValue {
                    target,
                    selector,
                    value_sha256,
                } => observation.evidence.iter().any(|evidence| matches!(
                    evidence,
                    Evidence::BrowserFieldValue {
                        target: observed_target,
                        selector: observed_selector,
                        value_sha256: observed_sha256,
                    } if observed_target == target
                        && observed_selector == selector
                        && observed_sha256 == value_sha256
                )),
                Condition::BrowserSelectValue {
                    target,
                    selector,
                    option_sha256,
                } => observation.evidence.iter().any(|evidence| matches!(
                    evidence,
                    Evidence::BrowserSelectValue {
                        target: observed_target,
                        selector: observed_selector,
                        option_sha256: observed_sha256,
                    } if observed_target == target
                        && observed_selector == selector
                        && observed_sha256 == option_sha256
                )),
                Condition::BrowserElementVisibility { target, selector, visible } => observation.evidence.iter().any(|evidence| matches!(
                    evidence,
                    Evidence::BrowserElementVisibility { target: observed_target, selector: observed_selector, visible: observed_visible }
                        if observed_target == target && observed_selector == selector && observed_visible == visible
                )),
            },
            ExpectedOutcome::FileContains { path, sha256 } => observation.evidence.iter().any(
                |evidence| matches!(evidence, Evidence::FileHash { path: observed_path, sha256: observed_hash } if observed_path == &path.to_string_lossy() && observed_hash.eq_ignore_ascii_case(sha256)),
            ),
            ExpectedOutcome::FilesCompared {
                first,
                second,
                first_sha256,
                second_sha256,
                ..
            } => observation.evidence.iter().any(|evidence| {
                matches!(
                    evidence,
                    Evidence::FilesCompared {
                        first: observed_first,
                        second: observed_second,
                        first_sha256: observed_first_sha,
                        second_sha256: observed_second_sha,
                        identical,
                    } if observed_first == &first.to_string_lossy()
                        && observed_second == &second.to_string_lossy()
                        && observed_first_sha == first_sha256
                        && observed_second_sha == second_sha256
                        && *identical == (first_sha256 == second_sha256)
                )
            }),
            ExpectedOutcome::FilesSearched {
                root,
                root_identity,
                query_sha256,
                max_results,
            } => observation.evidence.iter().any(|evidence| matches!(
                evidence,
                Evidence::FilesSearched {
                    root: observed_root,
                    root_identity: observed_identity,
                    query_sha256: observed_query,
                    report_sha256,
                    result_count,
                    max_results: observed_max_results,
                    ..
                } if observed_root == &root.to_string_lossy()
                    && observed_identity == root_identity
                    && observed_query == query_sha256
                    && crate::features::valid_lower_hex_digest(report_sha256)
                    && *result_count <= *max_results
                    && observed_max_results == max_results
                    && (1..=crate::execution::search::MAX_RESULTS).contains(max_results)
            )),
            ExpectedOutcome::BrowserScrolled {
                target,
                start_y,
                direction,
                pixels,
            } => observation.evidence.iter().any(|evidence| {
                let Evidence::BrowserScrollPosition {
                    target: observed_target,
                    scroll_y,
                    ..
                } = evidence
                else {
                    return false;
                };
                if observed_target != target
                    || !start_y.is_finite()
                    || !scroll_y.is_finite()
                    || !(0.0..=10_000_000.0).contains(start_y)
                    || !(0.0..=10_000_000.0).contains(scroll_y)
                    || !(100..=1_000).contains(pixels)
                {
                    return false;
                }
                let delta = scroll_y - start_y;
                delta.abs() <= f64::from(*pixels) + 2.0
                    && match direction {
                        crate::domain::BrowserScrollDirection::Up => delta < 0.0,
                        crate::domain::BrowserScrollDirection::Down => delta > 0.0,
                    }
            }),
            ExpectedOutcome::FileMoved {
                source,
                destination,
                identity,
                source_parent_identity,
                destination_parent_identity,
                sha256,
            } => observation.evidence.iter().any(|evidence| matches!(
                evidence,
                Evidence::FileMoved {
                    source: observed_source,
                    destination: observed_destination,
                    identity: observed_identity,
                    source_parent_identity: observed_source_parent,
                    destination_parent_identity: observed_destination_parent,
                    sha256: observed_sha256,
                } if observed_source == &source.to_string_lossy()
                    && observed_destination == &destination.to_string_lossy()
                    && observed_identity == identity
                    && observed_source_parent == source_parent_identity
                    && observed_destination_parent == destination_parent_identity
                    && observed_sha256 == sha256
            )),
            ExpectedOutcome::FileMatchesStream {
                path,
                channel_id,
                producer_node,
                maximum_bytes,
            } => observation
                .evidence
                .iter()
                .any(|evidence| matches!(
                    evidence,
                    Evidence::FileStreamHash {
                        path: observed_path,
                        channel_id: observed_channel,
                        producer_node: observed_producer,
                        file_sha256,
                        stream_sha256,
                        bytes,
                    } if observed_path == &path.to_string_lossy()
                        && observed_channel == channel_id
                        && observed_producer == producer_node
                        && file_sha256.len() == 64
                        && file_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                        && file_sha256 == stream_sha256
                        && *maximum_bytes > 0
                        && *maximum_bytes <= crate::execution::files::MAX_BYTES
                        && *bytes <= *maximum_bytes
                )),
            ExpectedOutcome::FileReadMatchesStream {
                path,
                channel_id,
                producer_node,
                output_port,
                consumer_node,
                maximum_bytes,
            } => observation.evidence.iter().any(|evidence| matches!(
                evidence,
                Evidence::FileReadStreamHash {
                    path: observed_path,
                    channel_id: observed_channel,
                    producer_node: observed_producer,
                    output_port: observed_port,
                    consumer_node: observed_consumer,
                    file_sha256,
                    stream_sha256,
                    bytes,
                } if observed_path == &path.to_string_lossy()
                    && observed_channel == channel_id
                    && observed_producer == producer_node
                    && observed_port == output_port
                    && observed_consumer == consumer_node
                    && file_sha256.len() == 64
                    && file_sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    && file_sha256 == stream_sha256
                    && *maximum_bytes > 0
                    && *maximum_bytes <= crate::execution::files::MAX_BYTES
                    && *bytes <= *maximum_bytes
            )),
            ExpectedOutcome::CommandExit { code } => observation.evidence.iter().any(
                |evidence| matches!(evidence, Evidence::CommandState { exit_code } if exit_code == code),
            ),
            ExpectedOutcome::ExternalSuccess { marker } => observation.evidence.iter().any(
                |evidence| matches!(evidence, Evidence::ExternalSuccess { marker: observed, observed: true } if observed == marker),
            ),
            ExpectedOutcome::UserAnswered => observation
                .evidence
                .iter()
                .any(|evidence| matches!(evidence, Evidence::UserAnswer { received: true })),
        };
        if verified {
            Ok(())
        } else {
            Err(CoreError::VerificationFailed(observation.summary.clone()))
        }
    }
}

fn browser_tab_state_matches(
    observed: &crate::domain::BrowserTabState,
    expected: &crate::domain::BrowserTabState,
) -> bool {
    match (observed, expected) {
        (
            crate::domain::BrowserTabState::Zoom {
                factor: observed_factor,
                default_factor: observed_default,
            },
            crate::domain::BrowserTabState::Zoom {
                factor: expected_factor,
                default_factor: expected_default,
            },
        ) => {
            observed_factor.is_finite()
                && observed_default.is_finite()
                && (observed_factor - expected_factor).abs() <= 0.005
                && (observed_default - expected_default).abs() <= 0.005
        }
        (
            crate::domain::BrowserTabState::Muted { muted: observed },
            crate::domain::BrowserTabState::Muted { muted: expected },
        ) => observed == expected,
        (
            crate::domain::BrowserTabState::Fullscreen {
                fullscreen: observed,
            },
            crate::domain::BrowserTabState::Fullscreen {
                fullscreen: expected,
            },
        ) => observed == expected,
        (
            crate::domain::BrowserTabState::ScrollPosition {
                scroll_x: observed_x,
                scroll_y: observed_y,
            },
            crate::domain::BrowserTabState::ScrollPosition {
                scroll_x: expected_x,
                scroll_y: expected_y,
            },
        ) => {
            observed_x.is_finite()
                && observed_y.is_finite()
                && expected_x.is_finite()
                && expected_y.is_finite()
                && (observed_x - expected_x).abs() <= 1.0
                && (observed_y - expected_y).abs() <= 1.0
        }
        (
            crate::domain::BrowserTabState::Navigation {
                navigation_generation: observed,
            },
            crate::domain::BrowserTabState::Navigation {
                navigation_generation: expected,
            },
        ) => *observed >= *expected,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn app_success_requires_the_prepared_signature_and_a_running_process() {
        let target = crate::application_target::ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.App".into(),
            code_digest: crate::application_target::ApplicationTarget::code_set_digest(&[
                "ab".repeat(20)
            ]),
            code_digests: vec!["ab".repeat(20)],
            signer: "TEAM".into(),
        };
        let expected = ExpectedOutcome::SignedApplication {
            target: target.clone(),
        };
        let observation = |evidence| Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::OperatingSystem,
                "test",
            ),
            summary: "signed application observation".into(),
            evidence: vec![evidence],
        };
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(Evidence::ApplicationState {
                        application: target.identifier.clone(),
                        running: true
                    })
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(Evidence::SignedApplication {
                        target: target.clone(),
                        process_id: 0
                    })
                )
                .is_err()
        );
        for altered in [
            crate::application_target::ApplicationTarget {
                bundle_path: "/tmp/Example.app".into(),
                ..target.clone()
            },
            crate::application_target::ApplicationTarget {
                code_digest: "cd".repeat(20),
                ..target.clone()
            },
            crate::application_target::ApplicationTarget {
                signer: "OTHER".into(),
                ..target.clone()
            },
        ] {
            assert!(
                Verifier
                    .verify(
                        &expected,
                        &observation(Evidence::SignedApplication {
                            target: altered,
                            process_id: 10
                        })
                    )
                    .is_err()
            );
        }
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(Evidence::SignedApplication {
                        target,
                        process_id: 10
                    })
                )
                .is_ok()
        );
    }

    #[test]
    fn application_control_verification_requires_fresh_exact_typed_readback() {
        let target = crate::application_target::ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.App".into(),
            code_digest: crate::application_target::ApplicationTarget::code_set_digest(&[
                "ab".repeat(20)
            ]),
            code_digests: vec!["ab".repeat(20)],
            signer: "TEAM".into(),
        };
        let control_id = "control-42".to_string();
        let value = crate::domain::ApplicationControlValue::Number(0.75);
        let expected = ExpectedOutcome::ApplicationControlValue {
            target: target.clone(),
            control_id: control_id.clone(),
            value: value.clone(),
        };
        let observation = |evidence| Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::OperatingSystem,
                "test",
            ),
            summary: "application control readback".into(),
            evidence: vec![evidence],
        };
        let evidence = |target, process_id, control_id, value| Evidence::ApplicationControlValue {
            target,
            process_id,
            control_id,
            value,
        };

        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(
                        target.clone(),
                        42,
                        control_id.clone(),
                        value.clone()
                    ))
                )
                .is_ok()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(
                        target.clone(),
                        0,
                        control_id.clone(),
                        value.clone()
                    ))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(
                        target.clone(),
                        42,
                        "different-control".into(),
                        value.clone()
                    ))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(
                        target.clone(),
                        42,
                        control_id.clone(),
                        crate::domain::ApplicationControlValue::Number(0.5),
                    ))
                )
                .is_err()
        );

        let stale = Observation {
            observed_at: chrono::Utc::now() - chrono::Duration::seconds(31),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::OperatingSystem,
                "test",
            ),
            summary: "stale application control readback".into(),
            evidence: vec![evidence(target, 42, control_id, value)],
        };
        assert!(Verifier.verify(&expected, &stale).is_err());
    }

    #[test]
    fn native_text_verification_requires_exact_signed_field_digest_and_cursor() {
        let target = crate::application_target::ApplicationTarget {
            platform: "macos".into(),
            bundle_path: "/Applications/Example.app".into(),
            identifier: "com.example.App".into(),
            code_digest: crate::application_target::ApplicationTarget::code_set_digest(&[
                "ab".repeat(20)
            ]),
            code_digests: vec!["ab".repeat(20)],
            signer: "TEAM".into(),
        };
        let expected = ExpectedOutcome::ApplicationTextValue {
            target: target.clone(),
            process_id: 42,
            control_id: "a".repeat(64),
            value_sha256: "b".repeat(64),
            selection_location: 7,
            selection_length: 0,
        };
        let observation = |evidence| Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::OperatingSystem,
                "test",
            ),
            summary: "text field digest readback".into(),
            evidence: vec![evidence],
        };
        let evidence = |process_id, control_id: String, value_sha256: String, cursor, selection| {
            Evidence::ApplicationTextValue {
                target: target.clone(),
                process_id,
                control_id,
                value_sha256,
                selection_location: cursor,
                selection_length: selection,
            }
        };
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(42, "a".repeat(64), "b".repeat(64), 7, 0))
                )
                .is_ok()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(43, "a".repeat(64), "b".repeat(64), 7, 0))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(42, "c".repeat(64), "b".repeat(64), 7, 0))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(42, "a".repeat(64), "c".repeat(64), 7, 0))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(42, "a".repeat(64), "b".repeat(64), 8, 0))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(evidence(42, "a".repeat(64), "b".repeat(64), 7, 1))
                )
                .is_err()
        );
    }

    #[test]
    fn browser_field_verification_requires_exact_target_selector_and_value_digest() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/form".into(),
        };
        let selector = crate::domain::ElementSelector {
            role: Some("textbox".into()),
            label: Some("Message".into()),
            automation_id: None,
            browser_selector: None,
        };
        let digest = "a".repeat(64);
        let expected = ExpectedOutcome::Condition {
            condition: Condition::BrowserFieldValue {
                target: target.clone(),
                selector: selector.clone(),
                value_sha256: digest.clone(),
            },
        };
        let observation = |target, selector, value_sha256| Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::Browser,
                "paired_browser",
            ),
            summary: "browser field digest readback".into(),
            evidence: vec![Evidence::BrowserFieldValue {
                target,
                selector,
                value_sha256,
            }],
        };
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(target.clone(), selector.clone(), digest.clone())
                )
                .is_ok()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(target.clone(), selector.clone(), "b".repeat(64))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(
                        crate::browser_target::BrowserTarget {
                            document_id: "other-document".into(),
                            ..target.clone()
                        },
                        selector.clone(),
                        digest.clone()
                    )
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(
                        target,
                        crate::domain::ElementSelector {
                            label: Some("Other".into()),
                            ..selector
                        },
                        digest
                    )
                )
                .is_err()
        );
    }

    #[test]
    fn browser_select_verification_requires_exact_target_selector_and_option_digest() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/form".into(),
        };
        let selector = crate::domain::ElementSelector {
            role: Some("combobox".into()),
            label: Some("Country".into()),
            automation_id: None,
            browser_selector: None,
        };
        let digest = "a".repeat(64);
        let expected = ExpectedOutcome::Condition {
            condition: Condition::BrowserSelectValue {
                target: target.clone(),
                selector: selector.clone(),
                option_sha256: digest.clone(),
            },
        };
        let observation = |target, selector, option_sha256| Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::Browser,
                "paired_browser",
            ),
            summary: "browser dropdown digest readback".into(),
            evidence: vec![Evidence::BrowserSelectValue {
                target,
                selector,
                option_sha256,
            }],
        };
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(target.clone(), selector.clone(), digest.clone())
                )
                .is_ok()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(target.clone(), selector.clone(), "b".repeat(64))
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(
                        crate::browser_target::BrowserTarget {
                            document_id: "other-document".into(),
                            ..target.clone()
                        },
                        selector.clone(),
                        digest.clone()
                    )
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(
                        target,
                        crate::domain::ElementSelector {
                            label: Some("Other".into()),
                            ..selector
                        },
                        digest
                    )
                )
                .is_err()
        );
    }

    #[test]
    fn browser_link_outcome_uses_only_the_prepared_same_origin_destination() {
        let task_id = uuid::Uuid::new_v4();
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/start".into(),
        };
        let mut proposal = ActionProposal {
            id: uuid::Uuid::new_v4(),
            task_id,
            action: Action::FollowBrowserLink {
                selector: crate::domain::ElementSelector {
                    role: Some("link".into()),
                    label: Some("Application deadline".into()),
                    automation_id: None,
                    browser_selector: None,
                },
            },
            expected_outcome: ExpectedOutcome::Condition {
                condition: Condition::UrlEquals {
                    url: "https://forged.example/".into(),
                },
            },
            target_resource: target.origin.clone(),
            provenance: crate::domain::Provenance::model(Vec::new()),
            metadata: std::collections::BTreeMap::from([
                (
                    "browser_target".into(),
                    serde_json::to_string(&target).unwrap(),
                ),
                (
                    "browser_link_url".into(),
                    "https://example.com/deadlines".into(),
                ),
            ]),
        };
        bind_required_outcome(&mut proposal).unwrap();
        assert_eq!(
            proposal.expected_outcome,
            ExpectedOutcome::Condition {
                condition: Condition::UrlEquals {
                    url: "https://example.com/deadlines".into(),
                },
            }
        );

        proposal
            .metadata
            .insert("browser_link_url".into(), "https://other.example/".into());
        assert!(bind_required_outcome(&mut proposal).is_err());
    }

    #[test]
    fn activation_verification_requires_the_prepared_document_selector_and_visibility() {
        let target = crate::browser_target::BrowserTarget {
            tab_id: 7,
            window_id: 4,
            frame_id: 0,
            document_id: "document-1".into(),
            navigation_generation: 1,
            origin: "https://example.com".into(),
            url: "https://example.com/editor".into(),
        };
        let selector = crate::domain::ElementSelector {
            role: Some("dialog".into()),
            label: Some("Settings".into()),
            automation_id: None,
            browser_selector: None,
        };
        let expected = ExpectedOutcome::Condition {
            condition: Condition::BrowserElementVisibility {
                target: target.clone(),
                selector: selector.clone(),
                visible: true,
            },
        };
        let observation = |target, selector, visible| Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::Browser,
                "paired_browser",
            ),
            summary: "Independent visibility readback".into(),
            evidence: vec![Evidence::BrowserElementVisibility {
                target,
                selector,
                visible,
            }],
        };
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(target.clone(), selector.clone(), true)
                )
                .is_ok()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(target.clone(), selector.clone(), false)
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(
                        crate::browser_target::BrowserTarget {
                            document_id: "replacement".into(),
                            ..target.clone()
                        },
                        selector.clone(),
                        true
                    )
                )
                .is_err()
        );
        assert!(
            Verifier
                .verify(
                    &expected,
                    &observation(
                        target,
                        crate::domain::ElementSelector {
                            label: Some("Other".into()),
                            ..selector
                        },
                        true
                    )
                )
                .is_err()
        );
    }

    #[test]
    fn stale_url_dispatch_hint_cannot_weaken_tab_verification() {
        let target = crate::preparation::tests::target();
        let url = "https://www.google.com/search?q=youtube".to_owned();
        let binding_id = uuid::Uuid::new_v4().to_string();
        let mut proposal = ActionProposal {
            id: uuid::Uuid::new_v4(),
            task_id: uuid::Uuid::new_v4(),
            action: Action::OpenBrowserTab {
                application: target.identifier.clone(),
                url: url.clone(),
                new_window: false,
            },
            expected_outcome: ExpectedOutcome::UserAnswered,
            target_resource: target.identifier.clone(),
            provenance: crate::domain::Provenance::user(),
            metadata: std::collections::BTreeMap::from([
                (
                    "application_target".into(),
                    serde_json::to_string(&target).unwrap(),
                ),
                (
                    "browser_tab_verification_mode".into(),
                    "url_dispatch".into(),
                ),
            ]),
        };
        bind_required_outcome(&mut proposal).unwrap();
        let expected = ExpectedOutcome::OpenedBrowserTab {
            target: target.clone(),
            url: url.clone(),
            new_window: false,
        };
        assert_eq!(proposal.expected_outcome, expected);
        let legacy_dispatch_outcome = ExpectedOutcome::BrowserUrlDispatched {
            target: target.clone(),
            url: url.clone(),
        };
        let observation = Observation {
            observed_at: chrono::Utc::now(),
            provenance: crate::domain::Provenance::external(
                crate::domain::ProvenanceSource::OperatingSystem,
                "signed_browser_url_dispatch",
            ),
            summary: "Sage sent the URL to Chrome, but could not verify that a new selected tab opened. Check Chrome before retrying.".into(),
            evidence: vec![Evidence::BrowserUrlDispatched {
                target: target.clone(),
                process_id: 123,
                requested_url: url.clone(),
                binding_id: binding_id.clone(),
                dispatch_ms: 4,
            }],
        };
        assert!(matches!(
            Verifier.verify(&legacy_dispatch_outcome, &observation),
            Err(CoreError::VerificationFailed(message))
                if message.contains("could not verify that a new selected tab opened")
        ));
        assert!(
            Verifier
                .verify(
                    &ExpectedOutcome::OpenedBrowserTab {
                        target: target.clone(),
                        url: url.clone(),
                        new_window: false,
                    },
                    &observation,
                )
                .is_err(),
            "URL dispatch alone must not claim an independently inspected tab"
        );
        let wrong_url = Observation {
            evidence: vec![Evidence::BrowserUrlDispatched {
                target,
                process_id: 123,
                requested_url: "https://www.google.com/search?q=wrong".into(),
                binding_id,
                dispatch_ms: 4,
            }],
            ..observation
        };
        assert!(
            Verifier
                .verify(&legacy_dispatch_outcome, &wrong_url)
                .is_err()
        );
    }
}
