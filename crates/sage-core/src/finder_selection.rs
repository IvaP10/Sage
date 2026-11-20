//! Task-local metadata from the authenticated native Finder adapter.
use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{CoreError, CoreResult, execution::bridge::AdapterBridge, local_item_open};

pub(crate) const FEATURE: &str = "finder_selection_v1";
pub(crate) const OPERATION: &str = "resolve_finder_selection";
pub(crate) const MAX_ITEMS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FilenameOrder {
    Ascending,
    Descending,
}

impl FilenameOrder {
    pub(crate) fn compare(self, first: &Path, second: &Path) -> Ordering {
        match self {
            Self::Ascending => filename_order(first, second),
            Self::Descending => filename_order(second, first),
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Ascending => "Finder selection sorted by filename, ascending",
            Self::Descending => "Finder selection sorted by filename, descending",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    process_id: u32,
    paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    session: String,
    selection: Selection,
}

impl Binding {
    pub(crate) async fn capture(adapters: &AdapterBridge) -> CoreResult<Self> {
        if !adapters.supports_feature("native", FEATURE).await {
            return Err(CoreError::ExecutorUnavailable(
                "Connect a compatible Sage client to read the Finder selection".into(),
            ));
        }
        let session = adapters.session_id("native").await.ok_or_else(changed)?;
        Ok(Self {
            selection: observe(adapters, &session).await?,
            session,
        })
    }

    pub(crate) fn paths(&self) -> &[PathBuf] {
        &self.selection.paths
    }

    pub(crate) async fn recheck(&self, adapters: &AdapterBridge) -> CoreResult<()> {
        if !Uuid::parse_str(&self.session).is_ok_and(|id| !id.is_nil())
            || observe(adapters, &self.session).await? != self.selection
        {
            return Err(changed());
        }
        Ok(())
    }
}

async fn observe(adapters: &AdapterBridge, session: &str) -> CoreResult<Selection> {
    let mut selection: Selection = serde_json::from_value(
        adapters
            .request_in_session("native", session, OPERATION, json!({}))
            .await?,
    )?;
    if selection.process_id == 0 || !(1..=MAX_ITEMS).contains(&selection.paths.len()) {
        return Err(changed());
    }
    for path in &selection.paths {
        local_item_open::validate_input(path, None)?;
        if let Some(reason) = crate::policy::protected_path_reason(path) {
            return Err(CoreError::PolicyDenied(reason));
        }
    }
    // Finder can report the same selection in a different order. Compare
    // exact paths as a set and reject duplicate entries instead of collapsing them.
    selection.paths.sort_unstable();
    if selection.paths.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(changed());
    }
    Ok(selection)
}

fn changed() -> CoreError {
    CoreError::VerificationFailed(
        "The Finder selection changed. Select the intended files and try again.".into(),
    )
}

pub(crate) fn filename_order(first: &Path, second: &Path) -> Ordering {
    let name = |path: &Path| {
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_lowercase()
    };
    let (left, right) = (name(first), name(second));
    compare_natural(left.as_bytes(), right.as_bytes()).then_with(|| first.cmp(second))
}

fn compare_natural(mut left: &[u8], mut right: &[u8]) -> Ordering {
    while let (Some(&a), Some(&b)) = (left.first(), right.first()) {
        if a.is_ascii_digit() && b.is_ascii_digit() {
            let (left_run, left_rest) =
                left.split_at(left.iter().take_while(|byte| byte.is_ascii_digit()).count());
            let (right_run, right_rest) = right.split_at(
                right
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .count(),
            );
            let left_number =
                &left_run[left_run.iter().take_while(|&&byte| byte == b'0').count()..];
            let right_number =
                &right_run[right_run.iter().take_while(|&&byte| byte == b'0').count()..];
            let order = left_number
                .len()
                .cmp(&right_number.len())
                .then_with(|| left_number.cmp(right_number));
            if order != Ordering::Equal {
                return order;
            }
            left = left_rest;
            right = right_rest;
        } else {
            let order = a.cmp(&b);
            if order != Ordering::Equal {
                return order;
            }
            left = &left[1..];
            right = &right[1..];
        }
    }
    left.len().cmp(&right.len())
}

pub(crate) fn number(text: &str) -> Option<usize> {
    const SMALL: [&str; 20] = [
        "zero",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    let value = text
        .parse()
        .ok()
        .or_else(|| SMALL.iter().position(|word| *word == text))
        .or_else(|| {
            let (tens, units) = text.split_once(['-', ' ']).unwrap_or((text, ""));
            let tens = TENS.iter().position(|word| *word == tens)?;
            let units = if units.is_empty() {
                0
            } else {
                SMALL[1..10].iter().position(|word| *word == units)? + 1
            };
            Some((tens + 2) * 10 + units)
        })?;
    (1..=MAX_ITEMS).contains(&value).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_order_compares_digit_runs_without_overflow() {
        let mut paths = [
            "/tmp/IMG100000000000000000000.png",
            "/tmp/img10.png",
            "/tmp/Img2.png",
            "/tmp/img01.png",
            "/tmp/img9.png",
        ];
        paths.sort_by(|left, right| filename_order(Path::new(left), Path::new(right)));
        assert_eq!(
            paths,
            [
                "/tmp/img01.png",
                "/tmp/Img2.png",
                "/tmp/img9.png",
                "/tmp/img10.png",
                "/tmp/IMG100000000000000000000.png"
            ]
        );
    }
}
