//! Read text from an exact approved raster image with the signed helper.

use std::path::{Path, PathBuf};

use crate::{
    CoreError, CoreResult,
    contracts::Verdict,
    domain::{Action, ActionGraph, ActionStatus, Task},
    model::PlanningContext,
    model_arguments::{ArgumentFeedback, ArgumentIssue},
};

pub(crate) const MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum ImageFormat {
    Png = 1,
    Jpeg = 2,
    Heic = 3,
    Tiff = 4,
}

impl ImageFormat {
    pub(crate) fn for_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "heic" => Some(Self::Heic),
            "tif" | "tiff" => Some(Self::Tiff),
            _ => None,
        }
    }
}

pub(crate) struct RequestedImageText {
    path: PathBuf,
    pub(crate) insertion: Option<crate::plan_bindings::RequestedInsertion>,
}

/// Preserve a single explicit image operand without inferring a file or granting access.
pub(crate) fn describe_operand(
    task: &Task,
    planning: &mut PlanningContext,
) -> Option<RequestedImageText> {
    let mut operands = crate::pdf_navigation_request::quoted_operands(&planning.user_request)?
        .into_iter()
        .map(Path::new)
        .filter(|path| path.is_absolute() && ImageFormat::for_path(path).is_some());
    let path = operands.next()?;
    if operands.any(|other| other.as_os_str() != path.as_os_str())
        || crate::features::validate(&Action::ReadImageText {
            path: path.to_owned(),
        })
        .is_err()
    {
        return None;
    }
    let tool = planning
        .available_tools
        .iter_mut()
        .find(|tool| tool.name == "read_image_text")?;
    tool.input_schema["properties"]["path"]["const"] = serde_json::json!(path);
    let path = path.to_owned();
    let unquoted = crate::share_reference::unquoted_text(&task.request);
    let words = unquoted
        .split(|ch: char| !ch.is_alphabetic() && ch != '\'' && ch != '’')
        .collect::<Vec<_>>();
    let explicit_ocr = (words.contains(&"ocr")
        || (words.contains(&"text")
            && words
                .iter()
                .any(|word| matches!(*word, "read" | "extract" | "recognize" | "transcribe"))))
        && !words
            .iter()
            .any(|word| matches!(*word, "not" | "don't" | "don’t" | "except" | "unless"));
    let mut recognized = task.tool_results.iter().filter(|result| {
        result.tool == "read_image_text" && result.verdict == Verdict::Confirmed
            && result.label.scope_id == task.id && task.action_is_current(result.action_id)
            && task.actions.get(&result.action_id).is_some_and(|state| {
                state.status == ActionStatus::Succeeded
                    && matches!(&state.proposal.action, Action::ReadImageText { path: source } if source == &path)
            })
    });
    let source = recognized.next().map(|result| result.action_id);
    let mut insertion = None;
    if explicit_ocr && planning.current_state[crate::tool_discovery::PREPARED_SCHEMA].is_null() {
        if source.is_none() {
            planning.current_state[crate::tool_discovery::PREPARED_SCHEMA] =
                serde_json::json!("read_image_text");
            tool.description = "Recognize text in the exact image supplied by the user. Its path is already bound. Use an empty argument object.".into();
        } else if let Some(source) = source.filter(|_| recognized.next().is_none()) {
            insertion = crate::plan_bindings::RequestedInsertion::describe(task, planning, source);
        }
    }
    Some(RequestedImageText { path, insertion })
}

impl RequestedImageText {
    pub(crate) fn pending_insertion(&self) -> bool {
        self.insertion
            .as_ref()
            .is_some_and(|insertion| insertion.pending())
    }

    pub(crate) fn validate_proposals(&self, graph: &ActionGraph) -> CoreResult<()> {
        for node in &graph.nodes {
            if let Action::ReadImageText { path } = &node.proposal.action {
                let problem = if path.as_os_str() != self.path.as_os_str() {
                    "Use the exact image operand already supplied by the user."
                } else if self.insertion.is_some() {
                    "The image text is already verified. Use the existing result without repeating the read."
                } else {
                    continue;
                };
                return Err(CoreError::ModelArguments(ArgumentFeedback {
                    tool: "read_image_text".into(),
                    issues: vec![ArgumentIssue {
                        path: "/path".into(),
                        problem: problem.into(),
                    }],
                }));
            }
        }
        if let Some(insertion) = &self.insertion {
            insertion.validate_proposals(graph)?;
        }
        Ok(())
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageText {
    pub(crate) source_sha256: String,
    pub(crate) text: String,
    pub(crate) line_count: usize,
}

pub(crate) fn is_available() -> bool {
    #[cfg(target_os = "macos")]
    return super::ocr_worker_path().is_ok();
    #[cfg(not(target_os = "macos"))]
    return false;
}

#[cfg(target_os = "macos")]
pub(crate) async fn extract(format: ImageFormat, bytes: Vec<u8>) -> CoreResult<ImageText> {
    use sha2::{Digest, Sha256};
    use zeroize::Zeroizing;

    const REQUEST: &[u8; 8] = b"SAGEIOQ1";
    const RESPONSE: &[u8; 8] = b"SAGEIOR1";
    const MAX_RESPONSE: usize = 384 * 1024;
    let bytes = Zeroizing::new(bytes);
    if bytes.is_empty() || bytes.len() as u64 > MAX_BYTES {
        return Err(CoreError::InvalidAction(
            "Image text reading has a 16 MiB limit.".into(),
        ));
    }
    let _permit = tokio::time::timeout(
        super::WORKER_TIMEOUT,
        super::DOCUMENT_WORKER_LIMIT.acquire(),
    )
    .await
    .map_err(|_| CoreError::Busy("The local image reader is busy.".into()))?
    .map_err(|_| CoreError::ExecutorUnavailable("The image reader is stopping.".into()))?;
    let digest = Sha256::digest(&bytes);
    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce)
        .map_err(|_| CoreError::ExecutionFailed("Could not challenge the image reader.".into()))?;
    let mut frame = Zeroizing::new(Vec::with_capacity(77 + bytes.len()));
    frame.extend_from_slice(REQUEST);
    frame.extend_from_slice(&nonce);
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&digest);
    frame.push(format as u8);
    frame.extend_from_slice(&bytes);
    drop(bytes);
    let (status, payload) = super::pdf_ocr_exchange(&frame, RESPONSE, &nonce, MAX_RESPONSE).await?;
    if status != 0 && payload.is_empty() {
        return Err(match status {
            1 => CoreError::VerificationFailed(
                "No readable text was recognized in the image.".into(),
            ),
            2 => CoreError::VerificationFailed(
                "The image text was unclear or exceeded the recognition bounds.".into(),
            ),
            3 => CoreError::InvalidAction(
                "The file is not a supported static image of the declared type.".into(),
            ),
            _ => invalid(),
        });
    }
    if status != 0 {
        return Err(invalid());
    }
    let result: ImageText = serde_json::from_slice(&payload).map_err(|_| invalid())?;
    if !valid_result(&result, &format!("{digest:x}")) {
        return Err(invalid());
    }
    Ok(result)
}

fn valid_result(result: &ImageText, digest: &str) -> bool {
    result.source_sha256 == digest
        && (1..=512).contains(&result.line_count)
        && (1..=64 * 1024).contains(&result.text.len())
        && result.text.split('\n').count() == result.line_count
        && result
            .text
            .split('\n')
            .all(|line| !line.is_empty() && line.trim() == line)
        && !result.text.chars().any(|ch| ch.is_control() && ch != '\n')
}

#[cfg(target_os = "macos")]
fn invalid() -> CoreError {
    CoreError::VerificationFailed(
        "The image reader did not confirm the exact source and text.".into(),
    )
}

#[cfg(not(target_os = "macos"))]
pub(crate) async fn extract(_: ImageFormat, _: Vec<u8>) -> CoreResult<ImageText> {
    Err(CoreError::ExecutorUnavailable(
        "Local image text reading requires macOS.".into(),
    ))
}

pub(crate) fn validate_receipt(result: &serde_json::Value) -> CoreResult<()> {
    let decode = || -> Option<ImageText> {
        Some(ImageText {
            source_sha256: result["source_sha256"].as_str()?.to_owned(),
            text: result["text"].as_str()?.to_owned(),
            line_count: result["line_count"].as_u64()?.try_into().ok()?,
        })
    };
    if result["complete"] == true
        && result["media_kind"] == "image_text"
        && decode().is_some_and(|value| {
            crate::features::valid_lower_hex_digest(&value.source_sha256)
                && valid_result(&value, &value.source_sha256)
        })
    {
        Ok(())
    } else {
        Err(CoreError::VerificationFailed(
            "The prepared image text evidence is incomplete.".into(),
        ))
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "image_text_flow_tests.rs"]
mod tests;
