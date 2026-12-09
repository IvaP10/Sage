//! Reviewed local PDF navigation with independent native viewer readback.
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    CoreError, CoreResult,
    capability::{CapabilityGrant, CapabilityOperation, CapabilityResource},
    document_worker_process::pdf_location::{self, LocatedMatch},
    domain::{Action, ActionProposal, ExecutionDomain, Provenance, ProvenanceSource},
    execution::{
        ExecutionReceipt,
        bridge::AdapterBridge,
        files::PinnedPath,
        io::{bounded_read, bounded_stream_read},
    },
    features::valid_lower_hex_digest,
    local_item_open::{self, ItemStamp},
    model_configuration::ModelConfiguration,
    observation::{Evidence, Observation},
    resources::ResourceResolver,
};

pub(crate) const FEATURE: &str = "pdf_navigation_v1";
pub(crate) const PASSAGE_FEATURE: &str = "pdf_passage_navigation_v1";
pub(crate) const SCAN_FEATURE: &str = "pdf_ocr_navigation_v1";
pub(crate) const RESOLVE: &str = "resolve_pdf_reference";
pub(crate) const OBSERVE: &str = "observe_pdf_navigation";
pub(crate) const REVIEW: &str = "pdf_navigation_review";
pub(crate) const MAX_QUERY_BYTES: usize = 256;
pub(crate) const MAX_OCCURRENCE: u32 = 100;

const NATIVE: &str = "native";
const EXECUTOR: &str = "sage-pdf-navigation";
const MAX_PDF_BYTES: u64 = pdf_location::MAX_PDF_BYTES;
pub(crate) const MAX_PAGES: u32 = 1000;
const MAX_REVIEW_BYTES: usize = 16 * 1024;
const MAX_SEMANTIC_BYTES: u64 = crate::document_worker_process::MAX_SOURCE_BYTES as u64;

pub(crate) fn schema(semantic: Option<bool>) -> Value {
    let path = json!({"type":["string","null"],"minLength":2,"maxLength":4096,
        "description":"Exact absolute local PDF path. Use null only for an explicitly referenced current or selected PDF."});
    let literal = json!({"type":"object","additionalProperties":false,"required":["path","query","occurrence"],
    "properties":{
        "path":path,
        "query":{"type":"string","minLength":1,"maxLength":MAX_QUERY_BYTES,"description":"Literal word or phrase from the request or verified document evidence."},
        "occurrence":{"type":"integer","minimum":1,"maximum":MAX_OCCURRENCE,"description":"One-based matching occurrence in document order."}
    }});
    let subject = json!({"type":"object","additionalProperties":false,"required":["path","query","occurrence","semantic"],
    "properties":{
        "path":path,
        "query":{"type":"string","minLength":1,"maxLength":MAX_QUERY_BYTES,"description":"The user's description of the passage to find by subject."},
        "occurrence":{"type":"integer","const":1},
        "semantic":{"type":"boolean","const":true}
    }});
    match semantic {
        Some(false) => literal,
        Some(true) => subject,
        None => json!({"anyOf":[literal,subject]}),
    }
}

fn invalid_review() -> CoreError {
    CoreError::CapabilityRejected(
        "PDF navigation requires the exact reviewed document and search".into(),
    )
}

fn changed_pdf() -> CoreError {
    CoreError::VerificationFailed("The PDF or its visible highlight changed".into())
}

fn validate_path(path: &Path) -> CoreResult<()> {
    local_item_open::validate_input(path, None)?;
    if !path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
    {
        return Err(CoreError::InvalidAction("Choose a local PDF file".into()));
    }
    if let Some(reason) = crate::policy::protected_path_reason(path) {
        return Err(CoreError::PolicyDenied(reason));
    }
    Ok(())
}

pub(crate) fn validate(action: &Action) -> CoreResult<()> {
    let Action::ShowPdfMatch {
        path,
        query,
        occurrence,
        semantic,
    } = action
    else {
        return Err(invalid_review());
    };
    if let Some(path) = path {
        validate_path(path)?;
    }
    if query.is_empty()
        || query.len() > MAX_QUERY_BYTES
        || query.trim() != query
        || query.chars().any(char::is_control)
        || !(1..=MAX_OCCURRENCE).contains(occurrence)
        || (*semantic && *occurrence != 1)
    {
        return Err(CoreError::InvalidAction(
            "Specify a nonempty PDF search phrase and a match number from 1 to 100".into(),
        ));
    }
    Ok(())
}

fn inspect(path: &Path) -> CoreResult<ItemStamp> {
    validate_path(path)?;
    let stamp = ItemStamp::read_pinned(&PinnedPath::open(path)?)?;
    if !stamp
        .regular_file_bytes()
        .is_some_and(|bytes| (1..=MAX_PDF_BYTES).contains(&bytes))
    {
        return Err(CoreError::InvalidAction(
            "Choose a regular PDF file up to 32 MiB".into(),
        ));
    }
    Ok(stamp)
}

fn encoded(metadata: &BTreeMap<String, String>) -> CoreResult<&str> {
    metadata
        .get(REVIEW)
        .map(String::as_str)
        .filter(|encoded| !encoded.is_empty() && encoded.len() <= MAX_REVIEW_BYTES)
        .ok_or_else(invalid_review)
}

pub(crate) fn review_digest(metadata: &BTreeMap<String, String>) -> CoreResult<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(encoded(metadata)?.as_bytes())
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub(crate) path: PathBuf,
    pub(crate) stamp: ItemStamp,
    query: String,
    occurrence: u32,
    native_session: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    semantic: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    search_scans: bool,
}

impl Review {
    pub(crate) fn from_proposal(proposal: &ActionProposal) -> CoreResult<Self> {
        validate(&proposal.action)?;
        let Action::ShowPdfMatch {
            path,
            query,
            occurrence,
            semantic,
        } = &proposal.action
        else {
            unreachable!();
        };
        let review: Self = serde_json::from_str(encoded(&proposal.metadata)?)?;
        validate_path(&review.path)?;
        if review.path.to_str() != Some(proposal.target_resource.as_str())
            || path
                .as_ref()
                .is_some_and(|path| path.as_os_str() != review.path.as_os_str())
            || review.query != *query
            || review.occurrence != *occurrence
            || review.semantic != *semantic
            || !review
                .stamp
                .regular_file_bytes()
                .is_some_and(|bytes| (1..=size_limit(*semantic)).contains(&bytes))
            || !Uuid::parse_str(&review.native_session).is_ok_and(|id| !id.is_nil())
        {
            return Err(invalid_review());
        }
        Ok(review)
    }

    async fn require_fresh_stamp(&self) -> CoreResult<()> {
        let path = self.path.clone();
        if bounded_read(move |_| inspect(&path)).await? != self.stamp {
            return Err(changed_pdf());
        }
        Ok(())
    }

    async fn read_source(&self) -> CoreResult<Zeroizing<Vec<u8>>> {
        let review = self.clone();
        bounded_stream_read(move |cancelled| {
            let pin = PinnedPath::open(&review.path)?;
            if ItemStamp::read_pinned(&pin)? != review.stamp {
                return Err(changed_pdf());
            }
            let bytes = review
                .stamp
                .regular_file_bytes()
                .ok_or_else(invalid_review)?;
            let mut file = pin.bounded_read_handle(bytes)?.take(bytes + 1);
            let mut source = Zeroizing::new(Vec::with_capacity(bytes as usize));
            let mut buffer = Zeroizing::new([0_u8; 64 * 1024]);
            loop {
                if cancelled.load(Ordering::Acquire) {
                    return Err(CoreError::Cancelled);
                }
                let count = file.read(&mut *buffer)?;
                if count == 0 {
                    break;
                }
                source.extend_from_slice(&buffer[..count]);
            }
            if source.len() as u64 != bytes
                || ItemStamp::read_pinned(&pin)? != review.stamp
                || inspect(&review.path)? != review.stamp
            {
                return Err(changed_pdf());
            }
            Ok(source)
        })
        .await
    }
}

fn size_limit(semantic: bool) -> u64 {
    if semantic {
        MAX_SEMANTIC_BYTES
    } else {
        MAX_PDF_BYTES
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForegroundPdf {
    path: PathBuf,
}

pub(crate) async fn resolve_source_reference(
    adapters: &AdapterBridge,
    session: &str,
) -> CoreResult<PathBuf> {
    let observation = adapters
        .request_in_session(NATIVE, session, RESOLVE, json!({}))
        .await?;
    Ok(serde_json::from_value::<ForegroundPdf>(observation)?.path)
}

async fn resolve_review(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    action: &Action,
    session: &str,
) -> CoreResult<Review> {
    validate(action)?;
    let Action::ShowPdfMatch {
        path,
        query,
        occurrence,
        semantic,
    } = action
    else {
        unreachable!();
    };
    let candidate = match path {
        Some(path) => path.clone(),
        None => resolve_source_reference(adapters, session).await?,
    };
    validate_path(&candidate)?;
    let resolver = resolver.clone();
    let semantic = *semantic;
    let (path, stamp) = bounded_read(move |_| {
        let path = resolver.prepare_pdf_path(&candidate)?;
        let stamp = inspect(&path)?;
        if semantic
            && stamp
                .regular_file_bytes()
                .is_some_and(|bytes| bytes > MAX_SEMANTIC_BYTES)
        {
            return Err(CoreError::InvalidAction(
                "Choose a PDF up to 16 MiB to search by subject.".into(),
            ));
        }
        Ok((path, stamp))
    })
    .await?;
    Ok(Review {
        path,
        stamp,
        query: query.clone(),
        occurrence: *occurrence,
        native_session: session.to_owned(),
        semantic,
        search_scans: adapters.supports_feature(NATIVE, SCAN_FEATURE).await,
    })
}

pub(crate) async fn prepare(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &mut ActionProposal,
) -> CoreResult<()> {
    if !adapters.supports_feature(NATIVE, FEATURE).await {
        return Err(CoreError::ExecutorUnavailable(
            "Connect a compatible Sage client for PDF navigation".into(),
        ));
    }
    if matches!(proposal.action, Action::ShowPdfMatch { semantic: true, .. })
        && !adapters.supports_feature(NATIVE, PASSAGE_FEATURE).await
    {
        return Err(CoreError::ExecutorUnavailable(
            "Connect a Sage client that supports PDF passage search.".into(),
        ));
    }
    let session = adapters.session_id(NATIVE).await.ok_or_else(|| {
        CoreError::ExecutorUnavailable("Connect the Sage client for PDF navigation".into())
    })?;
    let review = resolve_review(adapters, resolver, &proposal.action, &session).await?;
    if let Action::ShowPdfMatch {
        path: Some(path), ..
    } = &mut proposal.action
    {
        *path = review.path.clone();
    }
    proposal.target_resource = review.path.to_str().ok_or_else(invalid_review)?.into();
    proposal
        .metadata
        .insert(REVIEW.into(), serde_json::to_string(&review)?);
    Review::from_proposal(proposal)?;
    Ok(())
}

pub(crate) async fn refresh(
    adapters: &AdapterBridge,
    resolver: &ResourceResolver,
    proposal: &ActionProposal,
) -> CoreResult<()> {
    let reviewed = Review::from_proposal(proposal)?;
    if adapters.session_id(NATIVE).await.as_deref() != Some(reviewed.native_session.as_str()) {
        return Err(CoreError::ApprovalRejected(
            "The Sage viewer session changed while awaiting approval".into(),
        ));
    }
    if resolve_review(
        adapters,
        resolver,
        &proposal.action,
        &reviewed.native_session,
    )
    .await?
        != reviewed
    {
        return Err(CoreError::ApprovalRejected(
            "The reviewed PDF changed while awaiting approval".into(),
        ));
    }
    Ok(())
}

pub(crate) fn preview(proposal: &ActionProposal) -> CoreResult<String> {
    let review = Review::from_proposal(proposal)?;
    let scan_detail = if review.search_scans {
        "\nText recognition runs locally on scanned pages."
    } else {
        ""
    };
    if review.semantic {
        return Ok(format!(
            "Use your local model to find and show a passage in Sage's PDF viewer\nFile: {}\nSubject: {}{scan_detail}",
            review.path.display(),
            review.query,
        ));
    }
    Ok(format!(
        "Search and show a match in Sage's PDF viewer\nFile: {}\nPhrase: {}\nMatch: {}{scan_detail}",
        review.path.display(),
        review.query,
        review.occurrence,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewMatch {
    review_digest: String,
    view_id: Uuid,
    page: u32,
    match_sha256: String,
}

impl ViewMatch {
    fn validate(&self, digest: &str) -> CoreResult<()> {
        if self.review_digest != digest
            || !valid_lower_hex_digest(&self.review_digest)
            || self.view_id.get_version_num() != 4
            || !(1..=MAX_PAGES).contains(&self.page)
            || !valid_lower_hex_digest(&self.match_sha256)
        {
            return Err(changed_pdf());
        }
        Ok(())
    }

    fn from_observation(value: Value) -> CoreResult<Self> {
        let Value::Object(mut fields) = value else {
            return Err(changed_pdf());
        };
        if fields.remove("visible") != Some(Value::Bool(true))
            || fields.remove("highlighted") != Some(Value::Bool(true))
        {
            return Err(changed_pdf());
        }
        Ok(serde_json::from_value(Value::Object(fields))?)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicResult {
    page: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recognized_text: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NavigationReceipt {
    selection: ViewMatch,
    public_result: PublicResult,
}

impl NavigationReceipt {
    fn decode(receipt: &ExecutionReceipt, digest: &str) -> CoreResult<Self> {
        if receipt.executor != EXECUTOR {
            return Err(changed_pdf());
        }
        let data: Self = serde_json::from_value(receipt.transient_data.clone())?;
        data.selection.validate(digest)?;
        if data.public_result.page != data.selection.page {
            return Err(changed_pdf());
        }
        Ok(data)
    }
}

fn approved_review(
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
) -> CoreResult<(Review, String)> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    if grant.task_id != proposal.task_id
        || grant.action_id != proposal.id
        || grant.domain != ExecutionDomain::Native
        || grant.revoked
        || grant.remaining_uses != 0
        || grant.expires_at <= Utc::now()
        || grant.worker_session.as_deref() != Some(review.native_session.as_str())
        || grant.action_digest != crate::policy::approval_digest(proposal)?
        || grant.policy_version != crate::contracts::POLICY_VERSION
        || grant.operations != [CapabilityOperation::Observe, CapabilityOperation::Control].into()
        || grant.resource
            != (CapabilityResource::PdfNavigation {
                review_digest: digest.clone(),
            })
    {
        return Err(invalid_review());
    }
    Ok((review, digest))
}

#[derive(Default)]
pub(crate) struct NavigationTarget {
    passage: Option<crate::pdf_passage::Selection>,
    located: Option<LocatedMatch>,
}

pub(crate) fn needs_preparation(proposal: &ActionProposal) -> CoreResult<bool> {
    let review = Review::from_proposal(proposal)?;
    Ok(review.semantic || review.search_scans)
}

pub(crate) async fn locate_target(
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
    model: &ModelConfiguration,
) -> CoreResult<NavigationTarget> {
    let (review, _) = approved_review(proposal, grant)?;
    if !(review.semantic || review.search_scans) {
        return Err(invalid_review());
    }
    let source = review.read_source().await?;
    let mut target = NavigationTarget::default();
    if review.semantic {
        target.passage = Some(
            crate::pdf_passage::select(
                Some(model),
                proposal.task_id,
                &review.query,
                source.to_vec(),
                grant.expires_at,
                review.search_scans,
            )
            .await?,
        );
    }
    if review.search_scans {
        if grant.expires_at <= Utc::now() {
            return Err(invalid_review());
        }
        let (phrase, page) = target
            .passage
            .as_ref()
            .map_or((review.query.as_str(), None), |passage| {
                (passage.passage.text.as_str(), Some(passage.passage.page))
            });
        target.located =
            Some(pdf_location::locate(&source, phrase, review.occurrence, page).await?);
    }
    review.require_fresh_stamp().await?;
    Ok(target)
}

pub(crate) async fn execute(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    grant: &CapabilityGrant,
    target: Option<NavigationTarget>,
) -> CoreResult<ExecutionReceipt> {
    let (review, digest) = approved_review(proposal, grant)?;
    let target = target.unwrap_or_default();
    if review.semantic != target.passage.is_some()
        || review.search_scans != target.located.is_some()
    {
        return Err(invalid_review());
    }
    let mut payload = json!({
        "action":{"type":"show_pdf_match"},
        "review_json":encoded(&proposal.metadata)?,
        "capability":grant,
    });
    let mut selected_page = if let Some(passage) = &target.passage {
        let page = passage.passage.page;
        payload["semantic_passage"] = serde_json::to_value(passage)?;
        Some(page)
    } else {
        None
    };
    let highlight_digest = if let Some(located) = &target.located {
        if !located.valid()
            || target.passage.as_ref().is_some_and(|passage| {
                passage.passage.page != located.page
                    || passage.source_sha256 != located.source_sha256
            })
        {
            return Err(changed_pdf());
        }
        selected_page = Some(located.page);
        payload["located_match"] = serde_json::to_value(located)?;
        located.highlight_digest()
    } else {
        None
    };
    review.require_fresh_stamp().await?;
    if grant.expires_at <= Utc::now() {
        return Err(invalid_review());
    }
    let selection: ViewMatch = serde_json::from_value(
        adapters
            .request_in_session(NATIVE, &review.native_session, "execute", payload)
            .await?,
    )?;
    selection.validate(&digest)?;
    if selected_page.is_some_and(|page| page != selection.page)
        || highlight_digest
            .as_ref()
            .is_some_and(|digest| digest != &selection.match_sha256)
    {
        return Err(changed_pdf());
    }
    let page = selection.page;
    let recognized_text = highlight_digest.is_some();
    Ok(ExecutionReceipt {
        executor: EXECUTOR.into(),
        summary: if recognized_text {
            format!("Highlighted recognized text on PDF page {page}")
        } else {
            format!("Highlighted the PDF match on page {page}")
        },
        transient_data: serde_json::to_value(NavigationReceipt {
            public_result: PublicResult {
                page,
                recognized_text,
            },
            selection,
        })?,
        rollback: None,
    })
}

pub(crate) async fn observe(
    adapters: &AdapterBridge,
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
) -> CoreResult<Observation> {
    let review = Review::from_proposal(proposal)?;
    let digest = review_digest(&proposal.metadata)?;
    let receipt = NavigationReceipt::decode(receipt, &digest)?;
    let observed = ViewMatch::from_observation(
        adapters
            .request_in_session(
                NATIVE,
                &review.native_session,
                OBSERVE,
                json!({"review_digest":digest, "view_id":receipt.selection.view_id}),
            )
            .await?,
    )?;
    if observed != receipt.selection {
        return Err(changed_pdf());
    }
    review.require_fresh_stamp().await?;
    Ok(Observation {
        observed_at: Utc::now(),
        provenance: Provenance::external(ProvenanceSource::OperatingSystem, "sage_pdf_viewer"),
        summary: format!(
            "Verified the visible PDF highlight on page {}",
            observed.page
        ),
        evidence: vec![Evidence::PdfMatchShown {
            review_digest: observed.review_digest,
            view_id: observed.view_id,
            page: observed.page,
            match_sha256: observed.match_sha256,
        }],
    })
}

pub(crate) fn verify_output(
    proposal: &ActionProposal,
    receipt: &ExecutionReceipt,
    observation: &Observation,
) -> CoreResult<()> {
    if !matches!(proposal.action, Action::ShowPdfMatch { .. }) {
        return Ok(());
    }
    let digest = review_digest(&proposal.metadata)?;
    let expected = NavigationReceipt::decode(receipt, &digest)?.selection;
    if !observation.evidence.iter().any(|evidence| {
        matches!(
            evidence,
            Evidence::PdfMatchShown { review_digest, view_id, page, match_sha256 }
                if review_digest == &expected.review_digest
                    && *view_id == expected.view_id && *page == expected.page
                    && match_sha256 == &expected.match_sha256
        )
    }) {
        return Err(changed_pdf());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection() -> ViewMatch {
        ViewMatch {
            review_digest: "a".repeat(64),
            view_id: Uuid::new_v4(),
            page: 4,
            match_sha256: "b".repeat(64),
        }
    }

    #[test]
    fn independent_pdf_readback_requires_visible_highlighting_and_a_closed_result() {
        let expected = selection();
        let mut data = serde_json::to_value(&expected).unwrap();
        data["visible"] = json!(true);
        data["highlighted"] = json!(true);
        assert_eq!(ViewMatch::from_observation(data.clone()).unwrap(), expected);
        let mut hidden = data.clone();
        hidden["visible"] = json!(false);
        assert!(ViewMatch::from_observation(hidden).is_err());
        let mut unhighlighted = data.clone();
        unhighlighted["highlighted"] = json!(false);
        assert!(ViewMatch::from_observation(unhighlighted).is_err());
        data["text"] = json!("file body");
        assert!(ViewMatch::from_observation(data).is_err());
    }

    #[test]
    fn page_report_cannot_change_its_review_or_dispatched_page() {
        let selection = selection();
        let digest = selection.review_digest.clone();
        let mut receipt = ExecutionReceipt {
            executor: EXECUTOR.into(),
            summary: String::new(),
            transient_data: serde_json::to_value(NavigationReceipt {
                public_result: PublicResult {
                    page: selection.page,
                    recognized_text: false,
                },
                selection,
            })
            .unwrap(),
            rollback: None,
        };
        assert!(NavigationReceipt::decode(&receipt, &digest).is_ok());
        assert!(NavigationReceipt::decode(&receipt, &"f".repeat(64)).is_err());
        receipt.transient_data["public_result"]["page"] = json!(1);
        assert!(NavigationReceipt::decode(&receipt, &digest).is_err());
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "pdf_navigation_flow_tests.rs"]
mod flow_tests;
