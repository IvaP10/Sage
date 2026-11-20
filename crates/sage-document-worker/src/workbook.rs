use std::io::{self, Cursor, Read, Write};

use calamine::{Data, Reader, Xlsx};
use sage_protocol::pdf_tables::{
    CellSpan, MAX_CELLS, MAX_JSON_BYTES, MAX_PAGES, MAX_TABLES, MAX_WORKBOOK_BYTES, PdfTables,
    WORKBOOK_RESPONSE, WORKBOOK_WRITE_REQUEST, WorkbookReadback, Worksheet, valid_merges,
};
use sha2::{Digest, Sha256};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const BOOK_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const DOC_REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE_REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPE_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;

pub(super) fn run(
    magic: &[u8; 8],
    input: &mut impl Read,
    output: &mut impl Write,
) -> io::Result<()> {
    let mut nonce = [0; 32];
    input.read_exact(&mut nonce)?;
    let writing = magic == WORKBOOK_WRITE_REQUEST;
    let result = read_request(
        input,
        if writing {
            MAX_JSON_BYTES
        } else {
            MAX_WORKBOOK_BYTES
        },
    )
    .and_then(|payload| {
        if writing {
            let tables: PdfTables = serde_json::from_slice(&payload).map_err(io::Error::other)?;
            let sheets = tables.worksheets().ok_or_else(invalid)?;
            write_workbook(&sheets)
        } else {
            serde_json::to_vec(&read_workbook(&payload)?).map_err(io::Error::other)
        }
    });
    let (status, payload) = match result {
        Ok(data) => (0, data),
        Err(_) => (
            1,
            b"The local workbook could not be written or checked.".to_vec(),
        ),
    };
    output.write_all(WORKBOOK_RESPONSE)?;
    output.write_all(&nonce)?;
    output.write_all(&[status])?;
    output.write_all(&(payload.len() as u32).to_be_bytes())?;
    output.write_all(&payload)?;
    output.flush()
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid workbook data")
}

fn read_request(input: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if !(1..=limit).contains(&length) {
        return Err(invalid());
    }
    let mut digest = [0; 32];
    input.read_exact(&mut digest)?;
    let mut payload = vec![0; length];
    input.read_exact(&mut payload)?;
    if input.read(&mut [0])? != 0 || Sha256::digest(&payload).as_slice() != digest {
        return Err(invalid());
    }
    Ok(payload)
}

fn write_workbook(sheets: &[Worksheet]) -> io::Result<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file("[Content_Types].xml", options)?;
    write!(
        zip,
        r#"{XML}<Types xmlns="{CONTENT_TYPE_NS}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#
    )?;
    for index in 1..=sheets.len() {
        write!(
            zip,
            r#"<Override PartName="/xl/worksheets/sheet{index}.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
        )?;
    }
    zip.write_all(b"</Types>")?;

    zip.start_file("_rels/.rels", options)?;
    write!(
        zip,
        r#"{XML}<Relationships xmlns="{PACKAGE_REL_NS}"><Relationship Id="rId1" Type="{DOC_REL_NS}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
    )?;

    zip.start_file("xl/workbook.xml", options)?;
    write!(
        zip,
        r#"{XML}<workbook xmlns="{BOOK_NS}" xmlns:r="{DOC_REL_NS}"><sheets>"#
    )?;
    for (index, sheet) in sheets.iter().enumerate() {
        let id = index + 1;
        let name = quick_xml::escape::escape(&sheet.name);
        write!(
            zip,
            r#"<sheet name="{name}" sheetId="{id}" r:id="rId{id}"/>"#
        )?;
    }
    zip.write_all(b"</sheets></workbook>")?;

    zip.start_file("xl/_rels/workbook.xml.rels", options)?;
    write!(zip, r#"{XML}<Relationships xmlns="{PACKAGE_REL_NS}">"#)?;
    for index in 1..=sheets.len() {
        write!(
            zip,
            r#"<Relationship Id="rId{index}" Type="{DOC_REL_NS}/worksheet" Target="worksheets/sheet{index}.xml"/>"#
        )?;
    }
    zip.write_all(b"</Relationships>")?;

    for (position, sheet) in sheets.iter().enumerate() {
        zip.start_file(format!("xl/worksheets/sheet{}.xml", position + 1), options)?;
        write_sheet(&mut zip, sheet)?;
    }
    let bytes = zip.finish()?.into_inner();
    if bytes.len() > MAX_WORKBOOK_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

fn write_sheet(output: &mut impl Write, sheet: &Worksheet) -> io::Result<()> {
    if !valid_merges(&sheet.rows, &sheet.merges) {
        return Err(invalid());
    }
    write!(output, r#"{XML}<worksheet xmlns="{BOOK_NS}"><sheetData>"#)?;
    let columns: Vec<_> = (0..sheet.rows[0].len()).map(column_name).collect();
    for (index, row) in sheet.rows.iter().enumerate() {
        let number = index + 1;
        write!(output, r#"<row r="{number}">"#)?;
        for (column, value) in columns.iter().zip(row) {
            let protected = protect_excel_escapes(value);
            let text = quick_xml::escape::escape(&protected);
            // Explicit string cells preserve leading zeros and prevent data
            // beginning with formula syntax from becoming a formula.
            write!(
                output,
                r#"<c r="{column}{number}" t="inlineStr"><is><t xml:space="preserve">{text}</t></is></c>"#
            )?;
        }
        output.write_all(b"</row>")?;
    }
    output.write_all(b"</sheetData>")?;
    if !sheet.merges.is_empty() {
        write!(output, r#"<mergeCells count="{}">"#, sheet.merges.len())?;
        for span in &sheet.merges {
            write!(
                output,
                r#"<mergeCell ref="{}{}:{}{}"/>"#,
                columns[span.column_start],
                span.row_start + 1,
                columns[span.column_end],
                span.row_end + 1
            )?;
        }
        output.write_all(b"</mergeCells>")?;
    }
    output.write_all(b"</worksheet>")
}

fn column_name(index: usize) -> String {
    let mut number = index + 1;
    let mut letters = Vec::new();
    while number > 0 {
        let zero_based = number - 1;
        letters.push(char::from(b'A' + (zero_based % 26) as u8));
        number = zero_based / 26;
    }
    letters.into_iter().rev().collect()
}

fn protect_excel_escapes(text: &str) -> String {
    let mut value = String::with_capacity(text.len());
    for (index, character) in text.char_indices() {
        if character == '_'
            && text.as_bytes().get(index..index + 7).is_some_and(|bytes| {
                bytes[1] == b'x'
                    && bytes[2..6].iter().all(u8::is_ascii_hexdigit)
                    && bytes[6] == b'_'
            })
        {
            value.push_str("_x005F_");
        } else {
            value.push(character);
        }
    }
    value
}

fn read_workbook(bytes: &[u8]) -> io::Result<WorkbookReadback> {
    super::checked_archive(bytes).map_err(io::Error::other)?;
    let mut book = Xlsx::new(Cursor::new(bytes)).map_err(io::Error::other)?;
    let names = book.sheet_names();
    if names.first().is_none_or(|name| name != "Sources")
        || !(2..=MAX_TABLES + 1).contains(&names.len())
    {
        return Err(invalid());
    }
    let mut sheets = Vec::with_capacity(names.len());
    let mut cell_count = 0;
    for (index, name) in names.into_iter().enumerate() {
        let cells = book.worksheet_range(&name).map_err(io::Error::other)?;
        let formulas = book.worksheet_formula(&name).map_err(io::Error::other)?;
        let rows = if index == 0 {
            MAX_PAGES + MAX_TABLES + 2
        } else {
            128
        };
        if cells.start() != Some((0, 0))
            || cells.height() > rows
            || cells.width() > 64
            || !formulas.is_empty()
        {
            return Err(invalid());
        }
        cell_count += cells.width() * cells.height();
        if cell_count > MAX_CELLS + (MAX_PAGES + MAX_TABLES + 2) * 4 {
            return Err(invalid());
        }
        let rows = cells
            .rows()
            .map(|row| {
                row.iter()
                    .map(|cell| match cell {
                        Data::String(text) => Ok(text.clone()),
                        _ => Err(invalid()),
                    })
                    .collect::<io::Result<Vec<_>>>()
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut merges: Vec<_> = book
            .merge_cells_by_sheet_name(&name)
            .map_err(io::Error::other)?
            .into_iter()
            .map(|range| CellSpan {
                row_start: range.start.0 as usize,
                column_start: range.start.1 as usize,
                row_end: range.end.0 as usize,
                column_end: range.end.1 as usize,
            })
            .collect();
        merges.sort_unstable();
        if (index == 0 && !merges.is_empty()) || !valid_merges(&rows, &merges) {
            return Err(invalid());
        }
        sheets.push(Worksheet { name, rows, merges });
    }
    let encoded = serde_json::to_vec(&sheets).map_err(io::Error::other)?;
    Ok(WorkbookReadback {
        workbook_sha256: format!("{:x}", Sha256::digest(bytes)),
        worksheets_sha256: format!("{:x}", Sha256::digest(&encoded)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbook_round_trip_preserves_strings_and_empty_trailing_cells() {
        let sheets = [
            Worksheet {
                name: "Sources".into(),
                rows: vec![vec!["Page".into(), "Worksheet".into()]],
                merges: Vec::new(),
            },
            Worksheet {
                name: "Page 1 Table 1".into(),
                rows: vec![
                    vec!["=1+1".into(), "0042".into(), String::new()],
                    vec![" <A>&\t\n漢字 ".into(), "_x0041_".into(), "_x005F_".into()],
                    vec![String::new(), String::new(), String::new()],
                ],
                merges: Vec::new(),
            },
        ];
        let bytes = write_workbook(&sheets).unwrap();
        let checked = read_workbook(&bytes).unwrap();
        assert_eq!(
            checked.workbook_sha256,
            format!("{:x}", Sha256::digest(&bytes))
        );
        assert_eq!(
            checked.worksheets_sha256,
            format!("{:x}", Sha256::digest(serde_json::to_vec(&sheets).unwrap()))
        );
    }

    #[test]
    fn workbook_readback_hashes_merge_geometry_and_protects_covered_values() {
        let spans = [
            CellSpan {
                row_start: 0,
                column_start: 0,
                row_end: 0,
                column_end: 1,
            },
            CellSpan {
                row_start: 1,
                column_start: 0,
                row_end: 2,
                column_end: 0,
            },
        ];
        let mut sheets = [
            Worksheet {
                name: "Sources".into(),
                rows: vec![vec!["Page".into()]],
                merges: Vec::new(),
            },
            Worksheet {
                name: "Page 1 Table 1".into(),
                rows: vec![
                    vec!["Combined header".into(), String::new(), "Status".into()],
                    vec!["Quarter".into(), "Reference".into(), "Open".into()],
                    vec![String::new(), "Data".into(), "Closed".into()],
                ],
                merges: spans.to_vec(),
            },
        ];
        let checked = read_workbook(&write_workbook(&sheets).unwrap()).unwrap();
        assert_eq!(
            checked.worksheets_sha256,
            format!("{:x}", Sha256::digest(serde_json::to_vec(&sheets).unwrap()))
        );
        sheets[1].merges.pop();
        let changed = read_workbook(&write_workbook(&sheets).unwrap()).unwrap();
        assert_ne!(changed.worksheets_sha256, checked.worksheets_sha256);
        sheets[1].rows[0][1] = "Conflicting value".into();
        assert!(write_workbook(&sheets).is_err());
    }
}
