//! Ground explicit source and workbook operands for a standalone export.

use std::path::Path;

use crate::domain::{Action, Task};

pub(crate) const DESCRIPTION: &str =
    "Read the reviewed PDF locally and export detected tables into one verified Excel workbook.";

fn words(text: &str) -> Vec<&str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect()
}

pub(crate) fn explicit_current_pdf(request: &str) -> bool {
    let text = crate::share_reference::unquoted_text(request);
    let words = words(&text);
    words.iter().enumerate().any(|(index, word)| {
        if !matches!(*word, "this" | "that" | "current" | "selected" | "active") {
            return false;
        }
        let mut tail = &words[index + 1..];
        if matches!(tail.first(), Some(&("local" | "open"))) {
            tail = &tail[1..];
        }
        matches!(tail, ["pdf", ..])
            || matches!(tail, [count, "page" | "pages", "pdf", ..] if count.parse::<u32>().is_ok_and(|pages| pages > 0))
    })
}

pub(crate) fn for_task(task: &Task) -> Option<Action> {
    if task.is_setup_check()
        || task.workflow_run
        || task.background
        || task.recovery_attempt
        || task.continuation_of.is_some()
    {
        return None;
    }
    parse(&task.request)
}

fn parse(request: &str) -> Option<Action> {
    let text =
        crate::share_reference::unquoted_text(crate::intent::strip_request_preamble(request));
    let text = text.trim().trim_end_matches(['.', '!', '?']).trim_end();
    let text = text
        .strip_prefix("hey sage, ")
        .or_else(|| text.strip_prefix("hey sage "))
        .unwrap_or(text);
    let text = text.strip_prefix("please ").unwrap_or(text);
    let text = text
        .strip_prefix("i want to ")
        .or_else(|| text.strip_prefix("i'd like to "))
        .unwrap_or(text);
    let parts = words(text);
    if !matches!(
        parts.first(),
        Some(&("export" | "extract" | "convert" | "copy" | "save"))
    ) || !parts.iter().any(|word| matches!(*word, "table" | "tables"))
        || parts.iter().any(|word| {
            matches!(
                *word,
                "and" | "then" | "also" | "or" | "not" | "except" | "unless" | "only"
            )
        })
        || text.contains([',', ';', '\n'])
    {
        return None;
    }

    let mut source = None;
    let mut destination = None;
    for value in crate::pdf_navigation_request::quoted_operands(request)? {
        let path = Path::new(value);
        if !path.is_absolute() {
            return None;
        }
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "pdf" if source.is_none() => source = Some(path.to_path_buf()),
            "xlsx" if destination.is_none() => destination = Some(path.to_path_buf()),
            _ => return None,
        }
    }
    let current_pdf = explicit_current_pdf(request);
    if current_pdf == source.is_some() {
        return None;
    }
    if destination.is_none()
        && ![
            " excel",
            " an excel file",
            " an excel workbook",
            " xlsx",
            " an xlsx file",
            " an xlsx workbook",
            " a workbook",
            " a spreadsheet",
        ]
        .iter()
        .any(|ending| text.ends_with(ending))
    {
        return None;
    }
    if destination.is_some() && !text.ends_with("quoted_text") {
        return None;
    }
    let action = Action::ExportPdfTables {
        source,
        destination,
    };
    crate::pdf_tables::validate(&action).ok()?;
    Some(action)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn binds_current_pdf_or_exact_paths_without_assuming_unrequested_destinations() {
        assert_eq!(
            parse("Hey Sage, I want to extract all the tables from this 200-page PDF into Excel."),
            Some(Action::ExportPdfTables {
                source: None,
                destination: None
            })
        );
        assert_eq!(
            parse("Export the tables from \"/tmp/Field review.pdf\" into \"/tmp/Results.xlsx\"."),
            Some(Action::ExportPdfTables {
                source: Some(PathBuf::from("/tmp/Field review.pdf")),
                destination: Some(PathBuf::from("/tmp/Results.xlsx")),
            })
        );
        for request in [
            "Extract the tables from this PDF into Excel and send it.",
            "Extract tables from this PDF into an Excel workbook on my Desktop.",
            "Extract tables from this PDF and /tmp/second.pdf into Excel.",
            "Show me how to extract tables from this PDF into Excel.",
            "Extract the tables from these PDFs into Excel.",
        ] {
            assert!(parse(request).is_none(), "{request}");
        }
    }
}
