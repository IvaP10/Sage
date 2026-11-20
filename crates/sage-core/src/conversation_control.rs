//! Reviewed conversation lookup and metadata changes. Optional message matching
//! returns metadata only; neither titles nor matches grant task authority.
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::capability::{CapabilityGrant, CapabilityOperation, CapabilityResource};
use crate::domain::{Action, ActionProposal, Provenance, ProvenanceSource};
use crate::execution::ExecutionReceipt;
use crate::observation::{Evidence, Observation, Observer};
use crate::storage::LocalStore;
use crate::{CoreError, CoreResult};

const ANCHOR: &str = "conversation_before";
const MAX_RESULTS: u32 = 10;

pub(crate) fn migrate_search_index(store: &LocalStore) -> CoreResult<()> {
    store.with_connection(|db| {
        let migrated: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version=20)",
            [], |row| row.get(0),
        )?;
        if migrated { return Ok(()); }
        let tx = db.transaction()?;
        tx.execute_batch(r#"
            CREATE VIRTUAL TABLE IF NOT EXISTS conversation_message_fts USING fts5(
                message_id UNINDEXED, content, tokenize='unicode61 remove_diacritics 0'
            );
            CREATE TRIGGER conversation_message_index_insert AFTER INSERT ON messages BEGIN
                INSERT INTO conversation_message_fts(message_id,content)
                    SELECT new.id,new.content WHERE NOT EXISTS(
                        SELECT 1 FROM excluded_context_messages WHERE message_id=new.id);
            END;
            CREATE TRIGGER conversation_message_index_update AFTER UPDATE OF content ON messages BEGIN
                DELETE FROM conversation_message_fts WHERE message_id=old.id;
                INSERT INTO conversation_message_fts(message_id,content)
                    SELECT new.id,new.content WHERE NOT EXISTS(
                        SELECT 1 FROM excluded_context_messages WHERE message_id=new.id);
            END;
            CREATE TRIGGER conversation_message_index_delete AFTER DELETE ON messages BEGIN
                DELETE FROM conversation_message_fts WHERE message_id=old.id;
            END;
            CREATE TRIGGER conversation_message_index_exclude AFTER INSERT ON excluded_context_messages BEGIN
                DELETE FROM conversation_message_fts WHERE message_id=new.message_id;
            END;
            CREATE TRIGGER conversation_message_index_restore AFTER DELETE ON excluded_context_messages BEGIN
                INSERT INTO conversation_message_fts(message_id,content)
                    SELECT id,content FROM messages WHERE id=old.message_id;
            END;
            DELETE FROM conversation_message_fts;
            INSERT INTO conversation_message_fts(message_id,content)
                SELECT id,content FROM messages WHERE NOT EXISTS(
                    SELECT 1 FROM excluded_context_messages WHERE message_id=messages.id);
            INSERT INTO schema_migrations(version,applied_at) VALUES(20,CURRENT_TIMESTAMP);
        "#)?;
        tx.commit()?;
        Ok(())
    })
}

// Quote every token. User input cannot supply FTS operators, column selectors
// or expressions. All words must occur in one eligible message.
fn message_query(query: &str) -> Option<String> {
    let tokens = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| format!("\"{word}\""))
        .collect::<Vec<_>>();
    (!tokens.is_empty()).then(|| tokens.join(" AND "))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationState {
    pub id: Uuid,
    pub title: String,
    pub pinned: bool,
    pub archived: bool,
}

impl ConversationState {
    pub fn digest(&self) -> CoreResult<String> {
        hash(self)
    }

    fn patched(&self, action: &Action) -> CoreResult<Self> {
        let Action::UpdateConversation {
            id,
            expected_digest,
            title,
            pinned,
            archived,
        } = action
        else {
            return Err(invalid("Expected a conversation update"));
        };
        validate(action)?;
        if *id != self.id || *expected_digest != self.digest()? {
            return Err(CoreError::ApprovalRejected(
                "This conversation changed. Search again and review a fresh update.".into(),
            ));
        }
        Ok(Self {
            id: self.id,
            title: title.clone().unwrap_or_else(|| self.title.clone()),
            pinned: pinned.unwrap_or(self.pinned),
            archived: archived.unwrap_or(self.archived),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchCursor {
    query_digest: String,
    after_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchMatch {
    pub conversation: ConversationState,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchPage {
    pub matches: Vec<SearchMatch>,
    pub complete: bool,
    pub next_cursor: Option<String>,
}

fn invalid(message: &str) -> CoreError {
    CoreError::InvalidAction(message.into())
}

pub(crate) fn hash(value: &impl Serialize) -> CoreResult<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

pub(crate) fn is_control(action: &Action) -> bool {
    matches!(
        action,
        Action::SearchConversations { .. } | Action::UpdateConversation { .. }
    )
}

pub(crate) fn resource_key(action: &Action) -> CoreResult<String> {
    match action {
        Action::SearchConversations { .. } => Ok("conversations".into()),
        Action::UpdateConversation { id, .. } => Ok(format!("conversation:{id}")),
        _ => Err(invalid("Expected a conversation operation")),
    }
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let valid = match action {
        Action::SearchConversations {
            query,
            max_results,
            cursor,
            ..
        } => {
            query.len() <= 256
                && !query.chars().any(char::is_control)
                && (1..=MAX_RESULTS).contains(max_results)
                && cursor.as_ref().is_none_or(|cursor| {
                    cursor.len() <= 256
                        && serde_json::from_str::<SearchCursor>(cursor).is_ok_and(|cursor| {
                            !cursor.after_id.is_nil()
                                && crate::features::valid_lower_hex_digest(&cursor.query_digest)
                        })
                })
        }
        Action::UpdateConversation {
            id,
            expected_digest,
            title,
            pinned,
            archived,
        } => {
            !id.is_nil()
                && crate::features::valid_lower_hex_digest(expected_digest)
                && (title.is_some() || pinned.is_some() || archived.is_some())
                && title.as_ref().is_none_or(|title| {
                    !title.trim().is_empty()
                        && title.len() <= 512
                        && !title.chars().any(char::is_control)
                        && crate::redaction::redact_for_persistence(title) == *title
                })
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(
            "Conversation operation has invalid or unbounded arguments",
        ))
    }
}

pub(crate) fn read_state(db: &rusqlite::Connection, id: Uuid) -> CoreResult<ConversationState> {
    db.query_row(
        "SELECT id,title,pinned,archived FROM conversations WHERE id=?1",
        params![id.to_string()],
        state_row,
    )
    .optional()?
    .ok_or_else(|| invalid("Conversation not found"))
}

fn state_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationState> {
    let id: String = row.get(0)?;
    Ok(ConversationState {
        id: Uuid::parse_str(&id).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        title: row.get(1)?,
        pinned: row.get(2)?,
        archived: row.get(3)?,
    })
}

impl LocalStore {
    pub(crate) fn conversation_state(&self, id: Uuid) -> CoreResult<ConversationState> {
        self.with_connection(|db| Ok(read_state(db, id)?))
    }

    pub(crate) fn search_conversation_metadata(&self, action: &Action) -> CoreResult<SearchPage> {
        validate(action)?;
        let Action::SearchConversations {
            query,
            include_messages,
            archived,
            max_results,
            cursor,
        } = action
        else {
            return Err(invalid("Expected a conversation search"));
        };
        let query_digest = hash(&(query, archived, include_messages))?;
        let after_id = cursor
            .as_ref()
            .map(|cursor| -> CoreResult<Uuid> {
                let cursor: SearchCursor = serde_json::from_str(cursor)?;
                if cursor.query_digest != query_digest || cursor.after_id.is_nil() {
                    return Err(invalid("Conversation cursor belongs to a different search"));
                }
                Ok(cursor.after_id)
            })
            .transpose()?;
        self.with_connection(|db| {
            // Query every retained row before applying the page bound. The
            // sidebar's last-200 limit is not a search/retention boundary.
            // IDs provide stable pagination independent of chat activity.
            let terms = if *include_messages {message_query(query)} else {None};
            let predicate = if terms.is_some() {
                "instr(lower(title),lower(?1))>0 OR id IN (
                    SELECT messages.conversation_id FROM conversation_message_fts
                    JOIN messages ON messages.id=conversation_message_fts.message_id
                    WHERE conversation_message_fts MATCH ?5 AND NOT EXISTS(
                        SELECT 1 FROM excluded_context_messages WHERE message_id=messages.id))"
            } else {
                "instr(lower(title),lower(?1))>0"
            };
            let mut statement = db.prepare(&format!(
                "SELECT id,title,pinned,archived FROM conversations
                 WHERE ({predicate})
                   AND (?2 IS NULL OR archived=?2) AND (?3 IS NULL OR id>?3)
                 ORDER BY id LIMIT ?4"
            ))?;
            let mut values = vec![
                rusqlite::types::Value::Text(query.clone()),
                archived.map(|value|rusqlite::types::Value::Integer(i64::from(value))).unwrap_or(rusqlite::types::Value::Null),
                after_id.map(|id|rusqlite::types::Value::Text(id.to_string())).unwrap_or(rusqlite::types::Value::Null),
                rusqlite::types::Value::Integer(i64::from(*max_results)+1),
            ];
            if let Some(terms)=terms {values.push(rusqlite::types::Value::Text(terms));}
            let mut rows = statement.query_map(rusqlite::params_from_iter(values), state_row)?
                .collect::<Result<Vec<_>, _>>()?;
            let complete = rows.len() <= *max_results as usize;
            rows.truncate(*max_results as usize);
            let next_cursor = if complete { None } else {
                Some(serde_json::to_string(&SearchCursor {
                    query_digest, after_id: rows.last().expect("nonempty bounded page").id,
                })?)
            };
            let page = SearchPage {
                matches: rows.into_iter().map(|conversation| Ok(SearchMatch {
                    digest: conversation.digest()?, conversation,
                })).collect::<CoreResult<_>>()?,
                complete, next_cursor,
            };
            if serde_json::to_vec(&page)?.len() > 8_192 {
                return Err(invalid("Conversation metadata exceeds the bounded result surface; request fewer results").into());
            }
            Ok(page)
        })
    }

    pub(crate) fn prepare_conversation_control(
        &self,
        proposal: &mut ActionProposal,
    ) -> CoreResult<()> {
        validate(&proposal.action)?;
        if let Action::UpdateConversation { id, .. } = &proposal.action {
            let before = self.conversation_state(*id)?;
            before.patched(&proposal.action)?;
            proposal
                .metadata
                .insert(ANCHOR.into(), serde_json::to_string(&before)?);
        }
        Ok(())
    }

    fn update_conversation_metadata(
        &self,
        proposal: &ActionProposal,
    ) -> CoreResult<ConversationState> {
        let before = before(proposal)?;
        let after = before.patched(&proposal.action)?;
        self.with_connection(|db| Ok((|| -> CoreResult<ConversationState> {
            let tx = db.transaction()?;
            let current = read_state(&tx, before.id)?;
            if current != before {
                return Err(CoreError::ApprovalRejected("Conversation changed while awaiting approval".into()));
            }
            if after.archived && !before.archived {
                // Keep unfinished work reachable. This is checked atomically
                // with the update, including work admitted after the preview.
                let active: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tasks JOIN conversation_tasks ON tasks.id=conversation_tasks.task_id
                     WHERE conversation_tasks.conversation_id=?1 AND tasks.status IN
                     ('pending','planning','running','waiting_for_approval','waiting_for_user','paused','interrupted'))",
                    params![before.id.to_string()], |row| row.get(0),
                )?;
                if active {
                    return Err(invalid("Finish or stop unfinished work before archiving this conversation"));
                }
            }
            tx.execute(
                "UPDATE conversations SET title=?2,pinned=?3,archived=?4,updated_at=?5 WHERE id=?1",
                params![after.id.to_string(), after.title, after.pinned, after.archived, Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
            Ok(after)
        })()))?
    }
}

pub(crate) fn before(proposal: &ActionProposal) -> CoreResult<ConversationState> {
    let before: ConversationState = serde_json::from_str(
        proposal
            .metadata
            .get(ANCHOR)
            .ok_or_else(|| invalid("Conversation preparation is missing"))?,
    )?;
    before.patched(&proposal.action)?;
    Ok(before)
}

pub(crate) fn expected(proposal: &ActionProposal) -> CoreResult<ConversationState> {
    before(proposal)?.patched(&proposal.action)
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    match &proposal.action {
        Action::SearchConversations {
            query,
            include_messages,
            archived,
            max_results,
            ..
        } => Ok(format!(
            "Search conversations\nQuery: {query:?}\nSearch: {}\nArchived: {archived:?}\nMaximum results: {max_results}\n{}",
            if *include_messages {
                "Titles and eligible message text (all query words in one message)"
            } else {
                "Titles only"
            },
            if *include_messages {
                "Returns titles, IDs, digests and pin/archive flags only. Excluded context is not searched; message text is not returned."
            } else {
                "Returns metadata only; message content is not read."
            },
        )),
        Action::UpdateConversation { .. } => {
            let before = before(proposal)?;
            let after = before.patched(&proposal.action)?;
            Ok(format!(
                "Update conversation {}\nTitle: {:?} → {:?}\nPinned: {} → {}\nArchived: {} → {}\nMessages and task records are retained.",
                after.id,
                before.title,
                after.title,
                before.pinned,
                after.pinned,
                before.archived,
                after.archived,
            ))
        }
        _ => Err(invalid("Expected a conversation operation")),
    }
}

pub(crate) fn execute(
    store: &LocalStore,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<ExecutionReceipt> {
    validate(&proposal.action)?;
    let key = resource_key(&proposal.action)?;
    let operations = if matches!(proposal.action, Action::UpdateConversation { .. }) {
        [CapabilityOperation::Observe, CapabilityOperation::Write]
            .into_iter()
            .collect()
    } else {
        [CapabilityOperation::Read, CapabilityOperation::Observe]
            .into_iter()
            .collect()
    };
    if grant.resource
        != (CapabilityResource::Setting {
            namespace: "sage".into(),
            key,
        })
        || grant.operations != operations
        || grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.domain != crate::domain::ExecutionDomain::Native
        || grant.expires_at <= Utc::now()
        || grant.revoked
    {
        return Err(CoreError::CapabilityRejected(
            "Conversation grant does not match this exact operation".into(),
        ));
    }
    let (summary, data) = match &proposal.action {
        Action::SearchConversations { .. } => {
            let page = store.search_conversation_metadata(&proposal.action)?;
            (
                format!(
                    "Found {} conversations in this page{}",
                    page.matches.len(),
                    if page.complete {
                        ""
                    } else {
                        "; more results are available"
                    }
                ),
                serde_json::to_value(page)?,
            )
        }
        Action::UpdateConversation { .. } => {
            let after = store.update_conversation_metadata(proposal)?;
            (
                format!(
                    "Updated conversation {:?}: pinned={}, archived={}",
                    after.title, after.pinned, after.archived
                ),
                json!({"digest":after.digest()?,"conversation":after}),
            )
        }
        _ => return Err(invalid("Expected a conversation operation")),
    };
    Ok(ExecutionReceipt {
        executor: "sage-conversation-store".into(),
        summary,
        transient_data: data,
        rollback: None,
    })
}

pub(crate) struct ConversationObserver {
    pub store: LocalStore,
    pub inner: Arc<dyn Observer>,
}

#[async_trait]
impl Observer for ConversationObserver {
    async fn observe(
        &self,
        proposal: &ActionProposal,
        receipt: &ExecutionReceipt,
    ) -> CoreResult<Observation> {
        let evidence = match &proposal.action {
            Action::SearchConversations { .. } => {
                let fresh = self.store.search_conversation_metadata(&proposal.action)?;
                if receipt.executor != "sage-conversation-store"
                    || serde_json::to_value(&fresh)? != receipt.transient_data
                {
                    return Err(CoreError::VerificationFailed(
                        "Conversation search changed or its receipt was substituted; search again"
                            .into(),
                    ));
                }
                Evidence::ConversationSearch {
                    request_digest: hash(&proposal.action)?,
                    result_digest: hash(&fresh)?,
                }
            }
            Action::UpdateConversation { id, .. } => {
                let state = self.store.conversation_state(*id)?;
                if receipt.executor != "sage-conversation-store"
                    || receipt.transient_data
                        != json!({"digest":state.digest()?,"conversation":state})
                {
                    return Err(CoreError::VerificationFailed(
                        "Conversation update receipt does not match fresh storage".into(),
                    ));
                }
                Evidence::ConversationState { state }
            }
            _ => return self.inner.observe(proposal, receipt).await,
        };
        Ok(Observation {
            observed_at: Utc::now(),
            provenance: Provenance {
                source: ProvenanceSource::SageCore,
                trust: crate::domain::TrustClass::Observation,
                source_id: Some(proposal.id.to_string()),
                parent_ids: vec![],
            },
            summary: match &evidence {
                Evidence::ConversationState { state } => format!(
                    "Verified conversation {:?}: pinned={}, archived={}",
                    state.title, state.pinned, state.archived
                ),
                _ => "Verified bounded conversation-title search against current stored metadata"
                    .into(),
            },
            evidence: vec![evidence],
        })
    }
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    let bound = match &proposal.action {
        Action::SearchConversations { .. } => {
            let page: SearchPage = serde_json::from_value(receipt.transient_data.clone())?;
            let digest = hash(&page)?;
            observation.evidence.iter().any(|evidence| matches!(evidence,
                Evidence::ConversationSearch { request_digest, result_digest }
                if hash(&proposal.action).is_ok_and(|expected| *request_digest == expected) && *result_digest == digest))
        }
        Action::UpdateConversation { .. } => {
            let expected = expected(proposal)?;
            receipt.transient_data == json!({"digest":expected.digest()?,"conversation":expected})
                && observation.evidence.iter().any(|evidence| {
                    matches!(evidence,
                    Evidence::ConversationState { state } if state == &expected)
                })
        }
        _ => return Ok(()),
    };
    if bound {
        Ok(())
    } else {
        Err(CoreError::VerificationFailed(
            "Conversation result does not match its verified metadata".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::CapabilityBroker;
    use crate::domain::{ExpectedOutcome, Task, TaskStatus};
    use crate::observation::DeterministicObserver;

    fn store(directory: &std::path::Path) -> LocalStore {
        let store = LocalStore::open_encrypted(
            &directory.join("state.db"),
            &crate::secrets::SecretBytes::new(vec![37; 32]),
        )
        .unwrap();
        store.migrate_knowledge().unwrap();
        store
    }

    fn search(query: &str) -> Action {
        Action::SearchConversations {
            query: query.into(),
            include_messages: false,
            archived: None,
            max_results: 3,
            cursor: None,
        }
    }

    fn messages(query: &str) -> Action {
        let mut action = search(query);
        if let Action::SearchConversations {
            include_messages, ..
        } = &mut action
        {
            *include_messages = true;
        }
        action
    }

    fn append(store: &LocalStore, conversation_id: Uuid, content: &str) -> Uuid {
        let id = Uuid::new_v4();
        store
            .append_message(&crate::knowledge::Message {
                id,
                conversation_id,
                task_id: None,
                role: "user".into(),
                content: content.into(),
                provenance: Provenance::user(),
                created_at: Utc::now(),
            })
            .unwrap();
        id
    }

    fn patch(state: &ConversationState) -> Action {
        Action::UpdateConversation {
            id: state.id,
            expected_digest: state.digest().unwrap(),
            title: None,
            pinned: Some(true),
            archived: None,
        }
    }

    fn proposal(store: &LocalStore, action: Action) -> ActionProposal {
        let mut proposal = ActionProposal {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            target_resource: crate::resources::target_resource(&action),
            action,
            expected_outcome: ExpectedOutcome::UserAnswered,
            provenance: Provenance::model(vec![]),
            metadata: Default::default(),
        };
        store.prepare_conversation_control(&mut proposal).unwrap();
        crate::verification::bind_required_outcome(&mut proposal).unwrap();
        proposal
    }

    #[test]
    fn conversation_search_pages_all_retained_metadata_without_reading_messages() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        for index in 1..=205 {
            store
                .ensure_conversation(Some(Uuid::from_u128(index)), &format!("Topic {index}"))
                .unwrap();
        }
        let old = Uuid::from_u128(1);
        store
            .with_connection(|db| {
                db.execute(
                    "UPDATE conversations SET updated_at='2000-01-01T00:00:00Z' WHERE id=?1",
                    params![old.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            !store
                .conversations()
                .unwrap()
                .iter()
                .any(|conversation| conversation.id == old)
        );
        let mut action = search("");
        let mut ids = std::collections::BTreeSet::new();
        loop {
            let page = store.search_conversation_metadata(&action).unwrap();
            assert!(serde_json::to_string(&page).unwrap().len() <= 8192);
            for entry in page.matches {
                assert_eq!(entry.digest, entry.conversation.digest().unwrap());
                assert!(ids.insert(entry.conversation.id));
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            let Action::SearchConversations { cursor, .. } = &mut action else {
                unreachable!()
            };
            *cursor = page.next_cursor;
        }
        assert_eq!(ids.len(), 205);
        assert!(ids.contains(&old));
        let page = store
            .search_conversation_metadata(&search("topic 205"))
            .unwrap();
        assert_eq!(page.matches[0].conversation.id, Uuid::from_u128(205));
        let serialized = serde_json::to_value(page).unwrap();
        assert!(serialized.get("messages").is_none());
        assert!(
            serialized["matches"][0]["conversation"]
                .get("summary")
                .is_none()
        );
    }

    #[test]
    fn message_lookup_pages_all_retained_chats_without_releasing_message_text() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        for index in 1..=205 {
            let id = Uuid::from_u128(index);
            store
                .ensure_conversation(Some(id), &format!("Saved discussion {index}"))
                .unwrap();
            append(
                &store,
                id,
                "PRIVATE_BODY_NOT_RETURNED: méthodologie université",
            );
            if index % 2 == 0 {
                store
                    .update_conversation(id, &format!("Saved discussion {index}"), false, true)
                    .unwrap();
            }
        }
        append(
            &store,
            Uuid::from_u128(1),
            "Duplicate matching message: université méthodologie",
        );
        assert!(
            store
                .search_conversation_metadata(&search("université méthodologie"))
                .unwrap()
                .matches
                .is_empty()
        );
        let mut action = messages("Université méthodologie");
        let mut ids = std::collections::BTreeSet::new();
        for _ in 0..100 {
            let page = store.search_conversation_metadata(&action).unwrap();
            let serialized = serde_json::to_string(&page).unwrap();
            assert!(
                serialized.len() <= 8192
                    && !serialized.contains("PRIVATE_BODY_NOT_RETURNED")
                    && !serialized.contains("méthodologie")
            );
            for entry in &page.matches {
                assert!(ids.insert(entry.conversation.id));
            }
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            let Action::SearchConversations { cursor, .. } = &mut action else {
                unreachable!()
            };
            *cursor = page.next_cursor;
        }
        assert_eq!(ids.len(), 205);
        let mut archived = messages("université méthodologie");
        if let Action::SearchConversations {
            archived,
            max_results,
            ..
        } = &mut archived
        {
            *archived = Some(true);
            *max_results = 10;
        }
        assert!(
            store
                .search_conversation_metadata(&archived)
                .unwrap()
                .matches
                .iter()
                .all(|entry| entry.conversation.archived)
        );
        let page = store
            .search_conversation_metadata(&messages("université méthodologie"))
            .unwrap();
        let mut titles = search("université méthodologie");
        if let Action::SearchConversations { cursor, .. } = &mut titles {
            *cursor = page.next_cursor;
        }
        assert!(
            store.search_conversation_metadata(&titles).is_err(),
            "a message-search cursor cannot broaden a title search"
        );
        assert!(
            store
                .search_conversation_metadata(&messages("university methodology"))
                .unwrap()
                .matches
                .is_empty()
        );
        assert!(
            store
                .search_conversation_metadata(&messages("université OR absent"))
                .unwrap()
                .matches
                .is_empty(),
            "FTS operators are literal words"
        );
        assert!(
            store
                .search_conversation_metadata(&messages("\" : * ()"))
                .unwrap()
                .matches
                .is_empty()
        );
        let review = preview(&proposal(&store, messages("université méthodologie"))).unwrap();
        assert!(
            review.contains("Titles and eligible message text")
                && review.contains("message text is not returned")
        );
    }

    #[test]
    fn message_index_migrates_existing_history_and_tracks_edits_exclusions_and_deletion() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        // Recreate the pre-migration shape with retained and retired messages.
        store.with_connection(|db| {
            db.execute_batch("DROP TRIGGER conversation_message_index_insert; DROP TRIGGER conversation_message_index_update;
                DROP TRIGGER conversation_message_index_delete; DROP TRIGGER conversation_message_index_exclude;
                DROP TRIGGER conversation_message_index_restore; DROP TABLE conversation_message_fts;
                DELETE FROM schema_migrations WHERE version=20;")?;Ok(())
        }).unwrap();
        let id = store
            .ensure_conversation(None, "Old retained chat")
            .unwrap()
            .id;
        let visible = append(&store, id, "Migration visibleword");
        let retired = append(&store, id, "Migration retiredword");
        store
            .with_connection(|db| {
                db.execute(
                    "INSERT INTO excluded_context_messages(message_id) VALUES(?1)",
                    [retired.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        store.migrate_knowledge().unwrap();
        store.migrate_knowledge().unwrap();
        assert_eq!(
            store
                .search_conversation_metadata(&messages("visibleword"))
                .unwrap()
                .matches
                .len(),
            1
        );
        assert!(
            store
                .search_conversation_metadata(&messages("retiredword"))
                .unwrap()
                .matches
                .is_empty()
        );
        drop(store);
        let store = self::store(directory.path());
        assert_eq!(
            store
                .search_conversation_metadata(&messages("visibleword"))
                .unwrap()
                .matches[0]
                .conversation
                .id,
            id
        );
        assert!(
            store
                .search_conversation_metadata(&messages("retiredword"))
                .unwrap()
                .matches
                .is_empty()
        );
        store
            .with_connection(|db| {
                assert_eq!(
                    db.query_row("SELECT COUNT(*) FROM conversation_message_fts", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    1
                );
                db.execute(
                    "UPDATE messages SET content='Edited replacementword' WHERE id=?1",
                    [visible.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .search_conversation_metadata(&messages("visibleword"))
                .unwrap()
                .matches
                .is_empty()
        );
        assert_eq!(
            store
                .search_conversation_metadata(&messages("replacementword"))
                .unwrap()
                .matches
                .len(),
            1
        );
        store
            .with_connection(|db| {
                db.execute(
                    "INSERT INTO excluded_context_messages(message_id) VALUES(?1)",
                    [visible.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .search_conversation_metadata(&messages("replacementword"))
                .unwrap()
                .matches
                .is_empty()
        );
        store
            .with_connection(|db| {
                db.execute(
                    "DELETE FROM excluded_context_messages WHERE message_id=?1",
                    [visible.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store
                .search_conversation_metadata(&messages("replacementword"))
                .unwrap()
                .matches
                .len(),
            1
        );
        store
            .with_connection(|db| {
                db.execute(
                    "DELETE FROM messages WHERE id IN (?1,?2)",
                    params![visible.to_string(), retired.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .search_conversation_metadata(&messages("replacementword"))
                .unwrap()
                .matches
                .is_empty()
        );
        store
            .with_connection(|db| {
                assert_eq!(
                    db.query_row("SELECT COUNT(*) FROM conversation_message_fts", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    0
                );
                Ok(())
            })
            .unwrap();
        assert!(
            store.conversation_state(id).is_ok(),
            "lookup and message retirement do not delete conversations"
        );
    }

    #[test]
    fn legacy_conversation_search_stays_title_only_and_new_plans_declare_the_scope() {
        let action:Action=serde_json::from_value(json!({"type":"search_conversations","query":"project","archived":null,"max_results":3,"cursor":null})).unwrap();
        assert!(matches!(
            action,
            Action::SearchConversations {
                include_messages: false,
                ..
            }
        ));
        crate::features::validate_enabled(&action).unwrap();
        let descriptor = crate::features::descriptors()
            .into_iter()
            .find(|tool| tool.name == "search_conversations")
            .unwrap();
        assert_eq!(descriptor.version, "3");
        assert!(
            descriptor.input_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("include_messages"))
        );
        let mut raw = serde_json::to_value(&action).unwrap();
        raw.as_object_mut().unwrap().remove("type");
        raw.as_object_mut().unwrap().remove("include_messages");
        assert!(
            crate::model_arguments::check(&descriptor.name, &raw, &descriptor.input_schema)
                .is_err()
        );
    }

    #[tokio::test]
    async fn message_lookup_needs_its_exact_scope_and_rejects_retired_or_unverified_text() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let id = store
            .ensure_conversation(None, "Neutral heading")
            .unwrap()
            .id;
        let message = append(&store, id, "PRIVATETEXT markerword");
        let narrow = proposal(&store, search("markerword"));
        let broker = CapabilityBroker::default();
        let grant = broker
            .issue_unprepared_for_test(&narrow, crate::domain::ExecutionDomain::Native)
            .await
            .unwrap();
        let mut widened = narrow.clone();
        if let Action::SearchConversations {
            include_messages, ..
        } = &mut widened.action
        {
            *include_messages = true;
        }
        assert!(
            execute(&store, &widened, &grant).is_err(),
            "a title-only grant cannot read the message index"
        );
        let proposal = proposal(&store, messages("markerword"));
        let grant = broker
            .issue_unprepared_for_test(&proposal, crate::domain::ExecutionDomain::Native)
            .await
            .unwrap();
        let receipt = execute(&store, &proposal, &grant).unwrap();
        let observer = ConversationObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&proposal, &receipt).await.unwrap();
        verify_output(&proposal, &receipt, &observation).unwrap();
        assert!(
            !serde_json::to_string(&receipt.transient_data)
                .unwrap()
                .contains("PRIVATETEXT")
        );
        for nested in [false, true] {
            let mut forged = receipt.clone();
            if nested {
                forged.transient_data["matches"][0]["message"] = json!("PRIVATETEXT");
            } else {
                forged.transient_data["messages"] = json!(["PRIVATETEXT"]);
            }
            assert!(observer.observe(&proposal, &forged).await.is_err());
            assert!(verify_output(&proposal, &forged, &observation).is_err());
        }
        store
            .with_connection(|db| {
                db.execute(
                    "INSERT INTO excluded_context_messages(message_id) VALUES(?1)",
                    [message.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            observer.observe(&proposal, &receipt).await.is_err(),
            "retired content cannot verify a former match"
        );
        assert!(
            store
                .search_conversation_metadata(&messages("markerword"))
                .unwrap()
                .matches
                .is_empty()
        );
    }

    #[test]
    fn conversation_update_preserves_other_fields_and_rejects_stale_review() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let id = store
            .ensure_conversation(None, "Original title")
            .unwrap()
            .id;
        let original = store.conversation_state(id).unwrap();
        let old = proposal(&store, patch(&original));
        store
            .update_conversation(id, "User edited title", false, false)
            .unwrap();
        assert!(
            store
                .update_conversation_metadata(&old)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        let current = store.conversation_state(id).unwrap();
        let fresh = proposal(&store, patch(&current));
        let after = store.update_conversation_metadata(&fresh).unwrap();
        assert_eq!(after.title, "User edited title");
        assert!(after.pinned);
        assert!(!after.archived);
        let mut action = patch(&after);
        if let Action::UpdateConversation {
            archived, pinned, ..
        } = &mut action
        {
            *archived = Some(true);
            *pinned = None;
        }
        store
            .update_conversation_metadata(&proposal(&store, action))
            .unwrap();
        assert!(store.conversations().unwrap().is_empty());
        let archived = store
            .search_conversation_metadata(&search("edited"))
            .unwrap()
            .matches
            .remove(0)
            .conversation;
        assert!(archived.archived);
        let mut action = patch(&archived);
        if let Action::UpdateConversation {
            archived, pinned, ..
        } = &mut action
        {
            *archived = Some(false);
            *pinned = None;
        }
        store
            .update_conversation_metadata(&proposal(&store, action))
            .unwrap();
        assert_eq!(store.conversations().unwrap()[0].title, "User edited title");
    }

    #[test]
    fn archive_rechecks_work_admitted_after_preparation_and_preserves_records() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let id = store
            .ensure_conversation(None, "Work in progress")
            .unwrap()
            .id;
        let mut action = patch(&store.conversation_state(id).unwrap());
        if let Action::UpdateConversation {
            archived, pinned, ..
        } = &mut action
        {
            *archived = Some(true);
            *pinned = None;
        }
        let prepared = proposal(&store, action);
        let mut task = Task::new("Unfinished work");
        task.conversation_id = Some(id);
        task.message_id = Some(Uuid::new_v4());
        store.save_task(&mut task).unwrap();
        store
            .append_message(&crate::knowledge::Message {
                id: task.message_id.unwrap(),
                conversation_id: id,
                task_id: Some(task.id),
                role: "user".into(),
                content: "Retained request".into(),
                provenance: Provenance::user(),
                created_at: Utc::now(),
            })
            .unwrap();
        store.link_task(&task).unwrap();
        for status in [
            TaskStatus::Pending,
            TaskStatus::Paused,
            TaskStatus::Interrupted,
        ] {
            task.status = status;
            store.save_task(&mut task).unwrap();
            assert!(
                store
                    .update_conversation_metadata(&prepared)
                    .unwrap_err()
                    .to_string()
                    .contains("unfinished")
            );
            assert!(!store.conversation_state(id).unwrap().archived);
        }
        task.status = TaskStatus::Cancelled;
        store.save_task(&mut task).unwrap();
        store.update_conversation_metadata(&prepared).unwrap();
        assert_eq!(store.messages(id, 10).unwrap().len(), 1);
        assert_eq!(
            store
                .load_tasks(true)
                .unwrap()
                .into_iter()
                .find(|stored| stored.id == task.id)
                .unwrap()
                .status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn exact_grants_and_fresh_storage_bind_conversation_results() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let id = store.ensure_conversation(None, "Retained chat").unwrap().id;
        let proposal = proposal(&store, patch(&store.conversation_state(id).unwrap()));
        let broker = CapabilityBroker::default();
        let grant = broker
            .issue_unprepared_for_test(&proposal, crate::domain::ExecutionDomain::Native)
            .await
            .unwrap();
        let mut substituted = grant.clone();
        substituted.action_id = Uuid::new_v4();
        assert!(execute(&store, &proposal, &substituted).is_err());
        assert!(!store.conversation_state(id).unwrap().pinned);
        let receipt = execute(&store, &proposal, &grant).unwrap();
        let observer = ConversationObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&proposal, &receipt).await.unwrap();
        crate::verification::Verifier
            .verify(&proposal.expected_outcome, &observation)
            .unwrap();
        verify_output(&proposal, &receipt, &observation).unwrap();
        let mut forged = receipt.clone();
        forged.transient_data["conversation"]["title"] = json!("Invented result");
        assert!(observer.observe(&proposal, &forged).await.is_err());
        assert!(verify_output(&proposal, &forged, &observation).is_err());
        store
            .update_conversation(id, "Changed after dispatch", true, false)
            .unwrap();
        assert!(observer.observe(&proposal, &receipt).await.is_err());
    }

    #[tokio::test]
    async fn conversation_search_rejects_substituted_or_changed_pages() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        let id = store.ensure_conversation(None, "Visible title").unwrap().id;
        let proposal = proposal(&store, search("Visible"));
        let broker = CapabilityBroker::default();
        let grant = broker
            .issue_unprepared_for_test(&proposal, crate::domain::ExecutionDomain::Native)
            .await
            .unwrap();
        let receipt = execute(&store, &proposal, &grant).unwrap();
        let observer = ConversationObserver {
            store: store.clone(),
            inner: Arc::new(DeterministicObserver),
        };
        let observation = observer.observe(&proposal, &receipt).await.unwrap();
        verify_output(&proposal, &receipt, &observation).unwrap();
        let mut forged = receipt.clone();
        forged.transient_data["matches"][0]["conversation"]["pinned"] = json!(true);
        assert!(verify_output(&proposal, &forged, &observation).is_err());
        assert!(observer.observe(&proposal, &forged).await.is_err());
        store
            .update_conversation(id, "Visible but edited", false, false)
            .unwrap();
        assert!(observer.observe(&proposal, &receipt).await.is_err());
    }

    #[test]
    fn conversation_tools_reject_invalid_arguments_and_never_inherit_file_scopes() {
        let directory = tempfile::tempdir().unwrap();
        let store = store(directory.path());
        for index in 0..4 {
            store
                .ensure_conversation(None, &format!("Title {index}"))
                .unwrap();
        }
        let page = store
            .search_conversation_metadata(&search("Title"))
            .unwrap();
        let mut different_query = search("Other");
        if let Action::SearchConversations { cursor, .. } = &mut different_query {
            *cursor = page.next_cursor;
        }
        assert!(
            store
                .search_conversation_metadata(&different_query)
                .is_err()
        );
        let state = store
            .conversation_state(store.conversations().unwrap()[0].id)
            .unwrap();
        let mut invalid_update = patch(&state);
        if let Action::UpdateConversation { title, .. } = &mut invalid_update {
            *title = Some("\nUnbounded title".into());
        }
        assert!(validate(&invalid_update).is_err());
        let mut invalid_search = search("Title");
        if let Action::SearchConversations { max_results, .. } = &mut invalid_search {
            *max_results = 11;
        }
        assert!(validate(&invalid_search).is_err());
        let mut contract = crate::contracts::RunContract::local(Uuid::new_v4());
        contract.resources.push(crate::contracts::ResourceScope {
            root: directory.path().to_path_buf(),
            effects: [
                crate::contracts::Effect::Read,
                crate::contracts::Effect::Create,
            ]
            .into_iter()
            .collect(),
        });
        for action in [search("Title"), patch(&state)] {
            assert!(!contract.covers(&action));
            assert!(crate::policy::requires_explicit_user_approval(
                &action,
                true,
                crate::policy::RiskLevel::Sensitive
            ));
        }
    }
}
