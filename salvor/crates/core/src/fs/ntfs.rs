use super::{ExtentBuilder, FsScan, Tree, Volume};
use crate::formats::header_matches;
use crate::model::{Ctrl, Extent, FoundFile, FsKind, Origin, SPARSE};
use crate::ranges::RangeSet;
use crate::source::{Data, Source};
use crate::util::{filetime, le16, le32, le64};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    pub start: u64,
    pub size: u64,
    pub cluster: u64,
    pub record: usize,
    mft: u64,
    mirror: u64,
}

const ROOT: u64 = 5;

impl Geometry {
    pub fn parse(b: &[u8], start: u64) -> Option<Self> {
        if b.len() < 512 || &b[3..11] != b"NTFS    " || b[510..512] != [0x55, 0xaa] {
            return None;
        }
        let ss = le16(b, 11) as u64;
        let spc = match b[13] {
            n @ 1..=128 => n as u64,
            n @ 244.. => 1 << (256 - n as u64),
            _ => return None,
        };
        let cluster = ss * spc;
        if !matches!(ss, 512 | 1024 | 2048 | 4096) || !cluster.is_power_of_two() || cluster > 2 << 20 {
            return None;
        }
        let record = match b[64] as i8 {
            n @ -16..=-9 => 1 << -n,
            n @ 1.. => n as usize * cluster as usize,
            _ => return None,
        };
        let size = le64(b, 40).checked_mul(ss).filter(|&s| s > 0 && s < 1 << 60)?;
        let (mft, mirror) = (le64(b, 48), le64(b, 56));
        if !(512..=65536).contains(&record) || mft.checked_mul(cluster)? >= size {
            return None;
        }
        Some(Geometry { start, size, cluster, record, mft, mirror })
    }

    /// Whether the MFT is where the boot sector says.
    pub fn verify(&self, src: &Source) -> bool {
        let mut b = [0; 48];
        src.read_at(self.start.saturating_add(self.mft * self.cluster), &mut b);
        looks_like_record(&b)
    }

    pub fn volume(&self) -> Volume {
        Volume { kind: FsKind::Ntfs, start: self.start, size: self.size, cluster: self.cluster, label: String::new() }
    }
}

type Runs = Vec<(Option<u64>, u64)>;

#[derive(Debug, Default)]
pub struct Rec {
    no: u64,
    seq: u16,
    in_use: bool,
    dir: bool,
    /// Non-zero when this record only extends another one.
    base: u64,
    name: String,
    name_rank: u8,
    parent: u64,
    parent_seq: u16,
    mtime: Option<i64>,
    resident: Option<Vec<u8>>,
    /// (first VCN, runs)
    runs: Vec<(u64, Runs)>,
    size: u64,
    compressed: bool,
    encrypted: bool,
}

/// Quick test whether a sector starts an MFT record.
pub fn looks_like_record(b: &[u8]) -> bool {
    b.len() >= 48
        && &b[..4] == b"FILE"
        && matches!(le16(b, 4), 0x2a | 0x30)
        && matches!(le32(b, 28), 1024 | 2048 | 4096)
        && le16(b, 20) as u32 >= 0x30
        && le32(b, 24) <= le32(b, 28)
}

fn parse_runs(mut b: &[u8]) -> Option<Runs> {
    let mut out = Vec::new();
    let mut lcn = 0i64;
    while let Some(&h) = b.first() {
        if h == 0 {
            break;
        }
        let (ln, on) = ((h & 15) as usize, (h >> 4) as usize);
        if ln == 0 || ln > 8 || on > 8 || b.len() < 1 + ln + on {
            return None;
        }
        let len = b[1..1 + ln].iter().rev().fold(0u64, |a, x| a << 8 | *x as u64);
        if on == 0 {
            out.push((None, len));
        } else {
            let f = &b[1 + ln..1 + ln + on];
            // Signed little-endian delta.
            let mut d = if f[on - 1] & 0x80 != 0 { -1i64 } else { 0 };
            for x in f.iter().rev() {
                d = d << 8 | *x as i64;
            }
            lcn = lcn.checked_add(d)?;
            out.push((Some(u64::try_from(lcn).ok()?), len));
        }
        b = &b[1 + ln + on..];
    }
    Some(out)
}

impl Rec {
    /// `raw` is modified by applying the update sequence fixups.
    pub fn parse(raw: &mut [u8], no: Option<u64>) -> Option<Rec> {
        if raw.len() < 512 || &raw[..4] != b"FILE" {
            return None;
        }
        let (uo, un) = (le16(raw, 4) as usize, le16(raw, 6) as usize);
        if un < 2 || uo + un * 2 > raw.len() || (un - 1) * 512 > raw.len() {
            return None;
        }
        let usn = [raw[uo], raw[uo + 1]];
        for i in 1..un {
            let end = i * 512 - 2;
            if raw[end..end + 2] != usn {
                return None;
            }
            raw[end] = raw[uo + i * 2];
            raw[end + 1] = raw[uo + i * 2 + 1];
        }
        let b = &*raw;
        let flags = le16(b, 22);
        let mut r = Rec {
            no: no.unwrap_or(le32(b, 44) as u64),
            seq: le16(b, 16),
            in_use: flags & 1 != 0,
            dir: flags & 2 != 0,
            base: le64(b, 32) & 0xffff_ffff_ffff,
            ..Default::default()
        };
        let mut p = le16(b, 20) as usize;
        while p + 24 <= b.len() {
            let (kind, len) = (le32(b, p), le32(b, p + 4) as usize);
            if kind == 0xffff_ffff || len < 24 || p + len > b.len() {
                break;
            }
            let a = &b[p..p + len];
            p += len;
            let nonres = a[8] != 0;
            let body = if nonres {
                &[][..]
            } else {
                let (l, o) = (le32(a, 16) as usize, le16(a, 20) as usize);
                a.get(o..o + l).unwrap_or_default()
            };
            match kind {
                0x10 if body.len() >= 16 => r.mtime = filetime(le64(body, 8)),
                0x30 if body.len() >= 66 => {
                    let n = body[64] as usize;
                    // Prefer the long name over the DOS one.
                    let rank = if body[65] == 2 { 1 } else { 2 };
                    if let Some(raw) = body.get(66..66 + n * 2).filter(|_| rank > r.name_rank) {
                        let u: Vec<u16> = raw.chunks_exact(2).map(|c| le16(c, 0)).collect();
                        r.name = String::from_utf16_lossy(&u);
                        r.name_rank = rank;
                        r.parent = le64(body, 0) & 0xffff_ffff_ffff;
                        r.parent_seq = le16(body, 6);
                    }
                }
                // Only the unnamed stream is the file's content.
                0x80 if a[9] == 0 => {
                    let f = le16(a, 12);
                    r.compressed |= f & 0xff != 0;
                    r.encrypted |= f & 0x4000 != 0;
                    if !nonres {
                        r.size = body.len() as u64;
                        r.resident = Some(body.to_vec());
                    } else if len >= 64 {
                        let vcn = le64(a, 16);
                        if vcn == 0 {
                            r.size = le64(a, 48);
                        }
                        if let Some(runs) = a.get(le16(a, 32) as usize..).and_then(parse_runs) {
                            r.runs.push((vcn, runs));
                        }
                    }
                }
                _ => {}
            }
        }
        Some(r)
    }
}

fn runs_to_extents(runs: &[(u64, Runs)], start: u64, cluster: u64, size: u64) -> Option<Vec<Extent>> {
    let mut b = ExtentBuilder::new(size);
    for (_, rs) in runs {
        for &(lcn, len) in rs {
            let bytes = len.checked_mul(cluster)?;
            match lcn {
                Some(l) => b.push(l.checked_mul(cluster)?.checked_add(start)?, bytes),
                None => b.push(SPARSE, bytes),
            }
        }
    }
    Some(b.out)
}

/// Turns records into files. `place` maps a file's runs to extents.
fn build(
    mut recs: Vec<Rec>,
    origin: impl Fn(&Rec) -> Origin,
    place: impl Fn(&Rec) -> Option<Vec<Extent>>,
) -> Vec<FoundFile> {
    // Fold extension records into their base record.
    let index: HashMap<u64, usize> = recs.iter().enumerate().filter(|(_, r)| r.base == 0).map(|(i, r)| (r.no, i)).collect();
    for i in 0..recs.len() {
        if recs[i].base == 0 {
            continue;
        }
        if let Some(&b) = index.get(&recs[i].base) {
            let (runs, name) = (std::mem::take(&mut recs[i].runs), std::mem::take(&mut recs[i].name));
            let (size, rank, parent, pseq) = (recs[i].size, recs[i].name_rank, recs[i].parent, recs[i].parent_seq);
            let base = &mut recs[b];
            if runs.iter().any(|r| r.0 == 0) {
                base.size = size;
            }
            base.runs.extend(runs);
            if rank > base.name_rank {
                (base.name, base.name_rank, base.parent, base.parent_seq) = (name, rank, parent, pseq);
            }
        }
    }
    let mut tree = Tree::default();
    let mut seqs = HashMap::new();
    for r in recs.iter().filter(|r| r.dir && r.base == 0 && !r.name.is_empty() && r.no != ROOT) {
        tree.dirs.insert(r.no, (r.name.clone(), r.parent));
        seqs.insert(r.no, (r.seq, r.in_use));
    }
    let mut out = Vec::new();
    for r in &mut recs {
        r.runs.sort_by_key(|x| x.0);
        if r.dir || r.base != 0 || r.name.is_empty() || r.size == 0 || (r.no < 24 && r.name.starts_with('$')) {
            continue;
        }
        // The parent's slot may have been reused by an unrelated folder.
        let parent_ok = r.parent == ROOT
            || seqs.get(&r.parent).is_some_and(|&(s, used)| s == r.parent_seq || !used && s == r.parent_seq.wrapping_add(1));
        let dir = if parent_ok { tree.path(r.parent, ROOT) } else { format!("Unknown folder {}", r.parent) };
        if dir.starts_with("$Extend") {
            continue;
        }
        let inline = r.resident.take();
        let extents = match (&inline, place(r)) {
            (Some(_), _) => Vec::new(),
            (None, Some(e)) if !e.is_empty() => e,
            _ => continue,
        };
        let mut f = FoundFile::new(r.name.clone(), dir, r.size, extents, origin(r));
        f.inline = inline;
        f.modified = r.mtime;
        if r.encrypted {
            f.note = "Encrypted by Windows (EFS); content is unreadable without the key".into();
        } else if r.compressed {
            f.note = "NTFS-compressed; content is saved without being decompressed".into();
        }
        out.push(f);
    }
    out
}

pub fn scan(src: &Source, g: &Geometry, ctrl: &Ctrl) -> FsScan {
    let mut out = FsScan::default();
    let mut raw = vec![0; g.record];
    let mut mft = None;
    for lcn in [g.mft, g.mirror] {
        src.read_at(g.start + lcn.saturating_mul(g.cluster), &mut raw);
        mft = Rec::parse(&mut raw, Some(0)).filter(|r| !r.runs.is_empty());
        if mft.is_some() {
            break;
        }
    }
    let Some(mft) = mft else { return out };
    let Some(mut extents) = runs_to_extents(&mft.runs, g.start, g.cluster, mft.size) else { return out };
    let mut recs = Vec::new();
    let mut bitmap = None;
    let mut no = 0u64;
    let mut i = 0;
    let mut buf = vec![0; 1 << 20];
    while let Some(e) = extents.get(i).copied() {
        i += 1;
        out.handled.push(e.offset, e.len);
        let mut p = 0;
        while p < e.len && !ctrl.should_stop() {
            let n = src.read_at(e.offset.saturating_add(p), &mut buf[..(e.len - p).min(1 << 20) as usize]);
            if n < g.record {
                break;
            }
            for raw in buf[..n].chunks_exact_mut(g.record) {
                if let Some(r) = Rec::parse(raw, Some(no)) {
                    if r.base == 0 && no == 6 {
                        bitmap = runs_to_extents(&r.runs, g.start, g.cluster, r.size);
                    }
                    // Continuation of a heavily fragmented MFT.
                    if r.in_use && no != 0 && r.base == 0 && r.name.is_empty() && !r.runs.is_empty() && r.runs[0].0 > 0 {
                        let more: u64 = r.runs.iter().flat_map(|x| &x.1).map(|x| x.1).sum();
                        if let Some(m) = runs_to_extents(&r.runs, g.start, g.cluster, more.saturating_mul(g.cluster)) {
                            extents.extend(m);
                        }
                    }
                    recs.push(r);
                }
                no += 1;
            }
            p += n as u64;
        }
    }
    out.allocated = bitmap.and_then(|b| read_bitmap(src, &b, g));
    out.handled.normalize();
    out.files = build(
        recs,
        |r| if r.in_use { Origin::Existing(FsKind::Ntfs) } else { Origin::Deleted(FsKind::Ntfs) },
        |r| runs_to_extents(&r.runs, g.start, g.cluster, r.size),
    );
    out
}

fn read_bitmap(src: &Source, extents: &[Extent], g: &Geometry) -> Option<RangeSet> {
    let total = g.size / g.cluster;
    let mut set = RangeSet::default();
    let mut lcn = 0u64;
    for e in extents {
        let mut p = 0;
        while p < e.len {
            let mut b = vec![0; (e.len - p).min(1 << 20) as usize];
            let n = src.read_at(e.offset.saturating_add(p), &mut b);
            if n == 0 {
                return None;
            }
            push_bits(&b, &mut lcn, total, g.start, g.cluster, &mut set);
            p += n as u64;
        }
    }
    set.normalize();
    // An all-empty bitmap means it was lost, not that the disk is empty.
    (!set.is_empty()).then_some(set)
}

pub(crate) fn push_bits(b: &[u8], unit: &mut u64, total: u64, base: u64, size: u64, set: &mut RangeSet) {
    for &x in b {
        for bit in 0..8 {
            if x >> bit & 1 != 0 && *unit < total {
                set.push(base + *unit * size, size);
            }
            *unit += 1;
        }
    }
}

/// Interprets records found by a raw sweep, i.e. of a volume whose boot sector
/// and MFT were replaced by a format. `hits` are record offsets, `volumes` the
/// candidate geometries (old boot sector copies first).
pub fn resolve_lost(src: &Source, hits: &[u64], volumes: &[Volume], ctrl: &Ctrl) -> Vec<FoundFile> {
    let mut recs = Vec::new();
    for &h in hits {
        if ctrl.should_stop() {
            return Vec::new();
        }
        let mut b = vec![0; 4096];
        let n = src.read_at(h, &mut b);
        if n < 1024 {
            continue;
        }
        let size = (le32(&b, 28) as usize).min(n);
        if let Some(r) = Rec::parse(&mut b[..size], None) {
            recs.push(r);
        }
    }
    // Which geometry is right? Vote with files whose content is recognisable.
    let mut cands: Vec<(u64, u64)> = Vec::new();
    for v in volumes {
        for cl in [v.cluster, 4096, 8192, 16384, 32768, 65536, 2048, 1024, 512] {
            if !cands.contains(&(v.start, cl)) {
                cands.push((v.start, cl));
            }
        }
    }
    let matches = |r: &Rec, (start, cl): (u64, u64)| -> bool {
        let Some(&(Some(lcn), _)) = r.runs.first().and_then(|x| x.1.first()) else { return false };
        let Some(off) = lcn.checked_mul(cl).and_then(|o| o.checked_add(start)) else { return false };
        let mut head = [0; 512];
        let n = src.read_at(off, &mut head);
        header_matches(&crate::model::ext_of(&r.name), &head[..n]) == Some(true)
    };
    let mut votes = vec![0u32; cands.len()];
    let sample = recs.iter().filter(|r| !r.dir && r.base == 0 && !r.runs.is_empty() && header_matches(&crate::model::ext_of(&r.name), &[0; 512]).is_some());
    for r in sample.take(2000) {
        for (i, &c) in cands.iter().enumerate() {
            votes[i] += matches(r, c) as u32;
        }
    }
    let mut order: Vec<usize> = (0..cands.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(votes[i]));
    let order: Vec<(u64, u64)> = order.into_iter().map(|i| cands[i]).collect();
    let Some(&first) = order.first() else { return Vec::new() };
    let mut files = build(recs, |_| Origin::Lost(FsKind::Ntfs), |r| {
        let (start, cl) = order.iter().copied().find(|&c| matches(r, c)).unwrap_or(first);
        let e = runs_to_extents(&r.runs, start, cl, r.size)?;
        e.iter().all(|e| e.offset == SPARSE || e.offset.saturating_add(e.len) <= src.size).then_some(e)
    });
    files.dedup_by(|a, b| a.name == b.name && a.dir == b.dir && a.extents == b.extents && a.inline == b.inline);
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_list() {
        // 0x18 clusters at 0x5634, then 0x10 clusters 0x20 before that, then a 4-cluster hole.
        let r = parse_runs(&[0x21, 0x18, 0x34, 0x56, 0x11, 0x10, 0xe0, 0x01, 0x04, 0x00]).unwrap();
        assert_eq!(r, [(Some(0x5634), 0x18), (Some(0x5614), 0x10), (None, 4)]);
        assert!(parse_runs(&[0x99]).is_none());
    }
}
