use super::Cancellation;
use anyhow::{Result, ensure};
use lopdf::{Dictionary, Document, LoadOptions, Object, ObjectId, content::Content};
use std::{collections::HashMap, fs::File, io::Read};

pub(super) const FILE_LIMIT: u64 = 1 << 30;
const STREAM_LIMIT: usize = 16 << 20;
const FONT_LIMIT: usize = 4 << 20;
const DOCUMENT_LIMIT: usize = 128 << 20;

pub(super) fn matches(
    mut file: &File,
    line_breaks: bool,
    cancel: &Cancellation<'_>,
    visit: impl FnMut(&str) -> bool,
) -> Result<bool> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        cancel.check()?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        ensure!(
            (bytes.len() + count) as u64 <= super::worker::ISOLATION_THRESHOLD,
            "PDF grew during the search"
        );
        bytes.extend_from_slice(&buffer[..count]);
    }
    let pdf = Document::load_mem_with_options(
        &bytes,
        LoadOptions::with_max_decompressed_size(STREAM_LIMIT),
    )?;
    drop(bytes);
    scan(pdf, line_breaks, cancel, visit)
}

pub(super) fn matches_mapped(
    file: &File,
    line_breaks: bool,
    cancel: &Cancellation<'_>,
    visit: impl FnMut(&str) -> bool,
) -> Result<bool> {
    let len = file.metadata()?.len();
    ensure!((1..=FILE_LIMIT).contains(&len), "Invalid PDF size");
    // The parent opened this handle with read-only sharing before duplicating it.
    let bytes = unsafe { memmap2::MmapOptions::new().len(len as usize).map(file)? };
    let mut options = LoadOptions::with_max_decompressed_size(STREAM_LIMIT);
    options.filter = Some(text_objects);
    let mut pdf = Document::load_mem_with_options(&bytes, options)?;
    // lopdf only attempts its secondary page-tree recovery on an unfiltered load.
    if pdf.page_iter().next().is_none() {
        pdf = Document::load_mem_with_options(
            &bytes,
            LoadOptions::with_max_decompressed_size(STREAM_LIMIT),
        )?;
    }
    drop(bytes);
    scan(pdf, line_breaks, cancel, visit)
}

fn text_objects(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    if let Object::Stream(stream) = object {
        if stream.dict.get(b"Subtype").and_then(Object::as_name).ok() == Some(b"Image") {
            return None;
        }
        // Streams are always indirect objects. lopdf retains the original
        // stream, so the returned value only signals that it should be kept.
        return Some((id, Object::Null));
    }
    // Compressed non-stream objects use the value returned from the filter.
    Some((id, object.clone()))
}

fn scan(
    mut pdf: Document,
    line_breaks: bool,
    cancel: &Cancellation<'_>,
    mut visit: impl FnMut(&str) -> bool,
) -> Result<bool> {
    if pdf.is_encrypted() {
        cancel.check()?;
        pdf.decrypt("")?;
    }
    cancel.check()?;

    let mut scanner = Scanner {
        pdf: &pdf,
        cancel,
        remaining: DOCUMENT_LIMIT,
        line_breaks,
    };
    let mut page_error = None;
    for (number, id) in pdf.page_iter().enumerate() {
        cancel.check()?;
        ensure!(number < 32_768, "PDF page limit exceeded");
        let mut text = String::new();
        if let Err(error) = scanner.page(id, &mut text) {
            page_error.get_or_insert(error);
        }
        if line_breaks {
            text.truncate(text.trim_end_matches([' ', '\t']).len());
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            // A form feed marks the page boundary so the line scanner can report pages.
            text.push('\u{c}');
        }
        if visit(&text) {
            return Ok(true);
        }
    }
    if let Some(error) = page_error {
        return Err(error);
    }
    Ok(false)
}

struct Scanner<'a> {
    pdf: &'a Document,
    cancel: &'a Cancellation<'a>,
    remaining: usize,
    line_breaks: bool,
}

fn separator(text: &mut String) {
    if !text.is_empty() && !text.ends_with(char::is_whitespace) {
        text.push(' ');
    }
}

fn resolve<'a>(pdf: &'a Document, value: &'a Object) -> Option<&'a Object> {
    match value {
        Object::Reference(id) => pdf.get_object(*id).ok(),
        _ => Some(value),
    }
}

impl Scanner<'_> {
    fn next_line(&self, text: &mut String) {
        if self.line_breaks {
            text.truncate(text.trim_end_matches([' ', '\t']).len());
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
        } else {
            separator(text);
        }
    }

    fn page(&mut self, id: ObjectId, text: &mut String) -> Result<()> {
        let bytes = self
            .pdf
            .get_page_content_with_limit(id, self.remaining.min(STREAM_LIMIT))?;
        let (direct, ids) = self.pdf.get_page_resources(id)?;
        let resources =
            direct.or_else(|| ids.first().and_then(|id| self.pdf.get_dictionary(*id).ok()));
        self.content(&bytes, resources, text, 0)
    }

    fn content(
        &mut self,
        bytes: &[u8],
        resources: Option<&Dictionary>,
        text: &mut String,
        depth: usize,
    ) -> Result<()> {
        ensure!(depth <= 16, "PDF form nesting limit exceeded");
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() + 64)
            .ok_or_else(|| anyhow::anyhow!("PDF content expansion limit exceeded"))?;
        let pdf = self.pdf;
        let resource = |key| {
            resources
                .and_then(|dict| resolve(pdf, dict.get(key).ok()?))?
                .as_dict()
                .ok()
        };
        let mut fonts = HashMap::new();
        if let Some(fonts_dict) = resource(b"Font") {
            for (name, value) in fonts_dict.iter() {
                if let Some(font) = resolve(pdf, value).and_then(|value| value.as_dict().ok())
                    && let Ok(encoding) = font.get_font_encoding_with_limit(pdf, FONT_LIMIT)
                {
                    fonts.insert(name.as_slice(), encoding);
                }
            }
        }
        let xobjects = resource(b"XObject");
        let mut font = None;
        let mut saved_fonts = Vec::new();
        let mut line_y: Option<f32> = None;
        for (i, operation) in Content::decode_iter(bytes).enumerate() {
            if i % 256 == 0 {
                self.cancel.check()?;
            }
            let operation = operation?;
            let args = &operation.operands;
            let name = args.first().and_then(|v| v.as_name().ok());
            match operation.operator.as_str() {
                "Tf" => font = name.and_then(|name| fonts.get(name)),
                "q" => {
                    ensure!(saved_fonts.len() < 128, "PDF graphics state limit exceeded");
                    saved_fonts.push(font);
                }
                "Q" => {
                    if let Some(previous) = saved_fonts.pop() {
                        font = previous;
                    }
                }
                "ET" => separator(text),
                "T*" => self.next_line(text),
                "Td" | "TD"
                    if args
                        .get(1)
                        .and_then(|v| v.as_float().ok())
                        .is_some_and(|y| y.abs() > 0.1) =>
                {
                    self.next_line(text);
                    line_y = None;
                }
                "Tm" => {
                    let y = args.get(5).and_then(|v| v.as_float().ok());
                    if line_y
                        .zip(y)
                        .is_some_and(|(previous, y)| (previous - y).abs() > 1.)
                    {
                        self.next_line(text);
                    }
                    line_y = y;
                }
                "Tj" | "TJ" | "'" | "\"" => {
                    if matches!(operation.operator.as_str(), "'" | "\"") {
                        self.next_line(text);
                    }
                    let Some(encoding) = font else { continue };
                    if let Some(operand) = args.last() {
                        let values = operand
                            .as_array()
                            .map_or(std::slice::from_ref(operand), Vec::as_slice);
                        for value in values {
                            if let Ok(bytes) = value.as_str() {
                                encoding.write_to_string(bytes, text)?;
                            } else if value.as_float().is_ok_and(|space| space < -120.) {
                                separator(text);
                            }
                        }
                    }
                    ensure!(text.len() <= STREAM_LIMIT, "PDF page text limit exceeded");
                }
                "Do" => {
                    let Some(form) = xobjects
                        .zip(name)
                        .and_then(|(objects, name)| resolve(pdf, objects.get(name).ok()?))
                        .and_then(|value| value.as_stream().ok())
                        .filter(|form| {
                            form.dict.get(b"Subtype").and_then(Object::as_name).ok()
                                == Some(b"Form")
                        })
                    else {
                        continue;
                    };
                    let form_resources = form
                        .dict
                        .get(b"Resources")
                        .ok()
                        .and_then(|value| resolve(pdf, value))
                        .and_then(|value| value.as_dict().ok())
                        .or(resources);
                    let limit = self.remaining.min(STREAM_LIMIT);
                    separator(text);
                    if form.dict.has(b"Filter") {
                        let content = form.decompressed_content_with_limit(limit)?;
                        self.content(&content, form_resources, text, depth + 1)?;
                    } else {
                        ensure!(form.content.len() <= limit, "PDF form stream too large");
                        self.content(&form.content, form_resources, text, depth + 1)?;
                    }
                    separator(text);
                }
                _ => {}
            }
        }
        Ok(())
    }
}
