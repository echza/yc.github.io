use super::{ExtentBuilder, FsScan, Tree, Volume};
use crate::formats::header_matches;
use crate::model::{ext_of, Ctrl, Extent, FoundFile, FsKind, Origin};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{le16, le32, unix_time};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    pub start: u64,
    pub size: u64,
    pub cluster: u64,
    bits: u8,
    fat: u64,
    fat_len: u64,
    root: u64,
    root_len: u64,
    root_cluster: u32,
    /// Absolute offset of cluster 2.
    data: u64,
    clusters: u32,
}

impl Geometry {
    pub fn parse(b: &[u8], start: u64) -> Option<Self> {
        if b.len() < 512 || b[510..512] != [0x55, 0xaa] || !matches!(b[0], 0xeb | 0xe9) {
            return None;
        }
        let ss = le16(b, 11) as u64;
        let spc = b[13] as u64;
        let (reserved, fats, roots) = (le16(b, 14) as u64, b[16] as u64, le16(b, 17) as u64);
        if !matches!(ss, 512 | 1024 | 2048 | 4096)
            || !spc.is_power_of_two()
            || reserved == 0
            || !(1..=2).contains(&fats)
            || !(b[21] == 0xf0 || b[21] >= 0xf8)
        {
            return None;
        }
        let total = match le16(b, 19) {
            0 => le32(b, 32) as u64,
            n => n as u64,
        };
        let fat_secs = match le16(b, 22) {
            0 => le32(b, 36) as u64,
            n => n as u64,
        };
        let root_secs = (roots * 32).div_ceil(ss);
        let data = reserved + fats * fat_secs + root_secs;
        let clusters = total.checked_sub(data).filter(|_| fat_secs > 0)? / spc;
        let bits = match clusters {
            0 => return None,
            1..=4084 => 12,
            4085..=65524 => 16,
            _ => 32,
        };
        // Tiny FAT32 volumes are out of spec but common on test media.
        let bits = if le16(b, 22) == 0 { 32 } else { bits };
        Some(Geometry {
            start,
            size: total * ss,
            cluster: spc * ss,
            bits,
            fat: start + reserved * ss,
            fat_len: fat_secs * ss,
            root: start + (reserved + fats * fat_secs) * ss,
            root_len: roots * 32,
            root_cluster: if bits == 32 { le32(b, 44) } else { 0 },
            data: start + data * ss,
            clusters: clusters.min(0x0fff_fff0) as u32,
        })
    }

    pub fn volume(&self) -> Volume {
        Volume { kind: FsKind::Fat, start: self.start, size: self.size, cluster: self.cluster, label: String::new() }
    }

    /// The first FAT entry repeats the media descriptor.
    pub fn verify(&self, src: &Source) -> bool {
        let mut b = [0; 4];
        src.read_at(self.fat, &mut b);
        b[0] >= 0xf0 && b[1] == 0xff && (self.bits == 12 || b[2] == 0xff || self.bits == 16)
    }

    fn valid(&self, c: u32) -> bool {
        c >= 2 && c - 2 < self.clusters
    }

    fn at(&self, c: u32) -> u64 {
        self.data + (c as u64 - 2) * self.cluster
    }
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    deleted: bool,
    dir: bool,
    cluster: u32,
    size: u32,
    mtime: Option<i64>,
}

fn fat_time(date: u16, time: u16) -> Option<i64> {
    let (d, t) = (date as i64, time as i64);
    unix_time(1980 + (d >> 9), d >> 5 & 15, d & 31, t >> 11, t >> 5 & 63, (t & 31) * 2)
}

/// Deleting overwrites the first character of a short name. Cameras use fixed
/// prefixes, so for their files it can be told; otherwise it becomes `_`.
fn lost_first_char(raw: &[u8]) -> u8 {
    const PREFIXES: [&[u8]; 9] =
        [b"IMG_", b"DSC", b"MVI_", b"GOPR", b"DJI_", b"PICT", b"SAM_", b"CIMG", b"_MG_"];
    let digits = raw[4..8].iter().all(|b| b.is_ascii_digit());
    PREFIXES.iter().find(|p| digits && raw[1..].starts_with(&p[1..])).map_or(b'_', |p| p[0])
}

fn plausible_short(e: &[u8]) -> bool {
    let first = matches!(e[0], 0xe5 | 0x05) || e[0] > 0x20;
    first
        && e[1..11].iter().all(|&c| c >= 0x20 && !b"\"*+,/:;<=>?[\\]|.".contains(&c))
        && e[11] & 0xc0 == 0
        && (e[12] & !0x18) == 0
}

/// Parses raw directory data. Stops at the end marker or at the first garbage.
fn parse_dir(b: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut lfn: Vec<([u16; 13], u8)> = Vec::new();
    for e in b.chunks_exact(32) {
        if e[0] == 0 {
            break;
        }
        if e[11] == 0x0f {
            let mut u = [0u16; 13];
            for (i, o) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
                u[i] = le16(e, o);
            }
            if lfn.last().is_some_and(|l| l.1 != e[13]) {
                lfn.clear();
            }
            lfn.push((u, e[13]));
            continue;
        }
        let long = std::mem::take(&mut lfn);
        if matches!(&e[..11], b".          " | b"..         ") {
            continue;
        }
        if !plausible_short(e) {
            break;
        }
        if e[11] & 8 != 0 {
            continue;
        }
        let deleted = e[0] == 0xe5;
        let name = if long.is_empty() {
            let part = |r: &[u8], low: bool| -> String {
                let s: String = r.iter().map(|&c| if c < 0x80 { c as char } else { '_' }).collect();
                let s = s.trim_end().to_string();
                if low { s.to_lowercase() } else { s }
            };
            let mut raw = e[..11].to_vec();
            if deleted {
                raw[0] = lost_first_char(&raw);
            }
            let (n, x) = (part(&raw[..8], e[12] & 8 != 0), part(&raw[8..], e[12] & 16 != 0));
            if x.is_empty() { n } else { format!("{n}.{x}") }
        } else {
            // Stored last part first.
            let u: Vec<u16> = long.iter().rev().flat_map(|l| l.0).take_while(|&c| c != 0 && c != 0xffff).collect();
            String::from_utf16_lossy(&u)
        };
        out.push(Entry {
            name,
            deleted,
            dir: e[11] & 0x10 != 0,
            cluster: (le16(e, 20) as u32) << 16 | le16(e, 26) as u32,
            size: le32(e, 28),
            mtime: fat_time(le16(e, 24), le16(e, 22)),
        });
    }
    out
}

/// Sector that starts a subdirectory: `.` followed by `..`.
pub fn looks_like_dir(b: &[u8]) -> bool {
    b.len() >= 64
        && &b[..11] == b".          "
        && &b[32..43] == b"..         "
        && b[11] & 0x10 != 0
        && b[43] & 0x10 != 0
}

/// Sector from the middle of a directory. Large folders are fragmented, and
/// only their first cluster starts with `.` and `..`.
pub fn looks_like_entries(b: &[u8]) -> bool {
    if b.len() < 512 || b[0] <= 0x20 || b[0] == b'.' {
        return false;
    }
    let mut files = 0;
    let mut ended = false;
    for e in b[..512].chunks_exact(32) {
        if ended || e[0] == 0 {
            ended = true;
            if e != [0; 32] {
                return false;
            }
        } else if e[11] == 0x0f {
            if e[12] != 0 || e[26..28] != [0, 0] || (e[0] != 0xe5 && !matches!(e[0] & 0x3f, 1..=20)) {
                return false;
            }
        } else {
            if !plausible_short(e) || e[11] & 8 != 0 || fat_time(le16(e, 24), le16(e, 22)).is_none() {
                return false;
            }
            files += 1;
        }
    }
    files >= if ended { 1 } else { 4 }
}

struct Table {
    /// Next cluster for each cluster; 0 is free.
    next: Vec<u32>,
}

impl Table {
    fn read(src: &Source, g: &Geometry) -> Table {
        let n = g.clusters as usize + 2;
        let bytes = match g.bits {
            12 => n * 3 / 2 + 2,
            16 => n * 2,
            _ => n * 4,
        }
        .min(g.fat_len.min(src.size) as usize);
        let mut b = vec![0; bytes];
        src.read_at(g.fat, &mut b);
        let next = match g.bits {
            12 => (0..n.min(bytes.saturating_sub(1) * 2 / 3))
                .map(|i| {
                    let v = le16(&b, i * 3 / 2) as u32;
                    let v = if i & 1 == 1 { v >> 4 } else { v & 0xfff };
                    if v >= 0xff7 { u32::MAX } else { v }
                })
                .collect(),
            16 => b.chunks_exact(2).map(|x| le16(x, 0) as u32).map(|v| if v >= 0xfff7 { u32::MAX } else { v }).collect(),
            _ => b
                .chunks_exact(4)
                .map(|x| le32(x, 0) & 0x0fff_ffff)
                .map(|v| if v >= 0x0fff_fff7 { u32::MAX } else { v })
                .collect(),
        };
        Table { next }
    }

    fn free(&self, c: u32) -> bool {
        self.next.get(c as usize) == Some(&0)
    }

    fn chain(&self, g: &Geometry, mut c: u32, max: usize) -> Vec<u32> {
        let mut out = Vec::new();
        while g.valid(c) && out.len() < max {
            out.push(c);
            c = self.next.get(c as usize).copied().unwrap_or(0);
        }
        out
    }
}

/// Reads a directory starting at cluster `c` without chain information:
/// continues into following clusters while they still look like entries.
/// Returns the data, the number of clusters and whether the end was reached.
fn read_loose_dir(src: &Source, g: &Geometry, c: u32) -> (Vec<u8>, u32, bool) {
    let mut out = Vec::new();
    let mut n = 0;
    let mut ended = false;
    while !ended && g.valid(c + n) && n < 256 {
        let mut b = vec![0; g.cluster as usize];
        src.read_at(g.at(c + n), &mut b);
        if n > 0 && (b[0] == 0 || looks_like_dir(&b) || !b.chunks_exact(32).take(4).all(|e| e[0] == 0 || e[11] == 0x0f || plausible_short(e))) {
            break;
        }
        ended = b.chunks_exact(32).any(|e| e[0] == 0);
        out.extend(b);
        n += 1;
    }
    (out, n, ended)
}

/// Windows clears the upper half of the start cluster when deleting from
/// FAT32. Finds the half that puts matching content behind the entry.
fn repair_cluster(src: &Source, g: &Geometry, t: Option<&Table>, e: &Entry, parent: u32) -> u32 {
    if g.bits != 32 || e.cluster >> 16 != 0 || g.clusters <= 0xffff || e.size == 0 {
        return e.cluster;
    }
    let ext = ext_of(&e.name);
    let test = |c: u32| {
        let mut h = [0; 512];
        g.valid(c) && t.is_none_or(|t| t.free(c)) && {
            let n = src.read_at(g.at(c), &mut h);
            header_matches(&ext, &h[..n]) == Some(true)
        }
    };
    if test(e.cluster) || header_matches(&ext, &[0; 512]).is_none() {
        return e.cluster;
    }
    // Files usually live near their folder.
    let near = parent >> 16;
    let mut highs: Vec<u32> = (1..=g.clusters >> 16).collect();
    highs.sort_by_key(|h| h.abs_diff(near));
    highs.into_iter().map(|h| h << 16 | e.cluster).find(|&c| test(c)).unwrap_or(e.cluster)
}

fn deleted_extents(g: &Geometry, t: Option<&Table>, start: u32, size: u64) -> Vec<Extent> {
    let mut b = ExtentBuilder::new(size);
    // Overwritten from the start: report where it was, the check will tell.
    let reused = t.is_some_and(|t| !t.free(start));
    let mut c = start;
    while !b.done() && g.valid(c) {
        if reused || t.is_none_or(|t| t.free(c)) {
            b.push(g.at(c), g.cluster);
        }
        c += 1;
    }
    b.out
}

pub fn scan(src: &Source, g: &Geometry, ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let t = Table::read(src, g);
    let mut alloc = RangeSet::default();
    alloc.push(g.start, g.data - g.start);
    for c in 2..g.clusters + 2 {
        if !t.free(c) {
            alloc.push(g.at(c), g.cluster);
        }
    }
    alloc.normalize();
    out.allocated = Some(alloc);

    // (raw data, path, first cluster, folder is deleted)
    let root = if g.bits == 32 {
        read_chain(src, g, &t, g.root_cluster)
    } else {
        let mut b = vec![0; g.root_len as usize];
        src.read_at(g.root, &mut b);
        b
    };
    let mut todo = vec![(root, String::new(), g.root_cluster, false)];
    let mut seen = HashSet::new();
    while let Some((data, path, parent, gone)) = todo.pop() {
        if ctrl.should_stop() {
            break;
        }
        for e in parse_dir(&data) {
            let deleted = gone || e.deleted;
            let first = if deleted { repair_cluster(src, g, Some(&t), &e, parent) } else { e.cluster };
            if !g.valid(first) {
                continue;
            }
            if e.dir {
                if !seen.insert(first) {
                    continue;
                }
                let sub = if path.is_empty() { e.name.clone() } else { format!("{path}/{}", e.name) };
                let data = if deleted {
                    let (d, n, _) = read_loose_dir(src, g, first);
                    if !looks_like_dir(&d) {
                        continue;
                    }
                    out.handled.push(g.at(first), n as u64 * g.cluster);
                    d
                } else {
                    for c in t.chain(g, first, 65536) {
                        out.handled.push(g.at(c), g.cluster);
                    }
                    read_chain(src, g, &t, first)
                };
                todo.push((data, sub, first, deleted));
                continue;
            }
            if e.size == 0 {
                continue;
            }
            let (extents, origin) = if deleted {
                (deleted_extents(g, Some(&t), first, e.size as u64), Origin::Deleted(FsKind::Fat))
            } else {
                let mut b = ExtentBuilder::new(e.size as u64);
                for c in t.chain(g, first, (e.size as u64).div_ceil(g.cluster) as usize) {
                    b.push(g.at(c), g.cluster);
                }
                (b.out, Origin::Existing(FsKind::Fat))
            };
            if extents.is_empty() {
                continue;
            }
            let mut f = FoundFile::new(e.name, path.clone(), e.size as u64, extents, origin);
            f.modified = e.mtime;
            out.files.push(f);
        }
    }
    out.handled.normalize();
    out
}

fn read_chain(src: &Source, g: &Geometry, t: &Table, c: u32) -> Vec<u8> {
    let chain = t.chain(g, c, 65536.min((64 << 20) / g.cluster as usize));
    let mut b = vec![0; chain.len() * g.cluster as usize];
    for (part, c) in b.chunks_exact_mut(g.cluster as usize).zip(chain) {
        src.read_at(g.at(c), part);
    }
    b
}

/// Rebuilds folders of a formatted FAT volume from subdirectory clusters found
/// by a raw sweep. Each one names its own cluster number and its parent's, so
/// even the old cluster size and position can be derived from two of them.
///
/// `more` are positions of directory sectors without such a start.
pub fn resolve_lost(src: &Source, hits: &[u64], more: &[u64], current: &[Geometry], ctrl: &Ctrl) -> Vec<FoundFile> {
    let mut dirs: Vec<(u64, u32, u32)> = Vec::new();
    for &h in hits {
        let mut b = [0; 64];
        src.read_at(h, &mut b);
        let cl = |o: usize| (le16(&b, o + 20) as u32) << 16 | le16(&b, o + 26) as u32;
        if looks_like_dir(&b) && cl(0) >= 2 {
            dirs.push((h, cl(0), cl(32)));
        }
    }
    // (offset of cluster 2, cluster size)
    let mut geos: Vec<(u64, u64)> = current.iter().map(|g| (g.data, g.cluster)).collect();
    let mut votes: HashMap<(u64, u64), u32> = HashMap::new();
    for (i, a) in dirs.iter().enumerate().take(3000) {
        for b in dirs.iter().skip(i + 1).take(40) {
            let (dc, dp) = (b.1 as i64 - a.1 as i64, b.0 as i64 - a.0 as i64);
            if dc == 0 || dp % dc != 0 {
                continue;
            }
            let cs = dp / dc;
            if !(512..=262_144).contains(&cs) || !(cs as u64).is_power_of_two() {
                continue;
            }
            if let Some(base) = a.0.checked_sub((a.1 as u64 - 2) * cs as u64) {
                *votes.entry((base, cs as u64)).or_default() += 1;
            }
        }
    }
    let mut ranked: Vec<_> = votes.into_iter().filter(|v| v.1 >= 2 || dirs.len() < 4).collect();
    ranked.sort_by_key(|v| (std::cmp::Reverse(v.1), v.0));
    for (g, _) in ranked.into_iter().take(16) {
        if !geos.contains(&g) {
            geos.push(g);
        }
    }

    let mut out = Vec::new();
    let mut used = HashSet::new();
    for (data, cluster) in geos {
        let g = Geometry {
            start: data,
            size: src.size - data.min(src.size),
            cluster,
            bits: 32,
            fat: 0,
            fat_len: 0,
            root: 0,
            root_len: 0,
            root_cluster: 0,
            data,
            clusters: ((src.size - data.min(src.size)) / cluster).min(0x0fff_ffff) as u32,
        };
        let mine: Vec<_> =
            dirs.iter().filter(|d| g.valid(d.1) && g.at(d.1) == d.0 && !used.contains(&d.0)).copied().collect();
        used.extend(mine.iter().map(|d| d.0));
        let mut tree = Tree::default();
        let mut entries = Vec::new();
        let mut read = HashSet::new();
        // Folders whose end was not reached: (last cluster read, first cluster).
        let mut open: Vec<(u32, u32)> = Vec::new();
        // (cluster to read, folder it belongs to)
        let mut todo: Vec<(u32, Option<u32>)> = Vec::new();
        for &(_, c, parent) in &mine {
            // Parent 0 is the root. Names of first-level folders died with it.
            tree.dirs.insert(c as u64, (format!("Folder {c}"), parent as u64));
            todo.push((c, Some(c)));
        }
        let aligned = more.iter().filter(|&&h| h >= data && (h - data) % cluster == 0 && !used.contains(&h));
        todo.extend(aligned.map(|h| (((h - data) / cluster) as u32 + 2, None)).filter(|t| g.valid(t.0)));
        for (c, owner) in todo {
            if ctrl.should_stop() {
                return out;
            }
            if read.contains(&c) {
                continue;
            }
            // A loose piece most likely continues the closest unfinished folder before it.
            let before = open.iter().enumerate().filter(|(_, o)| o.0 < c).max_by_key(|(_, o)| o.0).map(|(i, _)| i);
            let owner = owner.or_else(|| before.map(|i| open.swap_remove(i).1));
            let (raw, n, ended) = read_loose_dir(src, &g, c);
            read.extend(c..c + n);
            used.extend((c..c + n).map(|c| g.at(c)));
            if let Some(o) = owner.filter(|_| !ended) {
                open.push((c + n - 1, o));
            }
            let dir = owner.unwrap_or(c);
            for e in parse_dir(&raw) {
                if e.dir {
                    tree.dirs.insert(e.cluster as u64, (e.name.clone(), dir as u64));
                } else {
                    entries.push((dir, e));
                }
            }
        }
        for (dir, e) in entries {
            let first = repair_cluster(src, &g, None, &e, dir);
            if e.size == 0 || !g.valid(first) {
                continue;
            }
            let extents = deleted_extents(&g, None, first, e.size as u64);
            let mut f = FoundFile::new(e.name, tree.path(dir as u64, 0), e.size as u64, extents, Origin::Lost(FsKind::Fat));
            f.modified = e.mtime;
            out.push(f);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_and_deleted_names() {
        let mut dir = Vec::new();
        for n in [b".          ", b"..         "] {
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(n);
            e[11] = 0x10;
            dir.extend(e);
        }
        assert!(looks_like_dir(&dir));
        let name: Vec<u16> = "Holiday photo 01.jpeg".encode_utf16().chain([0]).collect();
        let mut parts: Vec<Vec<u16>> = name.chunks(13).map(|c| c.to_vec()).collect();
        parts.iter_mut().for_each(|p| p.resize(13, 0xffff));
        for p in parts.iter().rev() {
            let mut e = [0u8; 32];
            e[0] = 0xe5;
            e[11] = 0x0f;
            e[13] = 0x77;
            for (i, o) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
                e[o..o + 2].copy_from_slice(&p[i].to_le_bytes());
            }
            dir.extend(e);
        }
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(b"\xe5OLIDA~1JPE");
        e[11] = 0x20;
        e[26] = 9;
        e[28] = 100;
        dir.extend(e);
        e[..11].copy_from_slice(b"\xe5EADME  TXT");
        dir.extend(e);
        let got = parse_dir(&dir);
        assert_eq!(got[0].name, "Holiday photo 01.jpeg");
        assert_eq!((got[0].cluster, got[0].size, got[0].deleted), (9, 100, true));
        assert_eq!(got[1].name, "_EADME.TXT");
        assert_eq!(lost_first_char(b"\xe5MG_0042JPG"), b'I');
        assert_eq!(lost_first_char(b"\xe5SC01234JPG"), b'D');
        assert_eq!(lost_first_char(b"\xe5MG_ABCDJPG"), b'_');
    }
}
