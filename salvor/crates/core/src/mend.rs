//! Rejoins files that were stored in several pieces when nothing on the disk
//! tells any more where the pieces are.
//!
//! The beginning is known, and the format says where it stops making sense.
//! Later clusters are then tried as the continuation. A result counts only if
//! the content proves it: checksums for PNG and ZIP based files, and for JPEG
//! a full decode that yields exactly the announced number of blocks.

use crate::cur::{Cur, CurRead};
use crate::model::{Ctrl, Extent};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{le16, le32};
use std::io::Read;
use std::time::{Duration, Instant};

/// How far behind the break a continuation is looked for.
const REACH: u64 = 256 << 20;
const MAX_PIECES: usize = 32;

/// Extents one after the other; the last one runs on to the end of the disk.
struct Spliced<'a> {
    src: &'a Source,
    /// (logical start, position)
    parts: Vec<(u64, u64)>,
}

impl Data for Spliced<'_> {
    fn len(&self) -> u64 {
        let l = self.parts.last().unwrap();
        l.0 + self.src.size.saturating_sub(l.1)
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> usize {
        let mut done = 0;
        let mut i = self.parts.partition_point(|p| p.0 <= off) - 1;
        while done < buf.len() && i < self.parts.len() {
            let at = off + done as u64;
            let (log, pos) = self.parts[i];
            let end = self.parts.get(i + 1).map_or(u64::MAX, |n| n.0);
            let n = (end - at).min((buf.len() - done) as u64) as usize;
            let got = self.src.read_at(pos + (at - log), &mut buf[done..done + n]);
            done += got;
            if got < n {
                break;
            }
            i += 1;
        }
        done
    }
}

pub struct Mender<'a> {
    pub src: &'a Source,
    /// Space known to belong to other files.
    pub taken: RangeSet,
    pub ctrl: &'a Ctrl,
    /// Time allowed per file.
    pub limit: Duration,
}

/// Where a parse got stuck: the break lies in `from..=to`.
struct Stuck {
    from: u64,
    to: u64,
}

pub fn supports(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png") || is_zip(ext)
}

fn is_zip(ext: &str) -> bool {
    matches!(ext, "zip" | "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp" | "epub" | "jar" | "apk" | "docm" | "xlsm" | "pptm")
}

impl Mender<'_> {
    /// Finds the pieces of the file that begins at `start`. Returns them if
    /// there is more than one and together they form a complete file.
    pub fn mend(&self, start: u64, ext: &str, cluster: u64) -> Option<Vec<Extent>> {
        let until = Instant::now() + self.limit;
        let mut parts = vec![(0, start)];
        let size = match ext {
            "jpg" | "jpeg" => self.jpeg(&mut parts, cluster, until)?,
            "png" => self.chunks(&mut parts, cluster, until, png_chunk)?,
            e if is_zip(e) => self.chunks(&mut parts, cluster, until, zip_entry)?,
            _ => return None,
        };
        if parts.len() < 2 {
            return None;
        }
        let ends = parts[1..].iter().map(|p| p.0).chain([size]);
        Some(parts.iter().zip(ends).filter(|(p, e)| *e > p.0).map(|(p, e)| Extent { offset: p.1, len: e - p.0 }).collect())
    }

    fn data(&self, parts: &[(u64, u64)]) -> Spliced<'_> {
        Spliced { src: self.src, parts: parts.to_vec() }
    }

    /// Clusters after `from` that might hold a continuation, in disk order.
    fn candidates(&self, from: u64, cluster: u64) -> impl Iterator<Item = u64> + '_ {
        let end = self.src.size.min(from.saturating_add(REACH));
        let mut p = from;
        std::iter::from_fn(move || {
            while let Some(e) = self.taken.end_if_contains(p) {
                p += (e - p).next_multiple_of(cluster);
            }
            let q = p;
            p += cluster;
            (q < end).then_some(q)
        })
    }

    /// For formats made of blocks with a known length and a checksum.
    fn chunks(&self, parts: &mut Vec<(u64, u64)>, cluster: u64, until: Instant, next: Step) -> Option<u64> {
        let mut p = 0;
        loop {
            let d = self.data(parts);
            let c = Cur::new(&d);
            let stuck = loop {
                match next(&c, p) {
                    Ok(Some(n)) => p = n,
                    Ok(None) => return Some(p),
                    Err(s) => break s,
                }
            };
            let &(log, pos) = parts.last()?;
            let first = stuck.from.max(log + 1).next_multiple_of(cluster);
            let breaks: Vec<u64> = (first..=stuck.to.min(stuck.from + (64 << 20))).step_by(cluster as usize).collect();
            if breaks.is_empty() || parts.len() >= MAX_PIECES {
                return None;
            }
            let mut joined = None;
            'search: for q in self.candidates(pos + (breaks[0] - log) + cluster, cluster) {
                if Instant::now() > until || self.ctrl.is_cancelled() {
                    return None;
                }
                for &b in breaks.iter().take_while(|&&b| pos + (b - log) < q) {
                    parts.push((b, q));
                    let d = self.data(parts);
                    let ok = matches!(next(&Cur::new(&d), p), Ok(n) if n.is_none_or(|n| n > b));
                    parts.pop();
                    if ok {
                        joined = Some((b, q));
                        break 'search;
                    }
                }
            }
            parts.push(joined?);
        }
    }

    /// Cameras use the same code tables for every picture, so data of another
    /// photo often decodes without an error. The number of blocks then comes
    /// out wrong, and brightness jumps against the row above: that jump shows
    /// where the break is and whether a continuation is the right one.
    fn jpeg(&self, parts: &mut Vec<(u64, u64)>, cluster: u64, until: Instant) -> Option<u64> {
        let d = self.data(parts);
        let j = Jpeg::parse(&Cur::new(&d))?;
        let row = j.row as usize;
        let mut at = j.begin();
        let mut dc: Vec<i32> = Vec::new();
        loop {
            let d = self.data(parts);
            let &(log, pos) = parts.last()?;
            // Last state before each cluster boundary since the previous join.
            let mut saved: Vec<(u64, State)> = Vec::new();
            let end = j.decode(&Cur::new(&d), &mut at, &mut dc, u64::MAX, &mut |s| {
                let b = s.p.next_multiple_of(cluster);
                match saved.last_mut() {
                    Some(l) if l.0 == b => l.1 = s.clone(),
                    _ => saved.push((b, s.clone())),
                }
            });
            if let Ok(size) = end {
                return Some(size);
            }
            saved.retain(|s| s.0 > log && s.0 <= at.p + cluster);
            if saved.is_empty() || parts.len() >= MAX_PIECES {
                return None;
            }
            // Roughness of the row that follows each boundary.
            let rough: Vec<i64> = (0..dc.len()).map(|i| roughness(&dc, i, row)).collect();
            let mean = |a: usize, b: usize| {
                let (a, b) = (a.min(rough.len()), b.min(rough.len()));
                if a < b { rough[a..b].iter().sum::<i64>() / (b - a) as i64 } else { 0 }
            };
            let mut order: Vec<(i64, usize)> = saved
                .iter()
                .enumerate()
                .map(|(i, (_, s))| {
                    let m = s.mcu as usize;
                    (-(mean(m, m + row / 2 + 1) * 256 / (mean(m.saturating_sub(row / 2 + 1), m) + 16)), i)
                })
                .collect();
            order.sort_unstable();
            let mut tries: Vec<usize> = (saved.len().saturating_sub(3)..saved.len()).collect();
            // The jump may show one cluster late if the first blocks happen to fit.
            for &(_, i) in order.iter().take(5) {
                tries.extend([i, i.saturating_sub(1)]);
            }
            tries.sort_unstable();
            tries.dedup();
            // What is normal is taken from the part that is certainly right.
            let mut usual: Vec<i64> = (0..saved[tries[0]].1.mcu as usize / row).map(|r| mean(r * row, (r + 1) * row)).collect();
            usual.sort_unstable();
            let usual = usual.get(usual.len() * 9 / 10).copied().unwrap_or(i64::MAX / 8);
            let limit = usual * 5 / 4 + 16;

            let mut best: Option<(i64, (u64, u64))> = None;
            // Joins that complete the picture, by smoothness.
            let mut whole: Option<(i64, (u64, u64), u64)> = None;
            let mut more = 4096;
            let mut head = vec![0; cluster.min(4096) as usize];
            for q in self.candidates(pos + (saved[tries[0]].0 - log) + cluster, cluster) {
                if Instant::now() > until || self.ctrl.is_cancelled() {
                    break;
                }
                if whole.is_some() {
                    more -= 1;
                    if more == 0 {
                        break;
                    }
                }
                if self.src.read_at(q, &mut head) < head.len() || !entropy_like(&head) {
                    continue;
                }
                for (b, s) in tries.iter().map(|&i| &saved[i]) {
                    if pos + (b - log) >= q {
                        continue;
                    }
                    parts.push((*b, q));
                    let d = self.data(parts);
                    let c = Cur::new(&d);
                    let (mut s, first) = (s.clone(), s.mcu as usize);
                    let mut now = dc[first.saturating_sub(row)..first].to_vec();
                    let old = now.len();
                    let mut end = Err(Broken);
                    let mut score = i64::MAX;
                    // A quarter of a row is enough to turn most candidates down.
                    for n in [row / 4 + 1, row] {
                        end = j.decode(&c, &mut s, &mut now, (first + n) as u64, &mut |_| {});
                        let seen = now.len() - old;
                        if seen < n && end.is_err() && s.mcu < j.mcus && s.p < b + cluster {
                            score = i64::MAX;
                            break;
                        }
                        score = (old..now.len()).map(|i| roughness(&now, i, row)).sum::<i64>() / seen.max(1) as i64;
                        if score > limit * 2 {
                            break;
                        }
                    }
                    if score <= limit && end.is_ok() {
                        // Fits here; does the rest of the picture follow?
                        end = j.decode(&c, &mut s, &mut now, u64::MAX, &mut |_| {});
                        if let Some(size) = end.as_ref().ok().filter(|_| whole.as_ref().is_none_or(|x| score < x.0)) {
                            whole = Some((score, (*b, q), *size));
                        }
                    }
                    parts.pop();
                    if score <= limit && best.as_ref().is_none_or(|x| score < x.0) {
                        best = Some((score, (*b, q)));
                    }
                }
            }
            if let Some((_, join, size)) = whole {
                parts.push(join);
                return Some(size);
            }
            let (_, join) = best?;
            at = saved.iter().find(|s| s.0 == join.0)?.1.clone();
            dc.truncate(at.mcu as usize);
            parts.push(join);
        }
    }
}

/// Difference in brightness between block `i` and its neighbour above, or to
/// the left in the first row.
fn roughness(dc: &[i32], i: usize, row: usize) -> i64 {
    let near = if i >= row { dc[i - row] } else if i > 0 { dc[i - 1] } else { dc[0] };
    (dc[i] as i64 - near as i64).abs()
}

/// Whether a baseline JPEG decodes to its regular end; `None` for other kinds.
pub fn decodes(d: &dyn Data) -> Option<bool> {
    let c = Cur::new(d);
    let j = Jpeg::parse(&c)?;
    Some(j.decode(&c, &mut j.begin(), &mut Vec::new(), u64::MAX, &mut |_| {}).is_ok())
}

/// `Ok(Some(next))`, `Ok(None)` at the regular end, or where to look for the break.
type Step = fn(&Cur, u64) -> Result<Option<u64>, Stuck>;

const PNG_KINDS: [&[u8; 4]; 24] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", b"tRNS", b"cHRM", b"gAMA", b"iCCP", b"sBIT", b"sRGB", b"cICP", b"tEXt", b"zTXt", b"iTXt",
    b"bKGD", b"hIST", b"pHYs", b"sPLT", b"eXIf", b"tIME", b"acTL", b"fcTL", b"fdAT", b"iDOT",
];

fn png_chunk(c: &Cur, p: u64) -> Result<Option<u64>, Stuck> {
    if p == 0 {
        return if c.is(12, b"IHDR") { Ok(Some(8)) } else { Err(Stuck { from: 0, to: 16 }) };
    }
    if p >= 12 && c.is(p - 8, b"IEND") {
        return Ok(None);
    }
    let known = |p: u64| c.arr::<4>(p).is_some_and(|k| PNG_KINDS.contains(&&k));
    let len = c.be32(p).map(u64::from).filter(|&n| known(p + 4) && n < 1 << 31).ok_or(Stuck { from: p, to: p + 8 })?;
    let end = p + 12 + len;
    let stuck = Stuck { from: p, to: end };
    let last = c.is(p + 4, b"IEND");
    // Looking at the neighbour first saves most of the checksums.
    if !last && !known(end + 4) && c.len() >= end + 8 {
        // The break may also cut the next chunk's header off this one.
        return if crc(c, p + 4, end - 4) { Ok(Some(end)) } else { Err(stuck) };
    }
    if crc(c, p + 4, end - 4) { Ok(Some(end)) } else { Err(stuck) }
}

fn crc(c: &Cur, from: u64, to: u64) -> bool {
    let mut h = crc32fast::Hasher::new();
    let mut q = from;
    while q < to {
        let Some(n) = c.chunk(q, |b| {
            let n = (b.len() as u64).min(to - q) as usize;
            h.update(&b[..n]);
            n as u64
        }) else {
            return false;
        };
        q += n;
    }
    c.be32(to) == Some(h.finalize())
}

fn zip_entry(c: &Cur, p: u64) -> Result<Option<u64>, Stuck> {
    let header = |n| Stuck { from: p, to: p + n };
    // The previous step ended behind the end record.
    let sig = c.arr::<4>(p);
    match sig.as_ref().map(|s| &s[..]) {
        Some(b"PK\x03\x04") => {
            let h = c.arr::<30>(p).ok_or(header(30))?;
            let (flags, method) = (le16(&h, 6), le16(&h, 8));
            let (packed, full) = (le32(&h, 18) as u64, le32(&h, 22) as u64);
            let data = p + 30 + le16(&h, 26) as u64 + le16(&h, 28) as u64;
            let end = data + packed;
            if flags & 8 != 0 && method == 8 {
                return streamed(c, data).map(Some).map_err(|to| Stuck { from: p, to });
            }
            if flags & 8 != 0 || packed == 0xffff_ffff || !matches!(method, 0 | 8) {
                return Err(Stuck { from: p, to: p });
            }
            let stuck = Stuck { from: p, to: end };
            if end > c.len() || !c.is(end, b"PK") && c.len() > end + 4 && !check_entry(c, data, packed, full, method, le32(&h, 14)) {
                return Err(stuck);
            }
            if check_entry(c, data, packed, full, method, le32(&h, 14)) { Ok(Some(end)) } else { Err(stuck) }
        }
        Some(b"PK\x01\x02") => {
            let h = c.arr::<46>(p).ok_or(header(46))?;
            let n = 46 + le16(&h, 28) as u64 + le16(&h, 30) as u64 + le16(&h, 32) as u64;
            // Names are not covered by a checksum, but the next record must follow.
            if c.is(p + n, b"PK") { Ok(Some(p + n)) } else { Err(header(n + 4)) }
        }
        Some(b"PK\x05\x06") => {
            let h = c.arr::<22>(p).ok_or(header(22))?;
            // Size and place of the directory have to fit what was put together.
            if le32(&h, 16) as u64 + le32(&h, 12) as u64 == p { Ok(Some(p + 22 + le16(&h, 20) as u64)) } else { Err(header(22)) }
        }
        _ if p >= 22 && ended(c, p) => Ok(None),
        _ => Err(header(30)),
    }
}

/// Entry whose sizes and checksum follow the data, as written by LibreOffice.
/// Returns its end, or how far it could be unpacked.
fn streamed(c: &Cur, data: u64) -> Result<u64, u64> {
    let mut d = flate2::bufread::DeflateDecoder::new(CurRead::new(c, data));
    let mut h = crc32fast::Hasher::new();
    let mut buf = [0; 16384];
    let mut full = 0u64;
    loop {
        match d.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                full += n as u64;
                h.update(&buf[..n]);
                if full > 1 << 32 {
                    return Err(data);
                }
            }
            Err(_) => return Err(d.get_ref().pos),
        }
    }
    let end = data + d.total_in();
    let at = if c.is(end, b"PK\x07\x08") { end + 4 } else { end };
    let ok = c.le32(at) == Some(h.finalize()) && c.le32(at + 4) == Some(d.total_in() as u32) && c.le32(at + 8) == Some(full as u32);
    if ok { Ok(at + 12) } else { Err(at + 12) }
}

/// Whether an end record finishes at `p`.
fn ended(c: &Cur, p: u64) -> bool {
    let from = p.saturating_sub(22 + 0xffff);
    let mut q = from;
    while let Some(at) = c.find(b"PK\x05\x06", q, p.saturating_sub(21)) {
        if c.le16(at + 20).is_some_and(|n| at + 22 + n as u64 == p) && c.le32(at + 16).zip(c.le32(at + 12)).is_some_and(|(a, b)| a as u64 + b as u64 == at) {
            return true;
        }
        q = at + 1;
    }
    false
}

fn check_entry(c: &Cur, data: u64, packed: u64, full: u64, method: u16, want: u32) -> bool {
    let raw = CurRead::new(c, data).take(packed);
    let mut h = crc32fast::Hasher::new();
    let mut n = 0;
    let mut buf = [0; 16384];
    let mut r: Box<dyn Read> = if method == 8 { Box::new(flate2::read::DeflateDecoder::new(raw)) } else { Box::new(raw) };
    loop {
        match r.read(&mut buf) {
            Ok(0) => return n == full && h.finalize() == want,
            Ok(k) => {
                n += k as u64;
                if n > full {
                    return false;
                }
                h.update(&buf[..k]);
            }
            Err(_) => return false,
        }
    }
}

// -------------------------------------------------------------------- JPEG

/// Compressed picture data has no markers in it and no long runs.
fn entropy_like(b: &[u8]) -> bool {
    let end = b.windows(2).position(|w| w == [0xff, 0xd9]).unwrap_or(b.len());
    let zeros = b[..end].iter().filter(|&&x| x == 0).count();
    zeros * 8 <= end.max(64) && b[..end].windows(2).all(|w| w[0] != 0xff || matches!(w[1], 0 | 0xd0..=0xd7))
}

struct Huffman {
    /// By the next 16 bits, split in two steps: code length and symbol.
    fast: Vec<(u8, u8)>,
    max: [i32; 18],
    delta: [i32; 17],
    symbols: Vec<u8>,
}

impl Huffman {
    fn new(counts: &[u8], symbols: Vec<u8>) -> Option<Huffman> {
        let mut h = Huffman { fast: vec![(0, 0); 512], max: [-1; 18], delta: [0; 17], symbols };
        let (mut code, mut k) = (0i32, 0i32);
        for len in 1..=16usize {
            let n = counts[len - 1] as i32;
            h.delta[len] = k - code;
            if n > 0 {
                if code + n > 1 << len {
                    return None;
                }
                for i in 0..n {
                    if len <= 9 {
                        let first = ((code + i) << (9 - len)) as usize;
                        h.fast[first..first + (1 << (9 - len))].fill((len as u8, h.symbols[(k + i) as usize]));
                    }
                }
                h.max[len] = code + n - 1;
            }
            code = (code + n) << 1;
            k += n;
        }
        Some(h)
    }
}

struct Component {
    blocks: u32,
    dc: usize,
    ac: usize,
    /// Quantiser of the DC value, to notice impossible brightness.
    quant: i32,
}

struct Jpeg {
    tables: Vec<Option<Huffman>>,
    comps: Vec<Component>,
    mcus: u64,
    /// Block groups (MCUs) per row.
    row: u64,
    restart: u64,
    data: u64,
}

#[derive(Clone, Debug)]
struct State {
    p: u64,
    bits: u64,
    n: u32,
    dc: [i32; 4],
    mcu: u64,
}

struct Broken;

impl Jpeg {
    /// Reads the header of a baseline JPEG with a single scan.
    fn parse(c: &Cur) -> Option<Jpeg> {
        let mut p = 2;
        let mut tables: Vec<Option<Huffman>> = (0..8).map(|_| None).collect();
        let mut quant = [1i32; 4];
        let mut frame: Vec<(u8, u32, u32, usize)> = Vec::new();
        let (mut w, mut h, mut restart) = (0, 0, 0);
        loop {
            while c.u8(p)? == 0xff && c.u8(p + 1)? == 0xff {
                p += 1;
            }
            let (ff, m) = (c.u8(p)?, c.u8(p + 1)?);
            let len = c.be16(p + 2)? as usize;
            if ff != 0xff || len < 2 {
                return None;
            }
            let b = c.vec(p + 4, len - 2)?;
            match m {
                0xc0 | 0xc1 => {
                    if *b.first()? != 8 || b.len() < 6 || b.len() < 6 + b[5] as usize * 3 || !(1..=4).contains(&b[5]) {
                        return None;
                    }
                    (h, w) = (u16::from_be_bytes([b[1], b[2]]) as u32, u16::from_be_bytes([b[3], b[4]]) as u32);
                    frame = b[6..].chunks_exact(3).map(|x| (x[0], (x[1] >> 4) as u32, (x[1] & 15) as u32, (x[2] & 3) as usize)).collect();
                    if w == 0 || h == 0 || frame.iter().any(|f| !(1..=4).contains(&f.1) || !(1..=4).contains(&f.2)) {
                        return None;
                    }
                }
                // Other frame types: progressive, lossless, arithmetic.
                0xc2 | 0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => return None,
                0xc4 => {
                    let mut q = 0;
                    while q + 17 <= b.len() {
                        let counts = &b[q + 1..q + 17];
                        let n: usize = counts.iter().map(|&x| x as usize).sum();
                        let slot = (b[q] >> 4) as usize * 4 + (b[q] & 3) as usize;
                        *tables.get_mut(slot)? = Some(Huffman::new(counts, b.get(q + 17..q + 17 + n)?.to_vec())?);
                        q += 17 + n;
                    }
                }
                0xdb => {
                    let mut q = 0;
                    while q < b.len() {
                        let wide = b[q] >> 4 != 0;
                        quant[(b[q] & 3) as usize] =
                            if wide { u16::from_be_bytes([*b.get(q + 1)?, *b.get(q + 2)?]) as i32 } else { *b.get(q + 1)? as i32 };
                        q += if wide { 129 } else { 65 };
                    }
                }
                0xdd => restart = u16::from_be_bytes([*b.first()?, *b.get(1)?]) as u64,
                0xda => {
                    let n = *b.first()? as usize;
                    if frame.is_empty() || n != frame.len() || b.len() < 1 + 2 * n {
                        return None;
                    }
                    let single = n == 1;
                    let (hm, vm) = (frame.iter().map(|f| f.1).max()?, frame.iter().map(|f| f.2).max()?);
                    let mut comps = Vec::new();
                    for (i, f) in frame.iter().enumerate() {
                        let t = b[2 + i * 2];
                        let (dc, ac) = ((t >> 4 & 3) as usize, 4 + (t & 3) as usize);
                        if tables[dc].is_none() || tables[ac].is_none() || b[1 + i * 2] != f.0 {
                            return None;
                        }
                        comps.push(Component { blocks: if single { 1 } else { f.1 * f.2 }, dc, ac, quant: quant[f.3].max(1) });
                    }
                    let (mw, mh) = if single { (8, 8) } else { (8 * hm, 8 * vm) };
                    let row = w.div_ceil(mw) as u64;
                    let mcus = row * h.div_ceil(mh) as u64;
                    return Some(Jpeg { tables, comps, mcus, row, restart, data: p + 2 + len as u64 });
                }
                _ => {}
            }
            p += 2 + len as u64;
        }
    }

    fn begin(&self) -> State {
        State { p: self.data, bits: 0, n: 0, dc: [0; 4], mcu: 0 }
    }

    /// Decodes on from `s` to the end of the picture and returns the file size,
    /// or stops at block group `until` with 0. `dc` gets the brightness of each.
    /// On failure `s` stands near the place where it went wrong.
    fn decode(&self, c: &Cur, s: &mut State, dc: &mut Vec<i32>, until: u64, mark: &mut dyn FnMut(&State)) -> Result<u64, Broken> {
        while s.mcu < self.mcus {
            if s.mcu >= until {
                return Ok(0);
            }
            mark(s);
            if self.restart > 0 && s.mcu > 0 && s.mcu % self.restart == 0 {
                // Whole bytes left over mean that the data did not fit.
                let want = 0xd0 + ((s.mcu / self.restart - 1) % 8) as u8;
                if s.n >= 8 || c.arr::<2>(s.p) != Some([0xff, want]) {
                    return Err(Broken);
                }
                *s = State { p: s.p + 2, bits: 0, n: 0, dc: [0; 4], mcu: s.mcu };
            }
            for (i, k) in self.comps.iter().enumerate() {
                for _ in 0..k.blocks {
                    self.block(c, s, i, k)?;
                }
            }
            dc.push(s.dc[0] * self.comps[0].quant);
            s.mcu += 1;
        }
        let mut p = s.p;
        while c.is(p, b"\xff\xff") {
            p += 1;
        }
        if s.n < 8 && c.is(p, b"\xff\xd9") { Ok(p + 2) } else { Err(Broken) }
    }

    fn block(&self, c: &Cur, s: &mut State, i: usize, k: &Component) -> Result<(), Broken> {
        let (Some(dc), Some(ac)) = (&self.tables[k.dc], &self.tables[k.ac]) else { return Err(Broken) };
        let n = symbol(c, s, dc)?;
        if n > 11 {
            return Err(Broken);
        }
        s.dc[i] += bits(c, s, n as u32)?;
        // 8 times the range of a sample, with room for rounding.
        if (s.dc[i] * k.quant).abs() > 1024 * 8 + 4 * k.quant + 512 {
            return Err(Broken);
        }
        let mut at = 1;
        while at < 64 {
            let x = symbol(c, s, ac)?;
            let (run, n) = (x >> 4, x & 15);
            if n == 0 {
                if run != 15 {
                    // Baseline knows no longer end-of-band runs.
                    return if run == 0 { Ok(()) } else { Err(Broken) };
                }
                at += 16;
                continue;
            }
            at += run as usize + 1;
            if at > 64 || n > 10 {
                return Err(Broken);
            }
            bits(c, s, n as u32)?;
        }
        if at == 64 { Ok(()) } else { Err(Broken) }
    }
}

/// Tops the bit buffer up; stops in front of markers.
fn fill(c: &Cur, s: &mut State) {
    while s.n <= 48 {
        let Some(b) = c.u8(s.p) else { return };
        if b == 0xff {
            if c.u8(s.p + 1) != Some(0) {
                return;
            }
            s.p += 1;
        }
        s.p += 1;
        s.bits = s.bits << 8 | b as u64;
        s.n += 8;
    }
}

fn symbol(c: &Cur, s: &mut State, h: &Huffman) -> Result<u8, Broken> {
    if s.n < 16 {
        fill(c, s);
    }
    // Missing bits in front of a marker count as ones, like the padding.
    let peek = |n: u32| -> i32 {
        let v = if s.n >= n { s.bits >> (s.n - n) } else { s.bits << (n - s.n) | ((1 << (n - s.n)) - 1) };
        (v & ((1 << n) - 1)) as i32
    };
    let (len, sym) = h.fast[peek(9) as usize];
    let (len, sym) = if len > 0 {
        (len as u32, sym)
    } else {
        let len = (10..=16).find(|&l| peek(l) <= h.max[l as usize]).ok_or(Broken)?;
        (len, *h.symbols.get((peek(len) + h.delta[len as usize]) as usize).ok_or(Broken)?)
    };
    if len > s.n {
        return Err(Broken);
    }
    s.n -= len;
    Ok(sym)
}

fn bits(c: &Cur, s: &mut State, n: u32) -> Result<i32, Broken> {
    if n == 0 {
        return Ok(0);
    }
    if s.n < n {
        fill(c, s);
    }
    if s.n < n {
        return Err(Broken);
    }
    s.n -= n;
    let v = (s.bits >> s.n & ((1 << n) - 1)) as i32;
    Ok(if v < 1 << (n - 1) { v - (1 << n) + 1 } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_whole_pictures() {
        // Any baseline JPEG in the corpus must decode to its exact end.
        let Some(dir) = std::env::var_os("SALVOR_CORPUS") else { return };
        let b = std::fs::read(std::path::Path::new(&dir).join("photo exif.jpg")).unwrap();
        assert_eq!(decodes(&b), Some(true));
        let mut bad = b.clone();
        bad.drain(100_000..104_096);
        assert_eq!(decodes(&bad), Some(false));
    }
}
