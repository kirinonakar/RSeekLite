use super::Cancellation;
use anyhow::{Context, Result};
use encoding_rs::{
    BIG5, CoderResult, EUC_KR, Encoding, GB18030, ISO_2022_JP, SHIFT_JIS, UTF_8, UTF_16BE,
    UTF_16LE, WINDOWS_1252,
};
use memchr::{memchr, memchr_iter};
use std::{fs::File, io::Read, sync::LazyLock};
use windows_sys::Win32::Globalization::MultiByteToWideChar;

const BLOCK: usize = 64 * 1024;
const LEGACY_SAMPLE: usize = 4 * 1024;

#[derive(Clone, Copy)]
enum Codec {
    Standard(&'static Encoding),
    Utf32(bool),
    Johab,
}
fn johab(b: &[u8]) -> Option<String> {
    if b.is_empty() {
        return Some(String::new());
    }
    let mut out = vec![0u16; b.len()];
    // Output capacity is the byte length; every decoded character occupies at most that many UTF-16 units.
    let n = unsafe {
        MultiByteToWideChar(
            1361,
            0,
            b.as_ptr(),
            b.len() as i32,
            out.as_mut_ptr(),
            out.len() as i32,
        )
    };
    (n > 0).then(|| String::from_utf16_lossy(&out[..n as usize]))
}

fn johab_complete_prefix(b: &[u8]) -> &[u8] {
    let mut pos = 0;
    while pos < b.len() {
        let end = pos + if b[pos].is_ascii() { 1 } else { 2 };
        if end > b.len() {
            break;
        }
        pos = end;
    }
    &b[..pos]
}

fn detect_header(b: &[u8]) -> Result<Option<(Codec, usize)>> {
    for (bom, codec) in [
        (&b"\xff\xfe\0\0"[..], Codec::Utf32(true)),
        (&b"\0\0\xfe\xff"[..], Codec::Utf32(false)),
        (&b"\xef\xbb\xbf"[..], Codec::Standard(UTF_8)),
        (&b"\xff\xfe"[..], Codec::Standard(UTF_16LE)),
        (&b"\xfe\xff"[..], Codec::Standard(UTF_16BE)),
    ] {
        if b.starts_with(bom) {
            return Ok(Some((codec, bom.len())));
        }
    }
    if memchr(0, b).is_some() {
        anyhow::ensure!(b.len() >= 4, "Binary input");
        let pairs = b.chunks_exact(2).count();
        let zero = |at: usize| b.chunks_exact(2).filter(|v| v[at] == 0).count();
        for (i, enc) in [(1, UTF_16LE), (0, UTF_16BE)] {
            if zero(i) * 3 >= pairs && zero(1 - i) * 10 < pairs {
                return Ok(Some((Codec::Standard(enc), 0)));
            }
        }
        anyhow::bail!("Binary input")
    }
    static CHARSET: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(r#"(?i)(?:<meta\b[^>]{0,512}?\bcharset\s*=\s*["']?|<\?xml\b[^>]{0,512}?\bencoding\s*=\s*["'])([a-z0-9_.-]+)"#).unwrap()
    });
    let header = &b[..b.len().min(8192)];
    if memchr(b'<', header).is_some()
        && let Some(cap) = CHARSET.captures(header)
        && let Some(label) = cap.get(1)
    {
        if label.as_bytes().eq_ignore_ascii_case(b"johab") {
            return Ok(Some((Codec::Johab, 0)));
        }
        if let Some(enc) = Encoding::for_label(label.as_bytes()) {
            return Ok(Some((Codec::Standard(enc), 0)));
        }
    }
    if memchr_iter(0x1b, b)
        .any(|i| matches!(b.get(i + 1..i + 3), Some(b"$B" | b"$@" | b"(B" | b"(J")))
    {
        return Ok(Some((Codec::Standard(ISO_2022_JP), 0)));
    }
    Ok(None)
}

// Bytes before the first non-ASCII byte are identical in each candidate.
fn detect_text(b: &[u8], whole: bool) -> Codec {
    let utf8 = std::str::from_utf8(b);
    if utf8.is_ok() || (!whole && utf8.is_err_and(|e| e.error_len().is_none())) {
        return Codec::Standard(UTF_8);
    }
    // Sample-level evidence from TxtAIEditor's East Asian candidates: pair validity,
    // kana and Hangul blocks, Johab-specific trails, and GB18030 four-byte sequences.
    if b.windows(4).any(|v| {
        (0x81..=0xfe).contains(&v[0])
            && v[1].is_ascii_digit()
            && (0x81..=0xfe).contains(&v[2])
            && v[3].is_ascii_digit()
    }) {
        return Codec::Standard(GB18030);
    }

    let (sample, rest) = b.split_at(b.len().min(LEGACY_SAMPLE));
    let (codec, margin) = score_candidates(sample, whole && rest.is_empty());
    // Compare the remaining evidence when the first sample is ambiguous.
    if margin < (sample.len() as i32 / 16).max(32) && !rest.is_ascii() {
        return score_candidates(b, whole).0;
    }
    codec
}

fn score_candidates(b: &[u8], whole: bool) -> (Codec, i32) {
    let score = |s: &str| {
        s.chars()
            .map(|c| {
                let weight = match c {
                    '\u{fffd}' => -90,
                    '가'..='힣' => 6,
                    'ぁ'..='ヿ' => 9,
                    '一'..='龥' => 3,
                    '\u{ff61}'..='\u{ff9f}' => -2,
                    'À'..='ÿ' => 1,
                    '\n' | '\r' | '\t' => 0,
                    c if c.is_control() => -16,
                    _ => 0,
                };
                weight + i32::from(!c.is_ascii() && "的是中文文件资料数据国发这为体个们简体汉字測試繁體國學語這為們檔案검색문서인코딩파일한글테스트입니다日本語東京資料検索".contains(c)) * 7
            })
            .sum::<i32>()
    };
    let mut best = (i32::MIN, Codec::Standard(EUC_KR));
    let mut runner_up = i32::MIN;
    let mut consider = |n, codec| {
        if n > best.0 {
            runner_up = best.0;
            best = (n, codec);
        } else {
            runner_up = runner_up.max(n);
        }
    };
    let mut decoded = String::new();
    for enc in [EUC_KR, SHIFT_JIS, GB18030, BIG5, WINDOWS_1252] {
        let mut decoder = enc.new_decoder_without_bom_handling();
        decoded.clear();
        decoded.reserve(decoder.max_utf8_buffer_length(b.len()).unwrap());
        let (result, consumed, _) = decoder.decode_to_string(b, &mut decoded, whole);
        debug_assert_eq!(result, CoderResult::InputEmpty);
        debug_assert_eq!(consumed, b.len());
        let mut n = score(&decoded);
        if enc == WINDOWS_1252 {
            n += b.iter().filter(|c| **c >= 128).count() as i32;
        }
        consider(n, Codec::Standard(enc));
    }
    let marker = b
        .windows(2)
        .any(|v| (0x84..=0xd3).contains(&v[0]) && matches!(v[1],0x5b..=0x60|0x7b..=0x7e));
    if let Some(s) = johab(if whole { b } else { johab_complete_prefix(b) })
        && (marker || s.chars().filter(|v| ('가'..='힣').contains(v)).count() >= 3)
    {
        consider(score(&s) + if marker { 4 } else { -4 }, Codec::Johab);
    }
    (best.1, best.0 - runner_up)
}
fn binary_signature(b: &[u8]) -> bool {
    [
        &b"\x7fELF"[..],
        b"\x89PNG\r\n\x1a\n",
        b"\xff\xd8\xff",
        b"GIF87a",
        b"GIF89a",
        b"PK\x03\x04",
        b"PK\x05\x06",
        b"7z\xbc\xaf\x27\x1c",
        b"Rar!\x1a\x07",
        b"\x1f\x8b",
        b"\xfd7zXZ\0",
        b"\x28\xb5\x2f\xfd",
        b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1",
        b"SQLite format 3\0",
        b"%PDF-",
    ]
    .iter()
    .any(|sig| b.starts_with(sig))
        || (b.starts_with(b"RIFF") && matches!(b.get(8..12), Some(b"WAVE" | b"WEBP" | b"AVI ")))
}

fn text_sample(b: &[u8], codec: Codec, whole: bool) -> bool {
    fn readable(chars: impl Iterator<Item = char>) -> bool {
        let (mut count, mut invalid) = (0, 0);
        for ch in chars {
            count += 1;
            invalid += usize::from(
                ch == char::REPLACEMENT_CHARACTER
                    || (ch.is_control() && !matches!(ch, '\t' | '\n' | '\r' | '\x0c')),
            );
        }
        invalid * 20 <= count
    }

    match codec {
        Codec::Standard(enc) if enc == UTF_8 => match std::str::from_utf8(b) {
            Ok(text) => readable(text.chars()),
            Err(e) if !whole && e.error_len().is_none() => {
                readable(std::str::from_utf8(&b[..e.valid_up_to()]).unwrap().chars())
            }
            Err(_) => false,
        },
        Codec::Standard(enc) => readable(enc.decode_without_bom_handling(b).0.chars()),
        Codec::Johab => johab(b).is_some_and(|text| readable(text.chars())),
        Codec::Utf32(le) => readable(b.chunks_exact(4).map(|bytes| {
            let bytes = bytes.try_into().unwrap();
            let unit = if le {
                u32::from_le_bytes(bytes)
            } else {
                u32::from_be_bytes(bytes)
            };
            char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER)
        })),
    }
}
#[derive(Default)]
pub(super) struct Buffers {
    sample: Vec<u8>,
    decoded: Vec<u8>,
}

fn read_block(file: &mut File, sample: &mut Vec<u8>) -> Result<bool> {
    sample.clear();
    Ok(file.take(BLOCK as u64).read_to_end(sample)? < BLOCK)
}

impl Buffers {
    pub(super) fn scan(
        &mut self,
        mut file: File,
        mut probe: bool,
        cancel: &Cancellation<'_>,
        mut chunk: impl FnMut(&[u8], bool) -> bool,
    ) -> Result<bool> {
        let mut whole = read_block(&mut file, &mut self.sample)?;
        if probe && binary_signature(&self.sample) {
            return Ok(false);
        }
        let (probe_len, probe_whole) = (self.sample.len(), whole);
        let header = match detect_header(&self.sample) {
            Ok(detected) => detected,
            Err(_) if probe => return Ok(false),
            Err(e) => return Err(e),
        };
        let (codec, skip) = if let Some(detected) = header {
            detected
        } else {
            let mut first = Encoding::ascii_valid_up_to(&self.sample);
            // ASCII can be searched as it arrives while the encoding is still unknown.
            while first == self.sample.len() {
                if probe {
                    let invalid = self
                        .sample
                        .iter()
                        .filter(|&&b| {
                            b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0c)
                        })
                        .count();
                    if invalid * 20 > self.sample.len() {
                        return Ok(false);
                    }
                    probe = false;
                }
                if whole {
                    return Ok(chunk(&self.sample, true));
                }
                if chunk(&self.sample, false) {
                    return Ok(true);
                }
                cancel.check()?;
                whole = read_block(&mut file, &mut self.sample)?;
                first = Encoding::ascii_valid_up_to(&self.sample);
            }

            if !probe && first != 0 && chunk(&self.sample[..first], false) {
                return Ok(true);
            }
            // A multibyte character may start at the very end of a read.
            let extra = LEGACY_SAMPLE.saturating_sub(self.sample.len() - first);
            if !whole && extra != 0 {
                whole = (&mut file)
                    .take(extra as u64)
                    .read_to_end(&mut self.sample)?
                    < extra;
            }
            let codec = detect_text(&self.sample[first..], whole);
            (codec, if probe { 0 } else { first })
        };
        if probe && !text_sample(&self.sample[skip..probe_len], codec, probe_whole) {
            return Ok(false);
        }
        let mut input = (&self.sample[skip..]).chain(file);
        self.decoded.resize(BLOCK, 0);
        match codec {
            Codec::Standard(enc) => {
                let mut reader = encoding_rs_io::DecodeReaderBytesBuilder::new()
                    .encoding(Some(enc))
                    .strip_bom(false)
                    .build(input);
                loop {
                    cancel.check()?;
                    let n = reader.read(&mut self.decoded)?;
                    if chunk(&self.decoded[..n], n == 0) {
                        return Ok(true);
                    }
                    if n == 0 {
                        break;
                    }
                }
            }
            _ => {
                let mut pending = vec![];
                loop {
                    cancel.check()?;
                    let n = input.read(&mut self.decoded)?;
                    pending.extend(&self.decoded[..n]);
                    let (text, used) = match codec {
                        Codec::Utf32(le) => {
                            let mut s = String::new();
                            for a in pending.chunks_exact(4) {
                                let a = a.try_into().unwrap();
                                s.push(
                                    char::from_u32(if le {
                                        u32::from_le_bytes(a)
                                    } else {
                                        u32::from_be_bytes(a)
                                    })
                                    .unwrap_or(char::REPLACEMENT_CHARACTER),
                                );
                            }
                            (s, pending.len() / 4 * 4)
                        }
                        Codec::Johab => {
                            let complete = johab_complete_prefix(&pending);
                            (
                                johab(complete).context("Johab conversion failed")?,
                                complete.len(),
                            )
                        }
                        _ => unreachable!(),
                    };
                    if chunk(text.as_bytes(), n == 0) {
                        return Ok(true);
                    }
                    if n == 0 {
                        break;
                    }
                    pending.drain(..used);
                }
            }
        }
        Ok(false)
    }
}
