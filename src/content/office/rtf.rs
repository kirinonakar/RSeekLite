//! Text extraction adapted from the MIT-licensed RTF reader in rdocs2md.
use super::Scan;
use anyhow::{Context, Result, ensure};
use encoding_rs::{Encoding, WINDOWS_1252};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Text,
    FontTable,
    Skip,
}

#[derive(Clone, Copy)]
struct State {
    destination: Destination,
    code_page: u16,
    font: i32,
    unicode_skip: usize,
    optional: bool,
    hidden: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            destination: Destination::Text,
            code_page: 1252,
            font: 0,
            unicode_skip: 1,
            optional: false,
            hidden: false,
        }
    }
}

fn encoding(page: u16) -> &'static Encoding {
    match page {
        932 => encoding_rs::SHIFT_JIS,
        936 => encoding_rs::GBK,
        949 => encoding_rs::EUC_KR,
        950 => encoding_rs::BIG5,
        65001 => encoding_rs::UTF_8,
        page => Encoding::for_label(format!("windows-{page}").as_bytes()).unwrap_or(WINDOWS_1252),
    }
}

struct Text {
    state: State,
    fonts: HashMap<i32, u16>,
    pending: Vec<u8>,
    paragraph: String,
    skip: usize,
    high: Option<u16>,
    default_font: i32,
}

impl Text {
    fn visible(&self) -> bool {
        self.state.destination == Destination::Text && !self.state.hidden
    }

    fn literal(&mut self, byte: u8) {
        if self.skip > 0 {
            self.skip -= 1;
        } else if self.visible() {
            self.pending.push(byte);
        }
    }

    fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.flush_high();
        let page = self
            .fonts
            .get(&self.state.font)
            .copied()
            .unwrap_or(self.state.code_page);
        self.paragraph
            .push_str(&encoding(page).decode_without_bom_handling(&self.pending).0);
        self.pending.clear();
    }

    fn flush_high(&mut self) {
        if self.high.take().is_some() {
            self.paragraph.push(char::REPLACEMENT_CHARACTER);
        }
    }

    fn unicode(&mut self, unit: u16) {
        if (0xd800..=0xdbff).contains(&unit) {
            self.flush_high();
            self.high = Some(unit);
        } else if let Some(high) = self.high.take() {
            self.paragraph.extend(
                char::decode_utf16([high, unit]).map(|v| v.unwrap_or(char::REPLACEMENT_CHARACTER)),
            );
        } else {
            self.paragraph
                .push(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
        self.skip = self.state.unicode_skip;
    }

    fn word(&mut self, word: &str, arg: Option<i32>) -> Result<bool> {
        self.flush();
        let n = arg.unwrap_or(1);
        if self.state.destination == Destination::Skip {
            return Ok(false);
        }
        if std::mem::take(&mut self.state.optional) {
            self.state.destination = Destination::Skip;
            return Ok(false);
        }
        match word {
            "fonttbl" => self.state.destination = Destination::FontTable,
            "stylesheet" | "colortbl" | "info" | "filetbl" | "object" | "objdata" | "datastore"
            | "xmlnstbl" | "listtable" | "listoverridetable" | "pict" | "shppict"
            | "nonshppict" | "themedata" | "generator" | "pntext" | "listtext" | "fldinst"
            | "annotation" => self.state.destination = Destination::Skip,
            "f" => self.state.font = n,
            "deff" => {
                self.default_font = n;
                self.state.font = n;
            }
            "plain" => {
                self.state.font = self.default_font;
                self.state.hidden = false;
            }
            "fcharset" if self.state.destination == Destination::FontTable => {
                let page = match n {
                    128 => 932,
                    129 => 949,
                    134 => 936,
                    136 => 950,
                    161 => 1253,
                    162 => 1254,
                    163 => 1258,
                    177 => 1255,
                    178 => 1256,
                    186 => 1257,
                    204 => 1251,
                    222 => 874,
                    238 => 1250,
                    _ => self.state.code_page,
                };
                self.fonts.insert(self.state.font, page);
            }
            "cpg" if self.state.destination == Destination::FontTable => {
                self.fonts.insert(self.state.font, n.try_into()?);
            }
            "ansicpg" => self.state.code_page = n.try_into()?,
            "uc" => {
                ensure!((0..=32).contains(&n), "Invalid RTF Unicode fallback");
                self.state.unicode_skip = n as usize;
            }
            "v" => self.state.hidden = n != 0,
            _ if !self.visible() => {}
            "u" => self.unicode(n as u16),
            "par" | "page" | "sect" | "cell" | "row" => {
                self.flush_high();
                return Ok(true);
            }
            "line" => self.paragraph.push('\n'),
            "tab" => self.paragraph.push('\t'),
            "emdash" => self.paragraph.push('—'),
            "endash" => self.paragraph.push('–'),
            "bullet" => self.paragraph.push('•'),
            "lquote" => self.paragraph.push('‘'),
            "rquote" => self.paragraph.push('’'),
            "ldblquote" => self.paragraph.push('“'),
            "rdblquote" => self.paragraph.push('”'),
            _ => {}
        }
        Ok(false)
    }
}

pub(super) fn matches(data: &[u8], scan: &mut Scan<'_, impl FnMut(&str) -> bool>) -> Result<bool> {
    let data = data
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(data)
        .trim_ascii_start();
    ensure!(data.starts_with(b"{\\rtf"), "Invalid RTF header");
    let mut text = Text {
        state: State::default(),
        fonts: HashMap::new(),
        pending: Vec::new(),
        paragraph: String::new(),
        skip: 0,
        high: None,
        default_font: 0,
    };
    let mut groups = Vec::new();
    let mut pos = 0;
    let mut next_check = 0;
    while let Some(&byte) = data.get(pos) {
        if pos >= next_check {
            scan.check()?;
            next_check = pos + 16 * 1024;
        }
        pos += 1;
        match byte {
            b'{' => {
                text.flush();
                ensure!(groups.len() < 128, "RTF group depth exceeds 128");
                groups.push(text.state);
                text.skip = 0;
            }
            b'}' => {
                text.flush();
                text.state = groups.pop().context("Unexpected RTF group close")?;
                text.skip = 0;
                if groups.is_empty() {
                    ensure!(
                        data[pos..]
                            .iter()
                            .all(|b| b.is_ascii_whitespace() || *b == 0),
                        "Trailing RTF data"
                    );
                    text.flush_high();
                    return Ok((scan.visit)(&text.paragraph));
                }
            }
            b'\r' | b'\n' => {}
            b'\\' => {
                let symbol = *data.get(pos).context("Truncated RTF escape")?;
                pos += 1;
                if symbol.is_ascii_alphabetic() {
                    let start = pos - 1;
                    while data.get(pos).is_some_and(u8::is_ascii_alphabetic) {
                        pos += 1;
                    }
                    let word = std::str::from_utf8(&data[start..pos])?;
                    let number = pos;
                    if data.get(pos) == Some(&b'-')
                        && data.get(pos + 1).is_some_and(u8::is_ascii_digit)
                    {
                        pos += 1;
                    }
                    while data.get(pos).is_some_and(u8::is_ascii_digit) {
                        pos += 1;
                    }
                    let arg = (pos > number)
                        .then(|| {
                            std::str::from_utf8(&data[number..pos])?
                                .parse::<i32>()
                                .map_err(anyhow::Error::from)
                        })
                        .transpose()?;
                    if data.get(pos) == Some(&b' ') {
                        pos += 1;
                    }
                    if word == "bin" {
                        let size = usize::try_from(arg.context("Missing RTF binary length")?)?;
                        ensure!(size <= data.len() - pos, "Truncated RTF binary data");
                        pos += size;
                    } else if text.word(word, arg)? {
                        if (scan.visit)(&text.paragraph) {
                            return Ok(true);
                        }
                        text.paragraph.clear();
                    }
                } else {
                    match symbol {
                        b'\'' => {
                            let digits =
                                data.get(pos..pos + 2).context("Truncated RTF hex escape")?;
                            text.literal(u8::from_str_radix(std::str::from_utf8(digits)?, 16)?);
                            pos += 2;
                        }
                        b'*' => text.state.optional = true,
                        b'{' | b'}' | b'\\' => text.literal(symbol),
                        b'~' | b'_' | b'-' if text.skip > 0 => text.skip -= 1,
                        b'~' | b'_' | b'-' if text.visible() => {
                            text.flush();
                            text.paragraph.push(match symbol {
                                b'~' => '\u{a0}',
                                b'_' => '‑',
                                _ => '\u{ad}',
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => text.literal(byte),
        }
    }
    anyhow::bail!("Unclosed RTF group")
}
