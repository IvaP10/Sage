//! Import static PDF pages with their original content streams and resources.
//! The broker verifies the result with a different parser before publishing it.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Read, Write},
};

use lopdf::{Dictionary, Document, Object, ObjectId, dictionary};
use sage_protocol::pdf_merge as wire;

const MAX_OBJECTS: usize = 50_000;
const MAX_DEPTH: usize = 64;
const INHERITED: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];
const DOCUMENT_FEATURES: &[&[u8]] = &[
    b"AcroForm",
    b"AF",
    b"AA",
    b"Collection",
    b"Dests",
    b"DSS",
    b"Extensions",
    b"Names",
    b"OCProperties",
    b"OpenAction",
    b"Outlines",
    b"OutputIntents",
    b"PageLabels",
    b"Perms",
    b"StructTreeRoot",
    b"Threads",
];
const PAGE_FEATURES: &[&[u8]] = &[b"AA", b"AF", b"B", b"PresSteps", b"StructParents"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rejection {
    Source,
    Unsupported,
    Limit,
}

impl Rejection {
    fn code(self) -> &'static [u8] {
        match self {
            Self::Source => b"source",
            Self::Unsupported => b"unsupported",
            Self::Limit => b"limit",
        }
    }
}

impl From<lopdf::Error> for Rejection {
    fn from(_: lopdf::Error) -> Self {
        Self::Source
    }
}

pub(super) fn run(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut nonce = [0; 32];
    input.read_exact(&mut nonce)?;
    let result = read_sources(&mut input).and_then(merge);
    let (status, payload): (u8, &[u8]) = match &result {
        Ok(pdf) => (0, pdf),
        Err(reason) => (1, reason.code()),
    };
    output.write_all(wire::BUILD_RESPONSE)?;
    output.write_all(&nonce)?;
    output.write_all(&[status])?;
    output.write_all(&(payload.len() as u32).to_be_bytes())?;
    output.write_all(payload)?;
    output.flush()
}

fn read_sources(mut input: impl Read) -> Result<Vec<Vec<u8>>, Rejection> {
    let mut count = [0; 2];
    input
        .read_exact(&mut count)
        .map_err(|_| Rejection::Source)?;
    let count = u16::from_be_bytes(count) as usize;
    if !(wire::MIN_DOCUMENTS..=wire::MAX_DOCUMENTS).contains(&count) {
        return Err(Rejection::Limit);
    }
    let mut remaining = wire::MAX_TOTAL_BYTES;
    let mut sources = Vec::with_capacity(count);
    for _ in 0..count {
        let mut length = [0; 4];
        input
            .read_exact(&mut length)
            .map_err(|_| Rejection::Source)?;
        let length = u32::from_be_bytes(length) as usize;
        if !(1..=wire::MAX_SOURCE_BYTES.min(remaining)).contains(&length) {
            return Err(Rejection::Limit);
        }
        let mut bytes = vec![0; length];
        input
            .read_exact(&mut bytes)
            .map_err(|_| Rejection::Source)?;
        sources.push(bytes);
        remaining -= length;
    }
    if input.read(&mut [0; 1]).map_err(|_| Rejection::Source)? != 0 {
        return Err(Rejection::Source);
    }
    Ok(sources)
}

fn merge(sources: Vec<Vec<u8>>) -> Result<Vec<u8>, Rejection> {
    let mut target = Document::with_version("1.5");
    let pages_id = target.new_object_id();
    let mut pages = Vec::new();
    for bytes in sources {
        if !bytes.starts_with(b"%PDF-") {
            return Err(Rejection::Source);
        }
        let document = Document::load_mem(&bytes)?;
        if document.trailer.has(b"Encrypt") || document.was_encrypted() {
            return Err(Rejection::Unsupported);
        }
        if document.objects.len() > MAX_OBJECTS {
            return Err(Rejection::Limit);
        }
        let catalog = document.catalog()?;
        reject_keys(catalog, DOCUMENT_FEATURES)?;
        let version = if catalog.has(b"Version") {
            let version = catalog.get_deref(b"Version", &document)?.as_name()?;
            document.version.as_bytes().max(version)
        } else {
            document.version.as_bytes()
        };
        match version {
            b"1.0" | b"1.1" | b"1.2" | b"1.3" | b"1.4" | b"1.5" => {}
            b"1.6" | b"1.7" | b"2.0" => {
                if version > target.version.as_bytes() {
                    target.version = String::from_utf8_lossy(version).into_owned();
                }
            }
            _ => return Err(Rejection::Unsupported),
        }
        let root = catalog.get(b"Pages")?.as_reference()?;
        let originals = ordered_pages(&document, root, wire::MAX_PAGES - pages.len())?;
        let mut importer = Importer::new(&document, &mut target);
        for source_id in originals {
            let source_page = effective_page(&document, source_id, root)?;
            let mut page = importer.dictionary(source_page, 0)?;
            page.set("Parent", pages_id);
            pages.push(Object::Reference(importer.add(page)?));
        }
        importer.finish()?;
    }

    target.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Count" => pages.len() as i64,
            "Kids" => pages,
        }),
    );
    let catalog = target.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    target.trailer.set("Root", catalog);

    let mut writer = BoundedOutput::default();
    target.save_to(&mut writer).map_err(|_| {
        if writer.overflowed {
            Rejection::Limit
        } else {
            Rejection::Source
        }
    })?;
    Ok(writer.bytes)
}

fn reject_keys(dict: &Dictionary, keys: &[&[u8]]) -> Result<(), Rejection> {
    if keys.iter().any(|key| dict.has(key)) {
        return Err(Rejection::Unsupported);
    }
    Ok(())
}

fn ordered_pages(
    document: &Document,
    root: ObjectId,
    limit: usize,
) -> Result<Vec<ObjectId>, Rejection> {
    let mut work = vec![(root, None, 0)];
    let mut seen = HashSet::new();
    let mut pages = Vec::new();
    while let Some((id, parent, depth)) = work.pop() {
        if depth > MAX_DEPTH || !seen.insert(id) {
            return Err(Rejection::Source);
        }
        let node = document.get_dictionary(id)?;
        match parent {
            Some(expected) if node.get(b"Parent")?.as_reference()? != expected => {
                return Err(Rejection::Source);
            }
            None if node.has(b"Parent") => return Err(Rejection::Source),
            _ => {}
        }
        match node.get(b"Type")?.as_name()? {
            b"Pages" => {
                let children = node.get_deref(b"Kids", document)?.as_array()?;
                if work.len() + children.len() > MAX_OBJECTS {
                    return Err(Rejection::Limit);
                }
                for child in children.iter().rev() {
                    work.push((child.as_reference()?, Some(id), depth + 1));
                }
            }
            b"Page" if parent.is_some() => {
                if pages.len() == limit {
                    return Err(Rejection::Limit);
                }
                pages.push(id);
            }
            _ => return Err(Rejection::Source),
        }
    }
    if pages.is_empty()
        || document
            .get_dictionary(root)?
            .get_deref(b"Count", document)?
            .as_i64()?
            != pages.len() as i64
    {
        return Err(Rejection::Source);
    }
    Ok(pages)
}

fn effective_page(
    document: &Document,
    id: ObjectId,
    root: ObjectId,
) -> Result<Dictionary, Rejection> {
    let mut page = document.get_dictionary(id)?.clone();
    reject_keys(&page, PAGE_FEATURES)?;
    if page.has(b"Annots") {
        match page.get_deref(b"Annots", document)? {
            Object::Null => {}
            Object::Array(entries) if entries.is_empty() => {}
            _ => return Err(Rejection::Unsupported),
        }
        page.remove(b"Annots");
    }
    let mut parent = page
        .remove(b"Parent")
        .ok_or(Rejection::Source)?
        .as_reference()?;
    loop {
        let node = document.get_dictionary(parent)?;
        for key in INHERITED {
            if !page.has(key)
                && let Ok(value) = node.get(key)
            {
                page.set(key, value.clone());
            }
        }
        if parent == root {
            break;
        }
        parent = node.get(b"Parent")?.as_reference()?;
    }
    Ok(page)
}

struct Importer<'a> {
    source: &'a Document,
    target: &'a mut Document,
    mapped: HashMap<ObjectId, ObjectId>,
    pending: VecDeque<(ObjectId, ObjectId)>,
}

impl<'a> Importer<'a> {
    fn new(source: &'a Document, target: &'a mut Document) -> Self {
        Self {
            source,
            target,
            mapped: HashMap::new(),
            pending: VecDeque::new(),
        }
    }

    fn allocate(&mut self) -> Result<ObjectId, Rejection> {
        if self.target.max_id as usize >= MAX_OBJECTS {
            return Err(Rejection::Limit);
        }
        Ok(self.target.new_object_id())
    }

    fn add(&mut self, page: Dictionary) -> Result<ObjectId, Rejection> {
        let id = self.allocate()?;
        self.target.objects.insert(id, Object::Dictionary(page));
        Ok(id)
    }

    fn reference(&mut self, source: ObjectId) -> Result<ObjectId, Rejection> {
        if let Some(&target) = self.mapped.get(&source) {
            return Ok(target);
        }
        if !self.source.objects.contains_key(&source) {
            return Err(Rejection::Source);
        }
        let target = self.allocate()?;
        self.mapped.insert(source, target);
        self.pending.push_back((source, target));
        Ok(target)
    }

    fn dictionary(
        &mut self,
        mut dictionary: Dictionary,
        depth: usize,
    ) -> Result<Dictionary, Rejection> {
        for (_, value) in dictionary.iter_mut() {
            self.rewrite(value, depth + 1)?;
        }
        Ok(dictionary)
    }

    fn rewrite(&mut self, object: &mut Object, depth: usize) -> Result<(), Rejection> {
        if depth > MAX_DEPTH {
            return Err(Rejection::Limit);
        }
        match object {
            Object::Reference(id) => *id = self.reference(*id)?,
            Object::Array(values) => {
                for value in values {
                    self.rewrite(value, depth + 1)?;
                }
            }
            Object::Dictionary(dictionary) => self.rewrite_dictionary(dictionary, depth)?,
            Object::Stream(stream) => {
                // lopdf retains the encoded body. Embed only streams whose
                // contents are in the approved file.
                reject_keys(&stream.dict, &[b"F", b"FFilter", b"FDecodeParms"])?;
                self.rewrite_dictionary(&mut stream.dict, depth)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn rewrite_dictionary(
        &mut self,
        dictionary: &mut Dictionary,
        depth: usize,
    ) -> Result<(), Rejection> {
        let object_type = dictionary
            .get_deref(b"Type", self.source)
            .and_then(Object::as_name)
            .ok();
        if matches!(
            object_type,
            Some(
                b"Page"
                    | b"Pages"
                    | b"Catalog"
                    | b"Annot"
                    | b"Action"
                    | b"Filespec"
                    | b"EmbeddedFile"
                    | b"Sig"
                    | b"StructElem"
                    | b"OBJR"
            )
        ) {
            return Err(Rejection::Unsupported);
        }
        if object_type == Some(b"XObject") {
            reject_keys(dictionary, &[b"Ref", b"OPI"])?;
            if dictionary
                .get_deref(b"Subtype", self.source)
                .and_then(Object::as_name)
                .ok()
                == Some(b"PS")
            {
                return Err(Rejection::Unsupported);
            }
        }
        for (_, value) in dictionary.iter_mut() {
            self.rewrite(value, depth + 1)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), Rejection> {
        while let Some((source, target)) = self.pending.pop_front() {
            let mut object = self.source.objects[&source].clone();
            self.rewrite(&mut object, 0)?;
            self.target.objects.insert(target, object);
        }
        Ok(())
    }
}

#[derive(Default)]
struct BoundedOutput {
    bytes: Vec<u8>,
    overflowed: bool,
}

impl Write for BoundedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > wire::MAX_OUTPUT_BYTES - self.bytes.len() {
            self.overflowed = true;
            return Err(io::Error::other("PDF output exceeds its byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(pages: &[&str], configure: impl FnOnce(&mut Dictionary)) -> Vec<u8> {
        let mut document = Document::with_version("1.5");
        let parent = document.new_object_id();
        let font = document.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let resources = document.add_object(dictionary! { "Font" => dictionary! { "F1" => font } });
        let kids = pages.iter().map(|text| {
            let header = document.add_object(lopdf::Stream::new(dictionary! {}, b"q\n".to_vec()));
            let content = document.add_object(lopdf::Stream::new(dictionary! {},
                format!("BT /F1 18 Tf 42 70 Td ({text}) Tj ET\nQ\n").into_bytes()));
            Object::Reference(document.add_object(dictionary! {
                "Type" => "Page", "Parent" => parent, "Contents" => vec![header.into(), content.into()],
            }))
        }).collect::<Vec<_>>();
        let bounds = |values: [i64; 4]| values.into_iter().map(Object::Integer).collect::<Vec<_>>();
        document.objects.insert(
            parent,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Count" => pages.len() as i64, "Kids" => kids,
                "Resources" => resources, "MediaBox" => bounds([0, 0, 250, 300]),
                "CropBox" => bounds([10, 15, 240, 290]), "Rotate" => 90,
            }),
        );
        let mut catalog = dictionary! { "Type" => "Catalog", "Pages" => parent };
        configure(&mut catalog);
        let catalog = document.add_object(catalog);
        document.trailer.set("Root", catalog);
        let mut data = Vec::new();
        document.save_to(&mut data).unwrap();
        data
    }

    #[test]
    fn import_keeps_stream_order_inherited_geometry_and_shared_resources() {
        let result = merge(vec![
            fixture(&["Zulu 1", "Zulu 2"], |_| ()),
            fixture(&["Alpha 1"], |_| ()),
        ])
        .unwrap();
        let pdf = Document::load_mem(&result).unwrap();
        let pages = pdf.get_pages().into_values().collect::<Vec<_>>();
        let mut resource_ids = Vec::new();
        for (id, text) in pages.iter().zip(["Zulu 1", "Zulu 2", "Alpha 1"]) {
            let page = pdf.get_dictionary(*id).unwrap();
            assert_eq!(page.get(b"Rotate").unwrap().as_i64().unwrap(), 90);
            assert_eq!(
                page.get(b"MediaBox").unwrap().as_array().unwrap()[2]
                    .as_i64()
                    .unwrap(),
                250
            );
            assert_eq!(
                page.get(b"CropBox").unwrap().as_array().unwrap()[0]
                    .as_i64()
                    .unwrap(),
                10
            );
            assert!(
                pdf.get_page_content(*id)
                    .unwrap()
                    .windows(text.len())
                    .any(|bytes| bytes == text.as_bytes())
            );
            assert_eq!(pdf.get_page_contents(*id).len(), 2);
            resource_ids.push(page.get(b"Resources").unwrap().as_reference().unwrap());
        }
        assert_eq!(pages.len(), 3);
        assert_eq!(resource_ids[0], resource_ids[1]);
        assert_ne!(resource_ids[0], resource_ids[2]);
    }

    #[test]
    fn rejects_an_interactive_catalog_or_inaccurate_page_inventory() {
        let annotated = fixture(&["Has form"], |catalog| {
            catalog.set("AcroForm", Dictionary::new())
        });
        let ordinary = fixture(&["One page"], |_| ());
        assert_eq!(
            merge(vec![ordinary.clone(), annotated]),
            Err(Rejection::Unsupported)
        );
        let mut bad_count = Document::load_mem(&ordinary).unwrap();
        let page_tree = bad_count
            .catalog()
            .unwrap()
            .get(b"Pages")
            .unwrap()
            .as_reference()
            .unwrap();
        bad_count
            .get_dictionary_mut(page_tree)
            .unwrap()
            .set("Count", 2);
        let mut source = Vec::new();
        bad_count.save_to(&mut source).unwrap();
        assert_eq!(merge(vec![ordinary, source]), Err(Rejection::Source));
    }
}
