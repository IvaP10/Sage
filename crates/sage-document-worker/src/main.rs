#![deny(unsafe_op_in_unsafe_fn)]

mod heap_budget;
mod pdf_merge;
mod workbook;
#[global_allocator]
static ALLOCATOR: heap_budget::BoundedAllocator =
    heap_budget::BoundedAllocator::new(heap_budget::MAX_HEAP_BYTES);

use std::io::{self, Cursor, Read, Write};

use calamine::{Data, Reader, open_workbook_auto_from_rs};
use quick_xml::{Reader as XmlReader, events::Event};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

const REQUEST_MAGIC: &[u8; 8] = b"SAGEDOC1";
const RESPONSE_MAGIC: &[u8; 8] = b"SAGEDOR1";
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_TEXT_BYTES: usize = 512 * 1024;
const MAX_SEGMENTS: usize = 10_000;
const MAX_PDF_PAGES: usize = 4_096;
const MAX_ARCHIVE_ENTRIES: usize = 4_096;
const MAX_XML_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SPREADSHEETS: usize = 128;
const MAX_SPREADSHEET_CELLS: usize = 20_000;
const MAX_XML_EVENTS: usize = 500_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DocumentFormat {
    Pdf,
    Docx,
    Pptx,
    Xls,
    Xlsx,
    Xlsb,
    Xlsm,
    Ods,
}

impl TryFrom<u8> for DocumentFormat {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Pdf),
            1 => Ok(Self::Docx),
            2 => Ok(Self::Pptx),
            3 => Ok(Self::Xls),
            4 => Ok(Self::Xlsx),
            5 => Ok(Self::Xlsb),
            6 => Ok(Self::Xlsm),
            7 => Ok(Self::Ods),
            _ => Err("unsupported document format"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentExtraction {
    version: u32,
    format: DocumentFormat,
    source_sha256: String,
    complete: bool,
    ocr_pages: Vec<u32>,
    sections: Vec<DocumentSection>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentSection {
    location: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<DocumentRegion>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentRegion {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

struct ExtractedSections {
    sections: Vec<DocumentSection>,
    ocr_pages: Vec<u32>,
    text_bytes: usize,
    complete: bool,
}

fn main() {
    if let Err(error) = apply_resource_limits().and_then(|()| {
        #[cfg(all(target_os = "macos", feature = "sandbox-probe"))]
        if std::env::args_os()
            .nth(1)
            .is_some_and(|argument| argument == "--sandbox-probe")
        {
            return sandbox_probe::run();
        }
        run()
    }) {
        eprintln!("sage-document-worker: {error}");
        std::process::exit(2);
    }
}

#[cfg(all(target_os = "macos", feature = "sandbox-probe"))]
mod sandbox_probe;

fn run() -> io::Result<()> {
    if std::env::args_os().len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "document worker accepts no command-line arguments",
        ));
    }
    let mut input = io::stdin().lock();
    let mut magic = [0_u8; 8];
    input.read_exact(&mut magic)?;
    if &magic == sage_protocol::pdf_merge::BUILD_REQUEST {
        return pdf_merge::run(&mut input, &mut io::stdout().lock());
    }
    if matches!(&magic, sage_protocol::pdf_tables::WORKBOOK_WRITE_REQUEST | sage_protocol::pdf_tables::WORKBOOK_READ_REQUEST) {
        return workbook::run(&magic, &mut input, &mut io::stdout().lock());
    }
    if &magic != REQUEST_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported document worker request",
        ));
    }
    let mut nonce = [0_u8; 32];
    input.read_exact(&mut nonce)?;
    let mut format_code = [0_u8; 1];
    input.read_exact(&mut format_code)?;
    let format = DocumentFormat::try_from(format_code[0])
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))?;
    let mut source_length = [0_u8; 4];
    input.read_exact(&mut source_length)?;
    let source_length = u32::from_be_bytes(source_length) as usize;
    if source_length == 0 || source_length > MAX_SOURCE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "document source exceeds its byte limit",
        ));
    }
    let mut expected_sha256 = [0_u8; 32];
    input.read_exact(&mut expected_sha256)?;
    let mut source = vec![0; source_length];
    input.read_exact(&mut source)?;
    let mut trailing = [0_u8; 1];
    if input.read(&mut trailing)? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "document request contains trailing data",
        ));
    }
    if Sha256::digest(&source).as_slice() != expected_sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "document source digest did not match",
        ));
    }

    let extraction = match extract(format, &source) {
        Ok(extraction) => extraction,
        Err(_) => {
            write_response(
                &nonce,
                1,
                b"Document is malformed, encrypted, or unsupported.",
            )?;
            return Ok(());
        }
    };
    let payload = serde_json::to_vec(&extraction)
        .map_err(|_| io::Error::other("document result could not be serialized"))?;
    if payload.len() > MAX_RESPONSE_BYTES {
        write_response(&nonce, 1, b"Document extraction exceeded its output limit.")?;
        return Ok(());
    }
    write_response(&nonce, 0, &payload)
}

fn write_response(nonce: &[u8; 32], status: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "document worker response exceeds its byte limit",
        ));
    }
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "response is too large"))?;
    let mut output = io::stdout().lock();
    output.write_all(RESPONSE_MAGIC)?;
    output.write_all(nonce)?;
    output.write_all(&[status])?;
    output.write_all(&length.to_be_bytes())?;
    output.write_all(payload)?;
    output.flush()
}

fn extract(format: DocumentFormat, source: &[u8]) -> Result<DocumentExtraction, String> {
    let mut result = ExtractedSections {
        sections: Vec::new(),
        ocr_pages: Vec::new(),
        text_bytes: 0,
        complete: true,
    };
    match format {
        DocumentFormat::Pdf => extract_pdf(source, &mut result)?,
        DocumentFormat::Docx => extract_docx(source, &mut result)?,
        DocumentFormat::Pptx => extract_pptx(source, &mut result)?,
        DocumentFormat::Xls
        | DocumentFormat::Xlsx
        | DocumentFormat::Xlsb
        | DocumentFormat::Xlsm
        | DocumentFormat::Ods => extract_spreadsheet(source, format, &mut result)?,
    }
    if result.sections.is_empty() && result.ocr_pages.is_empty() {
        result.complete = false;
    }
    Ok(DocumentExtraction {
        version: 1,
        format,
        source_sha256: format!("{:x}", Sha256::digest(source)),
        complete: result.complete,
        ocr_pages: result.ocr_pages,
        sections: result.sections,
    })
}

fn extract_pdf(source: &[u8], result: &mut ExtractedSections) -> Result<(), String> {
    if !source.starts_with(b"%PDF-") {
        return Err("PDF signature is invalid".into());
    }
    let pages = pdf_extract::extract_text_from_mem_by_pages(source)
        .map_err(|_| "PDF parser rejected the document".to_owned())?;
    if pages.len() > MAX_PDF_PAGES {
        result.complete = false;
    }
    for (index, page) in pages.into_iter().take(MAX_PDF_PAGES).enumerate() {
        if page.trim().is_empty() {
            result.ocr_pages.push((index + 1) as u32);
            continue;
        }
        if !push_section(result, format!("page:{}", index + 1), &page) {
            break;
        }
    }
    Ok(())
}

fn extract_docx(source: &[u8], result: &mut ExtractedSections) -> Result<(), String> {
    let mut archive = checked_archive(source)?;
    if !archive.file_names().any(|name| name == "word/document.xml") {
        return Err("Word document part is missing".into());
    }
    let xml = read_zip_part(&mut archive, "word/document.xml")?;
    let (paragraphs, complete) = extract_ooxml_paragraphs(&xml)?;
    result.complete &= complete;
    for (index, text) in paragraphs.into_iter().enumerate() {
        if !push_section(result, format!("paragraph:{}", index + 1), &text) {
            break;
        }
    }
    Ok(())
}

fn extract_pptx(source: &[u8], result: &mut ExtractedSections) -> Result<(), String> {
    let mut archive = checked_archive(source)?;
    if !archive
        .file_names()
        .any(|name| name == "ppt/presentation.xml")
    {
        return Err("Presentation part is missing".into());
    }
    let mut slides = archive
        .file_names()
        .filter_map(|name| parse_slide_number(name).map(|number| (number, name.to_owned())))
        .collect::<Vec<_>>();
    slides.sort_unstable_by_key(|(number, _)| *number);
    if slides.is_empty() {
        return Err("Presentation has no readable slides".into());
    }
    if slides.len() > MAX_PDF_PAGES {
        slides.truncate(MAX_PDF_PAGES);
        result.complete = false;
    }
    for (slide_number, name) in slides {
        let xml = read_zip_part(&mut archive, &name)?;
        let (paragraphs, complete) = extract_ooxml_paragraphs(&xml)?;
        result.complete &= complete;
        for (index, text) in paragraphs.into_iter().enumerate() {
            if !push_section(
                result,
                format!("slide:{slide_number} paragraph:{}", index + 1),
                &text,
            ) {
                return Ok(());
            }
        }
        if result.sections.len() >= MAX_SEGMENTS {
            result.complete = false;
            break;
        }
    }
    Ok(())
}

fn extract_spreadsheet(
    source: &[u8],
    format: DocumentFormat,
    result: &mut ExtractedSections,
) -> Result<(), String> {
    let cursor = Cursor::new(source.to_vec());
    let mut workbook = open_workbook_auto_from_rs(cursor)
        .map_err(|_| "Spreadsheet parser rejected the document".to_owned())?;
    match (&workbook, format) {
        (calamine::Sheets::Xls(_), DocumentFormat::Xls)
        | (calamine::Sheets::Xlsx(_), DocumentFormat::Xlsx | DocumentFormat::Xlsm)
        | (calamine::Sheets::Xlsb(_), DocumentFormat::Xlsb)
        | (calamine::Sheets::Ods(_), DocumentFormat::Ods) => {}
        _ => return Err("Spreadsheet contents do not match the file extension".into()),
    }
    let sheet_names = workbook.sheet_names().to_owned();
    if sheet_names.len() > MAX_SPREADSHEETS {
        result.complete = false;
    }
    let mut cells_seen = 0_usize;
    for (sheet_index, sheet_name) in sheet_names.iter().take(MAX_SPREADSHEETS).enumerate() {
        let range = workbook
            .worksheet_range(sheet_name)
            .map_err(|_| "Spreadsheet sheet could not be read".to_owned())?;
        let (row_count, column_count) = range.get_size();
        if row_count.saturating_mul(column_count) > MAX_SPREADSHEET_CELLS {
            result.complete = false;
        }
        let formulas = workbook.worksheet_formula(sheet_name).ok();
        let (start_row, start_column) = range.start().unwrap_or((0, 0));
        for (row_offset, row) in range.rows().enumerate() {
            if cells_seen >= MAX_SPREADSHEET_CELLS {
                result.complete = false;
                break;
            }
            for (column_offset, value) in row.iter().enumerate() {
                if cells_seen >= MAX_SPREADSHEET_CELLS {
                    result.complete = false;
                    break;
                }
                if matches!(value, Data::Empty) {
                    continue;
                }
                cells_seen += 1;
                let absolute_row = start_row.saturating_add(row_offset as u32);
                let absolute_column = start_column.saturating_add(column_offset as u32);
                let Some(cell_ref) = cell_reference(absolute_row, absolute_column) else {
                    result.complete = false;
                    continue;
                };
                let formula = formulas
                    .as_ref()
                    .and_then(|range| range.get_value((absolute_row, absolute_column)))
                    .filter(|formula| !formula.is_empty());
                let value = bounded_text(&value.to_string(), 4_096);
                let text = match formula {
                    Some(formula) => format!("{cell_ref} = {value} (formula: ={formula})"),
                    None => format!("{cell_ref} = {value}"),
                };
                if !push_section(
                    result,
                    format!("sheet:{}:{}!{cell_ref}", sheet_index + 1, sheet_name),
                    &text,
                ) {
                    return Ok(());
                }
            }
        }
        if result.sections.len() >= MAX_SEGMENTS {
            result.complete = false;
            break;
        }
    }
    Ok(())
}

fn checked_archive(source: &[u8]) -> Result<ZipArchive<Cursor<&[u8]>>, String> {
    if !source.starts_with(b"PK\x03\x04") && !source.starts_with(b"PK\x05\x06") {
        return Err("Office document is not a ZIP package".into());
    }
    let mut archive = ZipArchive::new(Cursor::new(source))
        .map_err(|_| "Office package directory is malformed".to_owned())?;
    if archive.is_empty() || archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err("Office package contains an unsupported number of entries".into());
    }
    let mut unique_names = std::collections::BTreeSet::new();
    if archive
        .file_names()
        .any(|name| !unique_names.insert(name.to_owned()))
    {
        return Err("Office package contains duplicate part names".into());
    }
    if archive
        .has_overlapping_files()
        .map_err(|_| "Office package overlap check failed".to_owned())?
    {
        return Err("Office package contains overlapping parts".into());
    }
    Ok(archive)
}

fn read_zip_part<R: Read + io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Vec<u8>, String> {
    let entry = archive
        .by_name(name)
        .map_err(|_| "Required Office document part is missing".to_owned())?;
    if entry.size() > MAX_XML_ENTRY_BYTES {
        return Err("Office document part exceeds its uncompressed byte limit".into());
    }
    let mut xml = Vec::new();
    entry
        .take(MAX_XML_ENTRY_BYTES + 1)
        .read_to_end(&mut xml)
        .map_err(|_| "Office document part could not be decompressed".to_owned())?;
    if xml.len() as u64 > MAX_XML_ENTRY_BYTES {
        return Err("Office document part exceeds its uncompressed byte limit".into());
    }
    Ok(xml)
}

fn parse_slide_number(name: &str) -> Option<u32> {
    let suffix = name
        .strip_prefix("ppt/slides/slide")?
        .strip_suffix(".xml")?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

fn extract_ooxml_paragraphs(xml: &[u8]) -> Result<(Vec<String>, bool), String> {
    let mut reader = XmlReader::from_reader(Cursor::new(xml));
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut paragraphs = Vec::new();
    let mut current = None::<String>;
    let mut in_text = false;
    let mut complete = true;
    let mut event_count = 0_usize;
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|_| "Office XML is malformed or uses an unsupported encoding".to_owned())?;
        event_count += 1;
        if event_count > MAX_XML_EVENTS {
            complete = false;
            break;
        }
        match event {
            Event::Start(element) => {
                let local_name = element.name().local_name().into_inner();
                if local_name == "p" && current.is_none() {
                    current = Some(String::new());
                } else if local_name == "t" && current.is_some() {
                    in_text = true;
                } else if (local_name == "tab" || local_name == "br")
                    && let Some(text) = current.as_mut()
                {
                    append_bounded(text, " ", MAX_TEXT_BYTES);
                }
            }
            Event::Empty(element) => {
                let local_name = element.name().local_name().into_inner();
                if (local_name == "tab" || local_name == "br")
                    && let Some(text) = current.as_mut()
                {
                    append_bounded(text, " ", MAX_TEXT_BYTES);
                }
            }
            Event::Text(text) if in_text => {
                let decoded = text.xml10_content();
                if let Some(current) = current.as_mut() {
                    append_bounded(current, decoded.as_ref(), MAX_TEXT_BYTES);
                }
            }
            Event::CData(text) if in_text => {
                let decoded = text.xml10_content();
                if let Some(current) = current.as_mut() {
                    append_bounded(current, decoded.as_ref(), MAX_TEXT_BYTES);
                }
            }
            Event::GeneralRef(reference) if in_text => {
                let value = if let Some(character) = reference
                    .resolve_char_ref()
                    .map_err(|_| "Office XML contains an invalid character reference".to_owned())?
                {
                    character.to_string()
                } else {
                    quick_xml::escape::resolve_xml_entity(reference.as_ref())
                        .ok_or_else(|| "Office XML contains an unknown entity".to_owned())?
                        .to_owned()
                };
                if let Some(current) = current.as_mut() {
                    append_bounded(current, &value, MAX_TEXT_BYTES);
                }
            }
            Event::End(element) => {
                let local_name = element.name().local_name().into_inner();
                if local_name == "t" {
                    in_text = false;
                } else if local_name == "p"
                    && let Some(text) = current.take()
                {
                    let text = text.trim().to_owned();
                    if !text.is_empty() {
                        if paragraphs.len() >= MAX_SEGMENTS {
                            complete = false;
                            break;
                        }
                        paragraphs.push(text);
                    }
                }
            }
            Event::DocType(_) => return Err("Office XML document types are not accepted".into()),
            Event::Eof => break,
            _ => {}
        }
        if current
            .as_ref()
            .is_some_and(|paragraph| paragraph.len() >= MAX_TEXT_BYTES)
        {
            complete = false;
        }
        buffer.clear();
    }
    Ok((paragraphs, complete))
}

fn push_section(result: &mut ExtractedSections, location: String, text: &str) -> bool {
    if result.sections.len() >= MAX_SEGMENTS || result.text_bytes >= MAX_TEXT_BYTES {
        result.complete = false;
        return false;
    }
    let available = MAX_TEXT_BYTES.saturating_sub(result.text_bytes);
    let original_bytes = text.len();
    let text = bounded_text(text, available);
    if text.is_empty() {
        return true;
    }
    if text.len() < original_bytes {
        result.complete = false;
    }
    result.text_bytes = result.text_bytes.saturating_add(text.len());
    result.sections.push(DocumentSection {
        location,
        text,
        region: None,
    });
    if result.text_bytes >= MAX_TEXT_BYTES {
        result.complete = false;
        return false;
    }
    true
}

fn bounded_text(text: &str, maximum: usize) -> String {
    if text.len() <= maximum {
        return text.to_owned();
    }
    let mut boundary = maximum;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text[..boundary].to_owned()
}

fn append_bounded(target: &mut String, text: &str, maximum: usize) {
    if target.len() >= maximum {
        return;
    }
    let remaining = maximum - target.len();
    target.push_str(&bounded_text(text, remaining));
}

fn cell_reference(row: u32, column: u32) -> Option<String> {
    if row >= 1_048_576 || column >= 16_384 {
        return None;
    }
    let mut value = u64::from(column) + 1;
    let mut letters = Vec::new();
    while value > 0 {
        value -= 1;
        letters.push((b'A' + (value % 26) as u8) as char);
        value /= 26;
    }
    letters.reverse();
    Some(format!(
        "{}{}",
        letters.into_iter().collect::<String>(),
        row + 1
    ))
}

#[cfg(unix)]
fn apply_resource_limits() -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let virtual_ceiling = sage_host_memory::current_virtual_size_bytes()?
        .checked_add(512 * 1024 * 1024)
        .ok_or_else(|| io::Error::other("document virtual memory budget overflow"))?;
    #[cfg(not(target_os = "macos"))]
    let virtual_ceiling = 512 * 1024 * 1024;
    let memory = libc::rlimit {
        rlim_cur: virtual_ceiling as libc::rlim_t,
        rlim_max: virtual_ceiling as libc::rlim_t,
    };
    let cpu = libc::rlimit {
        rlim_cur: 12,
        rlim_max: 15,
    };
    lower_limit(libc::RLIMIT_AS, memory)?;
    lower_limit(libc::RLIMIT_CPU, cpu)?;
    // The parser never needs subprocesses. This limit applies to this worker's
    // attempts to fork, without reducing the broker's process limit.
    lower_limit(
        libc::RLIMIT_NPROC,
        libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        },
    )?;
    Ok(())
}

#[cfg(unix)]
fn lower_limit(resource: libc::c_int, mut limit: libc::rlimit) -> io::Result<()> {
    let mut inherited = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: The current process writes one rlimit into a valid buffer.
    if unsafe { libc::getrlimit(resource, inherited.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getrlimit initialized this record.
    let inherited = unsafe { inherited.assume_init() };
    limit.rlim_max = limit.rlim_max.min(inherited.rlim_max);
    limit.rlim_cur = limit.rlim_cur.min(inherited.rlim_cur).min(limit.rlim_max);
    // SAFETY: This only lowers the current worker's own limits.
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn apply_resource_limits() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "document worker requires OS resource limits",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::{ZipWriter, write::SimpleFileOptions};

    fn office_package(parts: &[(&str, &str)]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut archive = ZipWriter::new(cursor);
        for (name, contents) in parts {
            archive
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            archive.write_all(contents.as_bytes()).unwrap();
        }
        archive.finish().unwrap().into_inner()
    }

    #[test]
    fn docx_extraction_keeps_paragraph_locations_and_decodes_xml_entities() {
        let source = office_package(&[(
            "word/document.xml",
            "<w:document xmlns:w=\"urn:w\"><w:body><w:p><w:r><w:t>Convolution &amp; kernels</w:t></w:r></w:p><w:p><w:r><w:t>Second paragraph</w:t></w:r></w:p></w:body></w:document>",
        )]);

        let extraction = extract(DocumentFormat::Docx, &source).unwrap();
        assert!(extraction.complete);
        assert_eq!(extraction.sections.len(), 2);
        assert_eq!(extraction.sections[0].location, "paragraph:1");
        assert_eq!(extraction.sections[0].text, "Convolution & kernels");
        assert_eq!(extraction.sections[1].location, "paragraph:2");
        assert_eq!(extraction.sections[1].text, "Second paragraph");
        assert_eq!(
            extraction.source_sha256,
            format!("{:x}", Sha256::digest(&source))
        );
    }

    #[test]
    fn pptx_extraction_sorts_slides_and_rejects_doctypes() {
        let source = office_package(&[
            (
                "ppt/presentation.xml",
                "<p:presentation xmlns:p=\"urn:p\"/>",
            ),
            (
                "ppt/slides/slide2.xml",
                "<p:sld xmlns:p=\"urn:p\"><p:sp><p:txBody><a:p xmlns:a=\"urn:a\"><a:r><a:t>Second</a:t></a:r></a:p></p:txBody></p:sp></p:sld>",
            ),
            (
                "ppt/slides/slide1.xml",
                "<p:sld xmlns:p=\"urn:p\"><p:sp><p:txBody><a:p xmlns:a=\"urn:a\"><a:r><a:t>First</a:t></a:r></a:p></p:txBody></p:sp></p:sld>",
            ),
        ]);
        let extraction = extract(DocumentFormat::Pptx, &source).unwrap();
        assert_eq!(extraction.sections[0].location, "slide:1 paragraph:1");
        assert_eq!(extraction.sections[0].text, "First");
        assert_eq!(extraction.sections[1].location, "slide:2 paragraph:1");
        assert_eq!(extraction.sections[1].text, "Second");

        let doctype =
            b"<!DOCTYPE document [<!ENTITY x SYSTEM 'file:///secret'>]><document>&x;</document>";
        assert!(extract_ooxml_paragraphs(doctype).is_err());
    }

    #[test]
    fn xlsx_extraction_reports_sheet_cells_and_formulas() {
        let source = office_package(&[
            (
                "[Content_Types].xml",
                "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>",
            ),
            (
                "_rels/.rels",
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>",
            ),
            (
                "xl/workbook.xml",
                "<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets><sheet name=\"Data\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>",
            ),
            (
                "xl/_rels/workbook.xml.rels",
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>",
            ),
            (
                "xl/worksheets/sheet1.xml",
                "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>42</t></is></c><c r=\"B1\"><f>A1+1</f><v>43</v></c></row></sheetData></worksheet>",
            ),
        ]);

        let extraction = extract(DocumentFormat::Xlsx, &source).unwrap();
        assert!(extraction.complete);
        assert_eq!(extraction.sections.len(), 2);
        assert_eq!(extraction.sections[0].location, "sheet:1:Data!A1");
        assert!(extraction.sections[0].text.contains("A1 = 42"));
        assert_eq!(extraction.sections[1].location, "sheet:1:Data!B1");
        assert!(
            extraction.sections[1]
                .text
                .contains("B1 = 43 (formula: =A1+1)")
        );
    }

    #[test]
    fn document_limits_and_native_cell_addresses_are_enforced() {
        assert!(extract(DocumentFormat::Docx, &[]).is_err());
        assert_eq!(cell_reference(0, 0).as_deref(), Some("A1"));
        assert_eq!(cell_reference(0, 25).as_deref(), Some("Z1"));
        assert_eq!(cell_reference(0, 26).as_deref(), Some("AA1"));
        assert_eq!(cell_reference(1_048_576, 0), None);
        assert_eq!(cell_reference(0, 16_384), None);

        let mut result = ExtractedSections {
            sections: Vec::new(),
            ocr_pages: Vec::new(),
            text_bytes: 0,
            complete: true,
        };
        assert!(!push_section(
            &mut result,
            "test".into(),
            &"é".repeat(MAX_TEXT_BYTES / 2 + 1)
        ));
        assert!(!result.complete);
        assert!(result.text_bytes <= MAX_TEXT_BYTES);
    }

    #[test]
    fn malformed_office_packages_fail_closed() {
        assert!(extract(DocumentFormat::Docx, b"not a zip file").is_err());
        let source = office_package(&[("word/other.xml", "<document/>")]);
        assert!(extract(DocumentFormat::Docx, &source).is_err());
    }
}
