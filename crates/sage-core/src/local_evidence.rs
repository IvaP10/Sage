use serde::Deserialize;
use serde_json::Value;

use crate::{
    CoreError, CoreResult,
    document_review::content,
    document_set, editor_watch, folder_topics,
    local_only::document,
    model::{ModelTurn, TurnContext},
    pdf_passage, public_research, screen_formula,
};

/// Read-only reasoning stages selected by Core after it prepares the evidence.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalEvidence {
    Formula,
    EditorAdvice,
    FolderTopic,
    PdfPassage,
    DocumentReview,
    PublicResearch,
    LocalDocument,
    DocumentComparison,
}

impl LocalEvidence {
    pub(crate) fn for_context(context: &TurnContext) -> Option<Self> {
        [
            (Self::Formula, screen_formula::is_analysis(context)),
            (Self::EditorAdvice, editor_watch::is_advice(context)),
            (Self::FolderTopic, folder_topics::is_classification(context)),
            (Self::PdfPassage, pdf_passage::is_selection(context)),
            (Self::DocumentReview, content::is_selection(context)),
            (Self::PublicResearch, public_research::is_selection(context)),
            (Self::LocalDocument, document::is_analysis(context)),
            (
                Self::DocumentComparison,
                context.planning.current_state["document_evidence_ready"] == true,
            ),
        ]
        .into_iter()
        .find_map(|(kind, matches)| matches.then_some(kind))
    }

    pub(crate) fn prompt(self, context: &TurnContext) -> CoreResult<(Value, Vec<Value>)> {
        let prompt = match self {
            Self::Formula => screen_formula::structured_explanation(context),
            Self::EditorAdvice => editor_watch::structured_advice(context),
            Self::FolderTopic => folder_topics::structured_classification(context),
            Self::PdfPassage => pdf_passage::structured_selection(context),
            Self::DocumentReview => content::structured_selection(context),
            Self::PublicResearch => public_research::structured_selection(context),
            Self::LocalDocument => document::structured(context),
            Self::DocumentComparison => document_set::structured_comparison(context),
        }?;
        prompt
            .ok_or_else(|| CoreError::InvalidAction("Missing local evidence for this turn.".into()))
    }

    pub(crate) fn token_limit(self) -> Option<u16> {
        match self {
            Self::Formula => Some(384),
            Self::EditorAdvice => Some(256),
            Self::FolderTopic | Self::PdfPassage | Self::DocumentReview | Self::PublicResearch => {
                Some(96)
            }
            Self::LocalDocument | Self::DocumentComparison => None,
        }
    }

    pub(crate) fn answer(self, context: &TurnContext, content: String) -> CoreResult<ModelTurn> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Comparison {
            comparison: String,
        }

        match self {
            Self::FolderTopic => folder_topics::structured_reply(&content),
            Self::PdfPassage => pdf_passage::structured_reply(context, &content),
            Self::DocumentReview => {
                content::structured_reply(context, &content)?.ok_or_else(|| {
                    CoreError::InvalidAction(
                        "Missing document review evidence for this turn.".into(),
                    )
                })
            }
            Self::DocumentComparison => {
                let reply: Comparison = serde_json::from_str(&content).map_err(|_| {
                    CoreError::Model(
                        "The local model did not return its structured comparison.".into(),
                    )
                })?;
                Ok(ModelTurn::Answer(
                    document_set::render_structured_comparison(context, &reply.comparison)?,
                ))
            }
            Self::Formula | Self::EditorAdvice | Self::PublicResearch | Self::LocalDocument => {
                Ok(ModelTurn::Answer(content))
            }
        }
    }
}
