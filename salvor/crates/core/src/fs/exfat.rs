use super::{ExtentBuilder, FsScan, Volume};
use crate::model::{Ctrl, Extent, FoundFile, FsKind, Origin};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{le16, le32, le64, unix_time};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    pub start: u64,
    pub size: u64,
    pub cluster: u64,
    fat: u64,
    data: u64,
    clusters: u32,
    root: u32,
}

impl Geometry {
    pub fn parse(b: &[u8], start: u64) -> Option<Self> {
        if b.len() < 512 || &b[3..11] != b"EXFAT   " || b[510..512] != [0x55, 0xaa] {
            return None;
        }
        let (ss, sc) = (b[108], b[109]);
        if !(9..=12).contains(&ss) || sc > 25 - ss {
            return None;
        }
        let sector = 1u64 << ss;
        let g = Geometry {
            start,
            size: le64(b, 72).checked_mul(sector).filter(|&s| s > 0 && s < 1 << 60)?,
            cluster: sector << sc,
            fat: start + le32(b, 80) as u64 * sector,
            data: start + le32(b, 88) as u64 * sector,
            clusters: le32(b, 92),
            root: le32(b, 96),
        };
        g.valid(g.root).then_some(g)
    }

    pub fn volume(&self) -> Volume {
        Volume { kind: FsKind::ExFat, start: self.start, size: self.size, cluster: self.cluster, label: String::new() }
    }

    pub fn verify(&self, src: &Source) -> bool {
        let mut b = [0; 4];
        src.read_at(self.fat, &mut b);
        b == [0xf8, 0xff, 0xff, 0xff]
    }

    fn valid(&self, c: u32) -> bool {
        c >= 2 && c - 2 < self.clusters
    }

    fn at(&self, c: u32) -> u64 {
        self.data + (c as u64 - 2) * self.cluster
    }

    fn chain(&self, src: &Source, first: u32, max: usize) -> Vec<u32> {
        let mut out = Vec::new();
        let mut c = first;
        let mut page = (u64::MAX, vec![0u8; 4096]);
        while self.valid(c) && out.len() < max {
            out.push(c);
            let off = c as u64 * 4;
            if page.0 != off / 4096 {
                page.0 = off / 4096;
                src.read_at(self.fat + page.0 * 4096, &mut page.1);
            }
            c = le32(&page.1, (off % 4096) as usize);
        }
        out
    }
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    deleted: bool,
    dir: bool,
    contiguous: bool,
    cluster: u32,
    size: u64,
    mtime: Option<i64>,
}

fn time(v: u32) -> Option<i64> {
    let (d, t) = ((v >> 16) as i64, (v & 0xffff) as i64);
    unix_time(1980 + (d >> 9), d >> 5 & 15, d & 31, t >> 11, t >> 5 & 63, (t & 31) * 2)
}

/// Parses the entry set at the start of `b`; returns it and its length in slots.
fn parse_set(b: &[u8]) -> Option<(Entry, usize)> {
    let kind = |i: usize| b.get(i * 32).map(|k| k | 0x80);
    if kind(0) != Some(0x85) || kind(1) != Some(0xc0) {
        return None;
    }
    let slots = b[1] as usize + 1;
    if !(3..=19).contains(&slots) || b.len() < slots * 32 {
        return None;
    }
    let deleted = b[0] & 0x80 == 0;
    // The checksum was computed while the entries were in use.
    let mut sum = 0u16;
    for (i, &x) in b[..slots * 32].iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        let x = if i % 32 == 0 { x | 0x80 } else { x };
        sum = sum.rotate_right(1).wrapping_add(x as u16);
    }
    if sum != le16(b, 2) {
        return None;
    }
    let s = &b[32..64];
    let mut u: Vec<u16> = Vec::new();
    for i in 2..slots {
        if kind(i) == Some(0xc1) {
            u.extend(b[i * 32 + 2..i * 32 + 32].chunks_exact(2).map(|c| le16(c, 0)));
        }
    }
    u.truncate(s[3] as usize);
    Some((
        Entry {
            name: String::from_utf16_lossy(&u),
            deleted,
            dir: le16(b, 4) & 0x10 != 0,
            contiguous: s[1] & 2 != 0,
            cluster: le32(s, 20),
            size: le64(s, 24),
            mtime: time(le32(b, 12)),
        },
        slots,
    ))
}

fn parse_dir(b: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut p = 0;
    while p + 32 <= b.len() {
        match parse_set(&b[p..]) {
            Some((e, n)) => {
                out.push(e);
                p += n * 32;
            }
            None => p += 32,
        }
    }
    out
}

/// Sector containing the start of a file entry set.
pub fn looks_like_dir(b: &[u8]) -> bool {
    (0..b.len() / 32 - 1).any(|i| {
        let e = &b[i * 32..];
        e[0] | 0x80 == 0x85 && e[32] | 0x80 == 0xc0 && (2..=18).contains(&e[1]) && e[6..8] == [0, 0] && e[33] & !3 == 0
    })
}

fn extents(g: &Geometry, src: &Source, e: &Entry, alloc: Option<&RangeSet>) -> Vec<Extent> {
    let mut b = ExtentBuilder::new(e.size);
    if !g.valid(e.cluster) {
        return b.out;
    }
    if e.contiguous {
        let max = (g.clusters - (e.cluster - 2)) as u64 * g.cluster;
        b.push(g.at(e.cluster), max.min(e.size));
    } else if !e.deleted && alloc.is_some() {
        for c in g.chain(src, e.cluster, e.size.div_ceil(g.cluster).min(g.clusters as u64) as usize) {
            b.push(g.at(c), g.cluster);
        }
    } else {
        // Fragmented when deleted. exFAT leaves the chain in place, so follow
        // it as far as it goes and assume adjacent clusters for the rest.
        let need = e.size.div_ceil(g.cluster).min(g.clusters as u64) as usize;
        let chain = if alloc.is_some() { g.chain(src, e.cluster, need) } else { vec![e.cluster] };
        let mut last = e.cluster;
        for &c in &chain {
            b.push(g.at(c), g.cluster);
            last = c;
        }
        while !b.done() && g.valid(last + 1) {
            last += 1;
            if alloc.is_none_or(|a| !a.contains(g.at(last))) {
                b.push(g.at(last), g.cluster);
            }
        }
    }
    b.out
}

fn read_dir(src: &Source, g: &Geometry, ex: &[Extent]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in ex {
        if out.len() > 64 << 20 {
            break;
        }
        let mut b = vec![0; e.len.next_multiple_of(g.cluster).min(64 << 20) as usize];
        src.read_at(e.offset, &mut b);
        out.extend(b);
    }
    out
}

pub fn scan(src: &Source, g: &Geometry, ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let root: Vec<Extent> =
        g.chain(src, g.root, 4096).into_iter().map(|c| Extent { offset: g.at(c), len: g.cluster }).collect();
    let data = read_dir(src, g, &root);
    // Allocation bitmap entry.
    let bitmap = data.chunks_exact(32).find(|e| e[0] == 0x81 && e[1] & 1 == 0 && g.valid(le32(e, 20)));
    if let Some(e) = bitmap {
        let mut b = vec![0; (g.clusters as u64).div_ceil(8).min(le64(e, 24)).min(src.size) as usize];
        src.read_at(g.at(le32(e, 20)), &mut b);
        let mut set = RangeSet::default();
        set.push(g.start, g.data - g.start);
        super::ntfs::push_bits(&b, &mut 0, g.clusters as u64, g.data, g.cluster, &mut set);
        set.normalize();
        out.allocated = Some(set);
    }
    let mut seen = HashSet::from([g.root]);
    root.iter().for_each(|e| out.handled.push(e.offset, e.len));
    let mut todo = vec![(data, String::new(), false)];
    while let Some((data, path, gone)) = todo.pop() {
        if ctrl.should_stop() {
            break;
        }
        for mut e in parse_dir(&data) {
            e.deleted |= gone;
            let ex = extents(g, src, &e, out.allocated.as_ref());
            if ex.is_empty() {
                continue;
            }
            if e.dir {
                if seen.insert(e.cluster) {
                    ex.iter().for_each(|x| out.handled.push(x.offset, x.len.next_multiple_of(g.cluster)));
                    let sub = if path.is_empty() { e.name } else { format!("{path}/{}", e.name) };
                    todo.push((read_dir(src, g, &ex), sub, e.deleted));
                }
                continue;
            }
            let origin = if e.deleted { Origin::Deleted(FsKind::ExFat) } else { Origin::Existing(FsKind::ExFat) };
            let mut f = FoundFile::new(e.name, path.clone(), e.size, ex, origin);
            f.modified = e.mtime;
            out.files.push(f);
        }
    }
    out.handled.normalize();
    out
}

/// Entry sets found by a raw sweep. Unlike FAT, folders carry no own cluster
/// number, so they are linked by the clusters their parents point to.
pub fn resolve_lost(src: &Source, hits: &[u64], geos: &[Geometry], ctrl: &Ctrl) -> Vec<FoundFile> {
    let mut out = Vec::new();
    let mut used = HashSet::new();
    for g in geos {
        let mut clusters: Vec<u32> = hits
            .iter()
            .filter(|&&h| h >= g.data && h < g.data + g.clusters as u64 * g.cluster)
            .map(|h| ((h - g.data) / g.cluster) as u32 + 2)
            .collect();
        clusters.dedup();
        clusters.retain(|&c| used.insert(g.at(c)));
        let mut found: Vec<(u32, Entry)> = Vec::new();
        for c in clusters {
            if ctrl.should_stop() {
                return out;
            }
            let mut b = vec![0; g.cluster as usize];
            src.read_at(g.at(c), &mut b);
            found.extend(parse_dir(&b).into_iter().map(|e| (c, e)));
        }
        // Cluster of a folder's content -> (name, cluster holding its entry)
        let mut owner: HashMap<u32, (String, u32)> = HashMap::new();
        for (c, e) in found.iter().filter(|(_, e)| e.dir) {
            for k in 0..e.size.div_ceil(g.cluster).clamp(1, 1024) as u32 {
                owner.entry(e.cluster.saturating_add(k)).or_insert((e.name.clone(), *c));
            }
        }
        let path = |mut c: u32| -> String {
            let mut parts = Vec::new();
            while let Some((n, up)) = owner.get(&c).filter(|_| parts.len() < 64) {
                parts.push(n.as_str());
                c = *up;
            }
            parts.reverse();
            parts.join("/")
        };
        for (c, e) in found.iter().filter(|(_, e)| !e.dir) {
            let ex = extents(g, src, e, None);
            if ex.is_empty() {
                continue;
            }
            let mut f = FoundFile::new(e.name.clone(), path(*c), e.size, ex, Origin::Lost(FsKind::ExFat));
            f.modified = e.mtime;
            out.push(f);
        }
    }
    out
}
