//! File format knowledge: magic numbers plus a structural parser per format.
//!
//! Like PhotoRec, a header alone is never trusted. Each parser follows the
//! format's own structure to find the true end of the file, which also reveals
//! truncated and fragmented files.

use crate::cur::{Cur, CurRead};
use crate::util::{be32, le16, le32, le64, unix_time};
use std::io::Read;

#[derive(Debug, Clone, PartialEq)]
pub struct Carved {
    pub size: u64,
    pub ext: String,
    /// The structure was intact up to its regular end.
    pub complete: bool,
    /// Name suggested by embedded metadata, without extension.
    pub title: Option<String>,
    pub modified: Option<i64>,
}

impl Carved {
    fn new(size: u64, ext: &str) -> Self {
        Carved { size, ext: ext.into(), complete: true, title: None, modified: None }
    }
}

type Parser = fn(&Cur) -> Option<Carved>;

pub struct Format {
    /// First entry is the default extension; all are files this parser understands.
    pub exts: &'static [&'static str],
    pub offset: usize,
    pub magic: &'static [u8],
    pub max: u64,
    pub parse: Parser,
}

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;
const TB: u64 = 1 << 40;

macro_rules! fmt {
    ($exts:expr, $off:expr, $magic:expr, $max:expr, $p:expr) => {
        Format { exts: &$exts, offset: $off, magic: $magic, max: $max, parse: $p }
    };
}

const TIFFS: [&str; 9] = ["tif", "tiff", "dng", "nef", "cr2", "arw", "pef", "srw", "nrw"];
const BMFF: [&str; 12] =
    ["mp4", "mov", "m4v", "m4a", "3gp", "3g2", "heic", "heif", "avif", "cr3", "qt", "m4b"];
const MPEGA: [&str; 3] = ["mp3", "mp2", "mpga"];
const OGGS: [&str; 4] = ["ogg", "oga", "opus", "ogv"];
const PES: [&str; 3] = ["mpg", "mpeg", "vob"];
const TS: [&str; 4] = ["ts", "m2ts", "mts", "tp"];

pub static FORMATS: &[Format] = &[
    fmt!(["jpg", "jpeg", "jpe", "mpo"], 0, b"\xff\xd8\xff", 256 * MB, jpeg),
    fmt!(["png"], 0, b"\x89PNG\r\n\x1a\n", GB, png),
    fmt!(["gif"], 0, b"GIF87a", 512 * MB, gif),
    fmt!(["gif"], 0, b"GIF89a", 512 * MB, gif),
    fmt!(["bmp"], 0, b"BM", GB, bmp),
    fmt!(TIFFS, 0, b"II*\0", 4 * GB, tiff),
    fmt!(TIFFS, 0, b"MM\0*", 4 * GB, tiff),
    fmt!(["rw2"], 0, b"IIU\0", GB, tiff),
    fmt!(["orf"], 0, b"IIRO", GB, tiff),
    fmt!(["raf"], 0, b"FUJIFILMCCD-RAW ", GB, raf),
    fmt!(["psd"], 0, b"8BPS\0\x01", 2 * GB, psd),
    fmt!(["ico"], 0, b"\0\0\x01\0", 16 * MB, ico),
    fmt!(["webp", "wav", "avi", "ani"], 0, b"RIFF", TB, riff),
    fmt!(BMFF, 4, b"ftyp", TB, bmff),
    fmt!(["mov", "qt"], 4, b"moov", TB, bmff),
    fmt!(["mov", "qt"], 4, b"wide", TB, bmff),
    fmt!(["mov", "qt"], 4, b"mdat", TB, bmff),
    fmt!(["mkv", "webm", "mka"], 0, b"\x1a\x45\xdf\xa3", TB, ebml),
    fmt!(["flv"], 0, b"FLV\x01", 64 * GB, flv),
    fmt!(["wmv", "wma", "asf"], 0, &ASF_HEADER, TB, asf),
    fmt!(PES, 0, b"\0\0\x01\xba", TB, mpeg_ps),
    fmt!(TS, 0, b"\x47", TB, mpeg_ts),
    fmt!(TS, 4, b"\x47", TB, mpeg_ts),
    fmt!(MPEGA, 0, b"ID3", 2 * GB, mp3),
    fmt!(MPEGA, 0, b"\xff\xfb", 2 * GB, mp3),
    fmt!(MPEGA, 0, b"\xff\xfa", 2 * GB, mp3),
    fmt!(MPEGA, 0, b"\xff\xf3", 2 * GB, mp3),
    fmt!(MPEGA, 0, b"\xff\xf2", 2 * GB, mp3),
    fmt!(["flac"], 0, b"fLaC\0", 4 * GB, flac),
    fmt!(OGGS, 0, b"OggS\0\x02", 16 * GB, ogg),
    fmt!(["aif", "aiff", "aifc"], 0, b"FORM", 4 * GB, aiff),
    fmt!(["mid", "midi"], 0, b"MThd\0\0\0\x06", 64 * MB, midi),
    fmt!(["pdf", "ai"], 0, b"%PDF-", 256 * MB, pdf),
    fmt!(["doc", "xls", "ppt", "msg", "vsd", "ole", "msi", "pub"], 0, b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1", 2 * GB, ole),
    fmt!(
        ["zip", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub", "jar", "apk", "docm", "xlsm", "pptm", "3mf", "cbz", "kmz", "xpi", "dotx"],
        0, b"PK\x03\x04", TB, zip
    ),
    fmt!(["rtf"], 0, b"{\\rtf", 256 * MB, rtf),
    fmt!(["djvu", "djv"], 0, b"AT&TFORM", GB, djvu),
    fmt!(["svg", "xml", "html", "htm", "gpx", "kml"], 0, b"<", 32 * MB, markup),
    fmt!(["vcf"], 0, b"BEGIN:VCARD", 64 * MB, vtext),
    fmt!(["ics"], 0, b"BEGIN:VCALENDAR", 64 * MB, vtext),
    fmt!(["sqlite", "db", "sqlite3", "sqlitedb"], 0, b"SQLite format 3\0", TB, sqlite),
    fmt!(["pst", "ost"], 0, b"!BDN", TB, pst),
    fmt!(["7z"], 0, b"7z\xbc\xaf\x27\x1c", TB, sevenz),
    fmt!(["rar", "cbr"], 0, b"Rar!\x1a\x07\0", TB, rar4),
    fmt!(["rar", "cbr"], 0, b"Rar!\x1a\x07\x01\0", TB, rar5),
    fmt!(["gz", "tgz"], 0, b"\x1f\x8b\x08", 64 * GB, gzip),
    fmt!(["xz", "txz"], 0, b"\xfd7zXZ\0", 16 * GB, xz),
    fmt!(["bz2", "tbz2"], 0, b"BZh", 4 * GB, bzip2),
    fmt!(["tar"], 257, b"ustar", TB, tar),
    fmt!(["cab"], 0, b"MSCF\0\0\0\0", 4 * GB, cab),
    fmt!(["iso"], 32769, b"CD001\x01", 128 * GB, iso),
    fmt!(["elf", "so", "o"], 0, b"\x7fELF", 4 * GB, elf),
    fmt!(["exe", "dll", "sys", "scr", "ocx"], 0, b"MZ", 4 * GB, pe),
    fmt!(["ttf"], 0, b"\0\x01\0\0", 64 * MB, sfnt),
    fmt!(["otf"], 0, b"OTTO", 64 * MB, sfnt),
    fmt!(["woff"], 0, b"wOFF", 64 * MB, woff),
    fmt!(["woff2"], 0, b"wOF2", 64 * MB, woff),
];

/// Largest `offset + magic` in the table: bytes a carver must be able to look ahead.
pub const LOOKAHEAD: usize = 32769 + 6;

impl Format {
    pub fn matches(&self, b: &[u8]) -> bool {
        b.get(self.offset..self.offset + self.magic.len()) == Some(self.magic)
    }

    /// Parses the file starting at offset 0 of `c`. `None` means "not this format".
    pub fn identify(&self, c: &Cur) -> Option<Carved> {
        // Input is arbitrary garbage from a damaged disk; a parser bug must
        // cost one file, not the whole scan.
        let run = std::panic::AssertUnwindSafe(|| (self.parse)(c));
        let found = std::panic::catch_unwind(run).unwrap_or(None);
        match found {
            Some(mut f) if f.size > 0 => {
                if f.size > c.len() {
                    f.size = c.len();
                    f.complete = false;
                }
                Some(f)
            }
            _ if c.marked() > 0 => {
                Some(Carved { complete: false, ..Carved::new(c.marked(), self.exts[0]) })
            }
            _ => None,
        }
    }
}

/// Result of comparing content with what the file extension promises.
#[derive(Debug, PartialEq)]
pub enum Check {
    /// We know nothing about this extension.
    Unknown,
    WrongContent,
    Damaged,
    Intact,
}

pub fn check(ext: &str, c: &Cur) -> Check {
    let mut known = false;
    for f in FORMATS.iter().filter(|f| f.exts.contains(&ext)) {
        // Plain text formats may legitimately start in many ways.
        known |= !matches!(f.magic, b"<" | b"\x47");
        if c.is(f.offset as u64, f.magic) {
            match f.identify(c) {
                Some(r) if r.complete => return Check::Intact,
                Some(_) => return Check::Damaged,
                None if f.magic.len() > 2 => return Check::Damaged,
                None => {}
            }
        }
    }
    if !known {
        return Check::Unknown;
    }
    // A PNG named .jpg is still a perfectly good file.
    let other = FORMATS.iter().filter(|f| f.magic.len() >= 4 && c.is(f.offset as u64, f.magic));
    for f in other {
        if f.identify(c).is_some_and(|r| r.complete) {
            return Check::Intact;
        }
    }
    Check::WrongContent
}

/// Cheap header comparison. `None` if the extension is not a known format.
pub fn header_matches(ext: &str, head: &[u8]) -> Option<bool> {
    let mut known = None;
    for f in FORMATS.iter().filter(|f| f.exts.contains(&ext) && f.magic.len() > 1) {
        if f.offset + f.magic.len() > head.len() {
            continue;
        }
        if f.matches(head) {
            return Some(true);
        }
        known = Some(false);
    }
    known
}

// ---------------------------------------------------------------- pictures

fn jpeg(c: &Cur) -> Option<Carved> {
    let mut p = 2;
    let mut out = Carved::new(0, "jpg");
    let (mut sof, mut sos) = (false, false);
    loop {
        if c.u8(p)? != 0xff {
            return None;
        }
        while c.u8(p + 1)? == 0xff {
            p += 1;
        }
        let m = c.u8(p + 1)?;
        match m {
            0xd9 if sos => {
                out.size = p + 2;
                return Some(out);
            }
            0x00 | 0x01 | 0xd0..=0xd9 | 0x02..=0xbf => return None,
            _ => {}
        }
        let len = c.be16(p + 2)? as u64;
        if len < 2 {
            return None;
        }
        match m {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let comps = c.u8(p + 9)? as u64;
                if len != 8 + 3 * comps || !(1..=4).contains(&comps) {
                    return None;
                }
                sof = true;
            }
            0xe1 if c.is(p + 4, b"Exif\0\0") => {
                let tiff = c.vec(p + 10, (len as usize).saturating_sub(8))?;
                exif(&tiff, &mut out);
            }
            _ => {}
        }
        p += 2 + len;
        if m != 0xda {
            // Between scans only tables may follow.
            if sos && !matches!(m, 0xc4 | 0xdb | 0xdc | 0xdd | 0xfe | 0xe0..=0xef) {
                return None;
            }
            continue;
        }
        if !sof {
            return None;
        }
        sos = true;
        // Entropy coded data: ends at the first marker that is not RSTn or a stuffed 0.
        let mut zeros = 0u32;
        loop {
            let (used, stop) = c.chunk(p, |b| {
                let mut i = 0;
                while i < b.len() {
                    if b[i] == 0 {
                        zeros += 1;
                        // Real scans never contain 4 KiB of zeros: unwritten or wiped area.
                        if zeros > 4096 {
                            return (i, 2);
                        }
                    } else {
                        zeros = 0;
                    }
                    if b[i] == 0xff {
                        match b.get(i + 1) {
                            None => return (i, 0),
                            Some(0x00 | 0xd0..=0xd7) => i += 1,
                            Some(0xff) => {}
                            Some(_) => return (i, 1),
                        }
                    }
                    i += 1;
                }
                (i, 0)
            })?;
            p += used as u64;
            c.mark(p);
            match stop {
                0 if used == 0 => return None,
                0 => {}
                1 => break,
                _ => return None,
            }
        }
    }
}

/// Pulls the capture date out of an EXIF/TIFF block.
fn exif(t: &[u8], out: &mut Carved) {
    let le = match t.get(..4) {
        Some(b"II*\0") => true,
        Some(b"MM\0*") => false,
        _ => return,
    };
    let u16at = |o: usize| -> Option<usize> {
        let b: [u8; 2] = t.get(o..o + 2)?.try_into().ok()?;
        Some(if le { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) } as usize)
    };
    let u32at = |o: usize| -> Option<usize> {
        let b: [u8; 4] = t.get(o..o + 4)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) } as usize)
    };
    let mut ifds = vec![u32at(4).unwrap_or(0)];
    let mut best = None;
    for _ in 0..3 {
        let Some(ifd) = ifds.pop().filter(|&o| o >= 8) else { break };
        for i in 0..u16at(ifd).unwrap_or(0).min(256) {
            let e = ifd + 2 + i * 12;
            let (Some(tag), Some(v)) = (u16at(e), u32at(e + 8)) else { break };
            match tag {
                0x8769 => ifds.push(v),
                0x9003 => best = t.get(v..v + 19).or(best),
                0x0132 if best.is_none() => best = t.get(v..v + 19),
                _ => {}
            }
        }
    }
    if let Some(d) = best.and_then(parse_date) {
        dated(out, "IMG", d);
    }
}

/// Uses an embedded timestamp as the file's date and as a readable name.
fn dated(out: &mut Carved, prefix: &str, t: i64) {
    let (y, m, d, h, mi, s) = crate::util::civil(t);
    out.modified = Some(t);
    out.title = Some(format!("{prefix}_{y:04}{m:02}{d:02}_{h:02}{mi:02}{s:02}"));
}

/// `YYYY:MM:DD HH:MM:SS`
fn parse_date(b: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(b).ok()?;
    let n = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.parse::<i64>().ok());
    unix_time(n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?)
}

fn png(c: &Cur) -> Option<Carved> {
    let mut p = 8;
    if !c.is(12, b"IHDR") {
        return None;
    }
    loop {
        let len = c.be32(p)? as u64;
        let kind = c.arr::<4>(p + 4)?;
        if !kind.iter().all(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        // CRC over type and data, so a foreign fragment is noticed at once.
        let mut h = crc32fast::Hasher::new();
        let (mut q, end) = (p + 4, p + 8 + len);
        if end + 4 > c.len() {
            return None;
        }
        while q < end {
            q += c.chunk(q, |b| {
                let n = (b.len() as u64).min(end - q) as usize;
                h.update(&b[..n]);
                n as u64
            })?;
        }
        if h.finalize() != c.be32(end)? {
            return None;
        }
        p = end + 4;
        c.mark(p);
        if &kind == b"IEND" {
            return Some(Carved::new(p, "png"));
        }
    }
}

fn gif(c: &Cur) -> Option<Carved> {
    let table = |flags: u8| if flags & 0x80 != 0 { 3u64 << ((flags & 7) + 1) } else { 0 };
    if c.le16(6)? == 0 || c.le16(8)? == 0 {
        return None;
    }
    let mut p = 13 + table(c.u8(10)?);
    let mut images = 0;
    let sub_blocks = |mut p: u64| loop {
        let n = c.u8(p)? as u64;
        p += n + 1;
        if n == 0 {
            return Some(p);
        }
    };
    loop {
        match c.u8(p)? {
            0x3b if images > 0 => return Some(Carved::new(p + 1, "gif")),
            0x21 => {
                if !matches!(c.u8(p + 1)?, 0x01 | 0xf9 | 0xfe | 0xff) {
                    return None;
                }
                p = sub_blocks(p + 2)?;
            }
            0x2c => {
                p += 10 + table(c.u8(p + 9)?);
                if !(2..=8).contains(&c.u8(p)?) {
                    return None;
                }
                c.mark(p);
                p = sub_blocks(p + 1)?;
                images += 1;
                c.mark(p);
            }
            _ => return None,
        }
    }
}

fn bmp(c: &Cur) -> Option<Carved> {
    let size = c.le32(2)? as u64;
    let (off, dib) = (c.le32(10)? as u64, c.le32(14)?);
    let ok = c.le32(6)? == 0
        && matches!(dib, 12 | 40 | 52 | 56 | 64 | 108 | 124)
        && off >= 14 + dib as u64
        && size > off;
    if !ok {
        return None;
    }
    if dib >= 40 {
        let (w, h) = (c.le32(18)? as i32 as i64, c.le32(22)? as i32 as i64);
        let (planes, bpp, comp) = (c.le16(26)?, c.le16(28)? as i64, c.le32(30)?);
        if planes != 1 || !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) || w <= 0 || h == 0 || comp > 6 {
            return None;
        }
        let need = ((w * bpp + 31) / 32 * 4).checked_mul(h.abs())? as u64;
        if comp == 0 && size < need {
            return None;
        }
    }
    Some(Carved::new(size, "bmp"))
}

fn tiff(c: &Cur) -> Option<Carved> {
    let le = c.u8(0)? == b'I';
    let r16 = |o| if le { c.le16(o) } else { c.be16(o) };
    let r32 = |o| if le { c.le32(o) } else { c.be32(o) }.map(u64::from);
    let first = r32(4)?;
    if first < 8 {
        return None;
    }
    let mut out = Carved::new(0, "tif");
    let mut ifds = vec![first];
    let mut end = 8u64;
    let mut seen = Vec::new();
    let mut has_data = false;
    let mut dng = false;
    let mut make = String::new();
    let mut date = None;
    while let Some(ifd) = ifds.pop() {
        if ifd < 8 || seen.contains(&ifd) || seen.len() > 64 {
            continue;
        }
        let first_ifd = seen.is_empty();
        seen.push(ifd);
        let n = r16(ifd)? as u64;
        if n == 0 || n > 1024 {
            return None;
        }
        end = end.max(ifd + 2 + n * 12 + 4);
        let (mut offs, mut lens): (Vec<u64>, Vec<u64>) = Default::default();
        let mut jpeg = (0, 0);
        for i in 0..n {
            let e = ifd + 2 + i * 12;
            let (tag, typ, count) = (r16(e)?, r16(e + 2)?, r32(e + 4)?);
            let unit = match typ {
                1 | 2 | 6 | 7 => 1,
                3 | 8 => 2,
                4 | 9 | 11 | 13 => 4,
                5 | 10 | 12 => 8,
                _ if first_ifd && i == 0 => return None,
                _ => continue,
            };
            let bytes = count * unit;
            let at = if bytes > 4 { r32(e + 8)? } else { e + 8 };
            if bytes > 4 {
                end = end.max(at + bytes);
            }
            let nums = || -> Option<Vec<u64>> {
                (0..count.min(100_000))
                    .map(|k| if unit == 2 { r16(at + k * 2).map(u64::from) } else { r32(at + k * 4) })
                    .collect()
            };
            match tag {
                0x0111 | 0x0144 => offs = nums()?,
                0x0117 | 0x0145 => lens = nums()?,
                0x014a | 0x8769 => ifds.extend(nums()?),
                0x0201 => jpeg.0 = nums()?.first().copied()?,
                0x0202 => jpeg.1 = nums()?.first().copied()?,
                0xc612 => dng = true,
                0x010f => {
                    make = String::from_utf8_lossy(&c.vec(at, count.min(32) as usize)?).to_uppercase()
                }
                0x9003 | 0x0132 if count == 20 && (tag == 0x9003 || date.is_none()) => {
                    date = parse_date(&c.arr::<19>(at)?)
                }
                _ => {}
            }
        }
        for (o, l) in offs.iter().zip(&lens) {
            end = end.max(o + l);
            has_data |= *l > 0;
        }
        if jpeg.1 > 0 {
            end = end.max(jpeg.0 + jpeg.1);
            has_data = true;
        }
        // Panasonic RW2 stores the raw strip without a byte count.
        if let (Some(b'U'), Some(o)) = (c.u8(2), offs.first()) {
            if lens.is_empty() {
                end = end.max(o + 1);
            }
        }
        if let Some(next) = r32(ifd + 2 + n * 12).filter(|&o| o != 0 && o < c.len()) {
            ifds.push(next);
        }
    }
    if !has_data {
        return None;
    }
    out.ext = match () {
        _ if c.is(0, b"IIRO") => "orf",
        _ if c.is(0, b"IIU\0") => "rw2",
        _ if dng => "dng",
        _ if c.is(8, b"CR\x02") => "cr2",
        _ if make.starts_with("NIKON") => "nef",
        _ if make.starts_with("SONY") => "arw",
        _ if make.starts_with("PENTAX") => "pef",
        _ if make.starts_with("SAMSUNG") => "srw",
        _ => "tif",
    }
    .into();
    out.size = end;
    if let Some(d) = date {
        dated(&mut out, "IMG", d);
    }
    Some(out)
}

fn raf(c: &Cur) -> Option<Carved> {
    let mut end = 0;
    for o in [84, 92, 100] {
        let (off, len) = (c.be32(o)? as u64, c.be32(o + 4)? as u64);
        end = end.max(off + len);
    }
    (end > 1024 && c.is(c.be32(84)? as u64, b"\xff\xd8")).then(|| Carved::new(end, "raf"))
}

fn psd(c: &Cur) -> Option<Carved> {
    let chans = c.be16(12)? as u64;
    let (h, w, depth) = (c.be32(14)? as u64, c.be32(18)? as u64, c.be16(22)? as u64);
    if !(1..=56).contains(&chans)
        || !(1..=30000).contains(&h)
        || !(1..=30000).contains(&w)
        || !matches!(depth, 1 | 8 | 16 | 32)
    {
        return None;
    }
    let mut p = 26;
    for _ in 0..3 {
        p += 4 + c.be32(p)? as u64;
    }
    c.mark(p);
    let rows = h * chans;
    let size = match c.be16(p)? {
        0 => 2 + rows * (w * depth).div_ceil(8),
        1 => {
            let mut n = 2 + rows * 2;
            for r in 0..rows {
                n += c.be16(p + 2 + r * 2)? as u64;
            }
            n
        }
        _ => return None,
    };
    Some(Carved::new(p + size, "psd"))
}

fn ico(c: &Cur) -> Option<Carved> {
    let n = c.le16(4)? as u64;
    if !(1..=64).contains(&n) {
        return None;
    }
    let mut expect = 6 + n * 16;
    for i in 0..n {
        let e = 6 + i * 16;
        let (len, off) = (c.le32(e + 8)? as u64, c.le32(e + 12)? as u64);
        let img = c.is(off, b"\x89PNG") || c.is(off, &[40, 0, 0, 0]);
        if off != expect || len < 40 || !img || c.u8(e + 3)? != 0 {
            return None;
        }
        expect = off + len;
    }
    Some(Carved::new(expect, "ico"))
}

// ------------------------------------------------------------ audio / video

fn riff(c: &Cur) -> Option<Carved> {
    let mut size = c.le32(4)? as u64 + 8;
    let ext = match &c.arr::<4>(8)? {
        b"AVI " => "avi",
        b"WAVE" => "wav",
        b"WEBP" => "webp",
        b"ACON" => "ani",
        _ => return None,
    };
    if ext == "wav" && size <= 8 {
        return None;
    }
    // Follow the chunk chain; garbage in it means a foreign fragment.
    let walk = |mut p: u64, end: u64| -> Option<()> {
        while p + 8 <= end {
            if !c.arr::<4>(p)?.iter().all(|b| (0x20..0x7f).contains(b)) {
                return None;
            }
            c.mark(p);
            p += 8 + c.le32(p + 4)? as u64;
            p += p & 1;
        }
        // An odd final chunk may lack its padding byte.
        (p <= end + 1 && end <= c.len()).then_some(())
    };
    walk(12, size)?;
    if ext == "avi" {
        // OpenDML files continue with further RIFF segments.
        while c.is(size, b"RIFF") && c.is(size + 8, b"AVIX") {
            let end = size + 8 + c.le32(size + 4)? as u64;
            walk(size + 12, end)?;
            size = end;
        }
    }
    Some(Carved::new(size, ext))
}

fn bmff(c: &Cur) -> Option<Carved> {
    const BOXES: [&[u8; 4]; 26] = [
        b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot", b"udta", b"uuid", b"meta",
        b"moof", b"mfra", b"sidx", b"styp", b"ssix", b"prft", b"emsg", b"pdin", b"idat", b"PICT",
        b"junk", b"mpvd", b"sefd", b"beam", b"inst", b"grpl",
    ];
    let mut ext = "mov";
    if c.is(4, b"ftyp") {
        let brand = c.arr::<4>(8)?;
        if !brand.iter().all(|b| (0x20..0x7f).contains(b)) {
            return None;
        }
        ext = match &brand {
            b"qt  " => "mov",
            b"heic" | b"heix" | b"mif1" | b"msf1" | b"hevc" => "heic",
            b"avif" | b"avis" => "avif",
            b"crx " => "cr3",
            b"M4A " | b"M4B " => "m4a",
            b"M4V " => "m4v",
            b"3gp4" | b"3gp5" | b"3gp6" | b"3gp7" | b"3gr6" | b"3gs7" => "3gp",
            _ => "mp4",
        };
    }
    let mut out = Carved::new(0, ext);
    let mut p = 0;
    let (mut index, mut data) = (false, false);
    let mut boxes = 0;
    while p < c.len() {
        let Some(kind) = c.arr::<4>(p + 4).filter(|k| BOXES.contains(&k)) else { break };
        let mut len = c.be32(p)? as u64;
        let mut head = 8;
        if len == 1 {
            len = c.be64(p + 8)?;
            head = 16;
        }
        // A second `ftyp` is the next file. Length 0 means "to end of file".
        if (len == 0 && &kind != b"mdat") || (len != 0 && len < head) || (boxes > 0 && &kind == b"ftyp") {
            break;
        }
        if len == 0 {
            c.mark(c.len());
            return None;
        }
        if &kind == b"moov" {
            if !c.arr::<4>(p + head + 4)?.iter().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            if c.is(p + head + 4, b"mvhd") {
                let v1 = c.u8(p + head + 8)? == 1;
                let t = if v1 { c.be64(p + head + 12)? } else { c.be32(p + head + 12)? as u64 };
                // Seconds since 1904.
                if let Some(t) = t.checked_sub(2_082_844_800).filter(|&t| (1..4_102_444_800).contains(&t)) {
                    dated(&mut out, if ext == "m4a" { "AUD" } else { "VID" }, t as i64);
                }
            }
        }
        index |= matches!(&kind, b"moov" | b"meta" | b"moof");
        data |= matches!(&kind, b"mdat" | b"idat" | b"moof");
        boxes += 1;
        p = p.checked_add(len)?;
        if p > c.len() {
            break;
        }
        if boxes > 1 || &kind == b"moov" {
            c.mark(p);
        }
    }
    if !(index && data) || p > c.len() {
        return None;
    }
    out.size = p;
    Some(out)
}

fn ebml(c: &Cur) -> Option<Carved> {
    // Returns (id, header length, payload size); size None = unknown.
    let elem = |p: u64| -> Option<(u32, u64, Option<u64>)> {
        let idl = c.u8(p)?.leading_zeros() as u64 + 1;
        if idl > 4 {
            return None;
        }
        let mut id = 0;
        for i in 0..idl {
            id = id << 8 | c.u8(p + i)? as u32;
        }
        let b = c.u8(p + idl)?;
        let sl = b.leading_zeros() as u64 + 1;
        if sl > 8 {
            return None;
        }
        let mut v = b as u64 & ((1u64 << (8 - sl)) - 1);
        for i in 1..sl {
            v = v << 8 | c.u8(p + idl + i)? as u64;
        }
        let unknown = v == (1 << (7 * sl)) - 1;
        Some((id, idl + sl, (!unknown).then_some(v)))
    };
    let (_, h, len) = elem(0)?;
    let head_end = h + len.filter(|&l| l < 4096)?;
    let ext = if c.find(b"webm", h, head_end).is_some() {
        "webm"
    } else if c.find(b"matroska", h, head_end).is_some() {
        "mkv"
    } else {
        return None;
    };
    let (id, h, len) = elem(head_end)?;
    if id != 0x18538067 {
        return None;
    }
    let mut p = head_end + h;
    let end = len.map(|l| p + l);
    let mut clusters = 0;
    while end.is_none_or(|e| p < e) {
        let next = elem(p).filter(|e| {
            matches!(
                e.0,
                0x114D9B74 | 0x1549A966 | 0x1654AE6B | 0x1F43B675 | 0x1C53BB6B | 0x1941A469
                    | 0x1043A770 | 0x1254C367 | 0xEC | 0xBF
            )
        });
        let Some((id, h, Some(l))) = next else {
            // Live recordings have no declared end: stop at the first alien element.
            if end.is_none() && clusters > 0 {
                break;
            }
            return None;
        };
        clusters += u32::from(id == 0x1F43B675);
        p = p.checked_add(h + l)?;
        if p > c.len() {
            return None;
        }
        c.mark(p);
    }
    (clusters > 0).then(|| Carved::new(p, ext))
}

fn flv(c: &Cur) -> Option<Carved> {
    if c.be32(5)? != 9 || c.be32(9)? != 0 {
        return None;
    }
    let mut p = 13;
    let mut tags = 0;
    while let Some(t) = c.u8(p) {
        let Some(len) = c.be32(p).map(|v| (v & 0xff_ffff) as u64) else { break };
        if !matches!(t, 8 | 9 | 18) || c.be32(p + 11 + len) != Some(len as u32 + 11) {
            break;
        }
        p += 15 + len;
        tags += 1;
    }
    (tags > 4).then(|| Carved::new(p, "flv"))
}

const ASF_HEADER: [u8; 16] =
    [0x30, 0x26, 0xb2, 0x75, 0x8e, 0x66, 0xcf, 0x11, 0xa6, 0xd9, 0, 0xaa, 0, 0x62, 0xce, 0x6c];

fn asf(c: &Cur) -> Option<Carved> {
    const FILE_PROPS: [u8; 16] =
        [0xa1, 0xdc, 0xab, 0x8c, 0x47, 0xa9, 0xcf, 0x11, 0x8e, 0xe4, 0, 0xc0, 0x0c, 0x20, 0x53, 0x65];
    const VIDEO: [u8; 16] =
        [0xc0, 0xef, 0x19, 0xbc, 0x4d, 0x5b, 0xcf, 0x11, 0xa8, 0xfd, 0, 0x80, 0x5f, 0x5c, 0x44, 0x2b];
    let head = c.le64(16)?;
    if head > 16 * MB {
        return None;
    }
    let fp = c.find(&FILE_PROPS, 30, head)?;
    let size = c.le64(fp + 40)?;
    let ext = if c.find(&VIDEO, 30, head).is_some() { "wmv" } else { "wma" };
    (size > head).then(|| Carved::new(size, ext))
}

fn mpeg_ps(c: &Cur) -> Option<Carved> {
    let mut p = 0;
    let mut packs = 0;
    while let Some(code) = c.be32(p) {
        match code {
            0x1ba => {
                let b = c.u8(p + 4)?;
                p += if b >> 6 == 1 {
                    14 + (c.u8(p + 13)? & 7) as u64
                } else if b >> 4 == 2 {
                    12
                } else {
                    break;
                };
                packs += 1;
            }
            0x1b9 => {
                p += 4;
                break;
            }
            0x1bb..=0x1ff => p += 6 + c.be16(p + 4)? as u64,
            _ => break,
        }
        if packs > 16 {
            c.mark(p);
        }
    }
    (packs > 16).then(|| Carved::new(p.min(c.len()), "mpg"))
}

fn mpeg_ts(c: &Cur) -> Option<Carved> {
    let (first, step) = if c.u8(0)? == 0x47 && c.u8(188)? == 0x47 { (0, 188) } else { (4, 192) };
    let mut n = 0u64;
    // Transport error bit clear, and at least one program association table.
    let mut pat = false;
    while let Some(h) = c.be32(first + n * step) {
        if h >> 24 != 0x47 || h & 0x80_0000 != 0 {
            break;
        }
        pat |= h >> 8 & 0x1fff == 0;
        n += 1;
    }
    (n >= 100 && pat).then(|| Carved::new(n * step, if step == 188 { "ts" } else { "m2ts" }))
}

/// Length of the MPEG audio frame whose header is `h`.
fn mpa_frame(h: u32) -> Option<(u64, u32)> {
    if h >> 21 != 0x7ff {
        return None;
    }
    let (ver, layer) = (h >> 19 & 3, h >> 17 & 3);
    let (br, sr, pad) = ((h >> 12 & 15) as usize, (h >> 10 & 3) as usize, (h >> 9 & 1) as u64);
    if ver == 1 || !matches!(layer, 1 | 2) || br == 0 || br == 15 || sr == 3 {
        return None;
    }
    const V1L3: [u64; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const V1L2: [u64; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
    const V2: [u64; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let rate = [44100, 48000, 32000][sr] >> [2, 0, 1, 0][ver as usize];
    let kbps = match (ver, layer) {
        (3, 1) => V1L3[br],
        (3, _) => V1L2[br],
        _ => V2[br],
    };
    let per = if ver != 3 && layer == 1 { 72_000 } else { 144_000 };
    // Version, layer and sample rate stay constant within a stream.
    Some((per * kbps / rate + pad, h & 0xfffe_0c00))
}

fn mp3(c: &Cur) -> Option<Carved> {
    let mut out = Carved::new(0, "mp3");
    let mut p = 0;
    if c.is(0, b"ID3") {
        let h = c.arr::<10>(0)?;
        if h[3] > 4 || h[6..].iter().any(|b| b & 0x80 != 0) {
            return None;
        }
        let len = h[6..].iter().fold(0u64, |a, b| a << 7 | *b as u64);
        out.title = id3_title(&c.vec(10, len.min(65536) as usize).unwrap_or_default(), h[3]);
        p = 10 + len;
        // Some taggers pad beyond the declared size.
        let limit = p + 4096;
        while p < limit && c.be32(p).and_then(mpa_frame).is_none() {
            p += 1;
        }
    }
    let mut kind = None;
    let mut frames = 0;
    while let Some((len, k)) = c.be32(p).and_then(mpa_frame) {
        if *kind.get_or_insert(k) != k {
            break;
        }
        p += len;
        frames += 1;
    }
    if frames < 10 {
        return None;
    }
    if p > c.len() {
        c.mark(c.len());
        return None;
    }
    if c.is(p, b"APETAGEX") {
        p += c.le32(p + 12)? as u64 + 32;
    }
    if c.is(p, b"TAG") {
        p += 128;
    }
    out.size = p;
    Some(out)
}

fn id3_title(t: &[u8], ver: u8) -> Option<String> {
    let text = |id: &[u8]| -> Option<String> {
        let mut p = 0;
        while ver >= 3 && p + 11 < t.len() && t[p] != 0 {
            let len = if ver == 4 {
                t[p + 4..p + 8].iter().fold(0usize, |a, b| a << 7 | (*b & 0x7f) as usize)
            } else {
                be32(t, p + 4) as usize
            };
            let body = t.get(p + 10..p.checked_add(10)?.checked_add(len)?)?;
            if &t[p..p + 4] == id {
                let (enc, b) = body.split_first()?;
                let s = match enc {
                    1 | 2 => {
                        let be = *enc == 2 || b.starts_with(&[0xfe, 0xff]);
                        let u: Vec<u16> = b
                            .chunks_exact(2)
                            .map(|x| if be { u16::from_be_bytes([x[0], x[1]]) } else { u16::from_le_bytes([x[0], x[1]]) })
                            .filter(|&x| x != 0xfeff)
                            .collect();
                        String::from_utf16_lossy(&u)
                    }
                    3 => String::from_utf8_lossy(b).into_owned(),
                    _ => b.iter().map(|&x| x as char).collect(),
                };
                let s = s.split('\0').next()?.trim().to_string();
                return (!s.is_empty()).then_some(s);
            }
            p += 10 + len;
        }
        None
    };
    let title = text(b"TIT2")?;
    Some(match text(b"TPE1") {
        Some(a) => format!("{a} - {title}"),
        None => title,
    })
}

fn flac(c: &Cur) -> Option<Carved> {
    if c.be32(4)? & 0xff_ffff != 34 {
        return None;
    }
    let min_frame = (c.be32(12)? >> 8).max(11) as u64;
    // 24-bit fields; zero means unknown.
    let max_frame = match c.be32(15)? as u64 >> 8 {
        0 => MB,
        n => n,
    };
    let mut p = 4;
    loop {
        let h = c.be32(p)?;
        if h >> 24 & 0x7f > 6 {
            return None;
        }
        p += 4 + (h & 0xff_ffff) as u64;
        if h >> 31 == 1 {
            break;
        }
    }
    // Frame header: sync, block/rate, channels/size, UTF-8 number, CRC-8.
    let header = |o: u64| -> Option<u64> {
        let b = c.arr::<4>(o)?;
        if b[0] != 0xff || b[1] & 0xfe != 0xf8 || b[2] >> 4 == 0 || b[2] & 15 == 15 || b[3] >> 4 > 10 || b[3] & 1 != 0 {
            return None;
        }
        let first = c.u8(o + 4)?;
        let ones = first.leading_ones() as u64;
        if ones == 1 || ones > 7 {
            return None;
        }
        let mut n = 4 + ones.max(1);
        n += match b[2] >> 4 { 6 => 1, 7 => 2, _ => 0 };
        n += match b[2] & 15 { 12 => 1, 13 | 14 => 2, _ => 0 };
        let raw = c.vec(o, n as usize + 1)?;
        let crc = raw[..n as usize].iter().fold(0u8, |mut r, x| {
            r ^= x;
            for _ in 0..8 {
                r = r << 1 ^ if r & 0x80 != 0 { 7 } else { 0 };
            }
            r
        });
        (crc == raw[n as usize]).then_some(n + 1)
    };
    header(p)?;
    c.mark(p);
    loop {
        let limit = p + max_frame + 32;
        let mut q = p + min_frame;
        let next = loop {
            // Both sync variants share the first byte.
            let Some(s) = c.find(b"\xff", q, limit) else { break None };
            if header(s).is_some() {
                break Some(s);
            }
            q = s + 1;
        };
        match next {
            Some(n) => {
                p = n;
                c.mark(p);
            }
            None => break,
        }
    }
    // Last frame: its CRC-16 footer makes the running CRC zero.
    let mut crc = 0u16;
    let (mut q, limit) = (p, p + max_frame + 32);
    while q < limit.min(c.len()) {
        crc ^= (c.u8(q)? as u16) << 8;
        for _ in 0..8 {
            crc = crc << 1 ^ if crc & 0x8000 != 0 { 0x8005 } else { 0 };
        }
        q += 1;
        if crc == 0 && q - p >= min_frame {
            return Some(Carved::new(q, "flac"));
        }
    }
    None
}

fn ogg(c: &Cur) -> Option<Carved> {
    let mut p = 0;
    let mut open: Vec<u32> = Vec::new();
    let mut ext = "ogg";
    while c.is(p, b"OggS\0") {
        let flags = c.u8(p + 5)?;
        let serial = c.le32(p + 14)?;
        let segs = c.u8(p + 26)? as usize;
        let body: u64 = c.vec(p + 27, segs)?.iter().map(|&b| b as u64).sum();
        let data = p + 27 + segs as u64;
        if flags & 2 != 0 {
            open.push(serial);
            if c.is(data, b"OpusHead") {
                ext = "opus";
            } else if c.is(data, b"\x80theora") {
                ext = "ogv";
            }
        }
        p = data + body;
        if p > c.len() {
            return None;
        }
        if flags & 4 != 0 {
            open.retain(|&s| s != serial);
            if open.is_empty() {
                return Some(Carved::new(p, ext));
            }
        }
        c.mark(p);
    }
    None
}

fn aiff(c: &Cur) -> Option<Carved> {
    if !c.is(8, b"AIFF") && !c.is(8, b"AIFC") {
        return None;
    }
    Some(Carved::new(8 + c.be32(4)? as u64, "aif"))
}

fn midi(c: &Cur) -> Option<Carved> {
    let n = c.be16(10)?;
    let mut p = 14;
    if n == 0 {
        return None;
    }
    for _ in 0..n {
        if !c.is(p, b"MTrk") {
            return None;
        }
        p += 8 + c.be32(p + 4)? as u64;
        c.mark(p);
    }
    Some(Carved::new(p, "mid"))
}

// --------------------------------------------------------------- documents

fn pdf(c: &Cur) -> Option<Carved> {
    let mut from = 0;
    let mut end = None;
    while let Some(eof) = c.find(b"%%EOF", from, u64::MAX) {
        // The next file's trailer must not be taken for ours.
        if c.find(b"\n%PDF-", from.max(8), eof).is_some() || next_pdf(c, from.max(8), eof) {
            break;
        }
        let mut e = eof + 5;
        for nl in *b"\r\n" {
            if c.u8(e) == Some(nl) {
                e += 1;
            }
        }
        end = Some((eof, e));
        from = e;
        // Incremental updates and linearized files continue right after %%EOF.
        let tail = c.vec(e, 32.min(c.len().saturating_sub(e)) as usize).unwrap_or_default();
        let more = tail.iter().find(|b| !b.is_ascii_whitespace());
        if !more.is_some_and(|b| b.is_ascii_digit() || *b == b'x' || *b == b'%') {
            break;
        }
    }
    let (eof, e) = end?;
    c.mark(e);
    // `startxref` must lead to a cross reference; if not, parts are missing.
    let back = eof.saturating_sub(64);
    let sx = c.find(b"startxref", back, eof)?;
    let num: String = c
        .vec(sx + 9, (eof - sx - 9) as usize)?
        .iter()
        .skip_while(|b| b.is_ascii_whitespace())
        .take_while(|b| b.is_ascii_digit())
        .map(|&b| b as char)
        .collect();
    let mut x = num.parse::<u64>().ok()?;
    while c.u8(x)?.is_ascii_whitespace() {
        x += 1;
    }
    if !c.is(x, b"xref") && !(c.u8(x)?.is_ascii_digit() && c.find(b"obj", x, x + 24).is_some()) {
        return None;
    }
    Some(Carved::new(e, "pdf"))
}

/// A `%PDF-` header on a sector boundary in `[from, to)`.
fn next_pdf(c: &Cur, from: u64, to: u64) -> bool {
    let mut p = from;
    while let Some(q) = c.find(b"%PDF-", p, to) {
        if q % 512 == 0 {
            return true;
        }
        p = q + 1;
    }
    false
}

fn ole(c: &Cur) -> Option<Carved> {
    let shift = c.le16(30)?;
    if !matches!(shift, 9 | 12) || c.le16(28)? != 0xfffe {
        return None;
    }
    let ss = 1u64 << shift;
    let at = |sec: u32| (sec as u64 + 1) * ss;
    let nfat = c.le32(44)? as usize;
    if nfat == 0 || nfat > 1 << 20 {
        return None;
    }
    let mut fat: Vec<u32> = Vec::new();
    for i in 0..109.min(nfat) {
        fat.push(c.le32(76 + i as u64 * 4)?);
    }
    c.mark(ss);
    let mut dif = c.le32(68)?;
    while fat.len() < nfat {
        let s = c.vec(at(dif), ss as usize)?;
        let n = ss as usize / 4 - 1;
        fat.extend((0..n.min(nfat - fat.len())).map(|i| le32(&s, i * 4)));
        dif = le32(&s, n * 4);
    }
    let mut last = 0u64;
    for (i, &f) in fat.iter().enumerate() {
        let s = c.vec(at(f), ss as usize)?;
        // A FAT sector marks itself; anything else is foreign data.
        let own = f as usize * 4;
        if own / ss as usize == i && le32(&s, own % ss as usize) != 0xffff_fffd {
            return None;
        }
        for k in (0..ss as usize / 4).rev() {
            if le32(&s, k * 4) != 0xffff_ffff {
                last = last.max(i as u64 * (ss / 4) + k as u64);
                break;
            }
        }
    }
    let dir = c.vec(at(c.le32(48)?), ss as usize)?;
    if le16(&dir, 0) != b'R' as u16 {
        return None;
    }
    let mut ext = "ole";
    let mut sec = c.le32(48)?;
    let mut steps = 0;
    while sec < 0xffff_fffa && steps < 256 {
        let s = c.vec(at(sec), ss as usize)?;
        for e in s.chunks_exact(128) {
            let n = (le16(e, 64) as usize / 2).clamp(1, 32) - 1;
            let name: String = (0..n).map(|i| char::from_u32(le16(e, i * 2) as u32).unwrap_or('?')).collect();
            match name.as_str() {
                "WordDocument" => ext = "doc",
                "Workbook" | "Book" => ext = "xls",
                "PowerPoint Document" => ext = "ppt",
                "VisioDocument" => ext = "vsd",
                "__properties_version1.0" => ext = "msg",
                _ => {}
            }
        }
        let fs = *fat.get(sec as usize / (ss as usize / 4))?;
        sec = c.le32(at(fs) + (sec as u64 % (ss / 4)) * 4)?;
        steps += 1;
    }
    Some(Carved::new((last + 2) * ss, ext))
}

fn zip(c: &Cur) -> Option<Carved> {
    let mut p = 0;
    let mut ext = "zip";
    let mut n = 0;
    let mut central = None;
    loop {
        match &c.arr::<4>(p)? {
            b"PK\x03\x04" => {
                let h = c.arr::<30>(p)?;
                let (flags, method) = (le16(&h, 6), le16(&h, 8));
                let (csize, usize_) = (le32(&h, 18) as u64, le32(&h, 22) as u64);
                let (nl, xl) = (le16(&h, 26) as usize, le16(&h, 28) as usize);
                if nl == 0 || nl > 4096 || method > 99 {
                    return None;
                }
                let name = String::from_utf8_lossy(&c.vec(p + 30, nl)?).into_owned();
                let extra = c.vec(p + 30 + nl as u64, xl)?;
                let data = p + 30 + (nl + xl) as u64;
                c.mark(data);
                if n == 0 && name == "mimetype" {
                    let m = c.vec(data, csize.min(80) as usize)?;
                    ext = match m.as_slice() {
                        b"application/epub+zip" => "epub",
                        m if m.ends_with(b"opendocument.text") => "odt",
                        m if m.ends_with(b"opendocument.spreadsheet") => "ods",
                        m if m.ends_with(b"opendocument.presentation") => "odp",
                        _ => ext,
                    };
                }
                if ext == "zip" || ext == "jar" {
                    ext = match name.as_str() {
                        "AndroidManifest.xml" => "apk",
                        "META-INF/MANIFEST.MF" | "META-INF/" => "jar",
                        s if s.starts_with("word/") => "docx",
                        s if s.starts_with("xl/") => "xlsx",
                        s if s.starts_with("ppt/") => "pptx",
                        s if s.starts_with("3D/") => "3mf",
                        _ => ext,
                    };
                }
                n += 1;
                if flags & 8 != 0 && csize == 0 {
                    p = zip_descriptor(c, data)?;
                } else {
                    let mut size = csize;
                    if csize == 0xffff_ffff {
                        // ZIP64 extra field: uncompressed then compressed size.
                        let mut x = 0;
                        while x + 4 <= extra.len() {
                            let len = le16(&extra, x + 2) as usize;
                            let skip = if usize_ == 0xffff_ffff { 8 } else { 0 };
                            if le16(&extra, x) == 1 && x + 4 + skip + 8 <= extra.len() {
                                size = le64(&extra, x + 4 + skip);
                            }
                            x += 4 + len;
                        }
                    }
                    p = data.checked_add(size)?;
                    if flags & 8 != 0 {
                        p += if c.is(p, b"PK\x07\x08") { 16 } else { 12 };
                    }
                }
                if p > c.len() {
                    return None;
                }
            }
            b"PK\x01\x02" => {
                central.get_or_insert(p);
                let h = c.arr::<46>(p)?;
                p += 46 + (le16(&h, 28) as u64) + (le16(&h, 30) as u64) + (le16(&h, 32) as u64);
            }
            // Archive extra data / digital signature.
            b"PK\x06\x08" | b"PK\x05\x05" => p += 8 + c.le32(p + 4)? as u64,
            b"PK\x06\x06" => p += 12 + c.le64(p + 4)?,
            b"PK\x06\x07" => p += 20,
            b"PK\x05\x06" => {
                let start = c.le32(p + 16)?;
                if start != u32::MAX && central != Some(start as u64) {
                    return None;
                }
                return Some(Carved::new(p + 22 + c.le16(p + 20)? as u64, ext));
            }
            _ => return None,
        }
    }
}

/// Streamed entry: sizes follow the data. Returns the position after them.
fn zip_descriptor(c: &Cur, data: u64) -> Option<u64> {
    let mut from = data;
    loop {
        let q = c.find(b"PK", from, u64::MAX)?;
        if c.is(q, b"PK\x07\x08") {
            let len = q - data;
            if c.le32(q + 8)? as u64 == len & 0xffff_ffff {
                // ZIP64 descriptors use 8-byte sizes.
                let z64 = c.is(q + 24, b"PK") && c.le64(q + 8)? == len;
                return Some(q + if z64 { 24 } else { 16 });
            }
        } else if (c.is(q, b"PK\x01\x02") || c.is(q, b"PK\x03\x04"))
            && q >= data + 12
            && c.le32(q - 8)? as u64 == q - 12 - data
        {
            return Some(q);
        }
        from = q + 2;
    }
}

fn rtf(c: &Cur) -> Option<Carved> {
    let mut depth = 0u32;
    let mut p = 0;
    let mut esc = false;
    c.mark(6);
    loop {
        let r = c.chunk(p, |b| {
            for (i, &x) in b.iter().enumerate() {
                if esc {
                    esc = false;
                    continue;
                }
                match x {
                    b'\\' => esc = true,
                    b'{' => depth += 1,
                    b'}' if depth == 0 => return (0, true),
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return (i + 1, true);
                        }
                    }
                    0 => return (0, true),
                    _ => {}
                }
            }
            (b.len(), false)
        })?;
        if r == (0, true) {
            return None;
        }
        p += r.0 as u64;
        c.mark(p);
        if r.1 {
            return Some(Carved::new(p, "rtf"));
        }
    }
}

fn djvu(c: &Cur) -> Option<Carved> {
    c.is(12, b"DJV").then_some(())?;
    Some(Carved::new(12 + c.be32(8)? as u64, "djvu"))
}

/// Length of the run of printable text (any 8-bit encoding).
fn text_len(c: &Cur) -> u64 {
    let mut p = 0;
    while let Some((n, stop)) = c.chunk(p, |b| {
        let i = b.iter().position(|&x| x < 9 || (14..32).contains(&x) && x != 27);
        (i.unwrap_or(b.len()), i.is_some())
    }) {
        p += n as u64;
        if stop {
            break;
        }
    }
    p
}

fn markup(c: &Cur) -> Option<Carved> {
    let head = c.vec(0, 512.min(c.len()) as usize)?;
    let head = String::from_utf8_lossy(&head).to_lowercase();
    let (ext, close): (_, &[&[u8]]) = if head.starts_with("<!doctype html") || head.starts_with("<html") {
        ("html", &[b"</html>", b"</HTML>"])
    } else if head.starts_with("<svg") || head.starts_with("<?xml") && head.contains("<svg") {
        ("svg", &[b"</svg>"])
    } else if head.starts_with("<?xml") {
        ("xml", &[])
    } else {
        return None;
    };
    let text = text_len(c);
    if text < 32 {
        return None;
    }
    let closing = close.iter().find_map(|t| c.find(t, 0, text).map(|p| p + t.len() as u64));
    let mut size = closing.unwrap_or(text);
    while c.u8(size).is_some_and(|b| matches!(b, b'\r' | b'\n')) && size < text {
        size += 1;
    }
    // Generic XML has to end with a tag to count as whole.
    let tail = c.vec(size.saturating_sub(8), size.min(8) as usize)?;
    let whole = closing.is_some()
        || close.is_empty() && tail.iter().rev().find(|b| !b.is_ascii_whitespace()) == Some(&b'>');
    Some(Carved { complete: whole, ..Carved::new(size, ext) })
}

fn vtext(c: &Cur) -> Option<Carved> {
    let (ext, end): (_, &[u8]) =
        if c.is(6, b"VCARD") { ("vcf", b"END:VCARD") } else { ("ics", b"END:VCALENDAR") };
    let text = text_len(c);
    let mut p = 0;
    while let Some(q) = c.find(end, p, text) {
        p = q + end.len() as u64;
    }
    if p == 0 {
        return None;
    }
    while p < text && matches!(c.u8(p), Some(b'\r' | b'\n')) {
        p += 1;
    }
    Some(Carved::new(p, ext))
}

fn sqlite(c: &Cur) -> Option<Carved> {
    let ps = match c.be16(16)? {
        1 => 65536,
        n if n >= 512 && n.is_power_of_two() => n as u64,
        _ => return None,
    };
    let pages = c.be32(28)? as u64;
    // The first page is always a b-tree page.
    if pages == 0 || !matches!(c.u8(100)?, 5 | 13) || c.arr::<3>(21)? != [64, 32, 32] {
        return None;
    }
    Some(Carved::new(pages * ps, "sqlite"))
}

fn pst(c: &Cur) -> Option<Carved> {
    c.is(8, b"SM").then_some(())?;
    let size = if c.le16(10)? >= 21 { c.le64(184)? } else { c.le32(168)? as u64 };
    (size > 1024).then(|| Carved::new(size, "pst"))
}

// ---------------------------------------------------------------- archives

fn crc_of(c: &Cur, off: u64, len: u64) -> Option<u32> {
    let mut h = crc32fast::Hasher::new();
    let end = off.checked_add(len).filter(|&e| e <= c.len())?;
    let mut p = off;
    while p < end {
        p += c.chunk(p, |b| {
            let n = (b.len() as u64).min(end - p);
            h.update(&b[..n as usize]);
            n
        })?;
    }
    Some(h.finalize())
}

fn sevenz(c: &Cur) -> Option<Carved> {
    if crc_of(c, 12, 20)? != c.le32(8)? {
        return None;
    }
    let (off, len) = (c.le64(12)?, c.le64(20)?);
    let start = off.checked_add(32)?;
    let size = start.checked_add(len)?;
    c.mark(size);
    if size > c.len() || len < 64 * MB && crc_of(c, start, len)? != c.le32(28)? {
        return None;
    }
    Some(Carved::new(size, "7z"))
}

fn rar4(c: &Cur) -> Option<Carved> {
    let mut p = 7;
    loop {
        let (kind, flags, len) = (c.u8(p + 2)?, c.le16(p + 3)?, c.le16(p + 5)? as u64);
        if !(0x72..=0x7b).contains(&kind) || len < 7 {
            return None;
        }
        let mut next = p + len;
        if flags & 0x8000 != 0 {
            next += c.le32(p + 7)? as u64;
            if flags & 0x100 != 0 && matches!(kind, 0x74 | 0x7a) {
                next += (c.le32(p + 32)? as u64) << 32;
            }
        }
        p = next;
        if p > c.len() {
            return None;
        }
        c.mark(p);
        if kind == 0x7b {
            return Some(Carved::new(p, "rar"));
        }
    }
}

fn rar5(c: &Cur) -> Option<Carved> {
    let vint = |p: &mut u64| -> Option<u64> {
        let mut v = 0;
        for i in 0..10 {
            let b = c.u8(*p)?;
            *p += 1;
            v |= ((b & 0x7f) as u64) << (7 * i).min(63);
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    };
    let mut p = 8;
    loop {
        let crc = c.le32(p)?;
        let mut q = p + 4;
        let size = vint(&mut q)?;
        let end = q.checked_add(size).filter(|_| size < 4 * MB)?;
        if crc_of(c, p + 4, end - p - 4)? != crc {
            return None;
        }
        let (kind, flags) = (vint(&mut q)?, vint(&mut q)?);
        if flags & 1 != 0 {
            vint(&mut q)?;
        }
        let data = if flags & 2 != 0 { vint(&mut q)? } else { 0 };
        p = end.checked_add(data).filter(|&e| e <= c.len())?;
        c.mark(p);
        if kind == 5 {
            return Some(Carved::new(p, "rar"));
        }
        // Encrypted headers cannot be followed any further.
        if kind == 4 {
            return None;
        }
    }
}

fn gzip(c: &Cur) -> Option<Carved> {
    if c.u8(3)? & 0xe0 != 0 {
        return None;
    }
    let mut out = Carved::new(0, "gz");
    if c.u8(3)? & 0x0c == 0x08 {
        let raw = c.vec(10, 256.min(c.len().saturating_sub(10)) as usize)?;
        let name = raw.split(|&b| b == 0).next().unwrap_or_default();
        out.title = std::str::from_utf8(name).ok().filter(|s| !s.is_empty()).map(Into::into);
    }
    let mut pos = 0;
    let mut buf = vec![0; 65536];
    while c.is(pos, b"\x1f\x8b\x08") {
        let mut d = flate2::bufread::GzDecoder::new(CurRead::new(c, pos));
        let mut total = 0u64;
        loop {
            match d.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if pos == 0 && total == 0 && buf.get(257..262) == Some(b"ustar") {
                        out.ext = "tar.gz".into();
                    }
                    total += n as u64;
                    if total > 65536 {
                        c.mark(d.get_ref().pos);
                    }
                    // Guards against decompression bombs.
                    if total > 64 * GB {
                        return None;
                    }
                }
                Err(_) if pos > 0 => break,
                Err(_) => return None,
            }
        }
        pos = d.get_ref().pos;
        out.size = pos;
    }
    if let Some(t) = &mut out.title {
        for s in [".tar", ".gz"] {
            if let Some(x) = t.strip_suffix(s) {
                *t = x.to_string();
            }
        }
    }
    Some(out)
}

fn xz(c: &Cur) -> Option<Carved> {
    let flags = c.arr::<2>(6)?;
    if crc32fast::hash(&flags) != c.le32(8)? {
        return None;
    }
    c.mark(12);
    let mut from = 12;
    loop {
        let q = c.find(b"YZ", from, u64::MAX)?;
        // Footer: CRC32, backward size, stream flags, "YZ".
        if (q + 2) % 4 == 0 && c.arr::<2>(q - 2)? == flags && crc32fast::hash(&c.arr::<6>(q - 6)?) == c.le32(q - 10)? {
            return Some(Carved::new(q + 2, "xz"));
        }
        from = q + 1;
    }
}

fn bzip2(c: &Cur) -> Option<Carved> {
    if !matches!(c.u8(3)?, b'1'..=b'9') || !c.is(4, b"\x31\x41\x59\x26\x53\x59") {
        return None;
    }
    // The end marker is bit aligned, followed by a 32-bit CRC.
    c.mark(10);
    let mut w = 0u64;
    let mut p = 4;
    loop {
        let (n, hit) = c.chunk(p, |b| {
            for (i, &x) in b.iter().enumerate() {
                w = w << 8 | x as u64;
                for s in 0..8 {
                    if w >> s & 0xffff_ffff_ffff == 0x1772_4538_5090 {
                        return (i, Some(s));
                    }
                }
            }
            (b.len(), None)
        })?;
        p += n as u64;
        if let Some(s) = hit {
            // `s` bits of the current byte already belong to the CRC.
            return Some(Carved::new(p + 1 + (32u64 - s).div_ceil(8), "bz2"));
        }
    }
}

fn tar(c: &Cur) -> Option<Carved> {
    let mut p = 0;
    loop {
        let h = c.arr::<512>(p)?;
        if h.iter().all(|&b| b == 0) {
            if p == 0 || c.arr::<512>(p + 512)? != [0; 512] {
                return None;
            }
            // Archives are padded to a whole 10 KiB record.
            let (mut end, record) = (p + 1024, (p + 1024).next_multiple_of(10240));
            while end < record && c.arr::<512>(end) == Some([0; 512]) {
                end += 512;
            }
            return Some(Carved::new(end, "tar"));
        }
        let octal = |r: std::ops::Range<usize>| -> Option<u64> {
            if h[r.start] & 0x80 != 0 {
                // GNU base-256 for huge files.
                return Some(h[r].iter().skip(1).fold(0u64, |a, b| a << 8 | *b as u64));
            }
            let s: String = h[r].iter().map(|&b| b as char).collect();
            u64::from_str_radix(s.trim_matches([' ', '\0']), 8).ok()
        };
        let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { b as u64 }).sum();
        if octal(148..156)? != sum {
            return None;
        }
        let size = octal(124..136).unwrap_or(0);
        p = p.checked_add(512)?.checked_add(size.checked_next_multiple_of(512)?)?;
        if p > c.len() {
            return None;
        }
        c.mark(p);
    }
}

fn cab(c: &Cur) -> Option<Carved> {
    let (size, files) = (c.le32(8)? as u64, c.le32(16)? as u64);
    (c.u8(25)? == 1 && files < size && size > 36).then(|| Carved::new(size, "cab"))
}

fn iso(c: &Cur) -> Option<Carved> {
    let v = 32768;
    let (blocks, bs) = (c.le32(v + 80)? as u64, c.le16(v + 128)? as u64);
    // Both-endian fields must agree.
    if c.be32(v + 84)? as u64 != blocks || bs != 2048 {
        return None;
    }
    Some(Carved::new(blocks * bs, "iso"))
}

// -------------------------------------------------------- programs and fonts

fn elf(c: &Cur) -> Option<Carved> {
    let h = c.arr::<64>(0)?;
    if h[6] != 1 || h[5] != 1 {
        return None;
    }
    let end = match h[4] {
        1 => le32(&h, 32) as u64 + le16(&h, 46) as u64 * le16(&h, 48) as u64,
        2 => le64(&h, 40).checked_add(le16(&h, 58) as u64 * le16(&h, 60) as u64)?,
        _ => return None,
    };
    let ext = match le16(&h, 16) {
        1 => "o",
        3 | 2 => "elf",
        _ => return None,
    };
    (end > 64).then(|| Carved::new(end, ext))
}

fn pe(c: &Cur) -> Option<Carved> {
    let pe = c.le32(60)? as u64;
    if pe > MB || !c.is(pe, b"PE\0\0") {
        return None;
    }
    let (n, opt, chars) = (c.le16(pe + 6)? as u64, c.le16(pe + 20)? as u64, c.le16(pe + 22)?);
    let table = pe + 24 + opt;
    let mut end = table + n * 40;
    for i in 0..n {
        let s = table + i * 40;
        end = end.max(c.le32(s + 16)? as u64 + c.le32(s + 20)? as u64);
    }
    // The signature (security directory) lies behind the last section.
    let dirs = pe + 24 + if c.le16(pe + 24)? == 0x20b { 112 } else { 96 };
    if opt >= dirs - pe - 24 + 40 {
        let (o, l) = (c.le32(dirs + 32)? as u64, c.le32(dirs + 36)? as u64);
        if o >= end && l < 64 * MB && l > 0 {
            end = o + l;
        }
    }
    (n > 0).then(|| Carved::new(end, if chars & 0x2000 != 0 { "dll" } else { "exe" }))
}

fn sfnt(c: &Cur) -> Option<Carved> {
    let n = c.be16(4)? as u64;
    if !(4..=64).contains(&n) {
        return None;
    }
    let mut end = 0;
    for i in 0..n {
        let e = 12 + i * 16;
        if !c.arr::<4>(e)?.iter().all(|b| (0x20..0x7f).contains(b)) {
            return None;
        }
        end = end.max(c.be32(e + 8)? as u64 + c.be32(e + 12)? as u64);
    }
    Some(Carved::new(end.next_multiple_of(4).min(c.len()), if c.u8(0)? == b'O' { "otf" } else { "ttf" }))
}

fn woff(c: &Cur) -> Option<Carved> {
    let n = c.be16(12)?;
    let size = c.be32(8)? as u64;
    if c.be16(14)? != 0 || !(1..=64).contains(&n) || size <= 44 {
        return None;
    }
    Some(Carved::new(size, if c.u8(3)? == b'2' { "woff2" } else { "woff" }))
}
