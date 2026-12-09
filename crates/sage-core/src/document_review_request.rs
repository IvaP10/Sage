//! Bind a stated folder, output and comparison dimensions when the user's
//! request identifies them explicitly.
use std::path::{Path, PathBuf};

use super::{MAX_DIMENSIONS, MAX_SOURCES, Request};
use crate::domain::{Action, Task};

pub(crate) const DESCRIPTION: &str = "Review the source folder with the stated comparison dimensions. Sage checks the source evidence and saves a cited Markdown review after a single exact approval.";

pub(crate) fn allows_finder_folder(request: &str) -> bool {
    let words = crate::share_reference::unquoted_text(request);
    let parts = words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    parts.windows(2).any(|pair| {
        matches!(
            pair,
            ["this" | "selected" | "highlighted", "folder" | "directory"]
        )
    })
}

pub(crate) fn requests_review(request: &str) -> bool {
    let text = crate::share_reference::unquoted_text(request);
    let words = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    words
        .windows(2)
        .any(|pair| matches!(pair, ["literature" | "comparative", "review"]))
        && words.iter().any(|word| {
            matches!(
                *word,
                "create"
                    | "write"
                    | "prepare"
                    | "draft"
                    | "compile"
                    | "generate"
                    | "make"
                    | "produce"
            )
        })
        && !words.iter().any(|word| {
            matches!(
                *word,
                "email" | "send" | "upload" | "delete" | "rename" | "then" | "not" | "don't"
            )
        })
}

fn expected_count(text: &str) -> Option<usize> {
    let words = text
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    for (index, word) in words.iter().enumerate() {
        if !matches!(*word, "papers" | "pdfs" | "articles" | "documents") || index == 0 {
            continue;
        }
        let previous = words[..index]
            .iter()
            .rfind(|word| !matches!(**word, "research" | "scientific" | "local" | "pdf"));
        if let Some(number) = previous.and_then(|value| {
            value
                .parse::<usize>()
                .ok()
                .or_else(|| crate::finder_selection::number(value))
        }) {
            return Some(number);
        }
    }
    None
}

pub(crate) fn stated_count(request: &str) -> Option<usize> {
    expected_count(&crate::share_reference::unquoted_text(request))
}

pub(crate) fn for_task(task: &Task) -> Option<Action> {
    if task.is_setup_check()
        || task.workflow_run
        || task.background
        || task.recovery_attempt
        || task.continuation_of.is_some()
        || !requests_review(&task.request)
    {
        return None;
    }
    parse(&task.request)
}

fn parse(request: &str) -> Option<Action> {
    let text = crate::share_reference::unquoted_text(request);
    let tail = text.split_once("comparing ")?.1;
    let dimensions_raw = tail.split(['.', '!', '?', ';', '\n']).next()?.trim();
    let dimensions_raw = dimensions_raw
        .strip_prefix("their ")
        .unwrap_or(dimensions_raw);
    if dimensions_raw.contains("quoted_text") {
        return None;
    }
    let comma_separated = dimensions_raw.replace(" and ", ",");
    let dimensions = comma_separated
        .split(',')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if dimensions.len() > MAX_DIMENSIONS
        || dimensions
            .iter()
            .any(|axis| axis.split_whitespace().count() > 6)
    {
        return None;
    }

    let operands = crate::pdf_navigation_request::quoted_operands(request)?;
    let finder = allows_finder_folder(request);
    let (folder, destination) = match operands.as_slice() {
        [folder, destination] if !finder => (
            Some(PathBuf::from(folder)),
            Some(PathBuf::from(destination)),
        ),
        [folder] if !finder => (Some(PathBuf::from(folder)), None),
        [destination] if finder => (None, Some(PathBuf::from(destination))),
        [] if finder => (None, None),
        _ => return None,
    };
    // A quoted output or explicit Markdown intent is part of this standalone
    // request. Other document formats stay with the ordinary planner.
    if destination.as_ref().is_some_and(|path| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("md"))
    }) || text.split_whitespace().any(|word| {
        matches!(
            word.trim_matches(['.', ',', '?']),
            "docx" | "word" | "google-docs"
        )
    }) || folder
        .as_deref()
        .is_some_and(|path| !Path::is_absolute(path))
    {
        return None;
    }
    let expected_count = expected_count(&text);
    if expected_count.is_some_and(|count| !(2..=MAX_SOURCES).contains(&count)) {
        return None;
    }
    let review = Request {
        folder,
        destination,
        dimensions,
        expected_count,
    };
    review.validate().ok()?;
    Some(Action::ReviewDocumentCollection { review })
}
