use anyhow::{Context, Result, ensure};
use encoding_rs::{
    BIG5, EUC_KR, Encoding, GB18030, ISO_2022_JP, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE,
    WINDOWS_1252,
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::Globalization::MultiByteToWideChar;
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
fn detect(b: &[u8], whole: bool) -> Result<(Codec, usize)> {
    for (bom, codec) in [
        (&b"\xff\xfe\0\0"[..], Codec::Utf32(true)),
        (&b"\0\0\xfe\xff"[..], Codec::Utf32(false)),
        (&b"\xef\xbb\xbf"[..], Codec::Standard(UTF_8)),
        (&b"\xff\xfe"[..], Codec::Standard(UTF_16LE)),
        (&b"\xfe\xff"[..], Codec::Standard(UTF_16BE)),
    ] {
        if b.starts_with(bom) {
            return Ok((codec, bom.len()));
        }
    }
    if b.len() >= 8 && b.contains(&0) {
        let pairs = b.chunks_exact(2).count();
        let zero = |at: usize| b.chunks_exact(2).filter(|v| v[at] == 0).count();
        for (i, enc) in [(1, UTF_16LE), (0, UTF_16BE)] {
            if zero(i) * 3 >= pairs && zero(1 - i) * 10 < pairs {
                return Ok((Codec::Standard(enc), 0));
            }
        }
        anyhow::bail!("Binary input")
    }
    static CHARSET: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(r#"(?i)(?:<meta\b[^>]{0,512}?\bcharset\s*=\s*["']?|<\?xml\b[^>]{0,512}?\bencoding\s*=\s*["'])([a-z0-9_.-]+)"#).unwrap()
    });
    if let Some(cap) = CHARSET.captures(&b[..b.len().min(8192)])
        && let Some(label) = cap.get(1)
    {
        if label.as_bytes().eq_ignore_ascii_case(b"johab") {
            return Ok((Codec::Johab, 0));
        }
        if let Some(enc) = Encoding::for_label(label.as_bytes()) {
            return Ok((Codec::Standard(enc), 0));
        }
    }
    if b.windows(3)
        .any(|p| matches!(p, b"\x1b$B" | b"\x1b$@" | b"\x1b(B" | b"\x1b(J"))
    {
        return Ok((Codec::Standard(ISO_2022_JP), 0));
    }
    if std::str::from_utf8(b).is_ok()
        || (!whole && std::str::from_utf8(b).is_err_and(|e| e.error_len().is_none()))
    {
        return Ok((Codec::Standard(UTF_8), 0));
    }
    // Sample-level evidence from TxtAIEditor's East Asian candidates: pair validity,
    // kana and Hangul blocks, Johab-specific trails, and GB18030 four-byte sequences.
    if b.windows(4).any(|v| {
        (0x81..=0xfe).contains(&v[0])
            && v[1].is_ascii_digit()
            && (0x81..=0xfe).contains(&v[2])
            && v[3].is_ascii_digit()
    }) {
        return Ok((Codec::Standard(GB18030), 0));
    }
    let score = |s: &str| {
        s.chars().map(|c|match c{
        '\u{fffd}'=>-90,'가'..='힣'=>6,'ぁ'..='ヿ'=>9,'一'..='龥'=>3,'\u{ff61}'..='\u{ff9f}'=>-2,
        'À'..='ÿ'=>1,'\n'|'\r'|'\t'=>0,c if c.is_control()=>-16,_=>0
    }+if "的是中文文件资料数据国发这为体个们简体汉字測試繁體國學語這為們檔案검색문서인코딩파일한글테스트입니다日本語東京資料検索".contains(c){7}else{0}).sum::<i32>()
    };
    let mut best = (i32::MIN, Codec::Standard(EUC_KR));
    for enc in [EUC_KR, SHIFT_JIS, GB18030, BIG5, WINDOWS_1252] {
        let (decoded, _, _) = enc.decode(b);
        let mut n = score(&decoded);
        if enc == WINDOWS_1252 {
            n += b.iter().filter(|c| **c >= 128).count() as i32;
        }
        if n > best.0 {
            best = (n, Codec::Standard(enc));
        }
    }
    let marker = b
        .windows(2)
        .any(|v| (0x84..=0xd3).contains(&v[0]) && matches!(v[1],0x5b..=0x60|0x7b..=0x7e));
    if let Some(s) = johab(b)
        && (marker || s.chars().filter(|v| ('가'..='힣').contains(v)).count() >= 3)
        && score(&s) + if marker { 4 } else { -4 } > best.0
    {
        best.1 = Codec::Johab;
    }
    Ok((best.1, 0))
}
pub fn scan(
    mut file: File,
    cancel: &AtomicBool,
    mut chunk: impl FnMut(&[u8], bool) -> bool,
) -> Result<bool> {
    const BLOCK: usize = 65536;
    let mut sample = Vec::new();
    (&mut file).take(BLOCK as u64).read_to_end(&mut sample)?;
    let (codec, skip) = detect(&sample, sample.len() < BLOCK)?;
    file.seek(SeekFrom::Start(skip as u64))?;
    match codec {
        Codec::Standard(enc) => {
            let mut reader = encoding_rs_io::DecodeReaderBytesBuilder::new()
                .encoding(Some(enc))
                .build(file);
            let mut buf = vec![0u8; BLOCK];
            loop {
                ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
                let n = reader.read(&mut buf)?;
                if chunk(&buf[..n], n == 0) {
                    return Ok(true);
                }
                if n == 0 {
                    break;
                }
            }
        }
        _ => {
            let mut pending = vec![];
            let mut buf = vec![0u8; BLOCK];
            loop {
                ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
                let n = file.read(&mut buf)?;
                pending.extend(&buf[..n]);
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
                        let mut pos = 0;
                        while pos < pending.len() {
                            let len = if pending[pos] >= 0x80 { 2 } else { 1 };
                            if pos + len > pending.len() {
                                break;
                            }
                            pos += len;
                        }
                        (
                            johab(&pending[..pos]).context("Johab conversion failed")?,
                            pos,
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
