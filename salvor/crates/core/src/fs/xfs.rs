//! XFS. Deleting a file clears the mode and size in its inode but leaves the
//! block list, and in the folder only half of the inode number is overwritten.
//! Older copies of inodes, with their sizes, are found in the log.

use super::{fit_size, ExtentBuilder, FsScan, Tree, Volume};
use crate::model::{Ctrl, Extent, FoundFile, FsKind, Origin, SPARSE};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{be16, be32, be64, le16, le32, le64};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Super {
    pub start: u64,
    pub sector: u64,
    bs: u64,
    blocks: u64,
    ag_blocks: u64,
    ags: u64,
    inode_size: usize,
    inop_log: u32,
    ag_log: u32,
    dir_block: u64,
    root: u64,
    log_block: u64,
    log_blocks: u64,
    v5: bool,
    ftype: bool,
    label: String,
}

impl Super {
    pub fn parse(b: &[u8], start: u64) -> Option<Super> {
        if b.len() < 512 || &b[..4] != b"XFSB" {
            return None;
        }
        let version = be16(b, 100);
        let v5 = version & 15 == 5;
        let s = Super {
            start,
            sector: be16(b, 102) as u64,
            bs: be32(b, 4) as u64,
            blocks: be64(b, 8),
            ag_blocks: be32(b, 84) as u64,
            ags: be32(b, 88) as u64,
            inode_size: be16(b, 104) as usize,
            inop_log: b[123] as u32,
            ag_log: b[124] as u32,
            dir_block: (be32(b, 4) as u64) << b[192].min(8),
            root: be64(b, 56),
            log_block: be64(b, 48),
            log_blocks: be32(b, 96) as u64,
            v5,
            ftype: if v5 { be32(b, 216) & 1 != 0 } else { version & 0x8000 != 0 && be32(b, 200) & 0x200 != 0 },
            label: String::from_utf8_lossy(&b[108..120]).trim_end_matches('\0').to_string(),
        };
        let ok = matches!(version & 15, 4 | 5)
            && s.bs.is_power_of_two()
            && (512..=65536).contains(&s.bs)
            && s.sector.is_power_of_two()
            && (512..=32768).contains(&s.sector)
            && s.inode_size.is_power_of_two()
            && (256..=2048).contains(&s.inode_size)
            && s.inode_size as u64 <= s.bs
            && s.bs / s.inode_size as u64 == 1u64.checked_shl(s.inop_log)?
            && s.dir_block <= 65536
            && (16..1 << 31).contains(&s.ag_blocks)
            && s.ag_log < 32
            && s.ag_blocks <= 1 << s.ag_log
            && (1..1 << 26).contains(&s.ags)
            && s.blocks > (s.ags - 1) * s.ag_blocks
            && s.blocks <= s.ags * s.ag_blocks
            && s.blocks.checked_mul(s.bs).is_some_and(|n| n < 1 << 60);
        ok.then_some(s)
    }

    pub fn volume(&self) -> Volume {
        Volume { kind: FsKind::Xfs, start: self.start, size: self.blocks * self.bs, cluster: self.bs, label: self.label.clone() }
    }

    pub fn moved(&self, start: u64) -> Super {
        Super { start, ..self.clone() }
    }

    pub fn group_bytes(&self) -> u64 {
        self.ag_blocks * self.bs
    }

    pub fn verify(&self, src: &Source) -> bool {
        // Any group header will do: a format may have hit the first one.
        (0..self.ags.min(16)).any(|g| {
            let mut b = vec![0; 512];
            src.read_at(self.start + g * self.group_bytes() + self.sector, &mut b);
            &b[..4] == b"XAGF" && be32(&b, 8) as u64 == g
        })
    }

    /// Absolute offset of a filesystem block number (group in the high bits).
    fn at(&self, n: u64) -> Option<u64> {
        let (ag, b) = (n >> self.ag_log, n & ((1 << self.ag_log) - 1));
        (ag < self.ags && b < self.ag_blocks && ag * self.ag_blocks + b < self.blocks)
            .then(|| self.start + (ag * self.ag_blocks + b) * self.bs)
    }

    fn inode_at(&self, ino: u64) -> Option<u64> {
        let slot = ino & ((1 << self.inop_log) - 1);
        Some(self.at(ino >> self.inop_log)? + slot * self.inode_size as u64)
    }

    /// Inode number for a position on the disk.
    fn number(&self, pos: u64) -> Option<u64> {
        let p = pos.checked_sub(self.start)?;
        if p % self.inode_size as u64 != 0 || p >= self.blocks * self.bs {
            return None;
        }
        let (ag, rest) = (p / self.group_bytes(), p % self.group_bytes());
        Some((ag << self.ag_log | rest / self.bs) << self.inop_log | rest % self.bs / self.inode_size as u64)
    }

    fn read(&self, src: &Source, at: u64, n: usize) -> Vec<u8> {
        let mut b = vec![0; n];
        src.read_at(at, &mut b);
        b
    }
}

/// Inode, folder block or block-list node: whatever helps after the sweep.
pub fn looks_like_meta(b: &[u8]) -> bool {
    match b.get(..4) {
        Some(b"XDB3" | b"XDD3" | b"BMA3") => true,
        Some(m) if &m[..2] == b"IN" => b.len() >= 176 && (1..=3).contains(&b[4]) && b[5] <= 3,
        _ => false,
    }
}

#[derive(Clone, Debug)]
struct Inode {
    mode: u16,
    format: u8,
    size: u64,
    mtime: i64,
    extents: u64,
    links: u32,
    generation: u32,
    fork: Vec<u8>,
}

impl Inode {
    fn parse(sb: &Super, b: &[u8], ino: u64) -> Option<Inode> {
        if &b[..2] != b"IN" || !(1..=3).contains(&b[4]) || b[4] == 3 && be64(b, 152) != ino {
            return None;
        }
        let v3 = b[4] == 3;
        let start = if v3 { 176 } else { 100 };
        // The attribute fork takes the end of the inode.
        let room = b.len() - start;
        let fork = if b[82] > 0 { (b[82] as usize * 8).min(room) } else { room };
        let big_time = v3 && be64(b, 120) & 8 != 0;
        let mtime = if big_time { (be64(b, 40) / 1_000_000_000) as i64 - (1 << 31) } else { be32(b, 40) as i32 as i64 };
        let many = v3 && be64(b, 120) & 16 != 0;
        Some(Inode {
            mode: be16(b, 2),
            format: b[5],
            size: be64(b, 56),
            mtime,
            extents: if many { be64(b, 24) } else { be32(b, 76) as u64 },
            links: be32(b, 16),
            generation: be32(b, 92),
            fork: b[start..start + fork].to_vec(),
        })
        .filter(|i| i.size < 1 << 62 && fork >= 6 && sb.inode_size == b.len())
    }
    fn blank() -> Inode {
        Inode { mode: 0, format: 0, size: 0, mtime: 0, extents: 0, links: 0, generation: 0, fork: Vec::new() }
    }
    fn is_dir(&self) -> bool {
        self.mode >> 12 == 4
    }
    fn is_file(&self) -> bool {
        self.mode >> 12 == 8
    }
}

/// (first file block, disk block or SPARSE, count)
type Runs = Vec<(u64, u64, u64)>;

/// Extent records up to the first implausible one.
fn records(sb: &Super, b: &[u8], max: u64) -> Runs {
    let mut out: Runs = Vec::new();
    for r in b.chunks_exact(16).take(max.min(1 << 16) as usize) {
        let (hi, lo) = (be64(r, 0), be64(r, 8));
        let log = hi >> 9 & ((1 << 54) - 1);
        let phys = (hi & 0x1ff) << 43 | lo >> 21;
        let n = lo & 0x1f_ffff;
        let next = out.last().map_or(0, |l| l.0 + l.2);
        if n == 0 || log < next || log > 1 << 45 || sb.at(phys).is_none() || sb.at(phys + n - 1).is_none() {
            break;
        }
        // The top bit marks reserved space that was never written.
        out.push((log, if hi >> 63 != 0 { SPARSE } else { phys }, n));
    }
    out
}

struct Ctx<'a> {
    src: &'a Source,
    sb: &'a Super,
    /// Block-list leaves found by the sweep, by owner.
    lists: HashMap<u64, Vec<u64>>,
}

impl Ctx<'_> {
    /// Records below a block-list node, `count` or all that look right.
    fn walk(&self, b: &[u8], root: bool, depth: u32, runs: &mut Runs) -> Option<()> {
        let head = if root { 4 } else if &b[..4] == b"BMA3" { 72 } else if &b[..4] == b"BMAP" { 24 } else { return None };
        let (level, n) = if root { (be16(b, 0), be16(b, 2)) } else { (be16(b, 4), be16(b, 6)) };
        if level == 0 {
            runs.extend(records(self.sb, &b[head..], n as u64));
            return Some(());
        }
        let ptrs = head + (b.len() - head) / 16 * 8;
        if depth == 0 || n == 0 || ptrs + n as usize * 8 > b.len() {
            return None;
        }
        for i in 0..n as usize {
            let at = self.sb.at(be64(b, ptrs + i * 8))?;
            self.walk(&self.sb.read(self.src, at, self.sb.bs as usize), false, depth - 1, runs)?;
        }
        Some(())
    }

    fn runs(&self, ino: u64, i: &Inode, deleted: bool) -> Runs {
        let mut runs = Vec::new();
        match i.format {
            2 if deleted => {
                runs = records(self.sb, &i.fork, u64::MAX);
                // Long lists live in blocks of their own, which name their owner.
                for &at in self.lists.get(&ino).into_iter().flatten() {
                    runs.extend(records(self.sb, &self.sb.read(self.src, at, self.sb.bs as usize)[72..], u64::MAX));
                }
                runs.sort_unstable();
                let mut next = 0;
                runs.retain(|r| {
                    let ok = r.0 >= next;
                    if ok {
                        next = r.0 + r.2;
                    }
                    ok
                });
            }
            2 => runs = records(self.sb, &i.fork, i.extents),
            3 => {
                self.walk(&i.fork, true, 8, &mut runs);
            }
            _ => {}
        }
        runs
    }

    fn extents(&self, runs: &Runs, size: u64) -> Vec<Extent> {
        let mut b = ExtentBuilder::new(size);
        let mut next = 0;
        for &(log, phys, n) in runs {
            if log < next || b.done() {
                break;
            }
            b.push(SPARSE, (log - next).saturating_mul(self.sb.bs));
            b.push(if phys == SPARSE { SPARSE } else { self.sb.at(phys).unwrap_or(SPARSE) }, n * self.sb.bs);
            next = log + n;
        }
        b.push(SPARSE, u64::MAX);
        b.out
    }
}

#[derive(Debug, PartialEq)]
struct Entry {
    ino: u64,
    name: String,
    kind: u8,
    live: bool,
}

fn entry_name(b: &[u8]) -> Option<String> {
    let ok = !b.is_empty() && !b.iter().any(|&c| c < 32 || c == b'/');
    ok.then(|| String::from_utf8_lossy(b).into_owned())
}

/// Entries of a small folder kept inside its inode, then what deletions left behind it.
fn short_dir(sb: &Super, b: &[u8], size: usize, live: bool) -> Vec<Entry> {
    let mut out = Vec::new();
    let wide = b.len() > 1 && b[1] > 0;
    let w = if wide { 8 } else { 4 };
    let parse = |p: usize| -> Option<(Entry, usize)> {
        let n = *b.get(p)? as usize;
        let name = entry_name(b.get(p + 3..p + 3 + n)?)?;
        let mut q = p + 3 + n;
        let kind = if sb.ftype { *b.get(q)? } else { 0 };
        q += usize::from(sb.ftype);
        let raw = b.get(q..q + w)?;
        let ino = if wide { be64(raw, 0) } else { be32(raw, 0) as u64 };
        let ok = kind <= 8 && (kind > 0 || !sb.ftype) && ino > 0 && be16(b, p + 1) >= 0x30 && sb.inode_at(ino).is_some();
        ok.then_some((Entry { ino, name, kind, live: false }, q + w - p))
    };
    let mut p = 2 + w;
    let end = if live { size.min(b.len()) } else { 0 };
    while p < end {
        let Some((e, n)) = parse(p) else { break };
        out.push(Entry { live: true, ..e });
        p += n;
    }
    while p < b.len() {
        match parse(p) {
            Some((e, n)) => {
                out.push(e);
                p += n;
            }
            None => p += 1,
        }
    }
    out
}

/// Entries of a folder block. Every entry ends with its own offset, which
/// makes stale ones recognisable. `dir` completes half-overwritten numbers.
fn block_dir(sb: &Super, b: &[u8], dir: u64) -> Vec<Entry> {
    let mut out = Vec::new();
    let head = if sb.v5 { 64 } else { 16 };
    let mut end = b.len();
    if matches!(&b[..4], b"XDB3" | b"XD2B") {
        end = (end - 8).saturating_sub(be32(b, end - 8) as usize * 8);
    }
    let mut p = head;
    // End of the free area being looked through.
    let mut free = 0;
    while p + 16 <= end {
        let freed = be16(b, p) == 0xffff;
        if freed {
            free = free.max(p + be16(b, p + 2) as usize);
        }
        let n = b[p + 8] as usize;
        let len = (8 + 1 + n + usize::from(sb.ftype) + 2).next_multiple_of(8);
        let good = p + len <= end && {
            let tag = be16(b, p + len - 2) as usize;
            // Merging free areas rewrites the tag to the start of the merged one.
            tag == p || p < free && tag % 8 == 0 && (head..p).contains(&tag)
        };
        if let Some(name) = entry_name(&b[(p + 9).min(end)..(p + 9 + n).min(end)]).filter(|_| good) {
            let ino = if freed { dir >> 32 << 32 | be32(b, p + 4) as u64 } else { be64(b, p) };
            let kind = if sb.ftype { b[p + 9 + n] } else { 0 };
            if ino > 0 && kind <= 8 && sb.inode_at(ino).is_some() {
                out.push(Entry { ino, name, kind, live: p >= free });
                p += len;
                continue;
            }
        }
        p += 8;
    }
    out
}

/// Old inode versions from the log: number -> newest last.
fn read_log(src: &Source, sb: &Super) -> HashMap<u64, Vec<Inode>> {
    let mut out: HashMap<u64, Vec<(u64, Inode)>> = HashMap::new();
    let Some(at) = sb.at(sb.log_block).filter(|_| sb.log_block > 0) else { return HashMap::new() };
    let log = sb.read(src, at, (sb.log_blocks * sb.bs).min(2 << 30) as usize);
    let n = log.len() / 512;
    let sector = |i: usize| &log[i % n * 512..][..512];
    for i in 0..n {
        let h = sector(i);
        if be32(h, 0) != 0xfeed_babe || !(1..=2).contains(&be32(h, 8)) {
            continue;
        }
        let (len, lsn) = (be32(h, 12) as usize, be64(h, 16));
        let size = be32(h, 320) as usize;
        let heads = if be32(h, 8) == 2 && size > 32768 { size.div_ceil(32768).min(8) } else { 1 };
        if len == 0 || len > 256 << 10 {
            continue;
        }
        // The first word of each sector was moved to the header.
        let mut data = Vec::with_capacity(len + 512);
        for k in 0..len.div_ceil(512) {
            let mut s = sector(i + heads + k).to_vec();
            let from = if k / 64 == 0 { 44 } else { 4 };
            if k / 64 < heads {
                s[..4].copy_from_slice(&sector(i + k / 64)[from + k % 64 * 4..][..4]);
            }
            data.extend(s);
        }
        let mut p = 0;
        // Inode number and changed fields announced by the previous region.
        let mut item: Option<(u64, u32)> = None;
        while p + 12 <= len {
            let n = be32(&data, p + 4) as usize;
            let body = p + 12;
            if data[p + 8] != 0x69 && data[p + 8] != 0xaa && n > 0 || body + n > len {
                break;
            }
            let r = &data[body..body + n];
            p = body + n;
            if n >= 56 && le16(r, 0) == 0x123b {
                item = Some((le64(r, 16), le32(r, 4)));
            } else if let Some((ino, fields)) = item.take().filter(|_| n >= 96 && &r[..2] == b"NI") {
                // Data fork logged as local data (2), extents (4) or tree root (8).
                let fork = if fields & 14 != 0 && p + 12 <= len {
                    let m = be32(&data, p + 4) as usize;
                    data.get(p + 12..p + 12 + m).filter(|_| p + 12 + m <= len).unwrap_or_default().to_vec()
                } else {
                    Vec::new()
                };
                let v3 = r[4] == 3 && n >= 176;
                let big_time = v3 && le64(r, 120) & 8 != 0;
                let many = v3 && le64(r, 120) & 16 != 0;
                let old = Inode {
                    mode: le16(r, 2),
                    format: r[5],
                    size: le64(r, 56),
                    // Timestamps are swapped like the rest, as one 64-bit number.
                    mtime: if big_time { (le64(r, 40) / 1_000_000_000) as i64 - (1 << 31) } else { le32(r, 40) as i32 as i64 },
                    extents: if many { le64(r, 24) } else { le32(r, 76) as u64 },
                    links: le32(r, 16),
                    generation: le32(r, 92),
                    fork,
                };
                if old.mode != 0 {
                    out.entry(ino).or_default().push((lsn, old));
                }
            }
        }
    }
    out.into_iter()
        .map(|(k, mut v)| {
            v.sort_by_key(|x| x.0);
            (k, v.into_iter().map(|x| x.1).collect())
        })
        .collect()
}

/// Leaf records of a per-group tree, `width` bytes each.
fn short_tree(src: &Source, sb: &Super, ag: u64, root: u32, magic: [&[u8; 4]; 2], width: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut todo = vec![root as u64];
    let mut seen = HashSet::new();
    while let Some(n) = todo.pop() {
        if n >= sb.ag_blocks || !seen.insert(n) {
            continue;
        }
        let b = sb.read(src, sb.start + (ag * sb.ag_blocks + n) * sb.bs, sb.bs as usize);
        if !magic.iter().any(|m| m[..] == b[..4]) {
            continue;
        }
        let head = if sb.v5 { 56 } else { 16 };
        let (level, n) = (be16(&b, 4), be16(&b, 6) as usize);
        if level == 0 {
            out.extend(b[head..].chunks_exact(width).take(n).map(<[u8]>::to_vec));
        } else {
            // Free space keys have two words, inode keys one.
            let key = if width == 8 { 8 } else { 4 };
            let ptrs = head + (b.len() - head) / (key + 4) * key;
            todo.extend((0..n).filter_map(|i| b.get(ptrs + i * 4..ptrs + i * 4 + 4)).map(|p| be32(p, 0) as u64));
        }
    }
    out
}

pub fn scan(src: &Source, sb: &Super, loose: &[u64], ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let mut free = RangeSet::default();
    let mut live: BTreeSet<u64> = BTreeSet::new();
    let mut numbers: BTreeSet<u64> = BTreeSet::new();
    let mut readable = 0;
    for ag in 0..sb.ags {
        if ctrl.should_stop() {
            return out;
        }
        let base = sb.start + ag * sb.group_bytes();
        let b = sb.read(src, base + sb.sector, 1024.max(2 * sb.sector as usize));
        if &b[..4] == b"XAGF" {
            readable += 1;
            for r in short_tree(src, sb, ag, be32(&b, 16), [b"ABTB", b"AB3B"], 8) {
                free.push(base + be32(&r, 0) as u64 * sb.bs, be32(&r, 4) as u64 * sb.bs);
            }
        }
        let b = &b[sb.sector as usize..];
        if &b[..4] == b"XAGI" {
            for r in short_tree(src, sb, ag, be32(b, 20), [b"IABT", b"IAB3"], 16) {
                for k in 0..64 {
                    let ino = (ag << (sb.ag_log + sb.inop_log)) + be32(&r, 0) as u64 + k;
                    numbers.insert(ino);
                    if be64(&r, 8) >> k & 1 == 0 {
                        live.insert(ino);
                    }
                }
            }
        }
    }
    free.normalize();
    // Used is what is not free; without all group headers it is not known.
    if readable == sb.ags {
        let mut alloc = RangeSet::default();
        let mut p = sb.start;
        for (s, e) in free.iter().chain([(sb.start + sb.blocks * sb.bs, 0)]) {
            alloc.push(p, s.saturating_sub(p));
            p = e.max(p);
        }
        alloc.normalize();
        out.allocated = Some(alloc);
    }

    let log = read_log(src, sb);
    let mut ctx = Ctx { src, sb, lists: HashMap::new() };
    let mut blocks: Vec<(u64, u64)> = Vec::new();
    for &at in loose.iter().filter(|&&p| p >= sb.start && p < sb.start + sb.blocks * sb.bs) {
        let b = sb.read(src, at, 176);
        match &b[..4] {
            b"BMA3" if be16(&b, 4) == 0 => ctx.lists.entry(be64(&b, 56)).or_default().push(at),
            b"XDB3" | b"XDD3" => blocks.push((at, be64(&b, 40))),
            _ => numbers.extend(sb.number(at).filter(|_| &b[..2] == b"IN")),
        }
    }
    numbers.extend(log.keys());
    numbers.insert(sb.root);

    let mut inodes: BTreeMap<u64, Inode> = BTreeMap::new();
    let load = |ino: u64| Inode::parse(sb, &sb.read(src, sb.inode_at(ino)?, sb.inode_size), ino);
    let mut live_names: HashMap<u64, (String, u64)> = HashMap::new();
    let mut old_names: HashMap<u64, Vec<(String, u64)>> = HashMap::new();
    let mut folders: HashSet<u64> = HashSet::new();
    let mut done: HashSet<u64> = HashSet::new();
    let mut todo: Vec<u64> = numbers.into_iter().collect();
    let mut seen: HashSet<u64> = todo.iter().copied().collect();
    // Following names to inodes may turn up further folders.
    while !todo.is_empty() || !blocks.is_empty() {
        let mut found: Vec<(u64, Entry)> = Vec::new();
        let read_block = |at: u64, dir: u64| {
            let b = sb.read(src, at, sb.dir_block as usize);
            let ok = matches!(&b[..4], b"XDB3" | b"XDD3") && be64(&b, 40) == dir || matches!(&b[..4], b"XD2B" | b"XD2D");
            if ok { block_dir(sb, &b, dir) } else { Vec::new() }
        };
        for ino in std::mem::take(&mut todo) {
            // The inode itself may be gone while the log still has a copy.
            let Some(i) = load(ino).or_else(|| log.contains_key(&ino).then(Inode::blank)) else { continue };
            let is_live = live.contains(&ino) && i.mode != 0;
            let mut look = |i: &Inode, now: bool| {
                if i.is_file() {
                    return;
                }
                if i.format == 1 || !now {
                    found.extend(short_dir(sb, &i.fork, i.size as usize, now).into_iter().map(|e| (ino, e)));
                }
                for (log, phys, n) in ctx.runs(ino, i, !now) {
                    for k in 0..n.min(1 << 16) {
                        // Folder data is limited to the first 32 GiB; an index follows.
                        let Some(at) = sb.at(phys + k).filter(|_| phys != SPARSE && (log + k) * sb.bs < 32 << 30) else { break };
                        if (log + k) * sb.bs % sb.dir_block == 0 && done.insert(at) {
                            found.extend(read_block(at, ino).into_iter().map(|e| (ino, Entry { live: e.live && now, ..e })));
                        }
                    }
                }
            };
            if is_live {
                look(&i, true);
            } else if !i.is_file() {
                look(&i, false);
            }
            for old in log.get(&ino).into_iter().flatten().rev().filter(|o| o.is_dir()) {
                look(old, false);
            }
            inodes.insert(ino, i);
        }
        for (at, dir) in std::mem::take(&mut blocks) {
            if done.insert(at) {
                found.extend(read_block(at, dir).into_iter().map(|e| (dir, Entry { live: false, ..e })));
            }
        }
        for (dir, e) in found {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if e.kind == 2 {
                folders.insert(e.ino);
            }
            if seen.insert(e.ino) {
                todo.push(e.ino);
            }
            if e.live {
                live_names.entry(e.ino).or_insert((e.name, dir));
            } else {
                old_names.entry(e.ino).or_default().push((e.name, dir));
            }
        }
    }
    // Numbers are reused: a name still in use is not that of the deleted file.
    let old_names: HashMap<u64, (String, u64)> = old_names
        .into_iter()
        .filter_map(|(ino, v)| Some((ino, v.into_iter().find(|n| live_names.get(&ino) != Some(n))?)))
        .collect();
    let mut tree = Tree::default();
    let current = live_names.iter().filter(|(n, _)| live.contains(n) && inodes.get(n).is_some_and(Inode::is_dir));
    for (ino, (name, parent)) in old_names.iter().chain(current) {
        tree.dirs.insert(*ino, (name.clone(), *parent));
    }
    let name_of = |ino: u64, now: bool| {
        let (a, b) = if now { (&live_names, &old_names) } else { (&old_names, &live_names) };
        match a.get(&ino).or(b.get(&ino).filter(|_| now)) {
            Some((n, p)) => (n.clone(), tree.path(*p, sb.root)),
            None => (format!("inode_{ino}"), "Name unknown".to_string()),
        }
    };
    let mut known: HashSet<u64> = HashSet::new();
    let mut emit = |ino: u64, runs: Runs, size: Option<u64>, i: &Inode, origin: Origin| {
        let full = runs.last().map_or(0, |r| (r.0 + r.2) * sb.bs);
        let size = size.filter(|&s| s > 0 && s <= full.saturating_add(1 << 40));
        if runs.iter().all(|r| r.1 == SPARSE) || full > 1 << 50 {
            return;
        }
        let (name, dir) = name_of(ino, matches!(origin, Origin::Existing(_)));
        let mut f = FoundFile::new(name, dir, size.unwrap_or(full), ctx.extents(&runs, size.unwrap_or(full)), origin);
        if size.is_none() {
            // A nameless inode may point anywhere, also at blocks of a folder.
            fit_size(src, &mut f, sb.bs);
        }
        f.modified = Some(i.mtime).filter(|&t| t > 0 && t < 1 << 34);
        out.files.push(f);
    };
    for (&ino, i) in &inodes {
        let is_live = live.contains(&ino) && i.mode != 0;
        let versions = log.get(&ino);
        if is_live {
            if i.is_file() {
                emit(ino, ctx.runs(ino, i, false), Some(i.size), i, Origin::Existing(FsKind::Xfs));
            }
            known.insert(ino);
        } else if i.is_file() && i.size > 0 {
            // Not cleared, so it was never deleted: a format came over it.
            let origin = if i.links > 0 { Origin::Lost(FsKind::Xfs) } else { Origin::Deleted(FsKind::Xfs) };
            emit(ino, ctx.runs(ino, i, i.links == 0), Some(i.size), i, origin);
            continue;
        } else if i.mode == 0 && !folders.contains(&ino) {
            let old = versions.and_then(|v| v.iter().rev().find(|o| o.is_file() && o.size > 0 && o.links > 0));
            let runs = ctx.runs(ino, i, true);
            // Without a name or an earlier version nothing says this was a file.
            if !runs.is_empty() && (old.is_some() || old_names.contains_key(&ino)) {
                let covers = |s: u64| s <= runs.last().map_or(0, |r| (r.0 + r.2) * sb.bs);
                emit(ino, runs.clone(), old.map(|o| o.size).filter(|&s| covers(s)), old.unwrap_or(i), Origin::Deleted(FsKind::Xfs));
                continue;
            }
        }
        // Reused or overwritten: the log may still know the previous file.
        let mut gens: HashSet<u32> = [i.generation].into_iter().filter(|_| is_live).collect();
        for o in versions.into_iter().flatten().rev().filter(|o| o.is_file() && o.size > 0 && o.links > 0) {
            if o.format == 2 && !o.fork.is_empty() && gens.insert(o.generation) {
                emit(ino, ctx.runs(ino, o, false), Some(o.size), o, Origin::Deleted(FsKind::Xfs));
            }
        }
    }
    out
}
