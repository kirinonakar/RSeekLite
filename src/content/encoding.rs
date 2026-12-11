use super::Cancellation;
use anyhow::{Context, Result};
use encoding_rs::{
    BIG5, CoderResult, Decoder, DecoderResult, EUC_KR, Encoding, GB18030, ISO_2022_JP, SHIFT_JIS,
    UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252,
};
use memchr::{memchr, memchr_iter};
use std::{fs::File, io::Read, sync::LazyLock};
use windows_sys::Win32::Globalization::{MB_ERR_INVALID_CHARS, MultiByteToWideChar};

const BLOCK: usize = 64 * 1024;
const LEGACY_SAMPLE: usize = 4 * 1024;

#[derive(Clone, Copy)]
enum Codec {
    Standard(&'static Encoding),
    Utf32(bool),
    Johab,
}

fn decode_johab<'a>(b: &[u8], flags: u32, out: &'a mut Vec<u16>) -> Option<&'a [u16]> {
    if b.is_empty() {
        return Some(&[]);
    }
    out.resize(b.len(), 0);
    // Output capacity is the byte length; every decoded character occupies at most that many UTF-16 units.
    let n = unsafe {
        MultiByteToWideChar(
            1361,
            flags,
            b.as_ptr(),
            b.len() as i32,
            out.as_mut_ptr(),
            out.len() as i32,
        )
    };
    (n > 0).then(|| &out[..n as usize])
}

fn johab(b: &[u8]) -> Option<String> {
    decode_johab(b, 0, &mut Vec::new()).map(String::from_utf16_lossy)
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
    // After allowing a multibyte sequence to finish, trailing ASCII scores the same for every candidate.
    let end = b
        .iter()
        .rposition(|c| !c.is_ascii())
        .map_or(b.len(), |i| (i + 4).min(b.len()));
    let b = &b[..end];
    let (sample, rest) = b.split_at(b.len().min(LEGACY_SAMPLE));
    let (codec, margin) = score_candidates(sample, whole && rest.is_empty());
    // Compare the remaining evidence when the first sample is ambiguous.
    if margin < (sample.len() as i32 / 16).max(32) && !rest.is_ascii() {
        return score_candidates(b, whole).0;
    }
    codec
}

// All characters with nonzero weights are in the BMP, so surrogate pairs also score zero.
static LEGACY_WEIGHTS: [i8; 1 << 16] = {
    let mut weights = [0; 1 << 16];
    let mut i = 0;
    while i < weights.len() {
        weights[i] = match i as u16 {
            0xfffd => -90,
            0xac00..=0xd7a3 => 3, // Hangul syllables
            0x3041..=0x30ff => 9, // Hiragana and katakana
            0x4e00..=0x9fa5 => 3, // CJK ideographs
            0x3001 | 0x3002 | 0x300c..=0x300f | 0xff01 | 0xff0c | 0xff1a | 0xff1f => 4,
            0xff61..=0xff9f => -2,
            0x00c0..=0x00ff => 1,
            0x09 | 0x0a | 0x0d => 0,
            0x00..=0x1f | 0x7f..=0x9f => -16,
            _ => 0,
        };
        i += 1;
    }
    let common = [
        '的', '是', '中', '文', '件', '资', '料', '数', '据', '国', '发', '这', '为', '体', '个',
        '们', '简', '汉', '字', '測', '試', '繁', '體', '國', '學', '語', '這', '為', '們', '檔',
        '案', '검', '색', '문', '서', '인', '코', '딩', '파', '일', '한', '글', '테', '스', '트',
        '입', '니', '다', '日', '本', '東', '京', '資', '検', '索', '一', '了', '人', '不', '有',
        '我', '他', '她', '在', '和', '就', '到', '也', '能', '會', '会', '來', '来', '時', '时',
        '過', '过', '對', '对', '說', '说', '要', '下', '上', '想', '請', '请', '與', '与', '給',
        '给', '報', '报', '学', '校', '老', '師', '师', '還', '还', '從', '从', '著', '着', '白',
        '雲', '云', '風', '风', '聲', '声', '天', '空', '이', '는', '을', '를', '가', '에', '하',
        '고', '들', '지', '었', '있', '은', '어', '로', '의', '도', '수', '기', '나', '며', '면',
        '게', '되', '그', '것', '만', '해', '대',
    ];
    let mut i = 0;
    while i < common.len() {
        weights[common[i] as usize] += 7;
        i += 1;
    }
    weights
};

fn gb18030_four_byte_count(mut bytes: &[u8]) -> i32 {
    // The decoder has already validated the sample. Walk character boundaries
    // so a trail byte followed by an ASCII digit cannot masquerade as a lead.
    let mut count = 0;
    while let [lead, rest @ ..] = bytes {
        let width = match (*lead, rest) {
            (0x81..=0xfe, [b'0'..=b'9', _, _, ..]) => {
                count += 1;
                4
            }
            (0x81..=0xfe, [0x40..=0x7e | 0x80..=0xfe, ..]) => 2,
            _ => 1,
        };
        bytes = &bytes[width..];
    }
    count
}

fn score_candidates(b: &[u8], whole: bool) -> (Codec, i32) {
    let score = |s: &[u16]| {
        s.iter()
            .map(|&c| i32::from(LEGACY_WEIGHTS[c as usize]))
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
    let mut decoded = Vec::new();
    for enc in [EUC_KR, SHIFT_JIS, GB18030, BIG5, WINDOWS_1252] {
        let mut decoder = enc.new_decoder_without_bom_handling();
        decoded.resize(decoder.max_utf16_buffer_length(b.len()).unwrap(), 0);
        let (result, consumed, written, malformed) =
            decoder.decode_to_utf16(b, &mut decoded, whole);
        debug_assert_eq!(result, CoderResult::InputEmpty);
        debug_assert_eq!(consumed, b.len());
        let mut n = score(&decoded[..written]);
        if enc == WINDOWS_1252 {
            n += b.iter().filter(|c| **c >= 128).count() as i32;
        } else if enc == GB18030 && !malformed {
            n += 12 * gb18030_four_byte_count(b);
        }
        consider(n, Codec::Standard(enc));
    }
    let marker = b
        .windows(2)
        .any(|v| (0x84..=0xd3).contains(&v[0]) && matches!(v[1],0x5b..=0x60|0x7b..=0x7e));
    if let Some(s) = decode_johab(
        if whole { b } else { johab_complete_prefix(b) },
        // The permissive Windows decoder turns invalid pairs into ordinary '?'
        // and unrelated Hangul, which can outscore correctly decoded Chinese.
        MB_ERR_INVALID_CHARS,
        &mut decoded,
    ) && (marker
        || s.iter()
            .filter(|v| (0xac00..=0xd7a3).contains(*v))
            .take(3)
            .count()
            == 3)
    {
        consider(score(s) + if marker { 4 } else { -4 }, Codec::Johab);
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

fn decode_cp932(
    decoder: &mut Decoder,
    input: &[u8],
    output: &mut [u8],
    last: bool,
) -> (CoderResult, usize, usize) {
    let (mut consumed, mut written) = (0, 0);
    loop {
        let (result, read, produced) = decoder.decode_to_utf8_without_replacement(
            &input[consumed..],
            &mut output[written..],
            last,
        );
        consumed += read;
        written += produced;
        match result {
            DecoderResult::InputEmpty => return (CoderResult::InputEmpty, consumed, written),
            DecoderResult::OutputFull => return (CoderResult::OutputFull, consumed, written),
            DecoderResult::Malformed(len, after) => {
                // Windows-31J maps these standalone bytes to private-use characters.
                // A malformed lead buffered by a previous call still becomes U+FFFD.
                let ch = match (len, after, read, input[..consumed].last()) {
                    (1, 0, 1.., Some(0xa0)) => '\u{f8f0}',
                    (1, 0, 1.., Some(0xfd)) => '\u{f8f1}',
                    (1, 0, 1.., Some(0xfe)) => '\u{f8f2}',
                    (1, 0, 1.., Some(0xff)) => '\u{f8f3}',
                    _ => char::REPLACEMENT_CHARACTER,
                };
                // The Shift_JIS decoder reserves space for a three-byte replacement.
                ch.encode_utf8(&mut output[written..]);
                written += 3;
            }
        }
    }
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
        Codec::Standard(enc) if enc == SHIFT_JIS => {
            let mut decoder = enc.new_decoder_without_bom_handling();
            let mut decoded = vec![0; decoder.max_utf8_buffer_length(b.len()).unwrap()];
            let (result, _, written) = decode_cp932(&mut decoder, b, &mut decoded, whole);
            debug_assert_eq!(result, CoderResult::InputEmpty);
            readable(std::str::from_utf8(&decoded[..written]).unwrap().chars())
        }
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

fn read_block<const STREAM: bool>(file: &mut impl Read, sample: &mut Vec<u8>) -> Result<bool> {
    if STREAM {
        // A short pipe read is not EOF. Never wait for a full block after a complete line.
        sample.resize(BLOCK, 0);
        let n = file.read(sample)?;
        sample.truncate(n);
        return Ok(n == 0);
    }
    sample.clear();
    Ok(file.take(BLOCK as u64).read_to_end(sample)? < BLOCK)
}

impl Buffers {
    pub(super) fn scan(
        &mut self,
        file: File,
        probe: bool,
        cancel: &Cancellation<'_>,
        chunk: impl FnMut(&[u8], bool) -> bool,
    ) -> Result<bool> {
        self.scan_reader::<false>(file, probe, cancel, chunk)
    }

    pub(super) fn scan_reader<const STREAM: bool>(
        &mut self,
        mut file: impl Read,
        mut probe: bool,
        cancel: &Cancellation<'_>,
        mut chunk: impl FnMut(&[u8], bool) -> bool,
    ) -> Result<bool> {
        let mut whole = read_block::<STREAM>(&mut file, &mut self.sample)?;
        if STREAM && matches!(self.sample.first(), Some(0xef | 0xff | 0xfe | 0)) {
            // A pipe can split a byte order mark across writes.
            let extra = 4usize.saturating_sub(self.sample.len());
            if extra > 0 {
                whole = (&mut file)
                    .take(extra as u64)
                    .read_to_end(&mut self.sample)?
                    < extra;
            }
        }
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
                whole = read_block::<STREAM>(&mut file, &mut self.sample)?;
                first = Encoding::ascii_valid_up_to(&self.sample);
            }

            if !probe && first != 0 && chunk(&self.sample[..first], false) {
                return Ok(true);
            }
            // A multibyte character may start at the very end of a read.
            let extra = LEGACY_SAMPLE.saturating_sub(self.sample.len() - first);
            if !STREAM && !whole && extra != 0 {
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
        self.decoded.resize(BLOCK, 0);
        if let Codec::Standard(enc) = codec {
            let mut decoder = enc.new_decoder_with_bom_removal();
            let mut offset = skip;
            loop {
                cancel.check()?;
                // Decode directly from the detection buffer, then reuse it for file reads.
                let input = &self.sample[offset..];
                let (result, consumed, written) = if enc == SHIFT_JIS {
                    decode_cp932(&mut decoder, input, &mut self.decoded, whole)
                } else {
                    let (result, consumed, written, _) =
                        decoder.decode_to_utf8(input, &mut self.decoded, whole);
                    (result, consumed, written)
                };
                let done = whole && result == CoderResult::InputEmpty;
                if chunk(&self.decoded[..written], done) {
                    return Ok(true);
                }
                if done {
                    return Ok(false);
                }
                if result == CoderResult::OutputFull {
                    offset += consumed;
                    continue;
                }
                whole = read_block::<STREAM>(&mut file, &mut self.sample)?;
                offset = 0;
            }
        }

        let mut input = (&self.sample[skip..]).chain(file);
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
                Codec::Standard(_) => unreachable!(),
            };
            if chunk(text.as_bytes(), n == 0) {
                return Ok(true);
            }
            if n == 0 {
                return Ok(false);
            }
            pending.drain(..used);
        }
    }
}
