//! Durable identities for accepted interactive commands. Transport replay
//! protection and effect idempotency are separate from command deduplication.
use prost::Message;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::storage::LocalStore;
use crate::{CoreError, CoreResult};

#[derive(Debug, Clone)]
pub(crate) struct SubmissionKey {
    pub id: Uuid,
    pub digest: String,
}

impl SubmissionKey {
    pub(crate) fn for_setup_cancellation(
        command: &sage_protocol::sage::ipc::v2::WorldModelCommand,
    ) -> CoreResult<Self> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Cancellation {
            submission_digest: String,
        }
        let id = Uuid::parse_str(&command.id)
            .map_err(|_| CoreError::Protocol("Invalid setup submission identity".into()))?;
        if id.get_version() != Some(uuid::Version::Random)
            || id.to_string() != command.id
            || command.json.len() > 128
            || command.upnp_renderer_observation_target.is_some()
        {
            return Err(CoreError::Protocol(
                "Invalid setup cancellation binding".into(),
            ));
        }
        let cancellation: Cancellation = serde_json::from_str(&command.json)?;
        let digest = cancellation.submission_digest;
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(CoreError::Protocol(
                "Invalid setup submission digest".into(),
            ));
        }
        Ok(Self { id, digest })
    }

    pub fn for_request(
        id: &str,
        request: &sage_protocol::sage::ipc::v2::SubmitTask,
    ) -> CoreResult<Self> {
        let id = Uuid::parse_str(id).map_err(|_| {
            CoreError::Protocol("Submission requires a UUID request identity".into())
        })?;
        let mut digest = Sha256::new();
        digest.update(b"sage:interactive-submit:v1\0");
        digest.update(request.encode_to_vec());
        Ok(Self {
            id,
            digest: format!("{:x}", digest.finalize()),
        })
    }

    /// Bind a world-model execution command to its inner request identity.
    /// The request envelope already rejects replayed UI ids; this durable key
    /// makes retries after reconnect return the accepted task instead of
    /// dispatching a second copy.
    pub fn for_world_model(id: &str, operation: &str, json: &str) -> CoreResult<Self> {
        let id = Uuid::parse_str(id).map_err(|_| {
            CoreError::Protocol("World-model execution requires a UUID request identity".into())
        })?;
        if operation.len() > 64 || json.len() > 64 * 1024 {
            return Err(CoreError::Protocol(
                "World-model execution request exceeds its bound".into(),
            ));
        }
        let mut digest = Sha256::new();
        digest.update(b"sage:world-model-execution:v1\0");
        digest.update(operation.as_bytes());
        digest.update([0]);
        digest.update(json.as_bytes());
        Ok(Self {
            id,
            digest: format!("{:x}", digest.finalize()),
        })
    }
}

impl LocalStore {
    /// A fence is retained even if the original SubmitTask never arrived. A
    /// delayed frame therefore cannot start a check after cancellation was saved.
    pub(crate) fn setup_submission_cancelled(&self, key: &SubmissionKey) -> CoreResult<bool> {
        let digest: Option<String> = self.with_connection(|db| {
            Ok(db.query_row("SELECT payload_digest FROM cancelled_setup_submissions WHERE principal='local-user' AND request_id=?1", [key.id.to_string()], |row| row.get(0)).optional()?)
        })?;
        match digest {
            Some(digest) if digest == key.digest => Ok(true),
            Some(_) => Err(CoreError::Protocol(
                "The cancelled request identity belongs to different content".into(),
            )),
            None => Ok(false),
        }
    }

    /// Caller serializes this transaction with interactive admission. The scope
    /// Stop and the cancellation fence commit together, including crash recovery.
    pub(crate) fn cancel_setup_submission(&self, key: &SubmissionKey) -> CoreResult<Option<Uuid>> {
        self.with_connection(|db| {
            let tx = db.transaction()?;
            let prior: Option<String> = tx.query_row("SELECT payload_digest FROM cancelled_setup_submissions WHERE principal='local-user' AND request_id=?1", [key.id.to_string()], |row| row.get(0)).optional()?;
            if prior.as_ref().is_some_and(|digest| digest != &key.digest) {
                return Err(CoreError::Protocol("The cancelled request identity belongs to different content".into()).into());
            }
            let accepted: Option<(String, String, String)> = tx.query_row(
                "SELECT payload_digest,task_id,task_json FROM command_inbox JOIN tasks ON tasks.id=command_inbox.task_id WHERE principal='local-user' AND request_id=?1",
                [key.id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?;
            let task_id = if let Some((digest, id, json)) = accepted {
                if digest != key.digest { return Err(CoreError::Protocol("The request identity belongs to different content".into()).into()); }
                let task: crate::domain::Task = serde_json::from_str(&json)?;
                if !task.is_setup_check() { return Err(CoreError::InvalidAction("Only setup checks can use submission cancellation".into()).into()); }
                let id: Uuid = id.parse()?;
                if id != task.id { return Err(CoreError::Storage("Mismatched accepted task identity".into()).into()); }
                tx.execute("INSERT INTO control_scopes(id,stopped_at) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET stopped_at=COALESCE(stopped_at,excluded.stopped_at)", params![task.control_scope().to_string(), chrono::Utc::now().to_rfc3339()])?;
                Some(id)
            } else {
                if prior.is_none() {
                    let orphans: u32 = tx.query_row("SELECT COUNT(*) FROM cancelled_setup_submissions c WHERE NOT EXISTS(SELECT 1 FROM command_inbox i WHERE i.principal=c.principal AND i.request_id=c.request_id)", [], |row| row.get(0))?;
                    if orphans >= 16_384 { return Err(CoreError::Busy("Setup cancellation history is full; pending cancellations must remain queued".into()).into()); }
                }
                None
            };
            tx.execute("INSERT OR IGNORE INTO cancelled_setup_submissions(principal,request_id,payload_digest,cancelled_at) VALUES('local-user',?1,?2,?3)", params![key.id.to_string(), key.digest, chrono::Utc::now().to_rfc3339()])?;
            if prior.is_none() {
                crate::storage::write_audit(&tx, task_id, None, "setup_submission_cancelled", &serde_json::json!({"request_id":key.id,"submission_digest":key.digest,"stop_recorded":true}))?;
            }
            tx.commit()?;
            Ok(task_id)
        })
    }

    pub(crate) fn accepted_submission(&self, key: &SubmissionKey) -> CoreResult<Option<Uuid>> {
        let prior: Option<(String, String)> = self.with_connection(|db| {
            Ok(db.query_row(
                "SELECT payload_digest,task_id FROM command_inbox WHERE principal='local-user' AND request_id=?1",
                params![key.id.to_string()], |row| Ok((row.get(0)?,row.get(1)?))).optional()?)
        })?;
        match prior {
            Some((digest, task)) if digest == key.digest => {
                Ok(Some(task.parse().map_err(|_| {
                    CoreError::Storage("Invalid accepted task identity".into())
                })?))
            }
            Some(_) => Err(CoreError::Protocol(
                "The request identity was already used for different content".into(),
            )),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Provenance, Task};
    use crate::events::{CoreEvent, CoreEventKind};
    use crate::knowledge::Message;
    use crate::secrets::SecretBytes;
    use prost::Message as _;

    fn records(conversation: Uuid) -> (Task, Message, CoreEvent) {
        let mut task = Task::new("Accept one durable request");
        task.conversation_id = Some(conversation);
        task.message_id = Some(Uuid::new_v4());
        let message = Message {
            id: task.message_id.unwrap(),
            conversation_id: conversation,
            task_id: Some(task.id),
            role: "user".into(),
            content: task.request.clone(),
            provenance: Provenance::user(),
            created_at: task.created_at,
        };
        let event = CoreEvent::new(Some(task.id), CoreEventKind::TaskStarted);
        (task, message, event)
    }

    #[test]
    fn setup_submission_hash_has_a_cross_language_fixture() {
        let request = sage_protocol::sage::ipc::v2::SubmitTask {
            source: sage_protocol::sage::ipc::v2::InputSource::Typed as i32,
            model_connection_check: true,
            expected_model_revision: 3,
            ..Default::default()
        };
        assert_eq!(request.encode_to_vec(), [0x10, 1, 0x48, 1, 0x50, 3]);
        let key = SubmissionKey::for_request(&Uuid::new_v4().to_string(), &request).unwrap();
        assert_eq!(
            key.digest,
            "856e3e7aa1c3edf1b607bd2d94c54314f6f0caed21ef5ea86ecb4882db245149"
        );
        let folder = sage_protocol::sage::ipc::v2::SubmitTask {
            source: sage_protocol::sage::ipc::v2::InputSource::Typed as i32,
            setup_folder_check: true,
            resources: vec![sage_protocol::sage::ipc::v2::ResourceScope {
                root: "/tmp/Sage checks/é".into(),
                effects: vec![sage_protocol::sage::ipc::v2::ResourceEffect::Read as i32],
            }],
            ..Default::default()
        };
        assert_eq!(
            folder
                .encode_to_vec()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "100122180a132f746d702f5361676520636865636b732fc3a91201015801"
        );
        assert_eq!(
            SubmissionKey::for_request(&Uuid::new_v4().to_string(), &folder)
                .unwrap()
                .digest,
            "97edd20a8b2b1f654afd0a849ae6ec8050c1a4747108f0ed717beb2107e5e670"
        );
    }

    #[test]
    fn setup_cancellation_fences_survive_reopening_and_cannot_cancel_ordinary_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let secret = SecretBytes::new(vec![19; 32]);
        let store = LocalStore::open_encrypted(&path, &secret).unwrap();
        store.migrate_knowledge().unwrap();
        let conversation = store.ensure_conversation(None, "fixture").unwrap();
        let make_key = || SubmissionKey {
            id: Uuid::new_v4(),
            digest: "a".repeat(64),
        };
        let before = make_key();
        assert_eq!(store.cancel_setup_submission(&before).unwrap(), None);
        assert_eq!(store.cancel_setup_submission(&before).unwrap(), None);
        let changed = SubmissionKey {
            digest: "b".repeat(64),
            ..before.clone()
        };
        assert!(store.cancel_setup_submission(&changed).is_err());
        assert!(store.setup_submission_cancelled(&changed).is_err());
        let (mut late, message, event) = records(conversation.id);
        late.setup_folder_check = true;
        assert!(
            store
                .accept_task(&mut late, &message, &event, Some(&before))
                .is_err()
        );
        assert!(store.load_tasks(true).unwrap().is_empty());

        let after = make_key();
        let (mut accepted, message, event) = records(conversation.id);
        accepted.setup_folder_check = true;
        store
            .accept_task(&mut accepted, &message, &event, Some(&after))
            .unwrap();
        assert_eq!(
            store.cancel_setup_submission(&after).unwrap(),
            Some(accepted.id)
        );
        assert!(
            store
                .control_scope_stopped(accepted.control_scope())
                .unwrap()
        );
        let ordinary_key = make_key();
        let (mut ordinary, message, event) = records(conversation.id);
        store
            .accept_task(&mut ordinary, &message, &event, Some(&ordinary_key))
            .unwrap();
        assert!(store.cancel_setup_submission(&ordinary_key).is_err());
        assert!(
            !store
                .control_scope_stopped(ordinary.control_scope())
                .unwrap()
        );
        assert!(!store.setup_submission_cancelled(&ordinary_key).unwrap());
        drop(store);
        let reopened = LocalStore::open_encrypted(&path, &secret).unwrap();
        for key in [before, after] {
            assert!(reopened.setup_submission_cancelled(&key).unwrap());
        }
        assert!(
            reopened
                .control_scope_stopped(accepted.control_scope())
                .unwrap()
        );
    }

    #[test]
    fn setup_cancellation_accepts_only_exact_bounded_bindings() {
        use sage_protocol::sage::ipc::v2::WorldModelCommand;
        let valid = WorldModelCommand {
            operation: "cancel_setup_check".into(),
            id: Uuid::new_v4().to_string(),
            json: serde_json::json!({"submission_digest":"a".repeat(64)}).to_string(),
            ..Default::default()
        };
        assert!(SubmissionKey::for_setup_cancellation(&valid).is_ok());
        for command in [
            WorldModelCommand {
                id: Uuid::nil().to_string(),
                ..valid.clone()
            },
            WorldModelCommand {
                id: valid.id.to_uppercase(),
                ..valid.clone()
            },
            WorldModelCommand {
                json: serde_json::json!({"submission_digest":"A".repeat(64)}).to_string(),
                ..valid.clone()
            },
            WorldModelCommand {
                json:
                    serde_json::json!({"submission_digest":"a".repeat(64),"text":"run something"})
                        .to_string(),
                ..valid.clone()
            },
            WorldModelCommand {
                json: " ".repeat(129),
                ..valid.clone()
            },
            WorldModelCommand {
                upnp_renderer_observation_target: Some(Default::default()),
                ..valid.clone()
            },
        ] {
            assert!(SubmissionKey::for_setup_cancellation(&command).is_err());
        }
    }

    #[test]
    fn acceptance_is_atomic_and_receipts_survive_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let secret = SecretBytes::new(vec![17; 32]);
        let store = LocalStore::open_encrypted(&path, &secret).unwrap();
        store.migrate_knowledge().unwrap();
        let conversation = store.ensure_conversation(None, "fixture").unwrap();
        let key = SubmissionKey::for_request(
            &Uuid::new_v4().to_string(),
            &sage_protocol::sage::ipc::v2::SubmitTask {
                text: "fixture".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let (mut first, message, event) = records(conversation.id);
        store
            .accept_task(&mut first, &message, &event, Some(&key))
            .unwrap();

        // Force a failure at the final INSERT, after the task, user message,
        // conversation link and event have all been written in the transaction.
        let (mut second, message, event) = records(conversation.id);
        assert!(
            store
                .accept_task(&mut second, &message, &event, Some(&key))
                .is_err()
        );
        store
            .with_connection(|db| {
                for table in [
                    "tasks",
                    "messages",
                    "conversation_tasks",
                    "events",
                    "command_inbox",
                ] {
                    let count: i64 =
                        db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                            row.get(0)
                        })?;
                    assert_eq!(count, 1, "partial acceptance leaked into {table}");
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(store.accepted_submission(&key).unwrap(), Some(first.id));
        let changed = SubmissionKey {
            id: key.id,
            digest: "different payload".into(),
        };
        assert!(matches!(
            store.accepted_submission(&changed),
            Err(CoreError::Protocol(_))
        ));
        drop(store);

        let reopened = LocalStore::open_encrypted(&path, &secret).unwrap();
        assert_eq!(reopened.accepted_submission(&key).unwrap(), Some(first.id));
    }
}
