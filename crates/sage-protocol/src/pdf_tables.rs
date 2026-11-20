//! Data exchanged between the PDF layout helper, Core and the workbook helper.

use serde::{Deserialize, Serialize};

pub const PDF_TABLE_REQUEST: &[u8; 8] = b"SAGETBL1";
pub const PDF_TABLE_RESPONSE: &[u8; 8] = b"SAGETBR1";
pub const WORKBOOK_WRITE_REQUEST: &[u8; 8] = b"SAGEXLW1";
pub const WORKBOOK_READ_REQUEST: &[u8; 8] = b"SAGEXLR1";
pub const WORKBOOK_RESPONSE: &[u8; 8] = b"SAGEXLA1";
pub const MAX_PAGES: usize = 256;
pub const MAX_TABLES: usize = 256;
pub const MAX_CELLS: usize = 32_768;
pub const MAX_TEXT_BYTES: usize = 768 * 1024;
pub const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_WORKBOOK_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PdfTables {
    pub version: u32,
    pub source_sha256: String,
    pub pages: Vec<PageTables>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageTables {
    pub status: PageStatus,
    pub tables: Vec<Table>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageStatus {
    Checked,
    NoGrid,
    NeedsReview,
    Unreadable,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub method: TableMethod,
    pub rows: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merges: Vec<CellSpan>,
    #[serde(default, skip_serializing_if = "TableLayout::is_ruled")]
    pub layout: TableLayout,
}

/// Zero-based inclusive coordinates. Only the top-left cell carries the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellSpan {
    pub row_start: usize,
    pub column_start: usize,
    pub row_end: usize,
    pub column_end: usize,
}

pub fn valid_merges(rows: &[Vec<String>], merges: &[CellSpan]) -> bool {
    if merges.is_empty() {
        return true;
    }
    let columns = rows.first().map_or(0, Vec::len);
    let slots = rows.len().saturating_mul(columns);
    if slots > MAX_CELLS
        || merges.len() > slots / 2
        || merges.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return false;
    }
    let mut used = vec![false; slots];
    for &span in merges {
        if span.row_start > span.row_end
            || span.column_start > span.column_end
            || span.row_end >= rows.len()
            || span.column_end >= columns
            || (span.row_start == span.row_end && span.column_start == span.column_end)
        {
            return false;
        }
        for (row, values) in rows
            .iter()
            .enumerate()
            .take(span.row_end + 1)
            .skip(span.row_start)
        {
            for column in span.column_start..=span.column_end {
                let anchor = row == span.row_start && column == span.column_start;
                if std::mem::replace(&mut used[row * columns + column], true)
                    || values
                        .get(column)
                        .is_none_or(|value| !anchor && !value.is_empty())
                {
                    return false;
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableMethod {
    TextLayer,
    Ocr,
    Mixed,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableLayout {
    #[default]
    Ruled,
    Borderless,
}

impl TableLayout {
    fn is_ruled(&self) -> bool {
        *self == Self::Ruled
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub pages: usize,
    pub text_layer_tables: usize,
    pub ocr_tables: usize,
    pub mixed_tables: usize,
    pub no_grid_pages: usize,
    pub unresolved_pages: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub merged_ranges: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub borderless_tables: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl Coverage {
    pub fn table_count(self) -> usize {
        self.text_layer_tables
            .saturating_add(self.ocr_tables)
            .saturating_add(self.mixed_tables)
    }

    pub fn is_valid(self) -> bool {
        (1..=MAX_PAGES).contains(&self.pages)
            && self.table_count() <= MAX_TABLES
            && self.no_grid_pages.saturating_add(self.unresolved_pages) <= self.pages
            && self.merged_ranges <= MAX_CELLS / 2
            && self.borderless_tables <= self.table_count()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worksheet {
    pub name: String,
    pub rows: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merges: Vec<CellSpan>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkbookReadback {
    pub workbook_sha256: String,
    pub worksheets_sha256: String,
}

impl PdfTables {
    pub fn validate(&self) -> Option<Coverage> {
        if self.version != 1
            || self.source_sha256.len() != 64
            || !self
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || !(1..=MAX_PAGES).contains(&self.pages.len())
        {
            return None;
        }
        let mut coverage = Coverage {
            pages: self.pages.len(),
            ..Coverage::default()
        };
        let (mut cells, mut text) = (0, 0);
        for page in &self.pages {
            match page.status {
                PageStatus::Checked if page.tables.is_empty() => return None,
                PageStatus::NoGrid | PageStatus::Unreadable if !page.tables.is_empty() => {
                    return None;
                }
                PageStatus::NoGrid => coverage.no_grid_pages += 1,
                PageStatus::NeedsReview | PageStatus::Unreadable => coverage.unresolved_pages += 1,
                PageStatus::Checked => (),
            }
            for table in &page.tables {
                let width = table.rows.first()?.len();
                if !(2..=128).contains(&table.rows.len())
                    || !(2..=64).contains(&width)
                    || table.rows.iter().any(|row| row.len() != width)
                    || !valid_merges(&table.rows, &table.merges)
                    || (table.layout == TableLayout::Borderless
                        && (table.rows.len() < 3 || !table.merges.is_empty()))
                {
                    return None;
                }
                cells += width * table.rows.len();
                if cells > MAX_CELLS {
                    return None;
                }
                coverage.merged_ranges += table.merges.len();
                if table.layout == TableLayout::Borderless {
                    coverage.borderless_tables += 1;
                }
                for value in table.rows.iter().flatten() {
                    if value.len() > 16_384
                        || value.chars().any(|character| {
                            (character.is_control() && !matches!(character, '\t' | '\n'))
                                || matches!(character, '\u{fffe}' | '\u{ffff}')
                        })
                    {
                        return None;
                    }
                    text += value.len();
                    if text > MAX_TEXT_BYTES {
                        return None;
                    }
                }
                match table.method {
                    TableMethod::TextLayer => coverage.text_layer_tables += 1,
                    TableMethod::Ocr => coverage.ocr_tables += 1,
                    TableMethod::Mixed => coverage.mixed_tables += 1,
                }
            }
        }
        coverage.is_valid().then_some(coverage)
    }

    /// The source index keeps page order and discloses pages the layout could
    /// not resolve. Every emitted table gets its own worksheet.
    pub fn worksheets(&self) -> Option<Vec<Worksheet>> {
        if self.validate()?.table_count() == 0 {
            return None;
        }
        let mut index = vec![
            ["PDF SHA-256", &self.source_sha256, "", ""]
                .map(str::to_owned)
                .to_vec(),
            ["Page", "Worksheet", "Extraction", "Status"]
                .map(str::to_owned)
                .to_vec(),
        ];
        let mut tables = Vec::new();
        for (page_index, page) in self.pages.iter().enumerate() {
            let page_number = (page_index + 1).to_string();
            for (table_index, table) in page.tables.iter().enumerate() {
                let name = format!("Page {page_number} Table {}", table_index + 1);
                let method = match table.method {
                    TableMethod::TextLayer => "Selectable text",
                    TableMethod::Ocr => "OCR",
                    TableMethod::Mixed => "Selectable text + OCR",
                };
                let status = match (table.layout, table.method) {
                    (TableLayout::Ruled, TableMethod::TextLayer) => "Extracted",
                    (TableLayout::Ruled, _) => "Check OCR text",
                    (TableLayout::Borderless, TableMethod::TextLayer) => "Check inferred columns",
                    (TableLayout::Borderless, _) => "Check inferred columns and OCR text",
                };
                index.push(vec![
                    page_number.clone(),
                    name.clone(),
                    method.into(),
                    status.into(),
                ]);
                tables.push(Worksheet {
                    name,
                    rows: table.rows.clone(),
                    merges: table.merges.clone(),
                });
            }
            let status = match page.status {
                PageStatus::Checked => continue,
                PageStatus::NoGrid => "No table detected",
                PageStatus::NeedsReview => "Some table cells or layout need review",
                PageStatus::Unreadable => "Page could not be inspected",
            };
            index.push(vec![
                page_number,
                String::new(),
                String::new(),
                status.into(),
            ]);
        }
        let mut workbook = vec![Worksheet {
            name: "Sources".into(),
            rows: index,
            merges: Vec::new(),
        }];
        workbook.append(&mut tables);
        Some(workbook)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borderless_tables_are_disclosed_in_coverage_and_the_source_index() {
        let mut document = PdfTables {
            version: 1,
            source_sha256: "aa".repeat(32),
            pages: vec![PageTables {
                status: PageStatus::Checked,
                tables: vec![Table {
                    method: TableMethod::Ocr,
                    rows: [["Site", "Count"], ["Pine", "0091"], ["Oak", "0084"]]
                        .map(|row| row.map(str::to_owned).to_vec())
                        .to_vec(),
                    merges: Vec::new(),
                    layout: TableLayout::Borderless,
                }],
            }],
        };
        let coverage = document.validate().unwrap();
        assert_eq!(coverage.borderless_tables, 1);
        let workbook = document.worksheets().unwrap();
        assert_eq!(
            workbook[0].rows[2],
            [
                "1",
                "Page 1 Table 1",
                "OCR",
                "Check inferred columns and OCR text"
            ]
        );
        assert_eq!(workbook[1].rows[1], ["Pine", "0091"]);
        assert!(
            !Coverage {
                borderless_tables: 2,
                ..coverage
            }
            .is_valid()
        );
        document.pages[0].tables[0].rows.pop();
        assert!(document.validate().is_none());
    }

    #[test]
    fn merged_cells_require_an_exact_rectangle_and_keep_contents_only_in_its_anchor() {
        let mut rows = vec![vec![String::new(); 3]; 3];
        rows[0][0] = "Combined header".into();
        let span = CellSpan {
            row_start: 0,
            column_start: 0,
            row_end: 1,
            column_end: 1,
        };
        assert!(valid_merges(&rows, &[span]));
        assert!(!valid_merges(
            &rows,
            &[
                span,
                CellSpan {
                    row_start: 1,
                    column_start: 1,
                    row_end: 2,
                    column_end: 2,
                }
            ]
        ));
        assert!(!valid_merges(&rows, &[CellSpan { row_end: 3, ..span }]));
        assert!(!valid_merges(
            &rows,
            &[CellSpan {
                row_end: 0,
                column_end: 0,
                ..span
            }]
        ));
        rows[1][1] = "Existing value".into();
        assert!(!valid_merges(&rows, &[span]));
    }
}
