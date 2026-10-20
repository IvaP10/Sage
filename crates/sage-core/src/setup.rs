//! Explicit component checks. These observations never grant execution access.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::domain::Task;
use crate::error::{CoreError, CoreResult};
use crate::model::{ModelProvider, PlanningContext};

pub const MODEL_CHECK_TITLE: &str = "Check model connection";
pub const MODEL_CHECK_SUCCESS: &str = "Model connection checked.";
pub const FOLDER_CHECK_TITLE: &str = "Check folder access";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConnectionCheck {
    pub revision: u64,
    pub provider_sha256: String,
}

pub(crate) fn provider_fingerprint(provider: &dyn ModelProvider) -> CoreResult<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            provider.descriptor(),
            provider.data_destination()?,
        ))?)
    ))
}

pub(crate) fn challenge(task_id: Uuid) -> String {
    format!("sage-connection-check-{}", task_id.simple())
}

pub(crate) fn model_context(task: &Task) -> CoreResult<PlanningContext> {
    if task.model_connection_check.is_none()
        || !task.actions.is_empty()
        || !task.tool_results.is_empty()
        || task.background
        || task.workflow_run
        || task
            .contract
            .as_ref()
            .is_none_or(|contract| !contract.resources.is_empty())
    {
        return Err(CoreError::InvalidAction(
            "The model check is not an isolated answer-only task".into(),
        ));
    }
    Ok(PlanningContext {
        task_id: task.id,
        user_request: format!("Connection check. Reply with exactly this text and nothing else: {}", challenge(task.id)),
        current_state: serde_json::json!({"connection_check":true,"remaining_steps":0}),
        available_tools: Vec::new(),
        trusted_constraints: vec!["This is a connection check. Return one answer containing the requested test text. No tool actions are allowed.".into()],
        untrusted_context: Vec::new(),
    })
}

pub(crate) fn checked_answer(task_id: Uuid, answer: &str) -> CoreResult<String> {
    if answer.trim() != challenge(task_id) {
        return Err(CoreError::Model("The service responded, but its answer did not pass the connection check. Review the model and service settings.".into()));
    }
    Ok(MODEL_CHECK_SUCCESS.into())
}

pub(crate) fn validate_submission(
    submit: &sage_protocol::sage::ipc::v2::SubmitTask,
) -> CoreResult<()> {
    if submit.model_connection_check && submit.setup_folder_check {
        return Err(CoreError::Protocol(
            "Choose one setup check at a time".into(),
        ));
    }
    if submit.setup_folder_check
        && (!submit.text.is_empty()
            || !submit.conversation_id.is_empty()
            || submit.resources.len() != 1
            || submit.resources[0].effects
                != [sage_protocol::sage::ipc::v2::ResourceEffect::Read as i32]
            || !submit.supersedes_task_id.is_empty()
            || !submit.voice_stream_id.is_empty()
            || submit.streamed_prefix
            || submit.finalize_stream
            || submit.expected_model_revision != 0
            || submit.source != sage_protocol::sage::ipc::v2::InputSource::Typed as i32)
    {
        return Err(CoreError::Protocol(
            "A folder check needs exactly one explicit read-only folder".into(),
        ));
    }
    if submit.model_connection_check {
        if !submit.text.is_empty()
            || !submit.conversation_id.is_empty()
            || !submit.resources.is_empty()
            || !submit.supersedes_task_id.is_empty()
            || !submit.voice_stream_id.is_empty()
            || submit.streamed_prefix
            || submit.finalize_stream
            || submit.source != sage_protocol::sage::ipc::v2::InputSource::Typed as i32
        {
            return Err(CoreError::Protocol(
                "A model check cannot carry user context, folders, a conversation or voice state"
                    .into(),
            ));
        }
    } else if submit.expected_model_revision != 0 {
        return Err(CoreError::Protocol(
            "A model check revision requires the explicit check operation".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sage_protocol::sage::ipc::v2 as wire;

    #[test]
    fn setup_check_wire_inputs_refuse_user_context_and_mixed_authority() {
        let model = wire::SubmitTask {
            model_connection_check: true,
            expected_model_revision: 3,
            source: wire::InputSource::Typed as i32,
            ..Default::default()
        };
        assert!(validate_submission(&model).is_ok());
        for invalid in [
            wire::SubmitTask {
                text: "private message".into(),
                ..model.clone()
            },
            wire::SubmitTask {
                conversation_id: Uuid::new_v4().to_string(),
                ..model.clone()
            },
            wire::SubmitTask {
                resources: vec![wire::ResourceScope {
                    root: "/tmp".into(),
                    effects: vec![wire::ResourceEffect::Read as i32],
                }],
                ..model.clone()
            },
            wire::SubmitTask {
                supersedes_task_id: Uuid::new_v4().to_string(),
                ..model.clone()
            },
            wire::SubmitTask {
                voice_stream_id: Uuid::new_v4().to_string(),
                ..model.clone()
            },
            wire::SubmitTask {
                streamed_prefix: true,
                ..model.clone()
            },
            wire::SubmitTask {
                finalize_stream: true,
                ..model.clone()
            },
            wire::SubmitTask {
                source: wire::InputSource::Voice as i32,
                ..model.clone()
            },
            wire::SubmitTask {
                source: 0,
                ..model.clone()
            },
            wire::SubmitTask {
                setup_folder_check: true,
                ..model.clone()
            },
            wire::SubmitTask {
                model_connection_check: false,
                ..model.clone()
            },
        ] {
            assert!(validate_submission(&invalid).is_err(), "{invalid:?}");
        }
        let folder = wire::SubmitTask {
            setup_folder_check: true,
            source: wire::InputSource::Typed as i32,
            resources: vec![wire::ResourceScope {
                root: "/tmp".into(),
                effects: vec![wire::ResourceEffect::Read as i32],
            }],
            ..Default::default()
        };
        assert!(validate_submission(&folder).is_ok());
        for invalid in [
            wire::SubmitTask {
                text: "private message".into(),
                ..folder.clone()
            },
            wire::SubmitTask {
                conversation_id: Uuid::new_v4().to_string(),
                ..folder.clone()
            },
            wire::SubmitTask {
                resources: vec![],
                ..folder.clone()
            },
            wire::SubmitTask {
                resources: vec![folder.resources[0].clone(), folder.resources[0].clone()],
                ..folder.clone()
            },
            wire::SubmitTask {
                resources: vec![wire::ResourceScope {
                    effects: vec![
                        wire::ResourceEffect::Read as i32,
                        wire::ResourceEffect::Create as i32,
                    ],
                    ..folder.resources[0].clone()
                }],
                ..folder.clone()
            },
            wire::SubmitTask {
                expected_model_revision: 1,
                ..folder.clone()
            },
            wire::SubmitTask {
                voice_stream_id: Uuid::new_v4().to_string(),
                ..folder.clone()
            },
            wire::SubmitTask {
                finalize_stream: true,
                ..folder.clone()
            },
            wire::SubmitTask {
                source: wire::InputSource::Automation as i32,
                ..folder.clone()
            },
        ] {
            assert!(validate_submission(&invalid).is_err(), "{invalid:?}");
        }
        assert!(validate_submission(&wire::SubmitTask::default()).is_ok());
    }

    #[test]
    fn setup_model_context_and_domain_graph_boundaries_are_closed() {
        let mut task = Task::new(MODEL_CHECK_TITLE);
        task.model_connection_check = Some(ModelConnectionCheck {
            revision: 0,
            provider_sha256: "a".repeat(64),
        });
        task.contract = Some(crate::contracts::RunContract::local(task.id));
        assert!(model_context(&task).is_ok());
        assert!(
            task.install_plan(crate::domain::ActionGraph {
                goal: "tools".into(),
                nodes: vec![]
            })
            .is_err()
        );
        assert!(
            task.append_plan(crate::domain::ActionGraph {
                goal: "tools".into(),
                nodes: vec![]
            })
            .is_err()
        );
        task.background = true;
        assert!(model_context(&task).is_err());
        task.background = false;
        task.workflow_run = true;
        assert!(model_context(&task).is_err());
        task.workflow_run = false;
        task.contract
            .as_mut()
            .unwrap()
            .resources
            .push(crate::contracts::ResourceScope {
                root: "/tmp".into(),
                effects: std::collections::BTreeSet::from([crate::contracts::Effect::Read]),
            });
        assert!(model_context(&task).is_err());
        assert!(checked_answer(task.id, "not the challenge").is_err());
        assert_eq!(
            checked_answer(task.id, &format!(" {}\n", challenge(task.id))).unwrap(),
            MODEL_CHECK_SUCCESS
        );
    }
}
