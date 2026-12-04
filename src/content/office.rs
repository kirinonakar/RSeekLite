//! Text-only document readers. Containers, XML and DEFLATE use standard libraries;
//! document parts, Word pieces, PowerPoint records and BIFF cells are interpreted here.
use super::Cancellation;
use anyhow::{Context, Result, bail, ensure};
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek},
};
use zip::ZipArchive;
mod biff;
mod hwp_legacy;
mod rtf;
const PART: usize = 48 << 20;
pub(super) const FILE_LIMIT: u64 = 512 << 20;
struct Scan<'a, F> {
    cancel: &'a Cancellation<'a>,
    visit: F,
    remaining: usize,
}
impl<F: FnMut(&str) -> bool> Scan<'_, F> {
    fn check(&self) -> Result<()> {
        self.cancel.check()
    }
    fn read(&mut self, mut r: impl Read) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        let mut buf = [0; 32768];
        loop {
            self.check()?;
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ensure!(
                n <= self.remaining && v.len() + n <= PART,
                "Document extraction limit exceeded"
            );
            self.remaining -= n;
            v.extend_from_slice(&buf[..n]);
        }
        Ok(v)
    }
    fn zip(&mut self, z: &mut ZipArchive<&File>, name: &str) -> Result<String> {
        let part = z.by_name(name)?;
        ensure!(part.size() <= PART as u64, "Document part too large");
        let b = self.read(part)?;
        let enc = encoding_rs::Encoding::for_bom(&b);
        if let Some((enc, skip)) = enc {
            Ok(enc.decode(&b[skip..]).0.into_owned())
        } else {
            Ok(String::from_utf8(b)?)
        }
    }
}
fn xml(s: &str) -> Result<Document<'_>> {
    Ok(Document::parse_with_options(
        s,
        ParsingOptions {
            nodes_limit: 1_500_000,
            ..Default::default()
        },
    )?)
}
fn tag<'a>(n: Node<'a, 'a>) -> &'a str {
    n.tag_name().name()
}
fn runs(n: Node<'_, '_>) -> String {
    n.descendants()
        .filter(|x| x.is_element() && tag(*x) == "t")
        .filter_map(|x| x.text())
        .collect()
}
fn rel_target(base: &str, target: &str) -> Option<String> {
    if target.contains([':', '\\']) {
        return None;
    }
    let mut parts = if target.starts_with('/') {
        vec![]
    } else {
        base.split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    };
    for s in target.split('/') {
        match s {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            v => parts.push(v),
        }
    }
    Some(parts.join("/"))
}
fn referenced<F: FnMut(&str) -> bool>(
    s: &mut Scan<F>,
    z: &mut ZipArchive<&File>,
    main: &str,
    rels: &str,
    element: &str,
) -> Result<Vec<String>> {
    let m = s.zip(z, main)?;
    let r = s.zip(z, rels)?;
    let md = xml(&m)?;
    let rd = xml(&r)?;
    let targets = rd
        .descendants()
        .filter(|n| {
            n.is_element()
                && tag(*n) == "Relationship"
                && n.attribute("TargetMode") != Some("External")
        })
        .filter_map(|n| Some((n.attribute("Id")?, n.attribute("Target")?)))
        .collect::<HashMap<_, _>>();
    let base = main.rsplit_once('/').map_or("", |p| p.0);
    Ok(md
        .descendants()
        .filter(|n| n.is_element() && tag(*n) == element)
        .filter_map(|n| {
            n.attributes()
                .find(|a| a.name() == "id" && a.namespace().is_some())
        })
        .filter_map(|a| targets.get(a.value()))
        .filter_map(|t| rel_target(base, t))
        .collect())
}
fn package<F: FnMut(&str) -> bool>(file: &File, ext: &str, s: &mut Scan<F>) -> Result<bool> {
    let mut z = ZipArchive::new(file)?;
    ensure!(z.len() <= 32768, "Too many document parts");
    let mut shared = Vec::new();
    let names = match ext {
        "xlsx" | "xlsm" => {
            if z.index_for_name("xl/sharedStrings.xml").is_some() {
                let source = s.zip(&mut z, "xl/sharedStrings.xml")?;
                let d = xml(&source)?;
                for si in d
                    .descendants()
                    .filter(|n| n.is_element() && tag(*n) == "si")
                {
                    shared.push(runs(si));
                }
            }
            referenced(
                s,
                &mut z,
                "xl/workbook.xml",
                "xl/_rels/workbook.xml.rels",
                "sheet",
            )?
        }
        "pptx" | "pptm" => referenced(
            s,
            &mut z,
            "ppt/presentation.xml",
            "ppt/_rels/presentation.xml.rels",
            "sldId",
        )?,
        "docx" | "docm" => {
            let mut parts = vec!["word/document.xml".into()];
            if z.index_for_name("word/_rels/document.xml.rels").is_some() {
                let source = s.zip(&mut z, "word/_rels/document.xml.rels")?;
                for r in xml(&source)?.descendants().filter(|n| {
                    n.is_element()
                        && tag(*n) == "Relationship"
                        && n.attribute("TargetMode") != Some("External")
                }) {
                    if let Some(t) = r.attribute("Type").and_then(|x| x.rsplit('/').next())
                        && ["header", "footer", "footnotes", "endnotes"].contains(&t)
                        && let Some(p) = r.attribute("Target").and_then(|v| rel_target("word", v))
                    {
                        parts.push(p);
                    }
                }
            }
            parts
        }
        "hwpx" => z
            .file_names()
            .filter_map(Result::ok)
            .filter(|name| name.starts_with("Contents/section") && name.ends_with(".xml"))
            .map(|s| s.into_owned())
            .collect(),
        _ => vec!["content.xml".into()],
    };
    ensure!(!names.is_empty(), "Missing document body");
    for name in names {
        let data = s.zip(&mut z, &name)?;
        let d = xml(&data)?;
        for (i, n) in d.descendants().filter(Node::is_element).enumerate() {
            if i % 1024 == 0 {
                s.check()?
            }
            let text = match (ext, tag(n)) {
                ("xlsx" | "xlsm", "c") => {
                    let v = n
                        .children()
                        .find(|c| c.is_element() && tag(*c) == "v")
                        .and_then(|x| x.text())
                        .unwrap_or("");
                    match n.attribute("t") {
                        Some("s") => shared
                            .get(v.parse::<usize>()?)
                            .context("Missing shared string")?
                            .clone(),
                        Some("inlineStr") => runs(n),
                        Some("b") => if v == "1" { "TRUE" } else { "FALSE" }.into(),
                        _ => v.to_owned(),
                    }
                }
                ("odt" | "ods" | "odp", "p" | "h") => n
                    .descendants()
                    .filter(Node::is_text)
                    .filter_map(|x| x.text())
                    .collect(),
                ("docx" | "docm" | "pptx" | "pptm" | "hwpx", "p") => {
                    let mut t = String::new();
                    for e in n.descendants().filter(Node::is_element) {
                        match tag(e) {
                            "t" => {
                                if let Some(v) = e.text() {
                                    t.push_str(v);
                                }
                            }
                            "br" | "lineBreak" => t.push('\n'),
                            "tab" => t.push('\t'),
                            _ => {}
                        }
                    }
                    t
                }
                _ => continue,
            };
            if (s.visit)(&text) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
fn bytes(b: &[u8], pos: usize, n: usize) -> Result<&[u8]> {
    b.get(pos..pos.checked_add(n).context("Offset overflow")?)
        .context("Truncated document record")
}
fn u16le(b: &[u8], pos: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, pos, 2)?.try_into()?))
}
fn u32le(b: &[u8], pos: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, pos, 4)?.try_into()?))
}
fn utf16(b: &[u8]) -> Result<String> {
    ensure!(b.len() % 2 == 0, "Truncated UTF-16");
    Ok(String::from_utf16_lossy(
        &b.chunks_exact(2)
            .map(|v| u16::from_le_bytes([v[0], v[1]]))
            .collect::<Vec<_>>(),
    ))
}
fn word<F: FnMut(&str) -> bool>(ole: &mut cfb::CompoundFile<&File>, s: &mut Scan<F>) -> Result<bool> {
    let b = s.read(ole.open_stream("WordDocument")?)?;
    ensure!(
        u16le(&b, 0)? == 0xa5ec && u16le(&b, 2)? >= 0xc1,
        "Unsupported DOC version"
    );
    let flags = u16le(&b, 10)?;
    ensure!(flags & 0x8100 == 0, "Encrypted DOC");
    let table = s.read(ole.open_stream(if flags & 0x200 != 0 {
        "1Table"
    } else {
        "0Table"
    })?)?;
    let mut p = 34 + 2 * u16le(&b, 32)? as usize;
    p += 2 + 4 * u16le(&b, p)? as usize;
    ensure!(u16le(&b, p)? > 33, "Missing CLX");
    p += 2 + 33 * 8;
    let clx = bytes(&table, u32le(&b, p)? as usize, u32le(&b, p + 4)? as usize)?;
    let mut off = 0;
    while clx.get(off) == Some(&1) {
        off += 3 + u16le(clx, off + 1)? as usize;
    }
    ensure!(clx.get(off) == Some(&2), "Missing piece table");
    let plc = bytes(clx, off + 5, u32le(clx, off + 1)? as usize)?;
    ensure!(
        plc.len() >= 4 && (plc.len() - 4) % 12 == 0,
        "Invalid piece table"
    );
    let count = (plc.len() - 4) / 12;
    let mut para = String::new();
    let mut fields = Vec::new();
    for i in 0..count {
        s.check()?;
        let len = u32le(plc, 4 * i + 4)?
            .checked_sub(u32le(plc, 4 * i)?)
            .context("Invalid Word piece")? as usize;
        let fc = u32le(plc, (count + 1) * 4 + i * 8 + 2)?;
        let compressed = fc & 0x40000000 != 0;
        let at = (fc & 0x3fffffff) as usize;
        let t = if compressed {
            encoding_rs::WINDOWS_1252
                .decode(bytes(&b, at / 2, len)?)
                .0
                .into_owned()
        } else {
            utf16(bytes(&b, at, 2 * len)?)?
        };
        for ch in t.chars() {
            match ch {
                '\u{13}' => {
                    ensure!(fields.len() < 128, "Word field nesting");
                    fields.push(false)
                }
                '\u{14}' => {
                    if let Some(v) = fields.last_mut() {
                        *v = true
                    }
                }
                '\u{15}' => {
                    fields.pop();
                }
                _ if fields.contains(&false) => {}
                '\r' | '\u{7}' | '\u{c}' => {
                    if (s.visit)(&para) {
                        return Ok(true);
                    }
                    para.clear()
                }
                _ => para.push(ch),
            }
            ensure!(para.len() <= PART, "Word paragraph too long");
        }
    }
    Ok((s.visit)(&para))
}
struct PptRecord<'a> {
    kind: u16,
    flags: u16,
    data: &'a [u8],
}
fn record(b: &[u8], at: usize) -> Result<PptRecord<'_>> {
    Ok(PptRecord {
        flags: u16le(b, at)?,
        kind: u16le(b, at + 2)?,
        data: bytes(b, at + 8, u32le(b, at + 4)? as usize)?,
    })
}
fn slides<F: FnMut(&str) -> bool>(ole: &mut cfb::CompoundFile<&File>, s: &mut Scan<F>) -> Result<bool> {
    let file = s.read(ole.open_stream("PowerPoint Document")?)?;
    let user = s.read(ole.open_stream("Current User")?)?;
    let current = record(&user, 0)?;
    ensure!(
        current.kind == 4086 && u32le(current.data, 4)? != 0xf3d1c4df,
        "Unsupported or encrypted PPT"
    );
    let mut at = u32le(current.data, 8)? as usize;
    let mut offsets = HashMap::new();
    let mut seen = HashSet::new();
    let mut active = None;
    loop {
        s.check()?;
        ensure!(
            seen.insert(at) && seen.len() < 4096,
            "Invalid PPT edit chain"
        );
        let edit = record(&file, at)?;
        ensure!(edit.kind == 4085, "Invalid edit atom");
        active.get_or_insert(u32le(edit.data, 16)?);
        let dir = record(&file, u32le(edit.data, 12)? as usize)?;
        ensure!(matches!(dir.kind, 6001 | 6002), "Invalid persist directory");
        let mut i = 0;
        while i < dir.data.len() {
            let h = u32le(dir.data, i)?;
            i += 4;
            for j in 0..(h >> 20) {
                ensure!(offsets.len() < 1_000_000, "Too many PPT objects");
                offsets
                    .entry((h & 0xfffff) + j)
                    .or_insert(u32le(dir.data, i)? as usize);
                i += 4;
            }
        }
        at = u32le(edit.data, 8)? as usize;
        if at == 0 {
            break;
        }
    }
    let doc = record(
        &file,
        *offsets
            .get(&active.context("Missing document id")?)
            .context("Missing PPT document")?,
    )?;
    let mut scan = vec![(doc.data, 0u8, false)];
    while let Some((mut b, depth, list)) = scan.pop() {
        ensure!(depth < 64, "PPT nesting too deep");
        while !b.is_empty() {
            s.check()?;
            let r = record(b, 0)?;
            b = &b[8 + r.data.len()..];
            match r.kind {
                4000 | 4008 => {
                    let t = if r.kind == 4000 {
                        utf16(r.data)?
                    } else {
                        r.data.iter().copied().map(char::from).collect()
                    };
                    if (s.visit)(&t) {
                        return Ok(true);
                    }
                }
                1011 if list => {
                    if let Some(at) = offsets.get(&u32le(r.data, 0)?) {
                        scan.push((record(&file, *at)?.data, depth + 1, false))
                    }
                }
                4080 if r.flags >> 4 != 0 => {}
                _ if r.flags & 15 == 15 => scan.push((r.data, depth + 1, list || r.kind == 4080)),
                _ => {}
            }
        }
    }
    Ok(false)
}
fn hangul<F: FnMut(&str) -> bool>(ole: &mut cfb::CompoundFile<&File>, s: &mut Scan<F>) -> Result<bool> {
    let hdr = s.read(ole.open_stream("FileHeader")?)?;
    ensure!(hdr.starts_with(b"HWP Document File"), "Unsupported HWP");
    let flags = u32le(&hdr, 36)?;
    ensure!(flags & 6 == 0, "Encrypted or distribution HWP");
    let names = ole
        .walk()
        .filter(|e| {
            e.is_stream()
                && e.path()
                    .to_string_lossy()
                    .replace('\\', "/")
                    .starts_with("/BodyText/Section")
        })
        .map(|e| e.path().to_owned())
        .collect::<Vec<_>>();
    ensure!(!names.is_empty(), "HWP body missing");
    for name in names {
        let stream = ole.open_stream(name)?;
        let b = if flags & 1 != 0 {
            s.read(flate2::read::DeflateDecoder::new(stream))?
        } else {
            s.read(stream)?
        };
        let mut i = 0;
        while i < b.len() {
            s.check()?;
            let h = u32le(&b, i)?;
            i += 4;
            let mut len = (h >> 20) as usize;
            if len == 4095 {
                len = u32le(&b, i)? as usize;
                i += 4
            }
            let body = bytes(&b, i, len)?;
            i += len;
            if h & 1023 != 67 {
                continue;
            }
            let mut text = Vec::new();
            let mut j = 0;
            while j < body.len() {
                let ch = u16le(body, j)?;
                j += 2;
                match ch {
                    9 => {
                        text.push(9);
                        j += 14
                    }
                    1..=8 | 11..=12 | 14..=23 => j += 14,
                    0 | 13 | 25..=29 => {}
                    24 => text.push(45),
                    30 | 31 => text.push(32),
                    _ => text.push(ch),
                }
            }
            ensure!(j <= body.len(), "Truncated HWP control");
            if (s.visit)(&String::from_utf16_lossy(&text)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
pub(super) fn matches(
    mut file: &File,
    ext: &str,
    cancel: &Cancellation<'_>,
    visit: impl FnMut(&str) -> bool,
) -> Result<bool> {
    ensure!(
        file.metadata()?.len() <= FILE_LIMIT,
        "Office container exceeds 512 MiB"
    );
    let mut s = Scan {
        cancel,
        visit,
        remaining: 128 << 20,
    };
    if ext == "rtf" {
        let bytes = s.read(file)?;
        return rtf::matches(&bytes, &mut s);
    }
    if ext == "hwp" {
        let mut signature = [0; 30];
        file.read_exact(&mut signature)?;
        if let Some(font_groups) = hwp_legacy::font_groups(&signature) {
            return hwp_legacy::matches(file, font_groups, &mut s);
        }
        file.rewind()?;
    }
    if matches!(ext, "doc" | "ppt" | "xls" | "hwp") {
        let mut ole = cfb::CompoundFile::open(file)?;
        return match ext {
            "doc" => word(&mut ole, &mut s),
            "ppt" => slides(&mut ole, &mut s),
            "hwp" => hangul(&mut ole, &mut s),
            "xls" => biff::workbook(&mut ole, &mut s),
            _ => bail!("Unsupported document"),
        };
    }
    package(file, ext, &mut s)
}
