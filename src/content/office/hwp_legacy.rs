//! Text reader for HWP 2.00, 2.10 and 3.00. Layout and HNC mappings are
//! adapted from rdocs2md's HWP reader. See THIRD-PARTY-NOTICES.txt.

use super::{PART, Scan, u16le, u32le};
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
};

const PARAGRAPH_SHAPE_SIZE: usize = 187;
const MAX_NESTING: usize = 32;

pub(super) fn font_groups(signature: &[u8; 30]) -> Option<usize> {
    match signature {
        b"HWP Document File V2.00 \x1a\x01\x02\x03\x04\x05" => Some(5),
        b"HWP Document File V2.10 \x1a\x01\x02\x03\x04\x05"
        | b"HWP Document File V3.00 \x1a\x01\x02\x03\x04\x05" => Some(7),
        _ => None,
    }
}

pub(super) fn matches<F: FnMut(&str) -> bool>(
    mut file: &File,
    font_groups: usize,
    scan: &mut Scan<F>,
) -> Result<bool> {
    scan.check()?;
    let mut info = [0; 128];
    file.read_exact(&mut info)?;
    ensure!(u16le(&info, 96)? == 0, "Password-protected HWP");
    // The 1008-byte summary and optional info blocks precede the body.
    file.seek(SeekFrom::Current(1008 + i64::from(u16le(&info, 126)?)))?;
    let file = BufReader::new(file);
    let body: Box<dyn BufRead> = if info[124] == 0 {
        Box::new(file)
    } else {
        Box::new(BufReader::new(flate2::bufread::DeflateDecoder::new(file)))
    };
    let char_shape_size = 10 + 3 * font_groups;
    let mut reader = Body {
        input: body.take(PART as u64),
        scan,
        char_shape_size,
    };
    for _ in 0..font_groups {
        let fonts = usize::from(reader.u16()?);
        reader.skip(fonts * 40)?;
    }
    let styles = usize::from(reader.u16()?);
    reader.skip(styles * (20 + char_shape_size + PARAGRAPH_SHAPE_SIZE))?;
    reader.paragraphs(0)
}

struct Body<'a, 'cancel, R, F> {
    input: R,
    scan: &'a mut Scan<'cancel, F>,
    char_shape_size: usize,
}

impl<R: BufRead, F: FnMut(&str) -> bool> Body<'_, '_, R, F> {
    fn read<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut value = [0; N];
        self.input.read_exact(&mut value)?;
        Ok(value)
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read()?))
    }

    fn skip(&mut self, mut bytes: usize) -> Result<()> {
        while bytes > 0 {
            self.scan.check()?;
            let count = self.input.fill_buf()?.len().min(bytes);
            ensure!(count > 0, "Truncated or oversized HWP body");
            self.input.consume(count);
            bytes -= count;
        }
        Ok(())
    }

    fn paragraphs(&mut self, depth: usize) -> Result<bool> {
        ensure!(depth <= MAX_NESTING, "HWP object nesting limit exceeded");
        let mut text = String::new();
        loop {
            self.scan.check()?;
            let header = self.read::<12>()?;
            let char_count = usize::from(u16le(&header, 1)?);
            self.skip(self.char_shape_size)?;
            if char_count == 0 {
                return Ok(false);
            }
            if header[0] == 0 {
                self.skip(PARAGRAPH_SHAPE_SIZE)?;
            }
            self.skip(usize::from(u16le(&header, 3)?) * 14)?;
            if header[5] != 0 {
                for _ in 0..char_count {
                    if self.read::<1>()?[0] != 1 {
                        self.skip(self.char_shape_size)?;
                    }
                }
            }
            if self.paragraph_text(char_count, depth, &mut text)? {
                return Ok(true);
            }
            text.clear();
        }
    }

    fn paragraph_text(
        &mut self,
        mut chars: usize,
        depth: usize,
        text: &mut String,
    ) -> Result<bool> {
        while chars > 0 {
            let code = self.u16()?;
            chars -= 1;
            // Controls can occupy a different number of bytes and character slots.
            let (bytes, slots) = match code {
                0..=5 | 12 | 27 | 29 => {
                    let bytes = u32::from_le_bytes(self.read()?) as usize;
                    ensure!(self.u16()? == code, "Invalid HWP control marker");
                    (bytes, 3)
                }
                6 => (40, 3),
                7 => (82, 41),
                8 => (94, 47),
                9 => {
                    text.push('\t');
                    (6, 3)
                }
                10 | 11 | 15..=17 => {
                    ensure!(chars >= 3, "Invalid HWP control length");
                    if !text.is_empty() && (self.scan.visit)(text) {
                        return Ok(true);
                    }
                    text.clear();
                    if self.object(code, depth + 1)? {
                        return Ok(true);
                    }
                    (0, 3)
                }
                13 => (0, 0),
                14 => (90, 3),
                18..=21 => (6, 3),
                22 => (22, 11),
                23 => (8, 4),
                24 => {
                    text.push('-');
                    (4, 2)
                }
                25 => (4, 2),
                26 => (244, 122),
                28 => (62, 31),
                30 | 31 => {
                    text.push(' ');
                    (2, 1)
                }
                _ => {
                    text.push(hnc_char(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                    (0, 0)
                }
            };
            chars = chars
                .checked_sub(slots)
                .context("Invalid HWP control length")?;
            self.skip(bytes)?;
        }
        Ok(!text.is_empty() && (self.scan.visit)(text))
    }

    fn object(&mut self, code: u16, depth: usize) -> Result<bool> {
        match code {
            10 => {
                self.skip(6)?;
                let header = self.read::<84>()?;
                let cells = usize::from(u16le(&header, 80)?);
                self.skip(cells * 27)?;
                for _ in 0..cells {
                    if self.paragraphs(depth)? {
                        return Ok(true);
                    }
                }
            }
            11 => {
                self.skip(6)?;
                let header = self.read::<348>()?;
                self.skip(u32le(&header, 0)? as usize)?;
            }
            15 => self.skip(14)?,
            16 => self.skip(16)?,
            17 => self.skip(20)?,
            _ => unreachable!(),
        }
        // Boxes and pictures end with captions. Codes 15–17 contain a nested text list.
        self.paragraphs(depth)
    }
}

fn hnc_char(code: u16) -> Option<char> {
    match code {
        0x007f => Some('¡'),
        0x0080 => Some('€'),
        0x0081 => Some('“'),
        0x0082 => Some('”'),
        0x0083 => Some('‘'),
        0x0084 => Some('’'),
        0x0085 => Some('·'),
        0x0086 => Some('„'),
        0x0087 => Some('‟'),
        0x0088..=0x009f | 0x3400 => Some('\u{3000}'),
        0x1f01..=0x1f53 => euc_kr_char(0xaa, (code - 0x1f00 + 0xa0) as u8),
        0x1f61..=0x1fb6 => euc_kr_char(0xab, (code - 0x1f60 + 0xa0) as u8),
        0x1f00..=0x1fff => None,
        0x2050 => Some('✡'),
        0x25c0 => Some('\u{f0088}'),
        0x25c8 => Some('\u{f008e}'),
        0x25d2 => Some('☼'),
        0x25d3 => Some('\u{f0091}'),
        0x2f08 => Some('▪'),
        0x2f11 | 0x2f14 => Some('◦'),
        0x2f17 => Some('•'),
        0x2f67 => Some('▸'),
        0x2f00..=0x2f6f if code & 0xf < 9 => {
            let group = usize::from((code - 0x2f00) >> 4);
            ["□○◇△▽◁▷", "■●◆▲▼◀▶"][usize::from(code & 0xf >= 6)]
                .chars()
                .nth(group)
        }
        0x3404 => Some('․'),
        0x3401..=0x37bf => {
            // Symbols use 96 columns. The last group skips the KS X 1001 kana rows.
            let offset = code - 0x3400;
            let row = if offset / 96 == 9 {
                0xac
            } else {
                0xa1 + offset / 96
            };
            euc_kr_char(row as u8, (offset % 96 + 0xa0) as u8)
        }
        0x4000..=0x5317 => {
            let offset = code - 0x4000;
            euc_kr_char((0xca + offset / 94) as u8, (0xa1 + offset % 94) as u8)
        }
        0x8000.. => kssm_char(code),
        _ => char::from_u32(u32::from(code)).filter(|ch| !ch.is_control()),
    }
}

fn euc_kr_char(row: u8, column: u8) -> Option<char> {
    encoding_rs::EUC_KR
        .decode_without_bom_handling_and_without_replacement(&[row, column])?
        .chars()
        .next()
}

fn kssm_char(code: u16) -> Option<char> {
    const INITIAL_JAMO: [char; 19] = [
        'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ',
        'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
    ];
    const FINAL_JAMO: [char; 27] = [
        'ㄱ', 'ㄲ', 'ㄳ', 'ㄴ', 'ㄵ', 'ㄶ', 'ㄷ', 'ㄹ', 'ㄺ', 'ㄻ', 'ㄼ', 'ㄽ', 'ㄾ', 'ㄿ', 'ㅀ',
        'ㅁ', 'ㅂ', 'ㅄ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅊ', 'ㅋ', 'ㅌ', 'ㅍ', 'ㅎ',
    ];

    let initial = usize::from((code >> 10) & 0x1f);
    let medial = u32::from((code >> 5) & 0x1f);
    let final_code = u32::from(code & 0x1f);
    let final_index = match final_code {
        1 => 0,
        2..=17 => final_code - 1,
        19..=29 => final_code - 2,
        _ => return None,
    };
    if medial == 2 {
        return match (initial, final_index) {
            (2..=20, 0) => Some(INITIAL_JAMO[initial - 2]),
            (1, 1..=27) => Some(FINAL_JAMO[final_index as usize - 1]),
            _ => None,
        };
    }
    let medial_index = match medial {
        3..=7 => medial - 3,
        10..=15 => medial - 5,
        18..=23 => medial - 7,
        26..=29 => medial - 9,
        _ => return None,
    };
    if initial == 1 && final_index == 0 {
        return char::from_u32('ㅏ' as u32 + medial_index);
    }
    let initial_index = initial.checked_sub(2).filter(|&n| n < 19)? as u32;
    char::from_u32(0xac00 + (initial_index * 21 + medial_index) * 28 + final_index)
}
