use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::{
    contracts::ResourceScope,
    domain::{Action, Task},
    download_rename::{Rename, Window},
    folder_organization::Request,
    folder_topics::{self, Rule},
    intent::{quoted_literal, strip_prefix_ascii, strip_request_preamble, strip_suffix_ascii},
};

pub(crate) const DESCRIPTION: &str =
    "Use the bound folder and grouping rule. Only the reviewed folder is eligible.";

pub(crate) fn for_task(task: &Task) -> Option<Action> {
    if task.background
        || task.workflow_run
        || task.is_setup_check()
        || task.intent.is_some()
        || task.continuation_of.is_some()
        || !task.actions.is_empty()
    {
        return None;
    }
    let scopes = &task.contract.as_ref()?.resources;
    parse_at(&task.request, scopes, task.created_at)
        .map(|organization| Action::OrganizeFolder { organization })
}

fn strip_any<'a>(text: &'a str, endings: &[&str]) -> &'a str {
    endings
        .iter()
        .find_map(|ending| strip_suffix_ascii(text, ending))
        .unwrap_or(text)
}

fn command_text(text: &str) -> &str {
    let text = text.trim();
    strip_request_preamble(strip_prefix_ascii(text, "Hey Sage, ").unwrap_or(text))
}

const PREVIEW_COMMANDS: &[&str] = &[
    "preview organizing ",
    "preview the organization of ",
    "show me how you would organize ",
    "show me how you'd organize ",
];

const NO_CHANGES: &[&str] = &[
    ", but don't change anything yet",
    ", but do not change anything yet",
    ", but don't change anything",
    ", but do not change anything",
    " without changing any files",
    " without moving anything",
    " without changing anything",
    ", for preview only",
];

pub(crate) fn applies_preview(text: &str) -> bool {
    let text = command_text(text)
        .trim_end_matches(['.', '?', '!'])
        .trim_end();
    let Some(operand) = strip_prefix_ascii(text, "apply ") else {
        return false;
    };
    let operand = ["this ", "that ", "the "]
        .iter()
        .find_map(|prefix| strip_prefix_ascii(operand, prefix))
        .unwrap_or(operand);
    ["preview", "folder preview", "organization preview"]
        .iter()
        .any(|name| operand.eq_ignore_ascii_case(name))
}

pub(crate) fn wants_preview(text: &str) -> bool {
    let text = command_text(text)
        .trim_end_matches(['.', '?', '!'])
        .trim_end();
    PREVIEW_COMMANDS
        .iter()
        .any(|prefix| strip_prefix_ascii(text, prefix).is_some())
        || NO_CHANGES
            .iter()
            .any(|suffix| strip_suffix_ascii(text, suffix).is_some())
}

pub(crate) fn parse(text: &str, scopes: &[ResourceScope]) -> Option<Request> {
    parse_at(text, scopes, Utc::now())
}

fn parse_at(text: &str, scopes: &[ResourceScope], requested_at: DateTime<Utc>) -> Option<Request> {
    if text.len() > crate::intent::MAX_INTENT_BYTES || text.chars().any(char::is_control) {
        return None;
    }
    let text = command_text(text)
        .trim_end_matches(['.', '?', '!'])
        .trim_end();
    let preview = wants_preview(text);
    let text = strip_any(text, NO_CHANGES);
    let text = strip_any(
        text,
        &[
            ", but don't delete anything",
            ", but do not delete anything",
            " without deleting anything",
        ],
    );
    if let Some(request) = downloaded_rename(text, scopes, preview, requested_at)
        .or_else(|| by_topic(text, scopes, preview))
    {
        return Some(request);
    }
    let text = strip_any(text, &[" by extension"]);
    let target = if let Some(operand) = PREVIEW_COMMANDS
        .iter()
        .copied()
        .chain(["organize ", "sort ", "clean up "])
        .find_map(|prefix| strip_prefix_ascii(text, prefix))
    {
        let operand = strip_prefix_ascii(operand, "the files in ")
            .or_else(|| strip_prefix_ascii(operand, "files in "))
            .unwrap_or(operand);
        folder(operand, scopes)?
    } else if let Some(operand) = strip_prefix_ascii(text, "show me what ") {
        let subject = strip_any(
            operand,
            &[
                " would look like if you organized everything into separate folders",
                " would look like if you organized the files into separate folders",
                " would look like if you grouped the files",
            ],
        );
        if !preview || subject == operand {
            return None;
        }
        folder(subject, scopes)?
    } else {
        let (description, command) = text.split_once(". ")?;
        if !["clean it up", "organize it", "sort it"]
            .iter()
            .any(|verb| command.eq_ignore_ascii_case(verb))
        {
            return None;
        }
        let subject = strip_any(
            description,
            &[
                " is a mess",
                " is messy",
                " is cluttered",
                " is disorganized",
                " needs organizing",
            ],
        );
        if subject == description {
            return None;
        }
        folder(subject, scopes)?
    };
    let request = Request {
        root: target,
        rules: Vec::new(),
        topic_rules: Vec::new(),
        downloaded_rename: None,
        preview,
    };
    request.validate().ok()?;
    Some(request)
}

fn split_unquoted<'a>(text: &'a str, separator: &str) -> Option<(&'a str, &'a str)> {
    let index = text
        .to_ascii_lowercase()
        .rmatch_indices(separator)
        .map(|(index, _)| index)
        .find(|index| {
            text[..*index]
                .bytes()
                .filter(|byte| *byte == b'"')
                .count()
                .is_multiple_of(2)
        })?;
    Some((text[..index].trim(), text[index + separator.len()..].trim()))
}

fn phrase<'a>(text: &'a str, prefixes: &[&str]) -> &'a str {
    prefixes
        .iter()
        .find_map(|prefix| strip_prefix_ascii(text, prefix))
        .unwrap_or(text)
}

fn name(text: &str) -> Option<&str> {
    if let Some((value, rest)) = quoted_literal(text) {
        return rest.is_empty().then_some(value);
    }
    (!text.contains('"') && !text.is_empty()).then_some(text)
}

fn extensions(text: &str) -> Option<Vec<String>> {
    let text = text.to_ascii_lowercase();
    if ["documents", "papers", "reports"].contains(&text.as_str()) {
        return Some(Vec::new());
    }
    let format = strip_any(&text, &[" files", " documents", " papers"]);
    let format = if folder_topics::supported(format) {
        format
    } else {
        format.strip_suffix('s')?
    };
    (format.bytes().all(|byte| byte.is_ascii_alphanumeric()) && folder_topics::supported(format))
        .then(|| vec![format.to_owned()])
}

fn downloaded_rename(
    text: &str,
    scopes: &[ResourceScope],
    preview: bool,
    requested_at: DateTime<Utc>,
) -> Option<Request> {
    let (file, destination) = if let Some(cases) = strip_prefix_ascii(text, "find ") {
        [
            ", and rename it to ",
            " and rename it to ",
            ", then rename it to ",
            " then rename it to ",
        ]
        .iter()
        .find_map(|separator| split_unquoted(cases, separator))?
    } else {
        split_unquoted(strip_prefix_ascii(text, "rename ")?, " to ")?
    };
    let file = phrase(file, &["the ", "my "]);
    let (format, source) = [" that i downloaded ", " i downloaded ", " downloaded "]
        .iter()
        .find_map(|separator| split_unquoted(file, separator))?;
    let (format, when, subject) = if let Some((when, subject)) = split_unquoted(source, " about ") {
        (format, when, subject)
    } else {
        let (format, subject) = split_unquoted(format, " about ")?;
        (format, source, subject)
    };
    let [extension] = extensions(format)?.try_into().ok()?;
    let (when, root) = split_unquoted(when, " in ")
        .and_then(|(date, place)| Some((date, folder(place, scopes)?)))
        .or_else(|| match scopes {
            [scope] => Some((when, scope.root.clone())),
            [] => Some((
                when,
                directories::UserDirs::new()?.download_dir()?.to_path_buf(),
            )),
            _ => None,
        })?;
    let window = Window::local_date(when, requested_at)?;
    let destination = name(destination)?;
    let stem = strip_suffix_ascii(destination, &format!(".{extension}")).unwrap_or(destination);
    let request = Request {
        root,
        rules: Vec::new(),
        topic_rules: Vec::new(),
        downloaded_rename: Some(Rename {
            topic: name(subject)?.into(),
            extension,
            window,
            stem: stem.into(),
        }),
        preview,
    };
    request.validate().ok()?;
    Some(request)
}

fn by_topic(text: &str, scopes: &[ResourceScope], preview: bool) -> Option<Request> {
    let (input, destination) = if let Some(creation) =
        strip_prefix_ascii(text, "create a folder called ")
            .or_else(|| strip_prefix_ascii(text, "create a folder named "))
    {
        let (destination, input) = split_unquoted(creation, ", find ")?;
        let operands = strip_any(
            input,
            &[
                ", and organize them inside it",
                ", and move them into it",
                ", and put them in it",
                " and organize them inside it",
                " and move them into it",
                " and put them in it",
            ],
        );
        if operands == input {
            return None;
        }
        (operands, destination)
    } else {
        let input = PREVIEW_COMMANDS
            .iter()
            .copied()
            .chain(["organize ", "collect ", "move ", "sort ", "put "])
            .find_map(|prefix| strip_prefix_ascii(text, prefix))?;
        split_unquoted(input, " into ")?
    };
    let (query, source) = [" from ", " in "].iter().find_map(|separator| {
        let (query, operand) = split_unquoted(input, separator)?;
        Some((query, folder(operand, scopes)?))
    })?;
    let query = phrase(phrase(query, &["all "]), &["my ", "the "]);
    let (subject, formats) = if let Some((format, subject)) =
        split_unquoted(query, " about ").or_else(|| split_unquoted(query, " on "))
    {
        (subject, extensions(format)?)
    } else {
        let (subject, format) = query.rsplit_once(' ')?;
        (subject, extensions(format)?)
    };
    let destination = phrase(
        destination,
        &[
            "a folder called ",
            "a folder named ",
            "the folder ",
            "a folder ",
        ],
    );
    let request = Request {
        root: source,
        rules: Vec::new(),
        topic_rules: vec![Rule {
            topic: name(subject)?.to_owned(),
            folder: name(destination)?.to_owned(),
            extensions: formats,
        }],
        downloaded_rename: None,
        preview,
    };
    request.validate().ok()?;
    Some(request)
}

fn folder(operand: &str, scopes: &[ResourceScope]) -> Option<PathBuf> {
    if let Some((path, rest)) = quoted_literal(operand) {
        return rest.is_empty().then(|| PathBuf::from(path));
    }
    if operand.starts_with('/') && !operand.chars().any(char::is_whitespace) {
        return Some(operand.into());
    }
    let name = operand.to_ascii_lowercase();
    if name == "this folder" {
        let [scope] = scopes else { return None };
        return Some(scope.root.clone());
    }
    let name = name
        .strip_prefix("my ")
        .or_else(|| name.strip_prefix("the "))
        .unwrap_or(&name);
    let name = name.strip_suffix(" folder").unwrap_or(name);
    let locations = directories::UserDirs::new()?;
    Some(
        match name {
            "desktop" => locations.desktop_dir()?,
            "downloads" => locations.download_dir()?,
            "documents" => locations.document_dir()?,
            "pictures" | "photos" => locations.picture_dir()?,
            "music" => locations.audio_dir()?,
            "movies" | "videos" => locations.video_dir()?,
            "public" => locations.public_dir()?,
            _ => return None,
        }
        .to_path_buf(),
    )
}
