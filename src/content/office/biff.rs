use super::*;
fn biff(b: &[u8], at: usize) -> Result<(u16, &[u8])> {
    Ok((u16le(b, at)?, bytes(b, at + 4, u16le(b, at + 2)? as usize)?))
}
pub(super) fn workbook<F: FnMut(&str) -> bool>(
    ole: &mut cfb::CompoundFile<&File>,
    scan: &mut Scan<F>,
) -> Result<bool> {
    let n = if ole.is_stream("Workbook") {
        "Workbook"
    } else {
        "Book"
    };
    let b = scan.read(ole.open_stream(n)?)?;
    let mut at = 0;
    let mut sheets = Vec::new();
    let mut shared = Vec::new();
    while at < b.len() {
        scan.check()?;
        let (k, v) = biff(&b, at)?;
        at += 4 + v.len();
        match k {
            0x2f => bail!("Encrypted XLS"),
            10 => break,
            0x85 if v.get(5) == Some(&0) => sheets.push(u32le(v, 0)? as usize),
            0xfc => {
                let count = u32le(v, 4)? as usize;
                ensure!(count <= 1_000_000, "Too many shared strings");
                let mut parts = vec![bytes(v, 8, v.len().saturating_sub(8))?];
                while at + 4 <= b.len() && u16le(&b, at)? == 0x3c {
                    let (_, part) = biff(&b, at)?;
                    at += 4 + part.len();
                    parts.push(part);
                }
                let mut r = Segments {
                    parts,
                    segment: 0,
                    offset: 0,
                };
                for _ in 0..count {
                    scan.check()?;
                    shared.push(r.string()?);
                }
            }
            _ => {}
        }
    }
    ensure!(!sheets.is_empty(), "Missing worksheets");
    for mut at in sheets {
        while at < b.len() {
            scan.check()?;
            let (k, v) = biff(&b, at)?;
            at += 4 + v.len();
            let t = match k {
                10 => break,
                0x2f => bail!("Encrypted XLS"),
                0xfd => {
                    if let Some(t) = shared.get(u32le(v, 6)? as usize)
                        && (scan.visit)(t)
                    {
                        return Ok(true);
                    }
                    continue;
                }
                0x203 => f64::from_le_bytes(bytes(v, 6, 8)?.try_into()?).to_string(),
                0x27e => rk(u32le(v, 6)? as i32).to_string(),
                0xbd => {
                    ensure!(v.len() >= 6, "Invalid MULRK");
                    for entry in v[4..v.len() - 2].chunks_exact(6) {
                        if (scan.visit)(&rk(u32le(entry, 2)? as i32).to_string()) {
                            return Ok(true);
                        }
                    }
                    continue;
                }
                0x205 if v.get(7) == Some(&0) => if v[6] == 0 { "FALSE" } else { "TRUE" }.into(),
                6 if bytes(v, 12, 2)? != [255, 255] => {
                    f64::from_le_bytes(bytes(v, 6, 8)?.try_into()?).to_string()
                }
                0x204 | 0xd6 | 0x207 => {
                    let skip = if k == 0x207 { 0 } else { 6 };
                    let mut parts = vec![v.get(skip..).context("Short BIFF cell")?];
                    while at + 4 <= b.len() && u16le(&b, at)? == 0x3c {
                        let (_, p) = biff(&b, at)?;
                        at += 4 + p.len();
                        parts.push(p);
                    }
                    Segments {
                        parts,
                        segment: 0,
                        offset: 0,
                    }
                    .string()?
                }
                _ => continue,
            };
            if (scan.visit)(&t) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Segmented BIFF string decoding adapted from rdocs2md (MIT, see assets/rdocs2md-LICENSE).
// BIFF8 changes compression flags at CONTINUE boundaries inside character data only.
struct Segments<'a> {
    parts: Vec<&'a [u8]>,
    segment: usize,
    offset: usize,
}
impl Segments<'_> {
    fn next(&mut self) -> Result<u8> {
        while self
            .parts
            .get(self.segment)
            .is_some_and(|p| self.offset == p.len())
        {
            self.segment += 1;
            self.offset = 0
        }
        let b = *self
            .parts
            .get(self.segment)
            .and_then(|p| p.get(self.offset))
            .context("Truncated BIFF string")?;
        self.offset += 1;
        Ok(b)
    }
    fn word(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes([self.next()?, self.next()?]))
    }
    fn long(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes([
            self.next()?,
            self.next()?,
            self.next()?,
            self.next()?,
        ]))
    }
    fn string(&mut self) -> Result<String> {
        let len = self.word()? as usize;
        let flags = self.next()?;
        let mut wide = flags & 1 != 0;
        let runs = if flags & 8 != 0 {
            self.word()? as usize
        } else {
            0
        };
        let ext = if flags & 4 != 0 {
            self.long()? as usize
        } else {
            0
        };
        let mut v = Vec::new();
        for _ in 0..len {
            if self
                .parts
                .get(self.segment)
                .is_some_and(|p| self.offset == p.len())
            {
                wide = self.next()? & 1 != 0
            }
            v.push(if wide {
                self.word()?
            } else {
                self.next()? as u16
            })
        }
        for _ in 0..runs * 4 + ext {
            self.next()?;
        }
        Ok(String::from_utf16_lossy(&v))
    }
}
fn rk(v: i32) -> f64 {
    let n = if v & 2 != 0 {
        (v >> 2) as f64
    } else {
        f64::from_bits(((v as u32 & !3) as u64) << 32)
    };
    if v & 1 != 0 { n / 100. } else { n }
}
