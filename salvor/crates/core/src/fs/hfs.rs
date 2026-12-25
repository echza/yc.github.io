//! HFS+ (Mac OS Extended). Names, sizes and block lists all sit together in
//! the records of the catalog tree. Deleting moves later records over the
//! removed one, so what survives is in slack space, unused nodes and the journal.

use super::{ExtentBuilder, FsScan, Tree, Volume};
use crate::model::{Ctrl, Extent, FoundFile, FsKind, Origin, SPARSE};
use crate::ranges::RangeSet;
use crate::source::{Data, FileData, Source};
use crate::util::{be16, be32, be64};
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

const ROOT: u64 = 2;
const MAC_EPOCH: i64 = 2_082_844_800;

#[derive(Clone, Debug, PartialEq)]
pub struct Super {
    pub start: u64,
    bs: u64,
    blocks: u64,
    bitmap: Fork,
    overflow: Fork,
    catalog: Fork,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Fork {
    size: u64,
    blocks: u64,
    runs: Vec<(u32, u32)>,
}

fn runs(b: &[u8]) -> Vec<(u32, u32)> {
    b.chunks_exact(8).take(8).map(|r| (be32(r, 0), be32(r, 4))).take_while(|r| r.1 > 0).collect()
}

impl Fork {
    fn parse(b: &[u8]) -> Fork {
        Fork { size: be64(b, 0), blocks: be32(b, 12) as u64, runs: runs(&b[16..80]) }
    }
}

impl Super {
    /// `b` is the volume header, `start` the beginning of the volume.
    pub fn parse(b: &[u8], start: u64) -> Option<Super> {
        if b.len() < 512 || !matches!(&b[..4], b"H+\0\x04" | b"HX\0\x05") {
            return None;
        }
        let s = Super {
            start,
            bs: be32(b, 40) as u64,
            blocks: be32(b, 44) as u64,
            bitmap: Fork::parse(&b[112..192]),
            overflow: Fork::parse(&b[192..272]),
            catalog: Fork::parse(&b[272..352]),
        };
        let ok = s.bs.is_power_of_two()
            && (512..=1 << 20).contains(&s.bs)
            && s.blocks > 8
            && !s.catalog.runs.is_empty()
            && s.catalog.runs.iter().all(|r| r.0 as u64 + r.1 as u64 <= s.blocks);
        ok.then_some(s)
    }

    pub fn volume(&self) -> Volume {
        Volume { kind: FsKind::Hfs, start: self.start, size: self.blocks * self.bs, cluster: self.bs, label: String::new() }
    }

    pub fn verify(&self, src: &Source) -> bool {
        self.header(src, &self.catalog).is_some()
    }

    fn extents(&self, runs: &[(u32, u32)], size: u64) -> Option<Vec<Extent>> {
        let mut b = ExtentBuilder::new(size);
        for r in runs {
            if r.0 as u64 + r.1 as u64 > self.blocks {
                return None;
            }
            b.push(self.start + r.0 as u64 * self.bs, r.1 as u64 * self.bs);
        }
        b.push(SPARSE, u64::MAX);
        Some(b.out)
    }

    fn load(&self, src: &Source, f: &Fork) -> Vec<u8> {
        // A damaged size must not ask for more than the volume or the disk holds.
        let size = f.size.min(self.blocks * self.bs).min(src.size).min(1 << 32);
        let ex = self.extents(&f.runs, size).unwrap_or_default();
        let file = FoundFile::new(String::new(), String::new(), size, ex, Origin::Carved);
        let mut b = vec![0; size as usize];
        FileData::new(src, &file).read_at(0, &mut b);
        b
    }

    /// (node size, first leaf) of the tree in `f`.
    fn header(&self, src: &Source, f: &Fork) -> Option<(usize, u32)> {
        let mut b = vec![0; 512];
        src.read_at(self.start + f.runs.first()?.0 as u64 * self.bs, &mut b);
        let size = be16(&b, 32) as usize;
        (b[8] == 1 && size.is_power_of_two() && size >= 512).then(|| (size, be32(&b, 24)))
    }
}

/// A catalog leaf node, wherever it lies.
pub fn looks_like_leaf(b: &[u8]) -> bool {
    b.len() >= 512 && b[8] == 0xff && b[9] == 1 && be16(b, 12) == 0 && be16(b, 10) > 0 && record(&b[14..512]).is_some()
}

#[derive(Clone, Debug, PartialEq)]
struct Record {
    parent: u64,
    name: String,
    id: u64,
    /// Files only.
    data: Option<(Fork, i64)>,
}

/// Parses the catalog record at the start of `b`. Returns `None` as its
/// content for thread records, together with its length.
fn record(b: &[u8]) -> Option<(Option<Record>, usize)> {
    if b.len() < 12 {
        return None;
    }
    let (key, parent, n) = (be16(b, 0) as usize, be32(b, 2), be16(b, 6) as usize);
    if key != 6 + n * 2 || n > 255 || parent == 0 || 2 + key + 8 > b.len() {
        return None;
    }
    let units: Vec<u16> = b[8..8 + n * 2].chunks_exact(2).map(|c| be16(c, 0)).collect();
    let d = &b[2 + key..];
    match be16(d, 0) {
        kind @ (1 | 2) if n > 0 && !units.contains(&0) => {
            let len = if kind == 1 { 88 } else { 248 };
            // A node found by its first sector may be cut short here.
            if d.len() < 20 || be32(d, 8) < 16 && kind == 2 || be32(d, 8) < 2 {
                return None;
            }
            // Stored decomposed; `/` and `:` are swapped between Finder and disk.
            let name: String = String::from_utf16_lossy(&units).nfc().map(|c| if c == '/' { ':' } else { c }).collect();
            let data = (kind == 2 && d.len() >= len).then(|| (Fork::parse(&d[88..168]), be32(d, 16) as i64 - MAC_EPOCH));
            let r = Record { parent: parent as u64, name, id: be32(d, 8) as u64, data };
            Some((Some(r), 2 + key + len))
        }
        3 | 4 if n == 0 => Some((None, 2 + key + 10 + be16(b.get(2 + key + 8..)?, 0) as usize * 2)).filter(|r| r.1 <= 540),
        _ => None,
    }
}

/// Records of a leaf: valid ones, then remains in its free space.
fn leaf(b: &[u8]) -> Option<(Vec<Record>, Vec<Record>)> {
    if b[8] != 0xff || b[9] != 1 {
        return None;
    }
    let n = be16(b, 10) as usize;
    if n == 0 || 14 + n * 2 + 2 > b.len() {
        return None;
    }
    let offset = |i: usize| be16(b, b.len() - 2 - i * 2) as usize;
    let limit = b.len() - n * 2 - 2;
    let mut live = Vec::new();
    for i in 0..n {
        live.extend(record(b.get(offset(i)..limit)?)?.0);
    }
    let mut old = Vec::new();
    let mut p = offset(n);
    while p + 12 < limit {
        match record(&b[p..limit]) {
            Some((r, len)) => {
                old.extend(r);
                p += len;
            }
            None => p += 2,
        }
    }
    Some((live, old))
}

pub fn scan(src: &Source, sb: &Super, loose: &[u64], ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let mut alloc = RangeSet::default();
    let bits: Vec<u8> = sb.load(src, &sb.bitmap).iter().map(|b| b.reverse_bits()).collect();
    super::ntfs::push_bits(&bits, &mut 0, sb.blocks, sb.start, sb.bs, &mut alloc);

    // Pieces beyond the first eight: (file, first block) -> runs
    let mut overflow: HashMap<(u64, u32), Vec<(u32, u32)>> = HashMap::new();
    if let Some((size, _)) = sb.header(src, &sb.overflow) {
        for b in sb.load(src, &sb.overflow).chunks_exact(size).filter(|b| b[8] == 0xff) {
            for i in 0..(be16(b, 10) as usize).min(size / 78) {
                let p = be16(b, size - 2 - i * 2) as usize;
                if let Some(r) = b.get(p..p + 76).filter(|r| be16(r, 0) == 10 && r[2] == 0) {
                    overflow.insert((be32(r, 4) as u64, be32(r, 8)), runs(&r[12..76]));
                }
            }
        }
    }
    let whole = |id: u64, f: &Fork| {
        let mut all = f.runs.clone();
        let mut n: u64 = all.iter().map(|r| r.1 as u64).sum();
        while n < f.blocks {
            let Some(r) = overflow.get(&(id, n as u32)).filter(|r| !r.is_empty()) else { break };
            n += r.iter().map(|r| r.1 as u64).sum::<u64>();
            all.extend(r);
        }
        (all, n)
    };

    let (mut now, mut old): (Vec<Record>, Vec<Record>) = Default::default();
    let (node, first) = sb.header(src, &sb.catalog).unwrap_or((8192, 0));
    let (all, _) = whole(4, &sb.catalog);
    let catalog = sb.load(src, &Fork { runs: all, ..sb.catalog.clone() });
    let nodes: Vec<&[u8]> = catalog.chunks_exact(node).collect();
    // The chain of leaves is the truth; all other nodes are leftovers.
    let mut chain = HashSet::new();
    let mut n = first as usize;
    while n > 0 && n < nodes.len() && chain.insert(n) {
        let Some((a, b)) = leaf(nodes[n]) else { break };
        now.extend(a);
        old.extend(b);
        n = be32(nodes[n], 0) as usize;
    }
    let intact = !chain.is_empty();
    for (i, b) in nodes.iter().enumerate().filter(|(i, _)| !chain.contains(i)) {
        if ctrl.should_stop() {
            return out;
        }
        if let Some((a, b)) = leaf(b).filter(|_| i > 0) {
            old.extend(a.into_iter().chain(b));
        }
    }
    let own: RangeSet = {
        let mut r = RangeSet::default();
        sb.catalog.runs.iter().for_each(|x| r.push(sb.start + x.0 as u64 * sb.bs, x.1 as u64 * sb.bs));
        r.normalize();
        r
    };
    for &at in loose.iter().filter(|&&p| !own.contains(p)) {
        // Another volume may have used another node size.
        for size in [node, 4096, 8192, 16384, 32768] {
            let mut b = vec![0; size];
            src.read_at(at, &mut b);
            if let Some((a, b)) = leaf(&b).filter(|_| be16(&b, size - 2) == 14) {
                old.extend(a.into_iter().chain(b));
                break;
            }
        }
    }

    let mut tree = Tree::default();
    for r in old.iter().chain(&now).filter(|r| r.data.is_none()) {
        tree.dirs.insert(r.id, (r.name.clone(), r.parent));
    }
    let known: HashSet<(u64, u64)> = now.iter().filter_map(|r| Some((r.id, r.data.as_ref()?.0.size))).collect();
    let mut seen = HashSet::new();
    let deleted = if intact { Origin::Deleted(FsKind::Hfs) } else { Origin::Lost(FsKind::Hfs) };
    let tagged = now.iter().map(|r| (r, Origin::Existing(FsKind::Hfs))).chain(old.iter().map(|r| (r, deleted)));
    for (r, origin) in tagged {
        let Some((f, mtime)) = &r.data else { continue };
        let stale = !matches!(origin, Origin::Existing(_));
        if f.size == 0 || f.size > 1 << 50 || stale && known.contains(&(r.id, f.size)) || !seen.insert((r.id, r.name.clone(), f.runs.clone())) {
            continue;
        }
        let (all, blocks) = whole(r.id, f);
        let Some(ex) = sb.extents(&all, f.size).filter(|_| !all.is_empty() && f.size.div_ceil(sb.bs) <= f.blocks) else { continue };
        let mut file = FoundFile::new(r.name.clone(), tree.path(r.parent, ROOT), f.size, ex, origin);
        file.modified = Some(*mtime).filter(|&t| t > 0);
        if stale && blocks < f.blocks {
            file.note = crate::i18n::mark("Heavily fragmented; the positions of its last parts are lost").into();
        }
        out.files.push(file);
    }
    if intact {
        alloc.normalize();
        out.allocated = Some(alloc);
    }
    out
}
